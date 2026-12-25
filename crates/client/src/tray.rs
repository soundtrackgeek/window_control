use crate::config::ClientConfig;
use crate::connection::{
    check_host_update, close_remote_app, close_remote_window, connect_and_auth, fetch_app_icons,
    fetch_apps, fetch_windows, trigger_host_update,
};
use crate::shortcuts::{
    TRAY_AUMID, default_shortcuts_dir, generate_app_shortcuts, set_process_app_user_model_id,
};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{info, warn};
use window_control_protocol::{
    AppEntry, CLIENT_UPDATE_TARGET, DEFAULT_GIT_BRANCH, UpdateStatus, WindowEntry,
    apply_git_update, check_git_update, default_app_icon, detect_repo_dir, ensure_repo_dir,
    WindowIcon, hidden_command, resolve_gui_sibling_exe, spawn_restarted_exe, version_display,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CREATESTRUCTW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, HICON, HMENU, ICONINFO, MENU_ITEM_FLAGS,
    MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SW_HIDE, SetForegroundWindow, SetWindowLongPtrW,
    ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
    WM_DESTROY, WM_LBUTTONUP, WM_NCCREATE, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{BOOL, PCWSTR};

const TRAY_MUTEX_NAME: &str = "Local\\WindowControlTrayMutex";
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_SHOW_BALLOON: u32 = WM_APP + 2;
const WM_RESTART_CLIENT: u32 = WM_APP + 3;
const TRAY_ICON_ID: u32 = 1;

const MAX_WINDOW_LABEL_CHARS: usize = 64;
const ID_REFRESH: u32 = 1001;
const ID_CREATE_SHORTCUTS: u32 = 1002;
const ID_CHECK_UPDATES: u32 = 1003;
const ID_UPDATE_CLIENT: u32 = 1004;
const ID_UPDATE_HOST: u32 = 1005;
const ID_UPDATE_BOTH: u32 = 1006;
const ID_OPEN_DIR: u32 = 1007;
const ID_QUIT: u32 = 1008;
const ID_APP_BASE: u32 = 2000;
const ID_APP_MAX: u32 = 2999;
const ID_WIN_BASE: u32 = 3000;
const ID_WIN_MAX: u32 = 3999;
const ID_CLOSE_APP_BASE: u32 = 4000;
const ID_CLOSE_APP_MAX: u32 = 4999;
const ID_CLOSE_WIN_BASE: u32 = 5000;
const ID_CLOSE_WIN_MAX: u32 = 5999;
const ID_FORCE_CLOSE_APP_BASE: u32 = 6000;
const ID_FORCE_CLOSE_APP_MAX: u32 = 6999;
const ID_FORCE_CLOSE_WIN_BASE: u32 = 7000;
const ID_FORCE_CLOSE_WIN_MAX: u32 = 7999;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

#[derive(Clone)]
pub struct ClientTrayOptions {
    pub config_path: PathBuf,
    pub cli_host: Option<String>,
    pub cli_token: Option<String>,
    pub cli_fingerprint: Option<String>,
    pub cli_insecure: bool,
    pub wait_for_restart: bool,
    pub headless: bool,
}

#[derive(Default)]
struct TraySnapshot {
    connected: bool,
    status_line: String,
    host_name: Option<String>,
    host_version: Option<String>,
    host_commit: Option<String>,
    host_elevated: Option<bool>,
    apps: Vec<AppEntry>,
    windows: Vec<WindowEntry>,
    client_update: Option<UpdateStatus>,
    host_update: Option<UpdateStatus>,
    update_busy: bool,
    shortcuts_busy: bool,
}

struct TraySharedState {
    opts: ClientTrayOptions,
    startup_exe: PathBuf,
    hwnd_raw: AtomicIsize,
    hicon_raw: isize,
    snapshot: Mutex<TraySnapshot>,
    balloons: Mutex<VecDeque<(String, String, bool)>>,
    refresh_notify: Arc<Notify>,
    restart_after_exit: AtomicBool,
    rt_handle: tokio::runtime::Handle,
    menu_apps: Mutex<Vec<String>>,
    menu_windows: Mutex<Vec<u64>>,
    menu_close_apps: Mutex<Vec<(String, String)>>,
    menu_close_windows: Mutex<Vec<(u64, String)>>,
}

struct TrayMutexGuard {
    handle: HANDLE,
}

impl Drop for TrayMutexGuard {
    fn drop(&mut self) {
        if !self.handle.0.is_null() {
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

fn acquire_tray_mutex(wait_for_restart: bool) -> Result<TrayMutexGuard> {
    let wide: Vec<u16> = TRAY_MUTEX_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let deadline = if wait_for_restart {
        Instant::now() + Duration::from_secs(6)
    } else {
        Instant::now()
    };
    loop {
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
            .context("CreateMutexW(WindowControlTrayMutex)")?;
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            let _ = unsafe { CloseHandle(handle) };
            if Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(150));
                continue;
            }
            bail!("another window-control tray instance is already running");
        }
        return Ok(TrayMutexGuard { handle });
    }
}

fn load_effective_conn(opts: &ClientTrayOptions) -> (ClientConfig, String, String, Option<String>) {
    let cfg = ClientConfig::load_if_exists(&opts.config_path)
        .ok()
        .flatten()
        .unwrap_or_default();
    let host = opts.cli_host.clone().unwrap_or_else(|| cfg.host.clone());
    let token = opts
        .cli_token
        .clone()
        .unwrap_or_else(|| cfg.auth_token.clone());
    let fp = if opts.cli_insecure {
        None
    } else {
        opts.cli_fingerprint
            .clone()
            .or_else(|| cfg.cert_fingerprint.clone())
    };
    (cfg, host, token, fp)
}

pub fn run_tray(opts: ClientTrayOptions) -> Result<()> {
    set_process_app_user_model_id(TRAY_AUMID);
    let startup_exe = std::env::current_exe().context("resolve current_exe")?;
    let instance_mutex = acquire_tray_mutex(opts.wait_for_restart)?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create client tray Tokio runtime")?;

    let taskbar_msg_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
    let taskbar_msg = unsafe { RegisterWindowMessageW(PCWSTR(taskbar_msg_name.as_ptr())) };
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::SeqCst);

    let class_name: Vec<u16> = format!("wc_client_tray_{}\0", std::process::id())
        .encode_utf16()
        .collect();
    let title_wide: Vec<u16> = "Window Control Tray\0".encode_utf16().collect();

    let wc = WNDCLASSW {
        lpfnWndProc: Some(client_tray_wndproc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        bail!("RegisterClassW failed: {}", std::io::Error::last_os_error());
    }

    let hicon = create_default_tray_hicon()?;
    let shared = Arc::new(TraySharedState {
        opts: opts.clone(),
        startup_exe: startup_exe.clone(),
        hwnd_raw: AtomicIsize::new(0),
        hicon_raw: hicon.0 as isize,
        snapshot: Mutex::new(TraySnapshot {
            status_line: "Connecting...".into(),
            ..Default::default()
        }),
        balloons: Mutex::new(VecDeque::new()),
        refresh_notify: Arc::new(Notify::new()),
        restart_after_exit: AtomicBool::new(false),
        rt_handle: rt.handle().clone(),
        menu_apps: Mutex::new(Vec::new()),
        menu_windows: Mutex::new(Vec::new()),
        menu_close_apps: Mutex::new(Vec::new()),
        menu_close_windows: Mutex::new(Vec::new()),
    });

    let raw_ptr = Arc::into_raw(Arc::clone(&shared));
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
            Some(raw_ptr.cast()),
        )
    } {
        Ok(h) => h,
        Err(err) => {
            unsafe {
                drop(Arc::from_raw(raw_ptr));
                let _ = DestroyIcon(hicon);
            }
            return Err(err.into());
        }
    };

    let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    shared.hwnd_raw.store(hwnd.0 as isize, Ordering::SeqCst);
    add_or_update_tray_icon(hwnd, hicon, NIM_ADD);

    let bg_shutdown = Arc::new(AtomicBool::new(false));
    let poller_state = Arc::clone(&shared);
    let poller_stop = Arc::clone(&bg_shutdown);
    rt.spawn(async move {
        run_background_poller(poller_state, poller_stop).await;
    });

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe { DispatchMessageW(&msg) };
    }

    bg_shutdown.store(true, Ordering::SeqCst);
    shared.refresh_notify.notify_waiters();
    delete_tray_icon(hwnd);
    shared.hwnd_raw.store(0, Ordering::SeqCst);

    unsafe {
        let _ = DestroyIcon(hicon);
        drop(Arc::from_raw(raw_ptr));
    }

    let should_restart = shared.restart_after_exit.load(Ordering::SeqCst);
    rt.shutdown_timeout(Duration::from_millis(500));
    drop(instance_mutex);

    if should_restart {
        let restart_args = build_tray_restart_args(&opts);
        info!(exe = %startup_exe.display(), ?restart_args, "restarting updated Window Control tray");
        spawn_restarted_exe(&startup_exe, &restart_args, opts.headless)?;
    }

    Ok(())
}

