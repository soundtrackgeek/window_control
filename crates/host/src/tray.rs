use crate::session::ShutdownControl;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use tracing::{info, warn};
use window_control_protocol::{
    HOST_UPDATE_TARGET, apply_git_update, check_git_update, default_app_icon, detect_repo_dir,
    ensure_repo_dir, hidden_command, version_display,
};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CREATESTRUCTW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, HICON, ICONINFO, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SW_HIDE, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP, WM_NCCREATE,
    WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{BOOL, PCWSTR};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_SHOW_BALLOON: u32 = WM_APP + 2;
const TRAY_ICON_ID: u32 = 1;

const ID_CHECK_UPDATE: u32 = 1001;
const ID_APPLY_UPDATE: u32 = 1002;
const ID_COPY_PAIRING: u32 = 1003;
const ID_OPEN_DIR: u32 = 1004;
const ID_QUIT: u32 = 1005;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

#[derive(Clone)]
pub struct HostTrayConfig {
    pub bind_addr: String,
    pub pairing_command: String,
    pub config_dir: PathBuf,
    pub repo_dir: Option<PathBuf>,
    pub git_repo_url: String,
    pub git_branch: String,
    pub shutdown: Arc<ShutdownControl>,
}

struct TrayWindowState {
    cfg: HostTrayConfig,
    hicon: HICON,
    balloons: Mutex<VecDeque<(String, String, bool)>>,
}

pub struct HostTrayHandle {
    hwnd_raw: Arc<AtomicIsize>,
    join: Option<JoinHandle<()>>,
}

impl HostTrayHandle {
    pub fn start(cfg: HostTrayConfig) -> Result<Self> {
        let hwnd_raw = Arc::new(AtomicIsize::new(0));
        let hwnd_clone = Arc::clone(&hwnd_raw);
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

        let join = std::thread::Builder::new()
            .name("wc-host-tray".into())
            .spawn(move || {
                if let Err(err) = run_tray_thread(cfg, hwnd_clone, init_tx) {
                    warn!(?err, "host tray thread exited with error");
                }
            })
            .context("spawn host tray thread")?;

        match init_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                hwnd_raw,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(err) => {
                let _ = join.join();
                anyhow::bail!("timed out starting host tray window: {err}")
            }
        }
    }
}

impl Drop for HostTrayHandle {
    fn drop(&mut self) {
        let raw = self.hwnd_raw.load(Ordering::SeqCst);
        if raw != 0 {
            let hwnd = HWND(raw as *mut c_void);
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn run_tray_thread(
    cfg: HostTrayConfig,
    hwnd_out: Arc<AtomicIsize>,
    init_tx: std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    let taskbar_msg_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
    let taskbar_msg = unsafe { RegisterWindowMessageW(PCWSTR(taskbar_msg_name.as_ptr())) };
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::SeqCst);

    let class_name: Vec<u16> = format!("wc_host_tray_{}\0", std::process::id())
        .encode_utf16()
        .collect();
    let title_wide: Vec<u16> = "Window Control Host\0".encode_utf16().collect();

    let wc = WNDCLASSW {
        lpfnWndProc: Some(host_tray_wndproc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        let err = anyhow::anyhow!("RegisterClassW failed: {}", std::io::Error::last_os_error());
        let _ = init_tx.send(Err(err));
        return Ok(());
    }

    let hicon = create_default_tray_hicon()?;
    let state = Box::new(TrayWindowState {
        cfg,
        hicon,
        balloons: Mutex::new(VecDeque::new()),
    });
    let state_ptr = Box::into_raw(state);

    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            Some(state_ptr.cast()),
        )
    } {
        Ok(h) => h,
        Err(err) => {
            unsafe {
                let state_box = Box::from_raw(state_ptr);
                let _ = DestroyIcon(state_box.hicon);
            }
            let _ = init_tx.send(Err(err.into()));
            return Ok(());
        }
    };

    let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    hwnd_out.store(hwnd.0 as isize, Ordering::SeqCst);

    add_or_update_tray_icon(hwnd, hicon, NIM_ADD);
    let _ = init_tx.send(Ok(()));

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe { DispatchMessageW(&msg) };
    }

    delete_tray_icon(hwnd);
    hwnd_out.store(0, Ordering::SeqCst);
    unsafe {
        let state_box = Box::from_raw(state_ptr);
        let _ = DestroyIcon(state_box.hicon);
    }
    Ok(())
}

