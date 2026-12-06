use crate::audio_capture::{EncodedAudioFrame, ProcessAudioCapturer};
use crate::audio_mute::{AudioMuteGuard, AudioMuteManager};
use crate::capture::{CapturedFrame, LatestFrameSlot, WindowCapturer};
use crate::config::{CaptureMode, HostConfig};
use crate::input::{InputInjector, focus_window};
use crate::screensaver::{ScreensaverGuard, ScreensaverManager};
use crate::window_mgr::{
    attach_or_launch_app, close_window, find_window_for_exe, get_window_cloaked,
    get_window_metadata, hwnd_from_u64, hwnd_to_u64, is_window_responsive, is_window_valid,
    list_windows, resize_client_area,
};
use anyhow::{Context, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use window_control_protocol::{
    AppEntry, AudioConfig, ControlEvent, ControlRequest, InputEvent, PROTOCOL_VERSION,
    STREAM_KIND_AUDIO, STREAM_KIND_VIDEO, VIDEO_FLAG_KEYFRAME, VideoFrameHeader, read_json_message,
    write_audio_frame, write_json_message, write_stream_kind, write_video_frame,
};
use window_control_video::MfH264Encoder;

pub async fn run_server(endpoint: quinn::Endpoint, config: Arc<HostConfig>) -> Result<()> {
    run_server_with_mute(endpoint, AudioMuteManager::new(), config).await
}

pub async fn run_server_with_mute(
    endpoint: quinn::Endpoint,
    audio_mute: Arc<AudioMuteManager>,
    config: Arc<HostConfig>,
) -> Result<()> {
    let screensaver = ScreensaverManager::new();
    while let Some(incoming) = endpoint.accept().await {
        let cfg = Arc::clone(&config);
        let ss = Arc::clone(&screensaver);
        let am = Arc::clone(&audio_mute);
        tokio::spawn(async move {
            match incoming.await {
                Ok(conn) => {
                    let remote = conn.remote_address();
                    info!(%remote, "QUIC client connected");
                    if let Err(err) = handle_connection(conn, cfg, ss, am).await {
                        warn!(%remote, ?err, "session ended with error");
                    }
                }
                Err(err) => {
                    warn!(?err, "failed incoming QUIC handshake");
                }
            }
        });
    }
    Ok(())
}

struct ActiveStream {
    hwnd_raw: u64,
    force_keyframe: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    cap_stop: Arc<AtomicBool>,
    audio_stop: Arc<AtomicBool>,
    slot: Arc<LatestFrameSlot>,
    _guard: ScreensaverGuard,
    _audio_mute_guard: Option<AudioMuteGuard>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ActiveStream {
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cap_stop.store(true, Ordering::SeqCst);
        self.audio_stop.store(true, Ordering::SeqCst);
        self.slot.wake();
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
            info!(%client_name, "authenticated client");
            write_json_message(
                &mut ctrl_send,
                &ControlEvent::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    host_name,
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
        let req: ControlRequest = match read_json_message(&mut ctrl_recv).await {
            Ok(req) => req,
            Err(err) => {
                debug!(?err, "control stream closed");
                break;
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
                        let hwnd = find_window_for_exe(&app.exe).map(hwnd_to_u64);
                        AppEntry {
                            id: id.clone(),
                            name: app.name.clone(),
                            exe: app.exe.clone(),
                            running: hwnd.is_some(),
                            hwnd,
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
            } => {
                if let Some(prev) = active.take() {
                    prev.shutdown();
                }
                let Some(app_cfg) = config.apps.get(&app_id).cloned() else {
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
                        )
                        .await
                        {
                            Ok(stream) => active = Some(stream),
                            Err(err) => {
                                let _ = event_tx.send(ControlEvent::Error {
                                    message: format!("failed to start capture: {err:#}"),
                                });
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        let _ = event_tx.send(ControlEvent::Error {
                            message: format!("{err:#}"),
                        });
                    }
                    Err(err) => {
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
                )
                .await
                {
                    Ok(stream) => active = Some(stream),
                    Err(err) => {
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
                        resize_client_area(hwnd_from_u64(hwnd_raw), width, height)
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
                            close_window(hwnd_from_u64(hwnd_raw))
                        })
                        .await;
                    }
                }
                break;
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

    let conn_in = conn.clone();
    let stop_in = Arc::clone(&stop);
    let input_task = tokio::spawn(async move {
        let (ev_tx, ev_rx) = std::sync::mpsc::channel::<InputEvent>();
        let worker = std::thread::Builder::new()
            .name(format!("wc-input-{hwnd_raw:x}"))
            .spawn(move || {
                let mut injector = InputInjector::new();
                while let Ok(ev) = ev_rx.recv() {
                    injector.apply_event(hwnd_raw, ev);
                }
            })
            .ok();

        while !stop_in.load(Ordering::Relaxed) {
            let Ok(mut uni_recv) = conn_in.accept_uni().await else {
                break;
            };
            info!(hwnd = format_args!("0x{hwnd_raw:x}"), "input stream accepted");
            while !stop_in.load(Ordering::Relaxed) {
                match read_json_message::<_, InputEvent>(&mut uni_recv).await {
                    Ok(ev) => {
                        if matches!(ev, InputEvent::MouseButton { .. } | InputEvent::Key { .. }) {
                            debug!(?ev, "forwarding input event");
                        }
                        if ev_tx.send(ev).is_err() {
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
            let _ = ev_tx.send(InputEvent::ReleaseAllKeys);
        }
        drop(ev_tx);
        if let Some(handle) = worker {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
    });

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
        slot: slot_stream,
        _guard: guard,
        _audio_mute_guard: audio_mute_guard,
        tasks,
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
