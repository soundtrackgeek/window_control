use crate::audio_capture::{EncodedAudioFrame, ProcessAudioCapturer};
use crate::audio_mute::{AudioMuteGuard, AudioMuteManager};
use crate::capture::{CapturedFrame, LatestFrameSlot, WindowCapturer};
use crate::clipboard::ClipboardWatcher;
use crate::config::{CaptureMode, HostConfig};
use crate::cursor::CursorTracker;
use crate::input::{InputInjector, focus_window};
use crate::popup_tracker::{PopupChange, PopupTracker};
use crate::screensaver::{ScreensaverGuard, ScreensaverManager};
use crate::window_mgr::{
    attach_or_launch_app, close_window_checked, close_windows_gracefully,
    collect_process_tree_pids, ensure_window_on_monitor, extract_app_icon, find_pids_for_exe,
    find_window_for_exe, find_windows_for_exe, force_terminate_pids, get_window_cloaked,
    get_window_metadata, get_window_pid, get_window_title, hwnd_from_u64, hwnd_to_u64,
    is_current_process_elevated, is_process_elevated, is_window_responsive, is_window_valid,
    list_windows, resize_client_area,
};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use window_control_protocol::{
    APP_VERSION, AppEntry, AppIconEntry, AudioConfig, CloseResult, ControlEvent, ControlRequest,
    GIT_COMMIT, HOST_UPDATE_TARGET, InputEvent, PROTOCOL_VERSION, PopupInfo, RoutedInput,
    STREAM_KIND_AUDIO, STREAM_KIND_VIDEO, VIDEO_FLAG_KEYFRAME, VideoFrameHeader, apply_git_update,
    check_git_update, detect_repo_dir, ensure_repo_dir, read_json_message, write_audio_frame,
    write_json_message, write_popup_stream_header, write_stream_kind, write_video_frame,
};
use window_control_video::MfH264Encoder;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerExitReason {
    Shutdown,
    RestartAfterUpdate,
}

pub struct ShutdownControl {
    pub startup_exe: PathBuf,
    notify: tokio::sync::Notify,
    reason: Mutex<Option<ServerExitReason>>,
    pub update_in_progress: AtomicBool,
}

impl ShutdownControl {
    pub fn new(startup_exe: PathBuf) -> Self {
        Self {
            startup_exe,
            notify: tokio::sync::Notify::new(),
            reason: Mutex::new(None),
            update_in_progress: AtomicBool::new(false),
        }
    }

    pub fn request_shutdown(&self) {
        if let Ok(mut guard) = self.reason.lock()
            && guard.is_none()
        {
            *guard = Some(ServerExitReason::Shutdown);
        }
        self.notify.notify_waiters();
    }

    pub fn request_restart(&self) {
        if let Ok(mut guard) = self.reason.lock() {
            *guard = Some(ServerExitReason::RestartAfterUpdate);
        }
        self.notify.notify_waiters();
    }

    pub fn current_reason(&self) -> Option<ServerExitReason> {
        self.reason.lock().ok().and_then(|g| *g)
    }

    pub async fn wait_for_exit(&self) -> ServerExitReason {
        loop {
            let notified = self.notify.notified();
            if let Some(reason) = self.current_reason() {
                return reason;
            }
            notified.await;
        }
    }
}

pub async fn run_server(endpoint: quinn::Endpoint, config: Arc<HostConfig>) -> Result<()> {
    run_server_with_mute(endpoint, AudioMuteManager::new(), config).await
}

pub async fn run_server_with_mute(
    endpoint: quinn::Endpoint,
    audio_mute: Arc<AudioMuteManager>,
    config: Arc<HostConfig>,
) -> Result<()> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("window-control-host.exe"));
    let shutdown = Arc::new(ShutdownControl::new(exe));
    let _ = run_server_with_control(endpoint, audio_mute, config, shutdown).await?;
    Ok(())
}

pub async fn run_server_with_control(
    endpoint: quinn::Endpoint,
    audio_mute: Arc<AudioMuteManager>,
    config: Arc<HostConfig>,
    shutdown: Arc<ShutdownControl>,
) -> Result<ServerExitReason> {
    let screensaver = ScreensaverManager::new();
    let mut conns = tokio::task::JoinSet::new();

    let exit_reason = loop {
        tokio::select! {
            reason = shutdown.wait_for_exit() => {
                break reason;
            }
            incoming_opt = endpoint.accept() => {
                let Some(incoming) = incoming_opt else {
                    break shutdown.current_reason().unwrap_or(ServerExitReason::Shutdown);
                };
                let cfg = Arc::clone(&config);
                let ss = Arc::clone(&screensaver);
                let am = Arc::clone(&audio_mute);
                let sd = Arc::clone(&shutdown);
                conns.spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            let remote = conn.remote_address();
                            info!(%remote, "QUIC client connected");
                            if let Err(err) = handle_connection(conn, cfg, ss, am, sd).await {
                                warn!(%remote, ?err, "session ended with error");
                            }
                        }
                        Err(err) => {
                            warn!(?err, "failed incoming QUIC handshake");
                        }
                    }
                });
            }
        }
        while conns.try_join_next().is_some() {}
    };

    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while conns.join_next().await.is_some() {}
    })
    .await;
    conns.abort_all();
    Ok(exit_reason)
}