/// Build CLI arguments for restarting `window-control` / `window-controlw` into tray mode.
/// Top-level flags must precede the `tray` subcommand so Clap accepts `--host`, `--token`, etc.
pub fn build_tray_restart_args(opts: &ClientTrayOptions) -> Vec<String> {
    let mut args = vec![
        "--config".to_string(),
        opts.config_path.to_string_lossy().into_owned(),
    ];
    if let Some(h) = &opts.cli_host {
        args.push("--host".into());
        args.push(h.clone());
    }
    if let Some(t) = &opts.cli_token {
        args.push("--token".into());
        args.push(t.clone());
    }
    if let Some(f) = &opts.cli_fingerprint {
        args.push("--fingerprint".into());
        args.push(f.clone());
    }
    if opts.cli_insecure {
        args.push("--insecure".into());
    }
    args.push("tray".to_string());
    args.push("--wait-for-restart".to_string());
    args
}

unsafe extern "system" fn client_tray_wndproc(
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

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TraySharedState;
    if msg != 0 && msg == TASKBAR_CREATED_MSG.load(Ordering::SeqCst) {
        if !state_ptr.is_null() {
            let state = unsafe { &*state_ptr };
            let hicon = HICON(state.hicon_raw as *mut c_void);
            add_or_update_tray_icon(hwnd, hicon, NIM_ADD);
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
                show_client_menu(hwnd, state);
            }
            LRESULT(0)
        }
        WM_SHOW_BALLOON => {
            if !state_ptr.is_null() {
                let state = unsafe { &*state_ptr };
                let hicon = HICON(state.hicon_raw as *mut c_void);
                if let Ok(mut queue) = state.balloons.lock() {
                    while let Some((title, body, err)) = queue.pop_front() {
                        show_balloon_now(hwnd, hicon, &title, &body, err);
                    }
                }
            }
            LRESULT(0)
        }
        WM_RESTART_CLIENT => {
            if !state_ptr.is_null() {
                let state = unsafe { &*state_ptr };
                state.restart_after_exit.store(true, Ordering::SeqCst);
            }
            let _ = unsafe { DestroyWindow(hwnd) };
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

fn post_balloon(state: &TraySharedState, title: String, body: String, is_error: bool) {
    let raw = state.hwnd_raw.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    if let Ok(mut q) = state.balloons.lock() {
        q.push_back((title, body, is_error));
    }
    let hwnd = HWND(raw as *mut c_void);
    let _ = unsafe { PostMessageW(Some(hwnd), WM_SHOW_BALLOON, WPARAM(0), LPARAM(0)) };
}

fn show_client_menu(hwnd: HWND, state: &TraySharedState) {
    let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };

    let (
        connected,
        status_line,
        host_label,
        apps,
        windows,
        client_up,
        host_up,
        update_busy,
        shortcuts_busy,
    ) = {
        let guard = state.snapshot.lock().expect("tray snapshot mutex");
        (
            guard.connected,
            guard.status_line.clone(),
            guard
                .host_name
                .clone()
                .unwrap_or_else(|| "Host".to_string()),
            guard.apps.clone(),
            guard.windows.clone(),
            guard.client_update.clone(),
            guard.host_update.clone(),
            guard.update_busy,
            guard.shortcuts_busy,
        )
    };

    append_menu_item(
        hmenu,
        MF_STRING | MF_GRAYED,
        0,
        &format!("Window Control {}", version_display()),
    );
    append_menu_item(hmenu, MF_STRING | MF_GRAYED, 0, &status_line);
    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, None) };

    if let Ok(mut app_ids) = state.menu_apps.lock() {
        app_ids.clear();
        if apps.is_empty() {
            append_menu_item(
                hmenu,
                MF_STRING | MF_GRAYED,
                0,
                if connected {
                    "(No configured apps)"
                } else {
                    "(Host unavailable)"
                },
            );
        } else {
            for (idx, app) in apps.iter().take(32).enumerate() {
                let id = ID_APP_BASE + idx as u32;
                if id > ID_APP_MAX {
                    break;
                }
                let badge = if app.running { "●" } else { "○" };
                let label = format!("{badge} {}", app.name);
                append_menu_item(hmenu, MF_STRING, id as usize, &label);
                app_ids.push(app.id.clone());
            }
        }
    }

    if let Ok(mut win_hwnds) = state.menu_windows.lock() {
        win_hwnds.clear();
        if !windows.is_empty()
            && let Ok(sub) = unsafe { CreatePopupMenu() }
        {
            for (idx, w) in windows.iter().take(25).enumerate() {
                let id = ID_WIN_BASE + idx as u32;
                if id > ID_WIN_MAX {
                    break;
                }
                let short_title: String = w.label().chars().take(MAX_WINDOW_LABEL_CHARS).collect();
                let admin_tag = if w.elevated { " [admin]" } else { "" };
                append_menu_item(
                    hmenu,
                    MF_STRING,
                    id as usize,
                    &format!("{short_title}{admin_tag}"),
                );
                win_hwnds.push(w.hwnd);
            }
            let sub_label: Vec<u16> = "Open Windows\0".encode_utf16().collect();
            let _ = unsafe {
                AppendMenuW(
                    hmenu,
                    MF_POPUP,
                    sub.0 as usize,
                    PCWSTR(sub_label.as_ptr()),
                )
            };
        }
    }

    if let (Ok(mut close_apps), Ok(mut close_wins)) =
        (state.menu_close_apps.lock(), state.menu_close_windows.lock())
    {
        close_apps.clear();
        close_wins.clear();
        let running_apps: Vec<&AppEntry> = apps.iter().filter(|a| a.running).take(32).collect();
        if connected && (!running_apps.is_empty() || !windows.is_empty())
            && let Ok(close_menu) = unsafe { CreatePopupMenu() }
        {
            for (idx, app) in running_apps.iter().enumerate() {
                let id = ID_CLOSE_APP_BASE + idx as u32;
                if id > ID_CLOSE_APP_MAX {
                    break;
                }
                let admin_tag = if app.elevated { " [admin]" } else { "" };
                append_menu_item(
                    close_menu,
                    MF_STRING,
                    id as usize,
                    &format!("Close {}{admin_tag}", app.name),
                );
                close_apps.push((app.id.clone(), app.name.clone()));
            }
            if !close_apps.is_empty() && !windows.is_empty() {
                let _ = unsafe { AppendMenuW(close_menu, MF_SEPARATOR, 0, None) };
            }
            for (idx, w) in windows.iter().take(25).enumerate() {
                let id = ID_CLOSE_WIN_BASE + idx as u32;
                if id > ID_CLOSE_WIN_MAX {
                    break;
                }
                let short_title: String = w.label().chars().take(MAX_WINDOW_LABEL_CHARS).collect();
                let admin_tag = if w.elevated { " [admin]" } else { "" };
                append_menu_item(
                    close_menu,
                    MF_STRING,
                    id as usize,
                    &format!("Close {short_title}{admin_tag}"),
                );
                close_wins.push((w.hwnd, short_title));
            }
            if let Ok(force_menu) = unsafe { CreatePopupMenu() } {
                for (idx, (app_id, name)) in close_apps.iter().enumerate() {
                    let id = ID_FORCE_CLOSE_APP_BASE + idx as u32;
                    if id > ID_FORCE_CLOSE_APP_MAX {
                        break;
                    }
                    let admin_tag = running_apps
                        .iter()
                        .find(|a| a.id == *app_id)
                        .is_some_and(|a| a.elevated);
                    let tag = if admin_tag { " [admin]" } else { "" };
                    append_menu_item(
                        force_menu,
                        MF_STRING,
                        id as usize,
                        &format!("Force Close {name}{tag}"),
                    );
                }
                if !close_apps.is_empty() && !close_wins.is_empty() {
                    let _ = unsafe { AppendMenuW(force_menu, MF_SEPARATOR, 0, None) };
                }
                for (idx, (hwnd_val, title)) in close_wins.iter().enumerate() {
                    let id = ID_FORCE_CLOSE_WIN_BASE + idx as u32;
                    if id > ID_FORCE_CLOSE_WIN_MAX {
                        break;
                    }
                    let admin_tag = windows
                        .iter()
                        .find(|w| w.hwnd == *hwnd_val)
                        .is_some_and(|w| w.elevated);
                    let tag = if admin_tag { " [admin]" } else { "" };
                    append_menu_item(
                        force_menu,
                        MF_STRING,
                        id as usize,
                        &format!("Force Close {title}{tag}"),
                    );
                }
                let _ = unsafe { AppendMenuW(close_menu, MF_SEPARATOR, 0, None) };
                let force_label: Vec<u16> = "Force Close (Terminate)\0".encode_utf16().collect();
                let _ = unsafe {
                    AppendMenuW(
                        close_menu,
                        MF_POPUP,
                        force_menu.0 as usize,
                        PCWSTR(force_label.as_ptr()),
                    )
                };
            }
            let close_label: Vec<u16> = "Close Remote App\0".encode_utf16().collect();
            let _ = unsafe {
                AppendMenuW(
                    hmenu,
                    MF_POPUP,
                    close_menu.0 as usize,
                    PCWSTR(close_label.as_ptr()),
                )
            };
        }
    }

    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, None) };
    append_menu_item(hmenu, MF_STRING, ID_REFRESH as usize, "Refresh Apps && Status");
    append_menu_item(
        hmenu,
        if shortcuts_busy || !connected {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        },
        ID_CREATE_SHORTCUTS as usize,
        if shortcuts_busy {
            "Creating Start Menu Shortcuts..."
        } else {
            "Create / Update Start Menu Shortcuts"
        },
    );

    if let Ok(upd_menu) = unsafe { CreatePopupMenu() } {
        let busy_flag = if update_busy {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        append_menu_item(
            upd_menu,
            busy_flag,
            ID_CHECK_UPDATES as usize,
            "Check for Updates",
        );

        let client_label = match &client_up {
            Some(st) if st.update_available => {
                format!("Update Client (Keiya) [{} behind]", st.commits_behind)
            }
            Some(_) => "Update Client (Keiya) [up to date]".into(),
            None => "Update Client (Keiya)".into(),
        };
        append_menu_item(upd_menu, busy_flag, ID_UPDATE_CLIENT as usize, &client_label);

        let host_label_str = match &host_up {
            Some(st) if st.update_available => {
                format!("Update Host ({host_label}) [{} behind]", st.commits_behind)
            }
            Some(_) => format!("Update Host ({host_label}) [up to date]"),
            None => format!("Update Host ({host_label})"),
        };
        let host_flags = if update_busy || !connected {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        append_menu_item(upd_menu, host_flags, ID_UPDATE_HOST as usize, &host_label_str);
        append_menu_item(
            upd_menu,
            host_flags,
            ID_UPDATE_BOTH as usize,
            "Update Both (Host first, then Client)",
        );

        let any_behind = client_up.as_ref().is_some_and(|s| s.update_available)
            || host_up.as_ref().is_some_and(|s| s.update_available);
        let root_title = if update_busy {
            "Updates (working...)\0".encode_utf16().collect::<Vec<u16>>()
        } else if any_behind {
            "Updates (available!)\0".encode_utf16().collect::<Vec<u16>>()
        } else {
            "Updates\0".encode_utf16().collect::<Vec<u16>>()
        };
        let _ = unsafe {
            AppendMenuW(
                hmenu,
                MF_POPUP,
                upd_menu.0 as usize,
                PCWSTR(root_title.as_ptr()),
            )
        };
    }

    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, None) };
    let cfg_dir = state
        .opts
        .config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    append_menu_item(hmenu, MF_STRING, ID_OPEN_DIR as usize, "Open Config && Logs Folder");
    append_menu_item(hmenu, MF_STRING, ID_QUIT as usize, "Quit");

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

    let chosen = cmd.0 as u32;
    if chosen == 0 {
        return;
    }

    if (ID_APP_BASE..=ID_APP_MAX).contains(&chosen) {
        let idx = (chosen - ID_APP_BASE) as usize;
        if let Some(app_id) = state.menu_apps.lock().ok().and_then(|v| v.get(idx).cloned()) {
            spawn_client_open(&state.opts, &state.startup_exe, &[app_id]);
        }
        return;
    }

    if (ID_WIN_BASE..=ID_WIN_MAX).contains(&chosen) {
        let idx = (chosen - ID_WIN_BASE) as usize;
        if let Some(remote_hwnd) = state
            .menu_windows
            .lock()
            .ok()
            .and_then(|v| v.get(idx).copied())
        {
            spawn_client_open(
                &state.opts,
                &state.startup_exe,
                &[format!("0x{remote_hwnd:x}"), "--hwnd".to_string()],
            );
        }
        return;
    }

    if (ID_CLOSE_APP_BASE..=ID_CLOSE_APP_MAX).contains(&chosen) {
        let idx = (chosen - ID_CLOSE_APP_BASE) as usize;
        if let Some((app_id, name)) = state
            .menu_close_apps
            .lock()
            .ok()
            .and_then(|v| v.get(idx).cloned())
        {
            let state_arc = clone_state_arc(state);
            spawn_close_job(state_arc, CloseTarget::App { app_id, name }, false);
        }
        return;
    }

    if (ID_CLOSE_WIN_BASE..=ID_CLOSE_WIN_MAX).contains(&chosen) {
        let idx = (chosen - ID_CLOSE_WIN_BASE) as usize;
        if let Some((remote_hwnd, title)) = state
            .menu_close_windows
            .lock()
            .ok()
            .and_then(|v| v.get(idx).cloned())
        {
            let state_arc = clone_state_arc(state);
            spawn_close_job(
                state_arc,
                CloseTarget::Window {
                    hwnd: remote_hwnd,
                    title,
                },
                false,
            );
        }
        return;
    }

    if (ID_FORCE_CLOSE_APP_BASE..=ID_FORCE_CLOSE_APP_MAX).contains(&chosen) {
        let idx = (chosen - ID_FORCE_CLOSE_APP_BASE) as usize;
        if let Some((app_id, name)) = state
            .menu_close_apps
            .lock()
            .ok()
            .and_then(|v| v.get(idx).cloned())
        {
            let state_arc = clone_state_arc(state);
            spawn_close_job(state_arc, CloseTarget::App { app_id, name }, true);
        }
        return;
    }

    if (ID_FORCE_CLOSE_WIN_BASE..=ID_FORCE_CLOSE_WIN_MAX).contains(&chosen) {
        let idx = (chosen - ID_FORCE_CLOSE_WIN_BASE) as usize;
        if let Some((remote_hwnd, title)) = state
            .menu_close_windows
            .lock()
            .ok()
            .and_then(|v| v.get(idx).cloned())
        {
            let state_arc = clone_state_arc(state);
            spawn_close_job(
                state_arc,
                CloseTarget::Window {
                    hwnd: remote_hwnd,
                    title,
                },
                true,
            );
        }
        return;
    }

    let state_arc = clone_state_arc(state);

    match chosen {
        ID_REFRESH => {
            state_arc.refresh_notify.notify_waiters();
        }
        ID_CREATE_SHORTCUTS => {
            spawn_shortcuts_job(state_arc);
        }
        ID_CHECK_UPDATES => {
            spawn_update_check_job(state_arc);
        }
        ID_UPDATE_CLIENT => {
            spawn_update_job(state_arc, true, false);
        }
        ID_UPDATE_HOST => {
            spawn_update_job(state_arc, false, true);
        }
        ID_UPDATE_BOTH => {
            spawn_update_job(state_arc, true, true);
        }
        ID_OPEN_DIR => {
            let _ = hidden_command("explorer.exe").arg(cfg_dir).spawn();
        }
        ID_QUIT => {
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        _ => {}
    }
}

