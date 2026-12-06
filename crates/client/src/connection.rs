use anyhow::{Context, Result, anyhow, bail};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use window_control_protocol::{
    AppEntry, ControlEvent, ControlRequest, DEFAULT_PORT, InputEvent, PROTOCOL_VERSION,
    WindowEntry, WindowMetadata, build_client_config, read_json_message, read_video_frame,
    write_json_message,
};
use window_control_video::{DecodedFrame, MfH264Decoder};
use winit::event_loop::EventLoopProxy;

#[derive(Debug)]
pub enum ViewerEvent {
    FrameReady,
    MetadataUpdated {
        title: String,
        client_width: u32,
        client_height: u32,
    },
    Disconnected {
        reason: String,
    },
}

#[derive(Debug)]
pub enum ClientCommand {
    Input(InputEvent),
    Resize { width: u32, height: u32 },
    RequestKeyframe,
    Close { close_remote_window: bool },
}

pub struct ConnectedHost {
    pub endpoint: Endpoint,
    pub conn: Connection,
    pub ctrl_send: SendStream,
    pub ctrl_recv: RecvStream,
    pub host_name: String,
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

    let host_name = match read_json_message::<_, ControlEvent>(&mut ctrl_recv).await? {
        ControlEvent::Welcome {
            protocol_version,
            host_name,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                bail!("protocol mismatch: host={protocol_version}, client={PROTOCOL_VERSION}");
            }
            host_name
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

pub struct ActiveViewerSession {
    pub host_name: String,
    pub metadata: WindowMetadata,
    pub latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    pub cmd_tx: mpsc::UnboundedSender<ClientCommand>,
}

pub async fn attach_and_start_session(
    mut host: ConnectedHost,
    request: ControlRequest,
    proxy: EventLoopProxy<ViewerEvent>,
) -> Result<ActiveViewerSession> {
    write_json_message(&mut host.ctrl_send, &request).await?;
    let metadata = match read_json_message::<_, ControlEvent>(&mut host.ctrl_recv).await? {
        ControlEvent::Attached { metadata } => metadata,
        ControlEvent::Error { message } => bail!("host failed to attach: {message}"),
        other => bail!("unexpected response while attaching: {other:?}"),
    };

    let video_recv = host
        .conn
        .accept_uni()
        .await
        .context("accept video stream from host")?;
    let input_send = host
        .conn
        .open_uni()
        .await
        .context("open input stream to host")?;

    let latest_frame = Arc::new(Mutex::new(None));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<ClientCommand>();

    spawn_video_pipeline(
        video_recv,
        Arc::clone(&latest_frame),
        cmd_tx.clone(),
        proxy.clone(),
    );
    spawn_control_reader(host.ctrl_recv, proxy);
    spawn_command_writer(host.endpoint, host.conn, host.ctrl_send, input_send, cmd_rx);

    Ok(ActiveViewerSession {
        host_name: host.host_name,
        metadata,
        latest_frame,
        cmd_tx,
    })
}

fn spawn_video_pipeline(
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
        debug!("video stream receiver exited");
    });

    std::thread::Builder::new()
        .name("wc-video-decode".into())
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

            while let Ok((w, h, payload)) = pkt_rx.recv() {
                // Drain queued packets only up to keeping decoder in sync? No: H264 P-frames depend
                // on previous frames, so decode every packet sequentially and overwrite `latest_frame`.
                match decoder.decode(&payload, w, h) {
                    Ok(frames) => {
                        if let Some(last) = frames.into_iter().last() {
                            if let Ok(mut guard) = latest_frame.lock() {
                                *guard = Some(last);
                            }
                            let _ = proxy.send_event(ViewerEvent::FrameReady);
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

fn spawn_control_reader(mut ctrl_recv: RecvStream, proxy: EventLoopProxy<ViewerEvent>) {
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
                ClientCommand::Input(ev) => {
                    if let Err(err) = write_json_message(&mut input_send, &ev).await {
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