struct PopupStreamHandle {
    stop: Arc<AtomicBool>,
    cap_stop: Arc<AtomicBool>,
    slot: Arc<LatestFrameSlot>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl PopupStreamHandle {
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cap_stop.store(true, Ordering::SeqCst);
        self.slot.wake();
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

struct ActiveStream {
    hwnd_raw: u64,
    force_keyframe: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    cap_stop: Arc<AtomicBool>,
    audio_stop: Arc<AtomicBool>,
    clipboard_stop: Arc<AtomicBool>,
    popup_stop: Arc<AtomicBool>,
    cursor_stop: Arc<AtomicBool>,
    slot: Arc<LatestFrameSlot>,
    popup_decorated_map: Arc<Mutex<HashMap<u64, bool>>>,
    popup_handles: Arc<Mutex<HashMap<u64, PopupStreamHandle>>>,
    clipboard_watcher: Option<Arc<ClipboardWatcher>>,
    _popup_tracker: Option<PopupTracker>,
    _guard: ScreensaverGuard,
    _audio_mute_guard: Option<AudioMuteGuard>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ActiveStream {
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cap_stop.store(true, Ordering::SeqCst);
        self.audio_stop.store(true, Ordering::SeqCst);
        self.clipboard_stop.store(true, Ordering::SeqCst);
        self.popup_stop.store(true, Ordering::SeqCst);
        self.cursor_stop.store(true, Ordering::SeqCst);
        self.slot.wake();
        if let Ok(mut guard) = self.popup_handles.lock() {
            for (_, handle) in guard.drain() {
                handle.shutdown();
            }
        }
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

async fn handle_connection(
    conn: quinn::Connection,
    config: Arc<HostConfig>,
    screensaver: Arc<ScreensaverManager>,
    audio_mute: Arc<AudioMuteManager>,
    shutdown: Arc<ShutdownControl>,
) -> Result<()> {
    let (mut ctrl_send, mut ctrl_recv) = conn
        .accept_bi()
        .await
        .context("accept control bidirectional stream")?;

    let hello: ControlRequest = read_json_message(&mut ctrl_recv)
        .await
        .context("read initial Hello")?;

    match hello {
        ControlRequest::Hello {
            protocol_version,
            auth_token,
            client_name,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let _ = write_json_message(
                    &mut ctrl_send,
                    &ControlEvent::AuthError {
                        message: format!(
                            "protocol version mismatch: client={protocol_version}, host={PROTOCOL_VERSION}"
                        ),
                    },
                )
                .await;
                return Ok(());
            }
            if !constant_time_eq(auth_token.as_bytes(), config.auth_token.as_bytes()) {
                let _ = write_json_message(
                    &mut ctrl_send,
                    &ControlEvent::AuthError {
                        message: "invalid auth token".into(),
                    },
                )
                .await;
                return Ok(());
            }
            let host_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "host".into());
            let host_elevated = is_current_process_elevated();
            info!(%client_name, host_elevated, "authenticated client");
            write_json_message(
                &mut ctrl_send,
                &ControlEvent::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    host_name,
                    host_version: Some(APP_VERSION.to_string()),
                    host_commit: Some(GIT_COMMIT.to_string()),
                    host_elevated: Some(host_elevated),
                },
            )
            .await?;
        }
        other => {
            let _ = write_json_message(
                &mut ctrl_send,
                &ControlEvent::AuthError {
                    message: format!("expected Hello first, got {other:?}"),
                },
            )
            .await;
            return Ok(());
        }
    }

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<ControlEvent>();
    let writer_task = tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            if write_json_message(&mut ctrl_send, &ev).await.is_err() {
                break;
            }
        }
    });

    let mut active: Option<ActiveStream> = None;

    loop {
        let req: ControlRequest = tokio::select! {
            _ = shutdown.wait_for_exit() => {
                debug!("host shutdown signaled, closing client control loop");
                break;
            }
            res = read_json_message(&mut ctrl_recv) => match res {
                Ok(req) => req,
                Err(err) => {
                    debug!(?err, "control stream closed");
                    break;
                }
            }
        };

        match req {
            ControlRequest::Hello { .. } => {
                let _ = event_tx.send(ControlEvent::Error {
                    message: "duplicate Hello".into(),
                });
            }
            ControlRequest::ListApps => {
                let apps = config
                    .apps
                    .iter()
                    .map(|(id, app)| {
                        let win = find_window_for_exe(&app.exe);
                        let hwnd = win.map(hwnd_to_u64);
                        let elevated = win
                            .map(|h| is_process_elevated(get_window_pid(h)))
                            .unwrap_or(false);
                        AppEntry {
                            id: id.clone(),
                            name: app.name.clone(),
                            exe: app.exe.clone(),
                            running: hwnd.is_some(),
                            hwnd,
                            elevated,
                        }
                    })
                    .collect();
                let _ = event_tx.send(ControlEvent::AppsList { apps });
            }
            ControlRequest::ListWindows => {
                let windows = tokio::task::spawn_blocking(list_windows)
                    .await
                    .unwrap_or_default();
                let _ = event_tx.send(ControlEvent::WindowsList { windows });
            }
            ControlRequest::AttachApp {
                app_id,
                initial_width,
                initial_height,
                audio,
                clipboard,
                popups,
            } => {
                if let Some(prev) = active.take() {
                    prev.shutdown();
                }
                let Some(app_cfg) = config.apps.get(&app_id).cloned() else {
                    warn!(%app_id, "client requested unknown app id");
                    let _ = event_tx.send(ControlEvent::Error {
                        message: format!("unknown app id '{app_id}'"),
                    });
                    continue;
                };
                match tokio::task::spawn_blocking(move || {
                    let hwnd = attach_or_launch_app(&app_cfg)?;
                    Ok::<_, anyhow::Error>((hwnd_to_u64(hwnd), app_cfg.capture_mode))
                })
                .await
                {
                    Ok(Ok((hwnd_raw, mode))) => {
                        match start_window_stream(
                            &conn,
                            &config,
                            &screensaver,
                            &audio_mute,
                            &event_tx,
                            hwnd_raw,
                            mode,
                            initial_width,
                            initial_height,
                            audio,
                            clipboard,
                            popups,
                        )
                        .await
                        {
                            Ok(stream) => active = Some(stream),
                            Err(err) => {
                                warn!(%app_id, hwnd = format_args!("0x{hwnd_raw:x}"), ?err, "failed to start window stream");
                                let _ = event_tx.send(ControlEvent::Error {
                                    message: format!("failed to start capture: {err:#}"),
                                });
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        warn!(%app_id, ?err, "attach_or_launch_app failed");
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("{err:#}"),
                        });
                    }
                    Err(err) => {
                        warn!(%app_id, ?err, "attach task panicked");
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("attach task panicked: {err}"),
                        });
                    }
                }
            }
            ControlRequest::AttachWindow {
                hwnd,
                initial_width,
                initial_height,
                audio,
                clipboard,
                popups,
            } => {
                if let Some(prev) = active.take() {
                    prev.shutdown();
                }
                match start_window_stream(
                    &conn,
                    &config,
                    &screensaver,
                    &audio_mute,
                    &event_tx,
                    hwnd,
                    CaptureMode::Client,
                    initial_width,
                    initial_height,
                    audio,
                    clipboard,
                    popups,
                )
                .await
                {
                    Ok(stream) => active = Some(stream),
                    Err(err) => {
                        warn!(hwnd = format_args!("0x{hwnd:x}"), ?err, "failed to attach window");
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("failed to attach HWND 0x{hwnd:x}: {err:#}"),
                        });
                    }
                }
            }
            ControlRequest::Resize { width, height } => {
                if let Some(stream) = &active {
                    let hwnd_raw = stream.hwnd_raw;
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(err) =
                            resize_client_area(hwnd_from_u64(hwnd_raw), width, height)
                        {
                            warn!(
                                hwnd = format_args!("0x{hwnd_raw:x}"),
                                width,
                                height,
                                ?err,
                                "failed to resize remote window"
                            );
                        }
                    })
                    .await;
                }
            }
            ControlRequest::ClosePopup { hwnd } => {
                if let Some(stream) = &active
                    && stream
                        .popup_decorated_map
                        .lock()
                        .ok()
                        .is_some_and(|m| m.contains_key(&hwnd))
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(err) = close_window_checked(hwnd_from_u64(hwnd)) {
                            warn!(hwnd = format_args!("0x{hwnd:x}"), ?err, "failed to close popup window");
                        }
                    })
                    .await;
                }
            }
            ControlRequest::ResizePopup {
                hwnd,
                width,
                height,
            } => {
                if let Some(stream) = &active
                    && stream
                        .popup_decorated_map
                        .lock()
                        .ok()
                        .is_some_and(|m| m.contains_key(&hwnd))
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        resize_client_area(hwnd_from_u64(hwnd), width, height)
                    })
                    .await;
                }
            }
            ControlRequest::SetClipboard { data } => {
                if let Some(stream) = &active
                    && let Some(watcher) = &stream.clipboard_watcher
                {
                    let watcher = Arc::clone(watcher);
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(err) = watcher.apply_remote(data) {
                            warn!(?err, "failed to apply remote clipboard update");
                        }
                    })
                    .await;
                }
            }
            ControlRequest::RequestKeyframe => {
                if let Some(stream) = &active {
                    stream.force_keyframe.store(true, Ordering::SeqCst);
                }
            }
            ControlRequest::CloseSession {
                close_remote_window,
            } => {
                if let Some(stream) = active.take() {
                    let hwnd_raw = stream.hwnd_raw;
                    stream.shutdown();
                    if close_remote_window {
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Err(err) = close_window_checked(hwnd_from_u64(hwnd_raw)) {
                                warn!(hwnd = format_args!("0x{hwnd_raw:x}"), ?err, "failed to close remote window on session exit");
                            }
                        })
                        .await;
                    }
                }
                break;
            }
            ControlRequest::CloseApp { app_id, force } => {
                let Some(app_cfg) = config.apps.get(&app_id).cloned() else {
                    warn!(%app_id, "client requested close for unknown app id");
                    let _ = event_tx.send(ControlEvent::Error {
                        message: format!("unknown app id '{app_id}'"),
                    });
                    continue;
                };
                if force
                    && let Some(stream) = &active
                    && find_windows_for_exe(&app_cfg.exe)
                        .into_iter()
                        .any(|h| hwnd_to_u64(h) == stream.hwnd_raw)
                    && let Some(prev) = active.take()
                {
                    prev.shutdown();
                }
                let outcome = tokio::task::spawn_blocking(move || {
                    let hwnds = find_windows_for_exe(&app_cfg.exe);
                    if force {
                        let mut pids: Vec<u32> = hwnds.into_iter().map(get_window_pid).collect();
                        pids.extend(find_pids_for_exe(&app_cfg.exe));
                        force_terminate_pids(&pids, &app_cfg.name)
                    } else if hwnds.is_empty() {
                        Ok(CloseResult {
                            closed_count: 0,
                            forced: false,
                            still_open: false,
                            message: format!("'{}' is not running", app_cfg.name),
                        })
                    } else {
                        close_windows_gracefully(&hwnds, &app_cfg.name, Duration::from_secs(2))
                    }
                })
                .await;
                match outcome {
                    Ok(Ok(result)) => {
                        info!(%app_id, force, closed = result.closed_count, still_open = result.still_open, msg = %result.message, "close app completed");
                        let _ = event_tx.send(ControlEvent::CloseResult { result });
                    }
                    Ok(Err(err)) => {
                        warn!(%app_id, force, ?err, "close app failed");
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("{err:#}"),
                        });
                    }
                    Err(err) => {
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("close app task panicked: {err}"),
                        });
                    }
                }
            }
            ControlRequest::CloseWindow { hwnd, force } => {
                if force
                    && active.as_ref().is_some_and(|s| s.hwnd_raw == hwnd)
                    && let Some(prev) = active.take()
                {
                    prev.shutdown();
                }
                let outcome = tokio::task::spawn_blocking(move || {
                    let h = hwnd_from_u64(hwnd);
                    if !is_window_valid(h) {
                        return Ok(CloseResult {
                            closed_count: 0,
                            forced: force,
                            still_open: false,
                            message: format!("window 0x{hwnd:x} is not open"),
                        });
                    }
                    let title = get_window_title(h);
                    let label = if title.trim().is_empty() {
                        format!("0x{hwnd:x}")
                    } else {
                        title
                    };
                    if force {
                        let pid = get_window_pid(h);
                        force_terminate_pids(&[pid], &label)
                    } else {
                        close_windows_gracefully(&[h], &label, Duration::from_secs(2))
                    }
                })
                .await;
                match outcome {
                    Ok(Ok(result)) => {
                        info!(hwnd = format_args!("0x{hwnd:x}"), force, closed = result.closed_count, still_open = result.still_open, msg = %result.message, "close window completed");
                        let _ = event_tx.send(ControlEvent::CloseResult { result });
                    }
                    Ok(Err(err)) => {
                        warn!(hwnd = format_args!("0x{hwnd:x}"), force, ?err, "close window failed");
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("{err:#}"),
                        });
                    }
                    Err(err) => {
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("close window task panicked: {err}"),
                        });
                    }
                }
            }
            ControlRequest::GetAppIcons => {
                let apps_snapshot: Vec<(String, String, String)> = config
                    .apps
                    .iter()
                    .map(|(id, app)| (id.clone(), app.name.clone(), app.exe.clone()))
                    .collect();
                let icons = tokio::task::spawn_blocking(move || {
                    apps_snapshot
                        .into_iter()
                        .map(|(id, name, exe)| AppIconEntry {
                            id,
                            name,
                            icon: extract_exe_or_window_icon(&exe),
                        })
                        .collect()
                })
                .await
                .unwrap_or_default();
                let _ = event_tx.send(ControlEvent::AppIcons { apps: icons });
            }
            ControlRequest::CheckUpdate => {
                let repo_cfg = config.repo_dir.clone();
                let branch = config.git_branch.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    let Some(repo) = detect_repo_dir(repo_cfg.as_deref()) else {
                        anyhow::bail!(
                            "window_control Git repository not found on host; configure `repo_dir` in host.toml or trigger update with clone"
                        );
                    };
                    check_git_update(&repo, &branch)
                })
                .await;
                match outcome {
                    Ok(Ok(status)) => {
                        let _ = event_tx.send(ControlEvent::UpdateStatus { status });
                    }
                    Ok(Err(err)) => {
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("{err:#}"),
                        });
                    }
                    Err(err) => {
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("update check panicked: {err}"),
                        });
                    }
                }
            }
            ControlRequest::TriggerUpdate { force } => {
                if shutdown
                    .update_in_progress
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    let _ = event_tx.send(ControlEvent::Error {
                        message: "host update is already in progress".into(),
                    });
                    continue;
                }
                if let Some(prev) = active.take() {
                    prev.shutdown();
                }

                let repo_cfg = config.repo_dir.clone();
                let repo_url = config.git_repo_url.clone();
                let branch = config.git_branch.clone();
                let startup_exe = shutdown.startup_exe.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    let repo = ensure_repo_dir(repo_cfg.as_deref(), &repo_url, &branch, true)?;
                    apply_git_update(&repo, &branch, &HOST_UPDATE_TARGET, &startup_exe, force)
                })
                .await;

                match outcome {
                    Ok(Ok(mut result)) => {
                        let will_restart = result.updated;
                        if will_restart {
                            result.restarting = true;
                        } else {
                            shutdown.update_in_progress.store(false, Ordering::SeqCst);
                        }
                        let _ = event_tx.send(ControlEvent::UpdateResult { result });
                        if will_restart {
                            // Give writer_task time to flush UpdateResult onto QUIC before closing.
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            shutdown.request_restart();
                            break;
                        }
                    }
                    Ok(Err(err)) => {
                        shutdown.update_in_progress.store(false, Ordering::SeqCst);
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("{err:#}"),
                        });
                    }
                    Err(err) => {
                        shutdown.update_in_progress.store(false, Ordering::SeqCst);
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("host update task panicked: {err}"),
                        });
                    }
                }
            }
        }
    }

    if let Some(stream) = active.take() {
        stream.shutdown();
    }
    drop(event_tx);
    let _ = writer_task.await;
    Ok(())
}