enum CloseTarget {
    App { app_id: String, name: String },
    Window { hwnd: u64, title: String },
}

fn clone_state_arc(state: &TraySharedState) -> Arc<TraySharedState> {
    unsafe {
        Arc::increment_strong_count(state as *const TraySharedState);
        Arc::from_raw(state as *const TraySharedState)
    }
}

fn spawn_close_job(state: Arc<TraySharedState>, target: CloseTarget, force: bool) {
    let handle = state.rt_handle.clone();
    handle.spawn(async move {
        let display_name = match &target {
            CloseTarget::App { name, .. } => name.clone(),
            CloseTarget::Window { title, .. } => title.clone(),
        };
        let outcome = async {
            let (_cfg, host, token, fp) = load_effective_conn(&state.opts);
            let mut conn = connect_and_auth(&host, &token, fp).await?;
            match target {
                CloseTarget::App { app_id, .. } => close_remote_app(&mut conn, &app_id, force).await,
                CloseTarget::Window { hwnd, .. } => {
                    close_remote_window(&mut conn, hwnd, force).await
                }
            }
        }
        .await;

        match outcome {
            Ok(res) => {
                let title = if res.still_open {
                    format!("{display_name} Still Open")
                } else if force {
                    format!("Force-Closed {display_name}")
                } else {
                    format!("Closed {display_name}")
                };
                post_balloon(&state, title, res.message, false);
            }
            Err(err) => {
                post_balloon(
                    &state,
                    format!("Failed to Close {display_name}"),
                    format!("{err:#}"),
                    true,
                );
            }
        }
        state.refresh_notify.notify_waiters();
    });
}

