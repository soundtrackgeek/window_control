use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use window_control_host::config::HostConfig;
use window_control_host::session::run_server;
use window_control_host::window_mgr::{
    enable_per_monitor_dpi_awareness, get_client_rect_screen, hwnd_from_u64, resize_client_area,
};
use window_control_protocol::{
    APP_VERSION, AudioCodec, AudioConfig, ControlEvent, ControlRequest, GIT_COMMIT, InputEvent,
    MouseButton, PROTOCOL_VERSION, RoutedInput, STREAM_KIND_AUDIO, STREAM_KIND_VIDEO,
    build_client_config, build_server_config, install_crypto_provider, load_or_generate_host_cert,
    read_json_message, read_stream_kind, read_video_frame, write_json_message,
};
use window_control_video::MfH264Decoder;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, HBRUSH, HGDIOBJ,
    InvalidateRect, PAINTSTRUCT, UpdateWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, IsZoomed, KillTimer,
    MSG, PostQuitMessage, RegisterClassW, SW_SHOW, SW_SHOWMAXIMIZED, SetTimer, ShowWindow,
    ShowWindowAsync, TranslateMessage,
    WINDOW_EX_STYLE, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::PCWSTR;

const TEST_TITLE: &str = "WindowControlE2ETest";
const CHILD_ENV: &str = "WC_E2E_CHILD_WINDOW";
// COLORREF is 0x00BBGGRR: R=24, G=64, B=216
const TEST_R: u8 = 24;
const TEST_G: u8 = 64;
const TEST_B: u8 = 216;
const TEST_COLORREF: u32 = ((TEST_B as u32) << 16) | ((TEST_G as u32) << 8) | (TEST_R as u32);

static PAINTED_ONCE: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn test_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let brush: HBRUSH = unsafe { CreateSolidBrush(COLORREF(TEST_COLORREF)) };
            unsafe { FillRect(hdc, &ps.rcPaint, brush) };
            let _ = unsafe { DeleteObject(HGDIOBJ(brush.0)) };
            let _ = unsafe { EndPaint(hwnd, &ps) };
            PAINTED_ONCE.store(true, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_TIMER => {
            let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = unsafe { KillTimer(Some(hwnd), 1) };
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[test]
fn child_test_window() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    enable_per_monitor_dpi_awareness();

    let class_name: Vec<u16> = format!("wc_e2e_win_{}\0", std::process::id())
        .encode_utf16()
        .collect();
    let title_wide: Vec<u16> = format!("{TEST_TITLE}\0").encode_utf16().collect();

    let wc = WNDCLASSW {
        lpfnWndProc: Some(test_wndproc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    let atom = unsafe { RegisterClassW(&wc) };
    assert!(atom != 0, "RegisterClassW failed");

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            480,
            360,
            None,
            None,
            None,
            None,
        )
    }
    .expect("CreateWindowExW");

    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
    let _ = unsafe { UpdateWindow(hwnd) };
    unsafe { SetTimer(Some(hwnd), 1, 40, None) };

    println!("WC_READY {}", hwnd.0 as usize as u64);

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe { DispatchMessageW(&msg) };
    }
}

struct ChildWindowGuard {
    child: Child,
}

impl Drop for ChildWindowGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_child_test_window() -> (u64, ChildWindowGuard) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args(["--exact", "child_test_window", "--nocapture"])
        .env(CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn child test window");

    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let hwnd_u64 = loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read child stdout");
        assert!(n > 0, "child process exited before printing WC_READY");
        if let Some(rest) = line.trim().strip_prefix("WC_READY ") {
            break rest.parse::<u64>().expect("parse hwnd");
        }
    };
    // Keep reading/dropping child stdout in background so pipe never blocks.
    std::thread::spawn(move || {
        let mut sink = String::new();
        while reader.read_line(&mut sink).unwrap_or(0) > 0 {
            sink.clear();
        }
    });
    std::thread::sleep(Duration::from_millis(150));
    (hwnd_u64, ChildWindowGuard { child })
}

