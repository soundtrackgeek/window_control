use crate::clipboard::ClipboardWatcher;
use anyhow::{Context, Result, anyhow, bail};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use window_control_audio::{AudioDecoder, AudioPlayer, SAMPLES_PER_FRAME};
use window_control_protocol::{
    AppEntry, AppIconEntry, AudioStreamInfo, ClipboardData, CloseResult, ControlEvent,
    ControlRequest, CursorShape, DEFAULT_PORT, PROTOCOL_VERSION, PopupInfo, RoutedInput,
    STREAM_KIND_AUDIO, STREAM_KIND_POPUP_VIDEO, STREAM_KIND_VIDEO, UpdateResult, UpdateStatus,
    WindowEntry, WindowMetadata, build_client_config, read_audio_frame, read_json_message,
    read_popup_stream_hwnd, read_stream_kind, read_video_frame, write_json_message,
};
use window_control_video::{DecodedFrame, MfH264Decoder};
use winit::event_loop::EventLoopProxy;

#[derive(Debug)]
pub enum ViewerEvent {
    FrameReady {
        hwnd: u64,
    },
    MetadataUpdated {
        title: String,
        client_width: u32,
        client_height: u32,
    },
    PopupOpened {
        popup: PopupInfo,
    },
    PopupUpdated {
        popup: PopupInfo,
    },
    PopupClosed {
        hwnd: u64,
    },
    CursorChanged {
        shape: CursorShape,
    },
    Disconnected {
        reason: String,
    },
}

#[derive(Debug)]
pub enum ClientCommand {
    Input(RoutedInput),
    Resize { width: u32, height: u32 },
    ResizePopup { hwnd: u64, width: u32, height: u32 },
    ClosePopup { hwnd: u64 },
    SetClipboard(ClipboardData),
    RequestKeyframe,
    Close { close_remote_window: bool },
}

pub struct ConnectedHost {
    pub endpoint: Endpoint,
    pub conn: Connection,
    pub ctrl_send: SendStream,
    pub ctrl_recv: RecvStream,
    pub host_name: String,
    pub host_version: Option<String>,
    pub host_commit: Option<String>,
    pub host_elevated: Option<bool>,
    pub observed_fingerprint: Option<String>,
}

pub async fn resolve_host_endpoint(host_spec: &str) -> Result<(SocketAddr, String)> {
    let normalized = if host_spec.starts_with('[') {
        if host_spec.contains("]:") {
            host_spec.to_string()
        } else {
            format!("{host_spec}:{DEFAULT_PORT}")
        }
    } else if host_spec.contains(':') {
        host_spec.to_string()
    } else {
        format!("{host_spec}:{DEFAULT_PORT}")
    };

    let mut addrs = tokio::net::lookup_host(&normalized)
        .await
        .with_context(|| format!("resolve host '{normalized}'"))?;
    let socket_addr = addrs
        .next()
        .ok_or_else(|| anyhow!("no addresses returned for '{normalized}'"))?;

    let host_part = normalized
        .rsplit_once(':')
        .map(|(h, _)| h.trim_matches(['[', ']']))
        .unwrap_or("localhost");
    let sni_name = if host_part.parse::<IpAddr>().is_ok() || host_part.is_empty() {
        "localhost".to_owned()
    } else {
        host_part.to_owned()
    };

    Ok((socket_addr, sni_name))
}