fn spawn_client_open(opts: &ClientTrayOptions, startup_exe: &Path, open_tail: &[String]) {
    let exe = resolve_gui_sibling_exe(startup_exe, "window-controlw.exe");
    let mut cmd = hidden_command(&exe);
    cmd.arg("--config").arg(&opts.config_path);
    if let Some(h) = &opts.cli_host {
        cmd.arg("--host").arg(h);
    }
    if let Some(t) = &opts.cli_token {
        cmd.arg("--token").arg(t);
    }
    if let Some(f) = &opts.cli_fingerprint {
        cmd.arg("--fingerprint").arg(f);
    }
    if opts.cli_insecure {
        cmd.arg("--insecure");
    }
    cmd.arg("open");
    cmd.args(open_tail);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Err(err) = cmd.spawn() {
        warn!(?err, exe = %exe.display(), "failed to launch viewer from tray");
    }
}

async fn run_background_poller(state: Arc<TraySharedState>, stop: Arc<AtomicBool>) {
    let mut last_update_check: Option<Instant> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        refresh_host_snapshot(&state).await;

        let should_auto_check = {
            let (cfg, _, _, _) = load_effective_conn(&state.opts);
            cfg.auto_check_updates
                && last_update_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(1800))
        };
        if should_auto_check {
            last_update_check = Some(Instant::now());
            run_update_check_async(&state, false).await;
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            _ = state.refresh_notify.notified() => {}
        }
    }
}