#[tokio::test]
async fn e2e_quic_wgc_h264_loopback() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("debug,quinn=warn")
        .with_test_writer()
        .try_init();
    enable_per_monitor_dpi_awareness();
    install_crypto_provider();

    let (hwnd_u64, mut win_guard) = spawn_child_test_window();

    let tmp = std::env::temp_dir().join(format!("wc_e2e_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let cert_path = tmp.join("host-cert.der");
    let key_path = tmp.join("host-key.der");
    let (cert, key, fp) =
        load_or_generate_host_cert(&cert_path, &key_path, &[]).expect("generate cert");

    let cfg = HostConfig {
        bind_addr: "127.0.0.1:0".into(),
        cert_path,
        key_path,
        fps: 30,
        bitrate_kbps: 6000,
        ..Default::default()
    };
    let auth_token = cfg.auth_token.clone();

    let server_cfg = build_server_config(cert, key).expect("server cfg");
    let server_ep =
        quinn::Endpoint::server(server_cfg, "127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .expect("bind server");
    let server_addr = server_ep.local_addr().expect("server addr");
    let server_task = tokio::spawn(run_server(server_ep, Arc::new(cfg)));

    let client_cfg = build_client_config(Some(fp), None).expect("client cfg");
    let mut client_ep =
        quinn::Endpoint::client("127.0.0.1:0".parse::<SocketAddr>().unwrap()).expect("client ep");
    client_ep.set_default_client_config(client_cfg);

    let conn = client_ep
        .connect(server_addr, "localhost")
        .expect("connect")
        .await
        .expect("QUIC handshake");

    let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await.expect("open bi");
    write_json_message(
        &mut ctrl_send,
        &ControlRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
            auth_token,
            client_name: "e2e-test".into(),
        },
    )
    .await
    .expect("send Hello");

    match read_json_message::<_, ControlEvent>(&mut ctrl_recv)
        .await
        .expect("read Welcome")
    {
        ControlEvent::Welcome {
            host_version,
            host_commit,
            host_elevated,
            ..
        } => {
            assert_eq!(host_version.as_deref(), Some(APP_VERSION));
            assert_eq!(host_commit.as_deref(), Some(GIT_COMMIT));
            assert!(host_elevated.is_some());
        }
        other => panic!("expected Welcome, got {other:?}"),
    }

    write_json_message(&mut ctrl_send, &ControlRequest::GetAppIcons)
        .await
        .expect("send GetAppIcons");
    match read_json_message::<_, ControlEvent>(&mut ctrl_recv)
        .await
        .expect("read AppIcons")
    {
        ControlEvent::AppIcons { apps } => {
            assert!(apps.iter().any(|a| a.id == "album-fixer"));
            assert!(apps.iter().any(|a| a.id == "aurora"));
            assert!(apps.iter().any(|a| a.id == "fileseek"));
            assert!(apps.iter().any(|a| a.id == "flipside"));
            assert!(apps.iter().any(|a| a.id == "forever"));
            assert!(apps.iter().any(|a| a.id == "goodsync"));
            assert!(apps.iter().any(|a| a.id == "totalcmd"));
            assert!(apps.iter().any(|a| a.id == "waves"));
        }
        other => panic!("expected AppIcons, got {other:?}"),
    }

    write_json_message(&mut ctrl_send, &ControlRequest::ListWindows)
        .await
        .expect("send ListWindows");
    match read_json_message::<_, ControlEvent>(&mut ctrl_recv)
        .await
        .expect("read WindowsList")
    {
        ControlEvent::WindowsList { windows } => {
            assert!(
                windows.iter().any(|w| w.hwnd == hwnd_u64),
                "test window 0x{hwnd_u64:x} missing from WindowsList"
            );
        }
        other => panic!("expected WindowsList, got {other:?}"),
    }

    write_json_message(
        &mut ctrl_send,
        &ControlRequest::AttachWindow {
            hwnd: hwnd_u64,
            initial_width: None,
            initial_height: None,
            audio: Some(AudioConfig {
                enabled: true,
                codec: AudioCodec::Opus,
                bitrate_kbps: 256,
                mute_host: false,
            }),
            clipboard: Some(false),
            popups: Some(true),
        },
    )
    .await
    .expect("send AttachWindow");

    let (meta, audio_info) = match read_json_message::<_, ControlEvent>(&mut ctrl_recv)
        .await
        .expect("read Attached")
    {
        ControlEvent::Attached { metadata, audio } => (metadata, audio),
        other => panic!("expected Attached, got {other:?}"),
    };
    assert_eq!(meta.title, TEST_TITLE);
    assert!(meta.client_width >= 200 && meta.client_height >= 150);
    assert!(
        audio_info.is_some(),
        "expected host to negotiate per-app WASAPI audio stream"
    );

    let mut video_recv = None;
    let mut audio_recv = None;
    for _ in 0..2 {
        let mut stream = conn.accept_uni().await.expect("accept media uni-stream");
        match read_stream_kind(&mut stream)
            .await
            .expect("read stream kind")
        {
            STREAM_KIND_VIDEO => video_recv = Some(stream),
            STREAM_KIND_AUDIO => audio_recv = Some(stream),
            other => panic!("unexpected stream kind: {other}"),
        }
    }
    let mut video_recv = video_recv.expect("video uni-stream opened");
    assert!(audio_recv.is_some(), "audio uni-stream opened");
    let mut input_send = conn.open_uni().await.expect("open input uni-stream");
    for ev in [
        InputEvent::MouseMove { nx: 0.5, ny: 0.5 },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
            nx: 0.5,
            ny: 0.5,
        },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
            nx: 0.5,
            ny: 0.5,
        },
        InputEvent::Key {
            scancode: 0x1E,
            pressed: true,
        },
        InputEvent::Key {
            scancode: 0x1E,
            pressed: false,
        },
    ] {
        write_json_message(&mut input_send, &RoutedInput { hwnd: None, event: ev })
            .await
            .expect("send input event");
    }
    let mut decoder = MfH264Decoder::new().expect("H264 decoder");

    let mut decoded_frames = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while decoded_frames.len() < 2 && Instant::now() < deadline {
        let read_fut = read_video_frame(&mut video_recv);
        let (hdr, payload) = match tokio::time::timeout(Duration::from_secs(5), read_fut).await {
            Ok(Ok(frame)) => frame,
            Ok(Err(err)) => {
                let extra = tokio::time::timeout(
                    Duration::from_millis(200),
                    read_json_message::<_, ControlEvent>(&mut ctrl_recv),
                )
                .await;
                panic!("read video frame failed: {err:#}; control event: {extra:?}");
            }
            Err(_) => panic!("timed out waiting for WGC video frame"),
        };
        assert!(hdr.width >= 200 && hdr.height >= 150);
        let frames = decoder
            .decode(&payload, hdr.width, hdr.height)
            .expect("decode WGC H264 frame");
        decoded_frames.extend(frames);
    }

    assert!(
        decoded_frames.len() >= 2,
        "expected >= 2 decoded WGC frames, got {}",
        decoded_frames.len()
    );

    let last = decoded_frames.last().expect("last frame");
    assert_eq!(last.width, meta.client_width);
    assert_eq!(last.height, meta.client_height);

    // Check interior pixels match the solid blue brush painted in WM_PAINT.
    let mut diff_sum = 0u64;
    let mut samples = 0u64;
    let w = last.width as usize;
    let h = last.height as usize;
    for y in (h / 4)..(3 * h / 4) {
        for x in (w / 4)..(3 * w / 4) {
            let px = last.xrgb[y * w + x];
            let r = ((px >> 16) & 0xff) as i32;
            let g = ((px >> 8) & 0xff) as i32;
            let b = (px & 0xff) as i32;
            diff_sum += ((r - TEST_R as i32).abs()
                + (g - TEST_G as i32).abs()
                + (b - TEST_B as i32).abs()) as u64;
            samples += 3;
        }
    }
    let avg_diff = diff_sum as f64 / samples as f64;
    assert!(
        avg_diff < 12.0,
        "decoded WGC pixel color drifted too far from solid blue: avg_diff={avg_diff}"
    );

    let _ = input_send.finish();
    write_json_message(
        &mut ctrl_send,
        &ControlRequest::CloseSession {
            close_remote_window: true,
        },
    )
    .await
    .expect("send CloseSession");
    let _ = ctrl_send.finish();

    // Confirm WM_CLOSE cleanly terminates the child window process.
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = win_guard.child.try_wait().expect("try_wait") {
            assert!(status.success(), "child window exited with {status}");
            break;
        }
        assert!(Instant::now() < wait_deadline, "child window did not close on WM_CLOSE");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    conn.close(0u32.into(), b"e2e done");
    server_task.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn resize_client_area_unmaximizes_window_to_exact_size() {
    enable_per_monitor_dpi_awareness();
    let (hwnd_u64, _guard) = spawn_child_test_window();
    let hwnd = hwnd_from_u64(hwnd_u64);
    let wait_for = |what: &str, cond: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; client rect: {:?}",
                get_client_rect_screen(hwnd)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let zoomed = || unsafe { IsZoomed(hwnd) }.as_bool();

    // Twice, because a streamed window can be maximized again at any time.
    for _ in 0..2 {
        let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOWMAXIMIZED) };
        wait_for("window to maximize", &zoomed);
        resize_client_area(hwnd, 700, 500).expect("resize maximized window");
        wait_for("exact 700x500 client area", &|| {
            !zoomed()
                && get_client_rect_screen(hwnd).is_some_and(|(_, _, w, h)| (w, h) == (700, 500))
        });
    }
}