pub async fn connect_and_auth(
    host_spec: &str,
    auth_token: &str,
    expected_fingerprint: Option<String>,
) -> Result<ConnectedHost> {
    if auth_token.trim().is_empty() {
        bail!("auth_token is empty; run `window-control pair ...` or configure client.toml");
    }

    let (socket_addr, sni_name) = resolve_host_endpoint(host_spec).await?;
    let observed_sink = Arc::new(Mutex::new(None));
    let client_cfg = build_client_config(expected_fingerprint, Some(Arc::clone(&observed_sink)))?;

    let mut endpoint = Endpoint::client("0.0.0.0:0".parse::<SocketAddr>()?)?;
    endpoint.set_default_client_config(client_cfg);

    let conn = endpoint
        .connect(socket_addr, &sni_name)
        .context("initiate QUIC connect")?
        .await
        .with_context(|| format!("QUIC handshake failed with {socket_addr}"))?;

    let (mut ctrl_send, mut ctrl_recv) = conn
        .open_bi()
        .await
        .context("open control stream")?;

    let client_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "client".into());
    write_json_message(
        &mut ctrl_send,
        &ControlRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
            auth_token: auth_token.to_owned(),
            client_name,
        },
    )
    .await?;

    let (host_name, host_version, host_commit, host_elevated) =
        match read_json_message::<_, ControlEvent>(&mut ctrl_recv).await? {
            ControlEvent::Welcome {
                protocol_version,
                host_name,
                host_version,
                host_commit,
                host_elevated,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    bail!("protocol mismatch: host={protocol_version}, client={PROTOCOL_VERSION}");
                }
                (host_name, host_version, host_commit, host_elevated)
            }
            ControlEvent::AuthError { message } => bail!("authentication rejected: {message}"),
            other => bail!("unexpected handshake response: {other:?}"),
        };

    let observed_fingerprint = observed_sink.lock().ok().and_then(|g| g.clone());
    Ok(ConnectedHost {
        endpoint,
        conn,
        ctrl_send,
        ctrl_recv,
        host_name,
        host_version,
        host_commit,
        host_elevated,
        observed_fingerprint,
    })
}

pub async fn fetch_apps(host: &mut ConnectedHost) -> Result<Vec<AppEntry>> {
    write_json_message(&mut host.ctrl_send, &ControlRequest::ListApps).await?;
    match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
        ControlEvent::AppsList { apps } => Ok(apps),
        ControlEvent::Error { message } => bail!("host error: {message}"),
        other => bail!("unexpected response to ListApps: {other:?}"),
    }
}

pub async fn fetch_windows(host: &mut ConnectedHost) -> Result<Vec<WindowEntry>> {
    write_json_message(&mut host.ctrl_send, &ControlRequest::ListWindows).await?;
    match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
        ControlEvent::WindowsList { windows } => Ok(windows),
        ControlEvent::Error { message } => bail!("host error: {message}"),
        other => bail!("unexpected response to ListWindows: {other:?}"),
    }
}

pub async fn fetch_app_icons(host: &mut ConnectedHost) -> Result<Vec<AppIconEntry>> {
    write_json_message(&mut host.ctrl_send, &ControlRequest::GetAppIcons).await?;
    match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
        ControlEvent::AppIcons { apps } => Ok(apps),
        ControlEvent::Error { message } => bail!("host error: {message}"),
        other => bail!("unexpected response to GetAppIcons: {other:?}"),
    }
}

pub async fn check_host_update(host: &mut ConnectedHost) -> Result<UpdateStatus> {
    write_json_message(&mut host.ctrl_send, &ControlRequest::CheckUpdate).await?;
    match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
        ControlEvent::UpdateStatus { status } => Ok(status),
        ControlEvent::Error { message } => bail!("host error: {message}"),
        other => bail!("unexpected response to CheckUpdate: {other:?}"),
    }
}

pub async fn trigger_host_update(host: &mut ConnectedHost, force: bool) -> Result<UpdateResult> {
    write_json_message(&mut host.ctrl_send, &ControlRequest::TriggerUpdate { force }).await?;
    match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
        ControlEvent::UpdateResult { result } => Ok(result),
        ControlEvent::Error { message } => bail!("host error: {message}"),
        other => bail!("unexpected response to TriggerUpdate: {other:?}"),
    }
}

pub async fn close_remote_app(
    host: &mut ConnectedHost,
    app_id: &str,
    force: bool,
) -> Result<CloseResult> {
    write_json_message(
        &mut host.ctrl_send,
        &ControlRequest::CloseApp {
            app_id: app_id.to_owned(),
            force,
        },
    )
    .await?;
    match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
        ControlEvent::CloseResult { result } => Ok(result),
        ControlEvent::Error { message } => bail!("{message}"),
        other => bail!("unexpected response to CloseApp: {other:?}"),
    }
}