fn extract_exe_or_window_icon(exe_path: &str) -> Option<window_control_protocol::WindowIcon> {
    extract_app_icon(exe_path)
}

fn resolve_audio_config(config: &HostConfig, requested: Option<AudioConfig>) -> Option<AudioConfig> {
    if !config.audio_enabled {
        return None;
    }
    let mut effective = match requested {
        Some(req) if !req.enabled => return None,
        Some(req) => req,
        None => AudioConfig {
            enabled: true,
            codec: config.audio_codec,
            bitrate_kbps: config.audio_bitrate_kbps,
            mute_host: config.mute_host_during_stream,
        },
    };
    if !config.mute_host_during_stream {
        effective.mute_host = false;
    }
    Some(effective)
}

#[allow(clippy::too_many_arguments)]
async fn start_window_stream(
    conn: &quinn::Connection,
    config: &HostConfig,
    screensaver: &Arc<ScreensaverManager>,
    audio_mute: &Arc<AudioMuteManager>,
    event_tx: &mpsc::UnboundedSender<ControlEvent>,
    hwnd_raw: u64,
    capture_mode: CaptureMode,
    initial_width: Option<u32>,
    initial_height: Option<u32>,
    requested_audio: Option<AudioConfig>,
    requested_clipboard: Option<bool>,
    requested_popups: Option<bool>,
) -> Result<ActiveStream> {
    let guard = screensaver.acquire();
    if let Some(reason) = crate::screensaver::diagnose_input_desktop() {
        warn!(
            %reason,
            "host interactive desktop is not active; WGC capture and input may be blocked until unlocked"
        );
    }

    let (metadata, cloaked, responsive) = tokio::task::spawn_blocking(move || -> Result<_> {
        let hwnd = hwnd_from_u64(hwnd_raw);
        if let (Some(w), Some(h)) = (initial_width, initial_height) {
            let _ = resize_client_area(hwnd, w, h);
        }
        ensure_window_on_monitor(hwnd);
        let _ = focus_window(hwnd);
        let meta = get_window_metadata(hwnd, true)?;
        let cloaked = get_window_cloaked(hwnd);
        let responsive = is_window_responsive(hwnd, 250);
        Ok((meta, cloaked, responsive))
    })
    .await??;
    debug!(
        hwnd = format_args!("0x{hwnd_raw:x}"),
        pid = metadata.pid,
        width = metadata.client_width,
        height = metadata.client_height,
        cloaked,
        responsive,
        title = %metadata.title,
        "acquired remote window metadata"
    );
    if cloaked != 0 {
        warn!(
            hwnd = format_args!("0x{hwnd_raw:x}"),
            cloaked,
            "target window is DWM-cloaked (e.g. on another Windows Virtual Desktop); capture may produce 0 frames"
        );
    }
    if !responsive {
        warn!(
            hwnd = format_args!("0x{hwnd_raw:x}"),
            pid = metadata.pid,
            title = %metadata.title,
            "target window is NOT RESPONDING (hung); WGC and PrintWindow cannot capture frames until the app responds or is restarted"
        );
    }

    let max_fps = config.fps;
    let mut capturer = tokio::task::spawn_blocking(move || {
        WindowCapturer::start(hwnd_raw, capture_mode, max_fps)
    })
    .await??;
    debug!(
        hwnd = format_args!("0x{hwnd_raw:x}"),
        ?capture_mode,
        fps = max_fps,
        "window capturer initialized"
    );

    let audio_stop = Arc::new(AtomicBool::new(false));
    let mut audio_capturer: Option<ProcessAudioCapturer> = None;
    let mut audio_rx: Option<mpsc::Receiver<EncodedAudioFrame>> = None;
    let mut audio_info = None;
    let mut audio_mute_guard = None;

    if let Some(audio_cfg) = resolve_audio_config(config, requested_audio) {
        let (tx, rx) = mpsc::channel::<EncodedAudioFrame>(32);
        let pid = metadata.pid;
        let stop_flag = Arc::clone(&audio_stop);
        let start_res = tokio::task::spawn_blocking(move || {
            ProcessAudioCapturer::start(pid, audio_cfg.codec, audio_cfg.bitrate_kbps, tx, stop_flag)
        })
        .await;
        match start_res {
            Ok(Ok(cap)) => {
                audio_info = Some(cap.stream_info);
                audio_capturer = Some(cap);
                audio_rx = Some(rx);
                if audio_cfg.mute_host {
                    audio_mute_guard = Some(audio_mute.acquire());
                }
            }
            Ok(Err(err)) => {
                warn!(pid, ?err, "WASAPI process loopback failed; continuing video-only");
            }
            Err(err) => {
                warn!(pid, ?err, "WASAPI audio init task panicked; continuing video-only");
            }
        }
    }

    event_tx.send(ControlEvent::Attached {
        metadata: metadata.clone(),
        audio: audio_info,
    })?;
    debug!(
        hwnd = format_args!("0x{hwnd_raw:x}"),
        has_audio = audio_info.is_some(),
        "sent Attached control event"
    );

    let mut video_send = conn.open_uni().await.context("open video uni-stream")?;
    write_stream_kind(&mut video_send, STREAM_KIND_VIDEO)
        .await
        .context("write video stream kind")?;

    let audio_stream_and_rx = if let (Some(cap), Some(rx)) = (audio_capturer, audio_rx) {
        let mut audio_send = conn.open_uni().await.context("open audio uni-stream")?;
        write_stream_kind(&mut audio_send, STREAM_KIND_AUDIO)
            .await
            .context("write audio stream kind")?;
        Some((audio_send, cap, rx))
    } else {
        None
    };
    debug!(
        hwnd = format_args!("0x{hwnd_raw:x}"),
        has_audio = audio_stream_and_rx.is_some(),
        "opened host media uni-streams"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let force_keyframe = Arc::new(AtomicBool::new(true));

    let slot = Arc::clone(&capturer.slot);
    let slot_stream = Arc::clone(&slot);
    let cap_stop = Arc::clone(&capturer.stop);
    let cap_closed = Arc::clone(&capturer.closed);
    let stop_enc = Arc::clone(&stop);
    let fk_enc = Arc::clone(&force_keyframe);
    let fps = config.fps.max(1);
    let bitrate_bps = config.bitrate_kbps.saturating_mul(1000).max(500_000);
    let event_tx_enc = event_tx.clone();

    let (pkt_tx, mut pkt_rx) = mpsc::channel::<(VideoFrameHeader, Vec<u8>)>(4);

    let encode_handle = tokio::task::spawn_blocking(move || {
        let mut encoder: Option<MfH264Encoder> = None;
        let mut last_frame: Option<CapturedFrame> = None;
        let mut seq = 0u64;
        while !stop_enc.load(Ordering::Relaxed) && !cap_closed.load(Ordering::Relaxed) {
            let next = slot.take_wait(Duration::from_millis(100), &stop_enc, &cap_closed);
            let frame = match next {
                Some(f) => {
                    last_frame = Some(f.clone());
                    f
                }
                None if fk_enc.load(Ordering::Acquire) => match &last_frame {
                    Some(prev) => prev.clone(),
                    None => continue,
                },
                None => continue,
            };
            let enc = match &mut encoder {
                Some(e) => e,
                None => match MfH264Encoder::new(frame.width, frame.height, fps, bitrate_bps) {
                    Ok(e) => encoder.insert(e),
                    Err(err) => {
                        let _ = event_tx_enc.send(ControlEvent::Error {
                            message: format!("H264 encoder init failed: {err:#}"),
                        });
                        break;
                    }
                },
            };
            let key = fk_enc.swap(false, Ordering::SeqCst);
            let stride = (frame.width as usize) * 4;
            match enc.encode_bgra(&frame.bgra, frame.width, frame.height, stride, key) {
                Ok(packets) => {
                    for pkt in packets {
                        if seq == 0 {
                            info!(
                                width = pkt.width,
                                height = pkt.height,
                                bytes = pkt.annex_b.len(),
                                is_keyframe = pkt.is_keyframe,
                                "encoded first video frame"
                            );
                        }
                        let flags = if pkt.is_keyframe {
                            VIDEO_FLAG_KEYFRAME
                        } else {
                            0
                        };
                        let hdr = VideoFrameHeader {
                            seq,
                            timestamp_us: pkt.timestamp_us,
                            width: pkt.width,
                            height: pkt.height,
                            flags,
                            payload_len: pkt.annex_b.len() as u32,
                        };
                        seq += 1;
                        if pkt_tx.blocking_send((hdr, pkt.annex_b)).is_err() {
                            break;
                        }
                    }
                }
                Err(err) => {
                    warn!(?err, "H264 encode failed");
                    encoder = None;
                    fk_enc.store(true, Ordering::SeqCst);
                }
            }
        }
        capturer.shutdown();
    });

    let stop_send = Arc::clone(&stop);
    let video_send_task = tokio::spawn(async move {
        while let Some((hdr, payload)) = pkt_rx.recv().await {
            if stop_send.load(Ordering::Relaxed) {
                break;
            }
            if write_video_frame(&mut video_send, &hdr, &payload)
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = video_send.finish();
    });

    let mut tasks = vec![encode_handle, video_send_task];
    if let Some((mut audio_send, cap, mut rx)) = audio_stream_and_rx {
        let stop_audio_send = Arc::clone(&stop);
        let audio_stop_tx = Arc::clone(&audio_stop);
        let audio_send_task = tokio::spawn(async move {
            let _keep_alive = cap;
            while let Some(frame) = rx.recv().await {
                if stop_audio_send.load(Ordering::Relaxed)
                    || audio_stop_tx.load(Ordering::Relaxed)
                {
                    break;
                }
                if write_audio_frame(&mut audio_send, &frame.header, &frame.payload)
                    .await
                    .is_err()
                {
                    break;
                }
            }
            audio_stop_tx.store(true, Ordering::SeqCst);
            let _ = audio_send.finish();
        });
        tasks.push(audio_send_task);
    }

    let target_pid = metadata.pid;
    let tracked_pids = Arc::new(Mutex::new(collect_process_tree_pids(target_pid)));
    let clipboard_enabled = config.clipboard_sync && requested_clipboard.unwrap_or(true);
    let popups_enabled = config.popup_mirroring && requested_popups.unwrap_or(true);
    let cursor_enabled = config.cursor_sync;
    let popup_decorated_map = Arc::new(Mutex::new(HashMap::<u64, bool>::new()));
    let popup_handles = Arc::new(Mutex::new(HashMap::<u64, PopupStreamHandle>::new()));

    let conn_in = conn.clone();
    let stop_in = Arc::clone(&stop);
    let popup_map_in = Arc::clone(&popup_decorated_map);
    let tracked_pids_in = Arc::clone(&tracked_pids);
    let primary_window_mode = capture_mode == CaptureMode::Window;
    let input_task = tokio::spawn(async move {
        let (ev_tx, ev_rx) = std::sync::mpsc::channel::<(u64, InputEvent, bool, bool)>();
        let worker = std::thread::Builder::new()
            .name(format!("wc-input-{hwnd_raw:x}"))
            .spawn(move || {
                let mut injector = InputInjector::new();
                while let Ok((target_hwnd, ev, win_mode, allow_focus)) = ev_rx.recv() {
                    let pids_snapshot = if allow_focus {
                        tracked_pids_in.lock().ok().map(|g| g.clone())
                    } else {
                        None
                    };
                    injector.apply_event_with_pids(
                        target_hwnd,
                        ev,
                        win_mode,
                        allow_focus,
                        pids_snapshot.as_ref(),
                    );
                }
            })
            .ok();

        while !stop_in.load(Ordering::Relaxed) {
            let Ok(mut uni_recv) = conn_in.accept_uni().await else {
                break;
            };
            info!(hwnd = format_args!("0x{hwnd_raw:x}"), "input stream accepted");
            while !stop_in.load(Ordering::Relaxed) {
                match read_json_message::<_, RoutedInput>(&mut uni_recv).await {
                    Ok(routed) => {
                        if matches!(
                            routed.event,
                            InputEvent::MouseButton { .. } | InputEvent::Key { .. }
                        ) {
                            debug!(?routed, "forwarding input event");
                        }
                        let (target_hwnd, win_mode, allow_focus) = match routed.hwnd {
                            None => (hwnd_raw, primary_window_mode, true),
                            Some(pop_hwnd) => {
                                let decorated = popup_map_in
                                    .lock()
                                    .ok()
                                    .and_then(|m| m.get(&pop_hwnd).copied());
                                match decorated {
                                    Some(dec) => (pop_hwnd, !dec, dec),
                                    None => continue,
                                }
                            }
                        };
                        if ev_tx
                            .send((target_hwnd, routed.event, win_mode, allow_focus))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        if !stop_in.load(Ordering::Relaxed) {
                            warn!(?err, "input stream read ended");
                        }
                        break;
                    }
                }
            }
            let _ = ev_tx.send((
                hwnd_raw,
                InputEvent::ReleaseAllKeys,
                primary_window_mode,
                true,
            ));
        }
        drop(ev_tx);
        if let Some(handle) = worker {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
    });

    let cursor_stop = Arc::new(AtomicBool::new(false));
    if cursor_enabled {
        let stop_cur = Arc::clone(&stop);
        let cstop = Arc::clone(&cursor_stop);
        let event_tx_cur = event_tx.clone();
        let popup_map_cur = Arc::clone(&popup_decorated_map);
        let tracked_pids_cur = Arc::clone(&tracked_pids);
        let cursor_task = tokio::task::spawn_blocking(move || {
            let mut tracker = CursorTracker::new();
            while !stop_cur.load(Ordering::Relaxed) && !cstop.load(Ordering::Relaxed) {
                let mut tracked = vec![hwnd_raw];
                if let Ok(guard) = popup_map_cur.lock() {
                    tracked.extend(guard.keys().copied());
                }
                let pids_snap: HashSet<u32> = tracked_pids_cur
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|_| HashSet::from([target_pid]));
                if let Some(shape) = tracker.poll_if_targeting(Some(&pids_snap), Some(&tracked))
                    && event_tx_cur.send(ControlEvent::CursorChanged { shape }).is_err()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        });
        tasks.push(cursor_task);
    }

    let clipboard_stop = Arc::new(AtomicBool::new(false));
    let clipboard_watcher = if clipboard_enabled {
        let (clip_tx, mut clip_rx) = mpsc::unbounded_channel();
        let watcher = Arc::new(ClipboardWatcher::start(Arc::clone(&clipboard_stop), clip_tx));
        let stop_clip = Arc::clone(&stop);
        let cstop = Arc::clone(&clipboard_stop);
        let event_tx_clip = event_tx.clone();
        let clip_task = tokio::spawn(async move {
            while let Some(data) = clip_rx.recv().await {
                if stop_clip.load(Ordering::Relaxed) || cstop.load(Ordering::Relaxed) {
                    break;
                }
                if event_tx_clip
                    .send(ControlEvent::ClipboardUpdated { data })
                    .is_err()
                {
                    break;
                }
            }
        });
        tasks.push(clip_task);
        Some(watcher)
    } else {
        None
    };

    let popup_stop = Arc::new(AtomicBool::new(false));
    let popup_tracker = if popups_enabled {
        let (pop_tx, mut pop_rx) = mpsc::unbounded_channel();
        match PopupTracker::start(
            target_pid,
            hwnd_raw,
            Arc::clone(&tracked_pids),
            Arc::clone(&popup_stop),
            pop_tx,
        ) {
            Ok(tracker) => {
                let conn_pop = conn.clone();
                let stop_pop = Arc::clone(&stop);
                let pstop = Arc::clone(&popup_stop);
                let event_tx_pop = event_tx.clone();
                let popup_map = Arc::clone(&popup_decorated_map);
                let handles_map = Arc::clone(&popup_handles);
                let bitrate_kbps = config.bitrate_kbps;
                let popup_task = tokio::spawn(async move {
                    while let Some(change) = pop_rx.recv().await {
                        if stop_pop.load(Ordering::Relaxed) || pstop.load(Ordering::Relaxed) {
                            break;
                        }
                        match change {
                            PopupChange::Opened(info) => {
                                let pop_hwnd = info.hwnd;
                                info!(
                                    hwnd = format_args!("0x{pop_hwnd:x}"),
                                    width = info.width,
                                    height = info.height,
                                    decorated = info.decorated,
                                    "mirroring popup window"
                                );
                                if let Ok(mut m) = popup_map.lock() {
                                    m.insert(pop_hwnd, info.decorated);
                                }
                                if event_tx_pop
                                    .send(ControlEvent::PopupOpened { popup: info.clone() })
                                    .is_err()
                                {
                                    break;
                                }
                                match start_popup_video_stream(&conn_pop, info, bitrate_kbps).await
                                {
                                    Ok(handle) => {
                                        if let Ok(mut hs) = handles_map.lock()
                                            && let Some(old) = hs.insert(pop_hwnd, handle)
                                        {
                                            old.shutdown();
                                        }
                                    }
                                    Err(err) => {
                                        debug!(
                                            hwnd = format_args!("0x{pop_hwnd:x}"),
                                            ?err,
                                            "failed to start popup capture stream"
                                        );
                                    }
                                }
                            }
                            PopupChange::Updated(info) => {
                                if let Ok(mut m) = popup_map.lock() {
                                    m.insert(info.hwnd, info.decorated);
                                }
                                if event_tx_pop
                                    .send(ControlEvent::PopupUpdated { popup: info })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            PopupChange::Closed(pop_hwnd) => {
                                info!(
                                    hwnd = format_args!("0x{pop_hwnd:x}"),
                                    "closed mirrored popup window"
                                );
                                if let Ok(mut m) = popup_map.lock() {
                                    m.remove(&pop_hwnd);
                                }
                                if let Ok(mut hs) = handles_map.lock()
                                    && let Some(handle) = hs.remove(&pop_hwnd)
                                {
                                    handle.shutdown();
                                }
                                if event_tx_pop
                                    .send(ControlEvent::PopupClosed { hwnd: pop_hwnd })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                });
                tasks.push(popup_task);
                Some(tracker)
            }
            Err(err) => {
                warn!(?err, "failed to initialize popup tracker");
                None
            }
        }
    } else {
        None
    };

    let stop_meta = Arc::clone(&stop);
    let event_tx_meta = event_tx.clone();
    let mut last_title = metadata.title;
    let mut last_w = metadata.client_width;
    let mut last_h = metadata.client_height;

    let meta_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(500));
        while !stop_meta.load(Ordering::Relaxed) {
            interval.tick().await;
            let valid =
                tokio::task::spawn_blocking(move || is_window_valid(hwnd_from_u64(hwnd_raw)))
                    .await
                    .unwrap_or(false);
            if !valid {
                let _ = event_tx_meta.send(ControlEvent::RemoteClosed {
                    reason: "remote window closed".into(),
                });
                stop_meta.store(true, Ordering::SeqCst);
                break;
            }
            if let Ok(Ok(meta)) = tokio::task::spawn_blocking(move || {
                get_window_metadata(hwnd_from_u64(hwnd_raw), false)
            })
            .await
                && (meta.title != last_title
                    || meta.client_width != last_w
                    || meta.client_height != last_h)
            {
                last_title = meta.title.clone();
                last_w = meta.client_width;
                last_h = meta.client_height;
                let _ = event_tx_meta.send(ControlEvent::MetadataUpdated {
                    title: meta.title,
                    client_width: meta.client_width,
                    client_height: meta.client_height,
                });
            }
        }
    });

    tasks.push(input_task);
    tasks.push(meta_task);

    Ok(ActiveStream {
        hwnd_raw,
        force_keyframe,
        stop,
        cap_stop,
        audio_stop,
        clipboard_stop,
        popup_stop,
        cursor_stop,
        slot: slot_stream,
        popup_decorated_map,
        popup_handles,
        clipboard_watcher,
        _popup_tracker: popup_tracker,
        _guard: guard,
        _audio_mute_guard: audio_mute_guard,
        tasks,
    })
}

async fn start_popup_video_stream(
    conn: &quinn::Connection,
    info: PopupInfo,
    host_bitrate_kbps: u32,
) -> Result<PopupStreamHandle> {
    let pop_hwnd = info.hwnd;
    let mode = if info.decorated {
        CaptureMode::Client
    } else {
        CaptureMode::Window
    };
    let prefer_pw = !info.decorated;
    let mut capturer = tokio::task::spawn_blocking(move || {
        WindowCapturer::start_with_backend(pop_hwnd, mode, 30, prefer_pw)
    })
    .await??;

    let mut popup_send = conn.open_uni().await.context("open popup video uni-stream")?;
    write_popup_stream_header(&mut popup_send, pop_hwnd)
        .await
        .context("write popup stream header")?;

    let stop = Arc::new(AtomicBool::new(false));
    let slot = Arc::clone(&capturer.slot);
    let slot_stream = Arc::clone(&slot);
    let cap_stop = Arc::clone(&capturer.stop);
    let cap_closed = Arc::clone(&capturer.closed);
    let stop_enc = Arc::clone(&stop);
    let bitrate_bps = host_bitrate_kbps.clamp(1_000, 4_000).saturating_mul(1000);
    let (pkt_tx, mut pkt_rx) = mpsc::channel::<(VideoFrameHeader, Vec<u8>)>(4);

    let enc_handle = tokio::task::spawn_blocking(move || {
        let mut encoder: Option<MfH264Encoder> = None;
        let mut seq = 0u64;
        while !stop_enc.load(Ordering::Relaxed) && !cap_closed.load(Ordering::Relaxed) {
            let Some(frame) = slot.take_wait(Duration::from_millis(100), &stop_enc, &cap_closed)
            else {
                continue;
            };
            let enc = match &mut encoder {
                Some(e) => e,
                None => match MfH264Encoder::new(frame.width, frame.height, 30, bitrate_bps) {
                    Ok(e) => encoder.insert(e),
                    Err(err) => {
                        debug!(?err, hwnd = format_args!("0x{pop_hwnd:x}"), "popup H264 encoder init failed");
                        break;
                    }
                },
            };
            let stride = (frame.width as usize) * 4;
            match enc.encode_bgra(&frame.bgra, frame.width, frame.height, stride, seq == 0) {
                Ok(packets) => {
                    for pkt in packets {
                        let flags = if pkt.is_keyframe {
                            VIDEO_FLAG_KEYFRAME
                        } else {
                            0
                        };
                        let hdr = VideoFrameHeader {
                            seq,
                            timestamp_us: pkt.timestamp_us,
                            width: pkt.width,
                            height: pkt.height,
                            flags,
                            payload_len: pkt.annex_b.len() as u32,
                        };
                        seq += 1;
                        if pkt_tx.blocking_send((hdr, pkt.annex_b)).is_err() {
                            break;
                        }
                    }
                }
                Err(err) => {
                    debug!(?err, hwnd = format_args!("0x{pop_hwnd:x}"), "popup H264 encode failed");
                    encoder = None;
                }
            }
        }
        capturer.shutdown();
    });

    let stop_send = Arc::clone(&stop);
    let send_task = tokio::spawn(async move {
        while let Some((hdr, payload)) = pkt_rx.recv().await {
            if stop_send.load(Ordering::Relaxed) {
                break;
            }
            if write_video_frame(&mut popup_send, &hdr, &payload)
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = popup_send.finish();
    });

    Ok(PopupStreamHandle {
        stop,
        cap_stop,
        slot: slot_stream,
        tasks: vec![enc_handle, send_task],
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