async fn refresh_host_snapshot(state: &TraySharedState) {
    let (_cfg, host, token, fp) = load_effective_conn(&state.opts);
    if token.trim().is_empty() {
        if let Ok(mut g) = state.snapshot.lock() {
            g.connected = false;
            g.status_line = "Not paired (run `window-control pair`)".into();
        }
        return;
    }

    let res = tokio::time::timeout(Duration::from_secs(5), async {
        let mut conn = connect_and_auth(&host, &token, fp).await?;
        let apps = fetch_apps(&mut conn).await?;
        let windows = fetch_windows(&mut conn).await.unwrap_or_default();
        Ok::<_, anyhow::Error>((
            conn.host_name,
            conn.host_version,
            conn.host_commit,
            conn.host_elevated,
            apps,
            windows,
        ))
    })
    .await;

    let mut g = state.snapshot.lock().expect("tray snapshot mutex");
    match res {
        Ok(Ok((host_name, host_ver, host_commit, host_elev, apps, windows))) => {
            let ver_str = match (&host_ver, &host_commit) {
                (Some(v), Some(c)) => format!("v{v} ({c})"),
                (Some(v), None) => format!("v{v}"),
                _ => "connected".into(),
            };
            let elev_tag = match host_elev {
                Some(true) => ", admin",
                Some(false) => ", non-elevated",
                None => "",
            };
            g.connected = true;
            g.status_line = format!("Host: {host_name} ({ver_str}{elev_tag})");
            g.host_name = Some(host_name);
            g.host_version = host_ver;
            g.host_commit = host_commit;
            g.host_elevated = host_elev;
            g.apps = apps;
            g.windows = windows;
        }
        Ok(Err(err)) => {
            g.connected = false;
            g.status_line = format!("Host offline ({err})");
        }
        Err(_) => {
            g.connected = false;
            g.status_line = "Host timed out".into();
        }
    }
}