pub async fn close_remote_window(
    host: &mut ConnectedHost,
    hwnd: u64,
    force: bool,
) -> Result<CloseResult> {
    write_json_message(
        &mut host.ctrl_send,
        &ControlRequest::CloseWindow { hwnd, force },
    )
    .await?;
    match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
        ControlEvent::CloseResult { result } => Ok(result),
        ControlEvent::Error { message } => bail!("{message}"),
        other => bail!("unexpected response to CloseWindow: {other:?}"),
    }
}

pub type FrameSlot = Arc<Mutex<Option<DecodedFrame>>>;
pub type PopupFrameSlots = Arc<Mutex<HashMap<u64, FrameSlot>>>;

pub struct ActiveViewerSession {
    pub host_name: String,
    pub metadata: WindowMetadata,
    pub latest_frame: FrameSlot,
    pub popup_frame_slots: PopupFrameSlots,
    pub cmd_tx: mpsc::UnboundedSender<ClientCommand>,
    clipboard_stop: Arc<AtomicBool>,
    _clipboard_watcher: Option<Arc<ClipboardWatcher>>,
}

impl Drop for ActiveViewerSession {
    fn drop(&mut self) {
        self.clipboard_stop.store(true, Ordering::SeqCst);
    }
}

pub fn get_or_create_frame_slot(slots: &PopupFrameSlots, hwnd: u64) -> FrameSlot {
    let mut guard = slots.lock().expect("popup slots mutex poisoned");
    Arc::clone(guard.entry(hwnd).or_insert_with(|| Arc::new(Mutex::new(None))))
}

pub async fn attach_and_start_session(
    mut host: ConnectedHost,
    request: ControlRequest,
    proxy: EventLoopProxy<ViewerEvent>,
    clipboard_enabled: bool,
) -> Result<ActiveViewerSession> {
    write_json_message(&mut host.ctrl_send, &request).await?;
    let (metadata, audio_info) =
        match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
            ControlEvent::Attached { metadata, audio } => (metadata, audio),
            ControlEvent::Error { message } => bail!("host failed to attach: {message}"),
            other => bail!("unexpected response while attaching: {other:?}"),
        };

    let audio_codec = audio_info
        .map(|a| format!("{:?}", a.codec))
        .unwrap_or_else(|| "none".into());
    info!(
        host = %host.host_name,
        title = %metadata.title,
        width = metadata.client_width,
        height = metadata.client_height,
        audio = %audio_codec,
        "attached to remote window"
    );

    let popup_frame_slots = Arc::new(Mutex::new(HashMap::new()));
    let cmd_pair = mpsc::unbounded_channel::<ClientCommand>();
    let (cmd_tx, cmd_rx) = cmd_pair;

    let expected_streams = if audio_info.is_some() { 2 } else { 1 };
    let mut video_recv: Option<RecvStream> = None;
    let mut audio_recv: Option<RecvStream> = None;
    let mut initial_popups: Vec<(u64, RecvStream)> = Vec::new();
    while video_recv.is_none() || (audio_info.is_some() && audio_recv.is_none()) {
        let mut stream = host
            .conn
            .accept_uni()
            .await
            .context("accept media stream from host")?;
        match read_stream_kind(&mut stream)
            .await
            .context("read incoming stream kind")?
        {
            STREAM_KIND_VIDEO => {
                if video_recv.replace(stream).is_some() {
                    bail!("host opened duplicate video stream");
                }
            }
            STREAM_KIND_AUDIO => {
                if audio_recv.replace(stream).is_some() {
                    bail!("host opened duplicate audio stream");
                }
            }
            STREAM_KIND_POPUP_VIDEO => {
                let pop_hwnd = read_popup_stream_hwnd(&mut stream)
                    .await
                    .context("read popup stream HWND")?;
                initial_popups.push((pop_hwnd, stream));
            }
            other => bail!("unknown incoming stream kind: {other}"),
        }
        if initial_popups.len() > 16 && video_recv.is_none() {
            bail!("host opened too many streams ({expected_streams} expected) without video");
        }
    }
    let video_recv = video_recv.context("host did not open video stream")?;

    let input_send = host
        .conn
        .open_uni()
        .await
        .context("open input stream to host")?;

    let primary_hwnd = metadata.hwnd;
    let latest_frame = Arc::new(Mutex::new(None));

    spawn_video_pipeline(
        primary_hwnd,
        video_recv,
        Arc::clone(&latest_frame),
        cmd_tx.clone(),
        proxy.clone(),
    );
    if let (Some(audio_stream), Some(info)) = (audio_recv, audio_info) {
        spawn_audio_pipeline(audio_stream, info);
    }
    for (pop_hwnd, stream) in initial_popups {
        let slot = get_or_create_frame_slot(&popup_frame_slots, pop_hwnd);
        spawn_video_pipeline(pop_hwnd, stream, slot, cmd_tx.clone(), proxy.clone());
    }
    spawn_popup_stream_acceptor(
        host.conn.clone(),
        Arc::clone(&popup_frame_slots),
        cmd_tx.clone(),
        proxy.clone(),
    );

    let clipboard_stop = Arc::new(AtomicBool::new(false));
    let clipboard_watcher = if clipboard_enabled {
        let (clip_tx, mut clip_rx) = mpsc::unbounded_channel();
        let watcher = Arc::new(ClipboardWatcher::start(Arc::clone(&clipboard_stop), clip_tx));
        let cmd_clip = cmd_tx.clone();
        let cstop = Arc::clone(&clipboard_stop);
        tokio::spawn(async move {
            while let Some(data) = clip_rx.recv().await {
                if cstop.load(Ordering::Relaxed) {
                    break;
                }
                if cmd_clip.send(ClientCommand::SetClipboard(data)).is_err() {
                    break;
                }
            }
        });
        Some(watcher)
    } else {
        None
    };

    spawn_control_reader(host.ctrl_recv, proxy, clipboard_watcher.clone());
    spawn_command_writer(host.endpoint, host.conn, host.ctrl_send, input_send, cmd_rx);

    Ok(ActiveViewerSession {
        host_name: host.host_name,
        metadata,
        latest_frame,
        popup_frame_slots,
        cmd_tx,
        clipboard_stop,
        _clipboard_watcher: clipboard_watcher,
    })
}