unsafe extern "system" fn host_tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize) };
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayWindowState;
    if msg != 0 && msg == TASKBAR_CREATED_MSG.load(Ordering::SeqCst) {
        if !state_ptr.is_null() {
            let state = unsafe { &*state_ptr };
            add_or_update_tray_icon(hwnd, state.hicon, NIM_ADD);
        }
        return LRESULT(0);
    }

    match msg {
        WM_TRAY_CALLBACK => {
            let ev = (lparam.0 as u32) & 0xFFFF;
            if (ev == WM_LBUTTONUP || ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU)
                && !state_ptr.is_null()
            {
                let state = unsafe { &*state_ptr };
                show_tray_menu(hwnd, state);
            }
            LRESULT(0)
        }
        WM_SHOW_BALLOON => {
            if !state_ptr.is_null() {
                let state = unsafe { &*state_ptr };
                if let Ok(mut queue) = state.balloons.lock() {
                    while let Some((title, body, is_error)) = queue.pop_front() {
                        show_balloon_now(hwnd, state.hicon, &title, &body, is_error);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn enqueue_balloon(hwnd_raw: isize, state_ptr_raw: usize, title: String, body: String, err: bool) {
    if hwnd_raw == 0 || state_ptr_raw == 0 {
        return;
    }
    let state = unsafe { &*(state_ptr_raw as *const TrayWindowState) };
    if let Ok(mut queue) = state.balloons.lock() {
        queue.push_back((title, body, err));
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let _ = unsafe { PostMessageW(Some(hwnd), WM_SHOW_BALLOON, WPARAM(0), LPARAM(0)) };
}

fn show_tray_menu(hwnd: HWND, state: &TrayWindowState) {
    let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };

    let updating = state.cfg.shutdown.update_in_progress.load(Ordering::SeqCst);
    append_menu_item(
        hmenu,
        MF_STRING | MF_GRAYED,
        0,
        &format!("Window Control Host {}", version_display()),
    );
    append_menu_item(
        hmenu,
        MF_STRING | MF_GRAYED,
        0,
        &format!("Listening: {}", state.cfg.bind_addr),
    );
    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, None) };

    let update_flags = if updating {
        MF_STRING | MF_GRAYED
    } else {
        MF_STRING
    };
    append_menu_item(hmenu, update_flags, ID_CHECK_UPDATE as usize, "Check for Updates (Git)");
    append_menu_item(
        hmenu,
        update_flags,
        ID_APPLY_UPDATE as usize,
        if updating {
            "Updating Host..."
        } else {
            "Update && Restart Host (from Git)"
        },
    );
    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, None) };
    append_menu_item(hmenu, MF_STRING, ID_COPY_PAIRING as usize, "Copy Pairing Command");
    append_menu_item(hmenu, MF_STRING, ID_OPEN_DIR as usize, "Open Config && Logs Folder");
    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, None) };
    append_menu_item(hmenu, MF_STRING, ID_QUIT as usize, "Quit Host");

    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let _ = unsafe { SetForegroundWindow(hwnd) };

    let cmd = unsafe {
        TrackPopupMenu(
            hmenu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        )
    };
    let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };
    let _ = unsafe { DestroyMenu(hmenu) };

    let selected = cmd.0 as u32;
    let hwnd_raw = hwnd.0 as isize;
    let state_addr = (state as *const TrayWindowState) as usize;

    match selected {
        ID_CHECK_UPDATE => {
            let repo_cfg = state.cfg.repo_dir.clone();
            let branch = state.cfg.git_branch.clone();
            std::thread::spawn(move || {
                let msg = match detect_repo_dir(repo_cfg.as_deref()) {
                    Some(repo) => match check_git_update(&repo, &branch) {
                        Ok(st) if st.update_available => (
                            "Update Available".to_string(),
                            format!(
                                "{} commit(s) behind origin/{} ({} -> {}).",
                                st.commits_behind,
                                st.branch,
                                st.current_commit,
                                &st.remote_head[..st.remote_head.len().min(8)]
                            ),
                            false,
                        ),
                        Ok(st) => (
                            "Up to Date".to_string(),
                            format!("Running latest build ({}).", st.current_commit),
                            false,
                        ),
                        Err(err) => ("Update Check Failed".into(), format!("{err:#}"), true),
                    },
                    None => (
                        "Repository Not Found".into(),
                        "Set `repo_dir` in host.toml or run `window-control-host update --clone`.".into(),
                        true,
                    ),
                };
                enqueue_balloon(hwnd_raw, state_addr, msg.0, msg.1, msg.2);
            });
        }
        ID_APPLY_UPDATE => {
            if state
                .cfg
                .shutdown
                .update_in_progress
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            let cfg = state.cfg.clone();
            std::thread::spawn(move || {
                enqueue_balloon(
                    hwnd_raw,
                    state_addr,
                    "Updating Host".into(),
                    "Pulling Git changes and building release binary...".into(),
                    false,
                );
                let res = (|| {
                    let repo = ensure_repo_dir(
                        cfg.repo_dir.as_deref(),
                        &cfg.git_repo_url,
                        &cfg.git_branch,
                        true,
                    )?;
                    apply_git_update(
                        &repo,
                        &cfg.git_branch,
                        &HOST_UPDATE_TARGET,
                        &cfg.shutdown.startup_exe,
                        false,
                    )
                })();
                match res {
                    Ok(r) if r.updated => {
                        info!(message = %r.message, "host tray triggered update; restarting");
                        cfg.shutdown.request_restart();
                    }
                    Ok(r) => {
                        cfg.shutdown.update_in_progress.store(false, Ordering::SeqCst);
                        enqueue_balloon(hwnd_raw, state_addr, "Host Update".into(), r.message, false);
                    }
                    Err(err) => {
                        cfg.shutdown.update_in_progress.store(false, Ordering::SeqCst);
                        warn!(?err, "host tray update failed");
                        enqueue_balloon(
                            hwnd_raw,
                            state_addr,
                            "Host Update Failed".into(),
                            format!("{err:#}"),
                            true,
                        );
                    }
                }
            });
        }
        ID_COPY_PAIRING if copy_text_to_clipboard(&state.cfg.pairing_command).is_ok() => {
            show_balloon_now(
                hwnd,
                state.hicon,
                "Pairing Command Copied",
                "Run the copied `window-control pair ...` command on Keiya.",
                false,
            );
        }
        ID_OPEN_DIR => {
            let _ = hidden_command("explorer.exe").arg(&state.cfg.config_dir).spawn();
        }
        ID_QUIT => {
            state.cfg.shutdown.request_shutdown();
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        _ => {}
    }
}