#[tokio::test]
async fn e2e_close_window_graceful_and_force() {
    enable_per_monitor_dpi_awareness();
    install_crypto_provider();

    let (hwnd_graceful, mut guard_graceful) = spawn_child_test_window();
    let (hwnd_force, mut guard_force) = spawn_child_test_window();

    let tmp = std::env::temp_dir().join(format!("wc_e2e_close_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let cert_path = tmp.join("host-cert.der");
    let key_path = tmp.join("host-key.der");
    let (cert, key, fp) =
        load_or_generate_host_cert(&cert_path, &key_path, &[]).expect("generate cert");

    let cfg = HostConfig {
        bind_addr: "127.0.0.1:0".into(),
        cert_path,
        key_path,
        fps: 30,
        bitrate_kbps: 6000,
        ..Default::default()
    };
    let auth_token = cfg.auth_token.clone();

    let server_cfg = build_server_config(cert, key).expect("server cfg");
    let server_ep =
        quinn::Endpoint::server(server_cfg, "127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .expect("bind server");
    let server_addr = server_ep.local_addr().expect("server addr");
    let server_task = tokio::spawn(run_server(server_ep, Arc::new(cfg)));

    let client_cfg = build_client_config(Some(fp), None).expect("client cfg");
    let mut client_ep =
        quinn::Endpoint::client("127.0.0.1:0".parse::<SocketAddr>().unwrap()).expect("client ep");
    client_ep.set_default_client_config(client_cfg);

    let conn = client_ep
        .connect(server_addr, "localhost")
        .expect("connect")
        .await
        .expect("QUIC handshake");

    let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await.expect("open bi");
    write_json_message(
        &mut ctrl_send,
        &ControlRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
            auth_token,
            client_name: "e2e-close-test".into(),
        },
    )
    .await
    .expect("send Hello");
    let _ = read_json_message::<_, ControlEvent>(&mut ctrl_recv)
        .await
        .expect("read Welcome");

    write_json_message(
        &mut ctrl_send,
        &ControlRequest::CloseWindow {
            hwnd: hwnd_graceful,
            force: false,
        },
    )
    .await
    .expect("send graceful CloseWindow");
    match read_json_message::<_, ControlEvent>(&mut ctrl_recv)
        .await
        .expect("read graceful CloseResult")
    {
        ControlEvent::CloseResult { result } => {
            assert_eq!(result.closed_count, 1);
            assert!(!result.forced);
            assert!(!result.still_open);
        }
        other => panic!("expected CloseResult, got {other:?}"),
    }
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = guard_graceful.child.try_wait().expect("try_wait") {
            assert!(status.success(), "graceful child exited with {status}");
            break;
        }
        assert!(Instant::now() < wait_deadline, "graceful child did not exit");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    write_json_message(
        &mut ctrl_send,
        &ControlRequest::CloseWindow {
            hwnd: hwnd_force,
            force: true,
        },
    )
    .await
    .expect("send force CloseWindow");
    match read_json_message::<_, ControlEvent>(&mut ctrl_recv)
        .await
        .expect("read force CloseResult")
    {
        ControlEvent::CloseResult { result } => {
            assert!(result.closed_count >= 1);
            assert!(result.forced);
            assert!(!result.still_open);
        }
        other => panic!("expected force CloseResult, got {other:?}"),
    }
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if guard_force.child.try_wait().expect("try_wait").is_some() {
            break;
        }
        assert!(Instant::now() < wait_deadline, "force child did not exit");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    conn.close(0u32.into(), b"e2e close done");
    server_task.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}