fn spawn_popup_stream_acceptor(
    conn: Connection,
    popup_frame_slots: PopupFrameSlots,
    cmd_tx: mpsc::UnboundedSender<ClientCommand>,
    proxy: EventLoopProxy<ViewerEvent>,
) {
    tokio::spawn(async move {
        loop {
            let Ok(mut stream) = conn.accept_uni().await else {
                break;
            };
            match read_stream_kind(&mut stream).await {
                Ok(STREAM_KIND_POPUP_VIDEO) => {
                    let Ok(pop_hwnd) = read_popup_stream_hwnd(&mut stream).await else {
                        continue;
                    };
                    let slot = get_or_create_frame_slot(&popup_frame_slots, pop_hwnd);
                    spawn_video_pipeline(pop_hwnd, stream, slot, cmd_tx.clone(), proxy.clone());
                }
                Ok(other) => {
                    warn!(kind = other, "unexpected late uni-stream kind from host");
                }
                Err(_) => break,
            }
        }
        debug!("popup uni-stream acceptor exited");
    });
}

fn spawn_video_pipeline(
    target_hwnd: u64,
    mut video_recv: RecvStream,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    cmd_tx: mpsc::UnboundedSender<ClientCommand>,
    proxy: EventLoopProxy<ViewerEvent>,
) {
    let (pkt_tx, pkt_rx) = std::sync::mpsc::sync_channel::<(u32, u32, Vec<u8>)>(8);

    tokio::spawn(async move {
        while let Ok((hdr, payload)) = read_video_frame(&mut video_recv).await {
            if pkt_tx.send((hdr.width, hdr.height, payload)).is_err() {
                break;
            }
        }
        debug!(hwnd = format_args!("0x{target_hwnd:x}"), "video stream receiver exited");
    });

    std::thread::Builder::new()
        .name(format!("wc-vdec-{target_hwnd:x}"))
        .spawn(move || {
            let mut decoder = match MfH264Decoder::new() {
                Ok(d) => d,
                Err(err) => {
                    let _ = proxy.send_event(ViewerEvent::Disconnected {
                        reason: format!("failed to initialize H264 decoder: {err:#}"),
                    });
                    return;
                }
            };

            let mut logged_first = false;
            while let Ok((w, h, payload)) = pkt_rx.recv() {
                // Drain queued packets only up to keeping decoder in sync? No: H264 P-frames depend
                // on previous frames, so decode every packet sequentially and overwrite `latest_frame`.
                match decoder.decode(&payload, w, h) {
                    Ok(frames) => {
                        if let Some(last) = frames.into_iter().last() {
                            if !logged_first {
                                logged_first = true;
                                info!(
                                    hwnd = format_args!("0x{target_hwnd:x}"),
                                    width = last.width,
                                    height = last.height,
                                    "decoded first video frame"
                                );
                            }
                            if let Ok(mut guard) = latest_frame.lock() {
                                *guard = Some(last);
                            }
                            let _ = proxy.send_event(ViewerEvent::FrameReady { hwnd: target_hwnd });
                        }
                    }
                    Err(err) => {
                        warn!(?err, "H264 decode error; requesting keyframe");
                        let _ = cmd_tx.send(ClientCommand::RequestKeyframe);
                    }
                }
            }
        })
        .expect("spawn video decode thread");
}