fn spawn_shortcuts_job(state: Arc<TraySharedState>) {
    {
        let mut g = state.snapshot.lock().expect("tray snapshot mutex");
        if g.shortcuts_busy {
            return;
        }
        g.shortcuts_busy = true;
    }
    let handle = state.rt_handle.clone();
    handle.spawn(async move {
        let outcome = async {
            let (_cfg, host, token, fp) = load_effective_conn(&state.opts);
            let mut conn = connect_and_auth(&host, &token, fp).await?;
            let icons = fetch_app_icons(&mut conn).await?;
            let out_dir = default_shortcuts_dir();
            let cfg_path = state.opts.config_path.clone();
            let startup_exe = state.startup_exe.clone();
            tokio::task::spawn_blocking(move || {
                generate_app_shortcuts(&icons, &out_dir, false, None, Some(&cfg_path), &startup_exe)
            })
            .await?
        }
        .await;

        if let Ok(mut g) = state.snapshot.lock() {
            g.shortcuts_busy = false;
        }
        match outcome {
            Ok(summary) => {
                post_balloon(
                    &state,
                    "Shortcuts Created".into(),
                    format!(
                        "Created {} shortcut(s) in Start Menu -> Window Control.",
                        summary.created.len()
                    ),
                    false,
                );
            }
            Err(err) => {
                post_balloon(
                    &state,
                    "Shortcut Generation Failed".into(),
                    format!("{err:#}"),
                    true,
                );
            }
        }
    });
}