fn append_menu_item(hmenu: windows::Win32::UI::WindowsAndMessaging::HMENU, flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS, id: usize, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let _ = unsafe { AppendMenuW(hmenu, flags, id, PCWSTR(wide.as_ptr())) };
}

fn write_wide_slice(dst: &mut [u16], text: &str) {
    dst.fill(0);
    let max_chars = dst.len().saturating_sub(1);
    for (slot, unit) in dst[..max_chars].iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
    }
}

fn base_nid(hwnd: HWND, hicon: HICON) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: hicon,
        ..Default::default()
    };
    let tip = format!("Window Control Host {}", version_display());
    write_wide_slice(&mut nid.szTip, &tip);
    nid
}

fn add_or_update_tray_icon(hwnd: HWND, hicon: HICON, msg: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE) {
    let mut nid = base_nid(hwnd, hicon);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    let _ = unsafe { Shell_NotifyIconW(msg, &nid) };
}

fn show_balloon_now(hwnd: HWND, hicon: HICON, title: &str, body: &str, is_error: bool) {
    let mut nid = base_nid(hwnd, hicon);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = if is_error { NIIF_ERROR } else { NIIF_INFO };
    write_wide_slice(&mut nid.szInfoTitle, title);
    write_wide_slice(&mut nid.szInfo, body);
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

fn delete_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

fn create_default_tray_hicon() -> Result<HICON> {
    let icon = default_app_icon();
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: icon.width as i32,
            biHeight: -(icon.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut c_void = std::ptr::null_mut();
    let hbm_color = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) }
        .context("CreateDIBSection for tray icon")?;
    if !bits_ptr.is_null() {
        let len = (icon.width as usize) * (icon.height as usize) * 4;
        let dst = unsafe { std::slice::from_raw_parts_mut(bits_ptr.cast::<u8>(), len) };
        for (s, d) in icon.rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }

    let hbm_mask = unsafe { CreateBitmap(icon.width as i32, icon.height as i32, 1, 1, None) };
    if hbm_mask.0.is_null() {
        let _ = unsafe { DeleteObject(HGDIOBJ(hbm_color.0)) };
        anyhow::bail!("CreateBitmap for tray mask returned null");
    }

    let info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hbm_mask,
        hbmColor: hbm_color,
    };
    let res = unsafe { CreateIconIndirect(&info) }.context("CreateIconIndirect");
    let _ = unsafe { DeleteObject(HGDIOBJ(hbm_color.0)) };
    let _ = unsafe { DeleteObject(HGDIOBJ(hbm_mask.0)) };
    res
}

fn copy_text_to_clipboard(text: &str) -> Result<()> {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * std::mem::size_of::<u16>();

    unsafe { OpenClipboard(None) }.context("OpenClipboard")?;
    let res = (|| -> Result<()> {
        unsafe { EmptyClipboard() }.context("EmptyClipboard")?;
        let hmem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }.context("GlobalAlloc")?;
        let ptr = unsafe { GlobalLock(hmem) };
        if ptr.is_null() {
            anyhow::bail!("GlobalLock returned null");
        }
        unsafe {
            std::ptr::copy_nonoverlapping(units.as_ptr(), ptr.cast::<u16>(), units.len());
            let _ = GlobalUnlock(hmem);
            SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0)))
                .context("SetClipboardData")?;
        }
        Ok(())
    })();
    let _ = unsafe { CloseClipboard() };
    res
}