fn spawn_audio_pipeline(mut audio_recv: RecvStream, info: AudioStreamInfo) {
    let (pkt_tx, pkt_rx) = std::sync::mpsc::sync_channel::<(bool, Vec<u8>)>(32);

    tokio::spawn(async move {
        while let Ok((hdr, payload)) = read_audio_frame(&mut audio_recv).await {
            match pkt_tx.try_send((hdr.is_silence(), payload)) {
                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
            }
        }
        debug!("audio stream receiver exited");
    });

    if let Err(err) = std::thread::Builder::new()
        .name("wc-audio-play".into())
        .spawn(move || {
            let mut decoder = match AudioDecoder::new(&info) {
                Ok(d) => d,
                Err(err) => {
                    warn!(?err, "failed to create client audio decoder; audio disabled");
                    while pkt_rx.recv().is_ok() {}
                    return;
                }
            };
            let mut player = match AudioPlayer::open_default() {
                Ok(p) => p,
                Err(err) => {
                    warn!(
                        ?err,
                        "failed to open client audio output device; continuing video-only"
                    );
                    while pkt_rx.recv().is_ok() {}
                    return;
                }
            };

            let mut pcm = Vec::with_capacity(SAMPLES_PER_FRAME);
            while let Ok((is_silence, payload)) = pkt_rx.recv() {
                if is_silence || payload.is_empty() {
                    decoder.decode_silence(&mut pcm);
                } else if let Err(err) = decoder.decode_frame(&payload, &mut pcm) {
                    warn!(?err, "audio frame decode failed; applying PLC");
                    if decoder.decode_plc(&mut pcm).is_err() {
                        decoder.decode_silence(&mut pcm);
                    }
                }
                player.push_48k_stereo(&pcm);
            }
            let stats = player.stats();
            debug!(
                frames = stats.frames_written,
                dropped = stats.dropped_samples,
                underruns = stats.underruns,
                "audio playback thread exited"
            );
        })
    {
        warn!(?err, "failed to spawn audio playback thread");
    }
}