fn spawn_update_check_job(state: Arc<TraySharedState>) {
    let handle = state.rt_handle.clone();
    handle.spawn(async move {
        run_update_check_async(&state, true).await;
    });
}

async fn run_update_check_async(state: &TraySharedState, notify_user: bool) {
    let (cfg, host, token, fp) = load_effective_conn(&state.opts);
    let repo_cfg = cfg.repo_dir.clone();
    let branch = if cfg.git_branch.trim().is_empty() {
        DEFAULT_GIT_BRANCH.to_string()
    } else {
        cfg.git_branch.clone()
    };

    let client_res = tokio::task::spawn_blocking(move || match detect_repo_dir(repo_cfg.as_deref()) {
        Some(repo) => check_git_update(&repo, &branch).map(Some),
        None => Ok(None),
    })
    .await;

    let host_res = if !token.trim().is_empty() {
        match connect_and_auth(&host, &token, fp).await {
            Ok(mut conn) => Some(check_host_update(&mut conn).await),
            Err(err) => Some(Err(err)),
        }
    } else {
        None
    };

    let client_status = match client_res {
        Ok(Ok(opt)) => opt,
        Ok(Err(err)) => {
            if notify_user {
                post_balloon(state, "Client Update Check Failed".into(), format!("{err:#}"), true);
            }
            None
        }
        Err(_) => None,
    };
    let host_status = match host_res {
        Some(Ok(st)) => Some(st),
        Some(Err(err)) => {
            if notify_user {
                post_balloon(state, "Host Update Check Failed".into(), format!("{err:#}"), true);
            }
            None
        }
        None => None,
    };

    if let Ok(mut g) = state.snapshot.lock() {
        if client_status.is_some() {
            g.client_update = client_status.clone();
        }
        if host_status.is_some() {
            g.host_update = host_status.clone();
        }
    }

    let c_behind = client_status.as_ref().map(|s| if s.update_available { s.commits_behind.max(1) } else { 0 }).unwrap_or(0);
    let h_behind = host_status.as_ref().map(|s| if s.update_available { s.commits_behind.max(1) } else { 0 }).unwrap_or(0);
    if c_behind > 0 || h_behind > 0 {
        post_balloon(
            state,
            "Updates Available".into(),
            format!("Client behind: {c_behind} | Host behind: {h_behind}. Open tray menu -> Updates."),
            false,
        );
    } else if notify_user {
        post_balloon(
            state,
            "Up to Date".into(),
            "Both client and host match the latest Git commit.".into(),
            false,
        );
    }
}