fn spawn_control_reader(
    mut ctrl_recv: RecvStream,
    proxy: EventLoopProxy<ViewerEvent>,
    clipboard_watcher: Option<Arc<ClipboardWatcher>>,
) {
    tokio::spawn(async move {
        loop {
            match read_json_message::<_, ControlEvent>(&mut ctrl_recv).await {
                Ok(ControlEvent::MetadataUpdated {
                    title,
                    client_width,
                    client_height,
                }) => {
                    let _ = proxy.send_event(ViewerEvent::MetadataUpdated {
                        title,
                        client_width,
                        client_height,
                    });
                }
                Ok(ControlEvent::PopupOpened { popup }) => {
                    let _ = proxy.send_event(ViewerEvent::PopupOpened { popup });
                }
                Ok(ControlEvent::PopupUpdated { popup }) => {
                    let _ = proxy.send_event(ViewerEvent::PopupUpdated { popup });
                }
                Ok(ControlEvent::PopupClosed { hwnd }) => {
                    let _ = proxy.send_event(ViewerEvent::PopupClosed { hwnd });
                }
                Ok(ControlEvent::CursorChanged { shape }) => {
                    let _ = proxy.send_event(ViewerEvent::CursorChanged { shape });
                }
                Ok(ControlEvent::ClipboardUpdated { data }) => {
                    if let Some(watcher) = &clipboard_watcher {
                        let w = Arc::clone(watcher);
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Err(err) = w.apply_remote(data) {
                                warn!(?err, "failed to apply host clipboard update");
                            }
                        })
                        .await;
                    }
                }
                Ok(ControlEvent::RemoteClosed { reason }) => {
                    let _ = proxy.send_event(ViewerEvent::Disconnected { reason });
                    break;
                }
                Ok(ControlEvent::Error { message }) => {
                    warn!(%message, "host reported session error");
                }
                Ok(_) => {}
                Err(err) => {
                    let _ = proxy.send_event(ViewerEvent::Disconnected {
                        reason: format!("connection closed: {err}"),
                    });
                    break;
                }
            }
        }
    });
}

fn spawn_command_writer(
    endpoint: Endpoint,
    conn: Connection,
    mut ctrl_send: SendStream,
    mut input_send: SendStream,
    mut cmd_rx: mpsc::UnboundedReceiver<ClientCommand>,
) {
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                ClientCommand::Input(routed) => {
                    if let Err(err) = write_json_message(&mut input_send, &routed).await {
                        warn!(?err, "failed to send input event");
                        break;
                    }
                }
                ClientCommand::Resize { width, height } => {
                    if let Err(err) =
                        write_json_message(&mut ctrl_send, &ControlRequest::Resize { width, height })
                            .await
                    {
                        warn!(?err, "failed to send Resize");
                        break;
                    }
                }
                ClientCommand::ResizePopup {
                    hwnd,
                    width,
                    height,
                } => {
                    if let Err(err) = write_json_message(
                        &mut ctrl_send,
                        &ControlRequest::ResizePopup {
                            hwnd,
                            width,
                            height,
                        },
                    )
                    .await
                    {
                        warn!(?err, "failed to send ResizePopup");
                        break;
                    }
                }
                ClientCommand::ClosePopup { hwnd } => {
                    if let Err(err) =
                        write_json_message(&mut ctrl_send, &ControlRequest::ClosePopup { hwnd })
                            .await
                    {
                        warn!(?err, "failed to send ClosePopup");
                        break;
                    }
                }
                ClientCommand::SetClipboard(data) => {
                    if let Err(err) =
                        write_json_message(&mut ctrl_send, &ControlRequest::SetClipboard { data })
                            .await
                    {
                        warn!(?err, "failed to send SetClipboard");
                        break;
                    }
                }
                ClientCommand::RequestKeyframe => {
                    if let Err(err) =
                        write_json_message(&mut ctrl_send, &ControlRequest::RequestKeyframe).await
                    {
                        warn!(?err, "failed to send RequestKeyframe");
                        break;
                    }
                }
                ClientCommand::Close {
                    close_remote_window,
                } => {
                    let _ = write_json_message(
                        &mut ctrl_send,
                        &ControlRequest::CloseSession {
                            close_remote_window,
                        },
                    )
                    .await;
                    let _ = input_send.finish();
                    let _ = ctrl_send.finish();
                    conn.close(0u32.into(), b"client closed");
                    info!("closed remote session");
                    break;
                }
            }
        }
        drop(endpoint);
    });
}