fn spawn_update_job(state: Arc<TraySharedState>, update_client: bool, update_host: bool) {
    {
        let mut g = state.snapshot.lock().expect("tray snapshot mutex");
        if g.update_busy {
            return;
        }
        g.update_busy = true;
    }

    let handle = state.rt_handle.clone();
    handle.spawn(async move {
        let mut host_err_msg: Option<String> = None;

        // Always update Host first before Client when updating both!
        if update_host {
            post_balloon(
                &state,
                "Updating Host".into(),
                "Pulling Git updates and rebuilding on host...".into(),
                false,
            );
            let (_cfg, host, token, fp) = load_effective_conn(&state.opts);
            let host_outcome = async {
                let mut conn = connect_and_auth(&host, &token, fp).await?;
                trigger_host_update(&mut conn, false).await
            }
            .await;

            match host_outcome {
                Ok(res) => {
                    post_balloon(&state, "Host Update".into(), res.message, false);
                    if res.restarting {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
                Err(err) => {
                    host_err_msg = Some(format!("{err:#}"));
                }
            }
        }

        if let Some(msg) = host_err_msg {
            if let Ok(mut g) = state.snapshot.lock() {
                g.update_busy = false;
            }
            post_balloon(&state, "Host Update Failed".into(), msg, true);
            return;
        }

        if update_client {
            post_balloon(
                &state,
                "Updating Client".into(),
                "Pulling Git updates and building release binaries...".into(),
                false,
            );
            let (cfg, _, _, _) = load_effective_conn(&state.opts);
            let repo_cfg = cfg.repo_dir.clone();
            let repo_url = cfg.git_repo_url.clone();
            let branch = if cfg.git_branch.trim().is_empty() {
                DEFAULT_GIT_BRANCH.to_string()
            } else {
                cfg.git_branch.clone()
            };
            let startup_exe = state.startup_exe.clone();

            let client_outcome = tokio::task::spawn_blocking(move || {
                let repo = ensure_repo_dir(repo_cfg.as_deref(), &repo_url, &branch, true)?;
                apply_git_update(&repo, &branch, &CLIENT_UPDATE_TARGET, &startup_exe, false)
            })
            .await;

            match client_outcome {
                Ok(Ok(res)) if res.updated => {
                    info!(message = %res.message, "client updated from Git; restarting tray");
                    let raw = state.hwnd_raw.load(Ordering::SeqCst);
                    if raw != 0 {
                        let hwnd = HWND(raw as *mut c_void);
                        let _ = unsafe { PostMessageW(Some(hwnd), WM_RESTART_CLIENT, WPARAM(0), LPARAM(0)) };
                    }
                    return;
                }
                Ok(Ok(res)) => {
                    post_balloon(&state, "Client Update".into(), res.message, false);
                }
                Ok(Err(err)) => {
                    post_balloon(&state, "Client Update Failed".into(), format!("{err:#}"), true);
                }
                Err(err) => {
                    post_balloon(
                        &state,
                        "Client Update Failed".into(),
                        format!("update task panicked: {err}"),
                        true,
                    );
                }
            }
        }

        if let Ok(mut g) = state.snapshot.lock() {
            g.update_busy = false;
        }
        state.refresh_notify.notify_waiters();
    });
}

fn append_menu_item(hmenu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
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
    let tip = format!("Window Control {}", version_display());
    write_wide_slice(&mut nid.szTip, &tip);
    nid
}

fn add_or_update_tray_icon(
    hwnd: HWND,
    hicon: HICON,
    msg: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE,
) {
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
    rgba_to_hicon(&default_app_icon())
}

/// Creates an owned `HICON` (free with `DestroyIcon`) from 32-bit RGBA pixels.
pub(crate) fn rgba_to_hicon(icon: &WindowIcon) -> Result<HICON> {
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
        .context("CreateDIBSection for icon")?;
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
        bail!("CreateBitmap for icon mask returned null");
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
