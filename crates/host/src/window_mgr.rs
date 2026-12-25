use crate::app_identity::{app_display_name, is_web_app_window, launches_web_app};
use crate::config::{CaptureMode, ConfiguredApp};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use window_control_protocol::{CloseResult, WindowEntry, WindowIcon, WindowMetadata};
use windows::Win32::Foundation::{
    CloseHandle, E_ACCESSDENIED, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, DIB_RGB_COLORS, DeleteObject,
    GetDC, GetDIBits, GetMonitorInfoW, GetObjectW, HBITMAP, HGDIOBJ, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow, ReleaseDC,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW,
    TerminateProcess,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, EnumWindows, GA_ROOT, GA_ROOTOWNER, GCLP_HICON, GCLP_HICONSM, GW_OWNER, GWL_EXSTYLE,
    GWL_STYLE, GetAncestor,
    GetClassLongPtrW, GetClassNameW, GetClientRect, GetIconInfo, GetWindow, GetWindowLongW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HICON,
    ICON_BIG, ICON_SMALL, ICON_SMALL2, ICONINFO, IsHungAppWindow, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, PostMessageW, SMTO_ABORTIFHUNG, SW_RESTORE, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageTimeoutW, SetWindowPos,
    ShowWindowAsync, WM_CLOSE, WM_GETICON, WM_NULL, WS_CAPTION, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Error as WinError, HRESULT, PWSTR};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

pub fn enable_per_monitor_dpi_awareness() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

pub fn hwnd_from_u64(raw: u64) -> HWND {
    HWND(raw as usize as *mut std::ffi::c_void)
}

pub fn hwnd_to_u64(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

pub fn is_window_valid(hwnd: HWND) -> bool {
    !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

/// Expands `root_pid` into the set containing `root_pid` and all descendant PIDs given `(pid, parent_pid)` edges.
pub fn expand_process_tree(root_pid: u32, edges: &[(u32, u32)]) -> HashSet<u32> {
    let mut result = HashSet::new();
    if root_pid == 0 {
        return result;
    }

    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(pid, ppid) in edges {
        if pid != 0 && ppid != 0 && pid != ppid {
            children.entry(ppid).or_default().push(pid);
        }
    }

    let mut queue = VecDeque::new();
    result.insert(root_pid);
    queue.push_back(root_pid);
    while let Some(pid) = queue.pop_front() {
        if let Some(child_pids) = children.get(&pid) {
            for &child in child_pids {
                if result.insert(child) {
                    queue.push_back(child);
                }
            }
        }
    }
    result
}

/// Collects `root_pid` and all live descendant PIDs (e.g. `msedgewebview2.exe` subprocesses).
pub fn collect_process_tree_pids(root_pid: u32) -> HashSet<u32> {
    if root_pid == 0 {
        return HashSet::new();
    }

    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return HashSet::from([root_pid]);
    };

    let mut edges = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            edges.push((entry.th32ProcessID, entry.th32ParentProcessID));
            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snapshot) };
    expand_process_tree(root_pid, &edges)
}

/// Returns `true` if `hwnd` has an owner chain reaching `root_hwnd` (or a window whose `GA_ROOT` is `root_hwnd`).
pub fn is_window_owned_by_root(hwnd: HWND, root_hwnd: HWND) -> bool {
    if hwnd.0.is_null() || root_hwnd.0.is_null() {
        return false;
    }
    let mut cur = hwnd;
    for _ in 0..8 {
        let Ok(owner) = (unsafe { GetWindow(cur, GW_OWNER) }) else {
            return false;
        };
        if owner.0.is_null() {
            return false;
        }
        if owner == root_hwnd {
            return true;
        }
        let anc = unsafe { GetAncestor(owner, GA_ROOT) };
        if !anc.0.is_null() && anc == root_hwnd {
            return true;
        }
        cur = owner;
    }
    false
}

/// Returns the main window that `hwnd` belongs to, or `hwnd` itself if no window owns it.
pub fn get_root_owner(hwnd: HWND) -> HWND {
    let root = unsafe { GetAncestor(hwnd, GA_ROOTOWNER) };
    if root.0.is_null() { hwnd } else { root }
}

pub fn has_caption(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    (style & WS_CAPTION.0) == WS_CAPTION.0
}

/// Returns `true` if `hwnd` looks like a separate main window next to `primary`, such as a second
/// browser or File Explorer window: titled, unowned and of the same class. Dialogs, tool windows,
/// menus and dropdowns differ in at least one of these.
pub fn is_sibling_main_window(hwnd: HWND, primary: HWND) -> bool {
    hwnd != primary
        && has_caption(hwnd)
        && get_root_owner(hwnd) == hwnd
        && get_window_class_name(hwnd) == get_window_class_name(primary)
}

pub fn get_window_cloaked(hwnd: HWND) -> u32 {
    let mut cloaked = 0u32;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok();
    if ok { cloaked } else { 0 }
}

pub fn is_window_responsive(hwnd: HWND, timeout_ms: u32) -> bool {
    if !is_window_valid(hwnd) {
        return false;
    }
    if unsafe { IsHungAppWindow(hwnd) }.as_bool() {
        return false;
    }
    let res = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            timeout_ms,
            None,
        )
    };
    res.0 != 0
}

pub fn normalize_exe_path(path: &str) -> String {
    path.trim().replace('/', "\\").to_ascii_lowercase()
}

pub fn get_window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 2];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..copied.max(0) as usize])
}

pub fn get_window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

pub fn get_process_exe(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return String::new();
    };
    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    if ok.is_ok() {
        String::from_utf16_lossy(&buf[..size as usize])
    } else {
        String::new()
    }
}

fn is_token_elevated(proc_handle: HANDLE) -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let result = (|| {
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        if unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
        }
        .is_ok()
            && elev.TokenIsElevated != 0
        {
            return true;
        }

        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed) };
        if needed == 0 {
            return false;
        }
        let mut buf = vec![0u8; needed as usize];
        if unsafe {
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .is_err()
        {
            return false;
        }
        let label = unsafe { &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
        if label.Label.Sid.0.is_null() {
            return false;
        }
        let sub_count = unsafe { *GetSidSubAuthorityCount(label.Label.Sid) };
        if sub_count == 0 {
            return false;
        }
        let rid = unsafe { *GetSidSubAuthority(label.Label.Sid, u32::from(sub_count - 1)) };
        rid >= 0x3000
    })();
    let _ = unsafe { CloseHandle(token) };
    result
}

pub fn is_current_process_elevated() -> bool {
    is_token_elevated(unsafe { GetCurrentProcess() })
}

pub fn is_process_elevated(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let elevated = is_token_elevated(handle);
    let _ = unsafe { CloseHandle(handle) };
    elevated
}

pub fn is_protected_force_close_exe(exe_path: &str) -> bool {
    let file_name = exe_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe_path)
        .trim()
        .to_ascii_lowercase();
    matches!(
        file_name.as_str(),
        "explorer.exe"
            | "csrss.exe"
            | "wininit.exe"
            | "winlogon.exe"
            | "lsass.exe"
            | "services.exe"
            | "smss.exe"
            | "dwm.exe"
            | "system"
    )
}

fn is_access_denied(err: &WinError) -> bool {
    err.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0) || err.code() == E_ACCESSDENIED
}

fn uipi_close_error(label: &str, pid: u32, action: &str) -> anyhow::Error {
    anyhow!(
        "Cannot {action} elevated app '{label}' (PID {pid}) because window-control-host is not running elevated. Run 'window-control-host install-autostart --elevated' from an elevated PowerShell on the host and restart it."
    )
}

pub fn get_client_rect_screen(hwnd: HWND) -> Option<(i32, i32, u32, u32)> {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) }.ok()?;
    let w = (client.right - client.left).max(0) as u32;
    let h = (client.bottom - client.top).max(0) as u32;
    let mut origin = POINT { x: 0, y: 0 };
    if !unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
        return None;
    }
    Some((origin.x, origin.y, w, h))
}

pub fn get_window_rect_screen(hwnd: HWND) -> Option<(i32, i32, u32, u32)> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    let w = (rect.right - rect.left).max(0) as u32;
    let h = (rect.bottom - rect.top).max(0) as u32;
    Some((rect.left, rect.top, w, h))
}

pub fn get_window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
}

struct EnumWindowsState {
    entries: Vec<(HWND, WindowEntry)>,
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut EnumWindowsState) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return BOOL(1);
    }
    let title = get_window_title(hwnd);
    if title.trim().is_empty() {
        return BOOL(1);
    }
    let minimized = unsafe { IsIconic(hwnd) }.as_bool();
    let (_, _, width, height) = get_client_rect_screen(hwnd).unwrap_or((0, 0, 0, 0));
    if !minimized && (width < 64 || height < 64) {
        return BOOL(1);
    }
    let pid = get_window_pid(hwnd);
    let exe = get_process_exe(pid);
    if exe.is_empty() {
        return BOOL(1);
    }
    let elevated = is_process_elevated(pid);
    state.entries.push((
        hwnd,
        WindowEntry {
            hwnd: hwnd_to_u64(hwnd),
            pid,
            title,
            exe,
            app_name: String::new(),
            width,
            height,
            minimized,
            elevated,
        },
    ));
    BOOL(1)
}

pub fn list_windows() -> Vec<WindowEntry> {
    let mut state = EnumWindowsState {
        entries: Vec::new(),
    };
    let _ = unsafe {
        EnumWindows(
            Some(enum_windows_cb),
            LPARAM(&mut state as *mut EnumWindowsState as isize),
        )
    };
    let mut names: HashMap<String, String> = HashMap::new();
    state
        .entries
        .into_iter()
        .map(|(hwnd, mut entry)| {
            entry.app_name = names
                .entry(entry.exe.clone())
                .or_insert_with(|| app_display_name(&entry.exe))
                .clone();
            if is_web_app_window(hwnd, &entry.exe) {
                entry.app_name.push_str(" app");
            }
            entry
        })
        .collect()
}

/// Finds the best window for a configured app. A browser entry does not match the web apps
/// installed through it, unless its own arguments launch a web app.
pub fn find_window_for_app(app: &ConfiguredApp) -> Option<HWND> {
    best_window(app_windows(app))
}

pub fn find_windows_for_app(app: &ConfiguredApp) -> Vec<HWND> {
    app_windows(app).into_iter().map(|(hwnd, _)| hwnd).collect()
}

fn app_windows(app: &ConfiguredApp) -> Vec<(HWND, WindowEntry)> {
    let mut windows = exe_windows(&app.exe);
    if !launches_web_app(&app.args) {
        windows.retain(|(hwnd, entry)| !is_web_app_window(*hwnd, &entry.exe));
    }
    windows
}

fn exe_windows(exe_path: &str) -> Vec<(HWND, WindowEntry)> {
    let target = normalize_exe_path(exe_path);
    let mut state = EnumWindowsState {
        entries: Vec::new(),
    };
    let _ = unsafe {
        EnumWindows(
            Some(enum_windows_cb),
            LPARAM(&mut state as *mut EnumWindowsState as isize),
        )
    };

    state
        .entries
        .into_iter()
        .filter(|(_, entry)| normalize_exe_path(&entry.exe) == target)
        .collect()
}

fn best_window(windows: Vec<(HWND, WindowEntry)>) -> Option<HWND> {
    windows
        .into_iter()
        .max_by_key(|(hwnd, entry)| {
            let uncloaked = u8::from(get_window_cloaked(*hwnd) == 0);
            let responsive = u8::from(!unsafe { IsHungAppWindow(*hwnd) }.as_bool());
            let unowned = unsafe { GetWindow(*hwnd, GW_OWNER) }.is_err();
            let area = (entry.width as u64) * (entry.height as u64);
            let non_min = u8::from(!entry.minimized);
            (uncloaked, responsive, u8::from(unowned), non_min, area)
        })
        .map(|(hwnd, _)| hwnd)
}

pub fn find_pids_for_exe(exe_path: &str) -> Vec<u32> {
    let target = normalize_exe_path(exe_path);
    if target.is_empty() {
        return Vec::new();
    }
    let self_pid = std::process::id();
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    let mut seen = HashSet::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            let pid = entry.th32ProcessID;
            if pid != 0 && pid != self_pid && seen.insert(pid) {
                let exe = get_process_exe(pid);
                if !exe.is_empty() && normalize_exe_path(&exe) == target {
                    pids.push(pid);
                }
            }
            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snapshot) };
    pids
}

pub fn ensure_restored(hwnd: HWND) {
    if unsafe { IsIconic(hwnd) }.as_bool() {
        let _ = unsafe { ShowWindowAsync(hwnd, SW_RESTORE) };
        thread::sleep(Duration::from_millis(120));
    }
}

/// Un-maximizes `hwnd` and waits briefly for it to take effect. `SetWindowPos` alone leaves a
/// maximized window flagged as maximized, with frame metrics that do not match its normal state.
fn ensure_not_maximized(hwnd: HWND) {
    if !unsafe { IsZoomed(hwnd) }.as_bool() {
        return;
    }
    let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE) };
    let deadline = Instant::now() + Duration::from_secs(1);
    while unsafe { IsZoomed(hwnd) }.as_bool() {
        if Instant::now() >= deadline {
            warn!(
                hwnd = format_args!("0x{:x}", hwnd_to_u64(hwnd)),
                "window stayed maximized; resizing it anyway"
            );
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

pub fn attach_or_launch_app(app: &ConfiguredApp) -> Result<HWND> {
    if let Some(hwnd) = find_window_for_app(app) {
        debug!(app = %app.name, hwnd = hwnd_to_u64(hwnd), "attaching to already running window");
        ensure_restored(hwnd);
        return Ok(hwnd);
    }

    let exe_path = Path::new(&app.exe);
    if !exe_path.is_file() {
        bail!(
            "executable for '{}' not found at {}",
            app.name,
            app.exe
        );
    }

    let mut cmd = Command::new(exe_path);
    if !app.args.is_empty() {
        cmd.args(&app.args);
    }
    if let Some(wd) = &app.working_dir {
        cmd.current_dir(wd);
    } else if let Some(parent) = exe_path.parent() {
        cmd.current_dir(parent);
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("launch '{}' ({})", app.name, app.exe))?;
    info!(app = %app.name, pid = child.id(), "launched app, waiting for window");

    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(hwnd) = find_window_for_app(app) {
            ensure_restored(hwnd);
            if let Some((_, _, w, h)) = get_client_rect_screen(hwnd)
                && w >= 64
                && h >= 64
            {
                info!(
                    app = %app.name,
                    hwnd = format_args!("0x{:x}", hwnd_to_u64(hwnd)),
                    width = w,
                    height = h,
                    "found launched app window"
                );
                return Ok(hwnd);
            }
        }
        thread::sleep(Duration::from_millis(150));
    }

    Err(anyhow!(
        "timed out waiting for '{}' ({}) to show a window",
        app.name,
        app.exe
    ))
}

pub fn compute_client_crop(
    hwnd: HWND,
    tex_w: u32,
    tex_h: u32,
    mode: CaptureMode,
) -> CropRect {
    if mode == CaptureMode::Window || tex_w == 0 || tex_h == 0 {
        return CropRect {
            x: 0,
            y: 0,
            width: tex_w,
            height: tex_h,
        };
    }

    let mut dwm_rect = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut dwm_rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if !dwm_ok && unsafe { GetWindowRect(hwnd, &mut dwm_rect) }.is_err() {
        return CropRect {
            x: 0,
            y: 0,
            width: tex_w,
            height: tex_h,
        };
    }

    let Some((cx, cy, cw, ch)) = get_client_rect_screen(hwnd) else {
        return CropRect {
            x: 0,
            y: 0,
            width: tex_w,
            height: tex_h,
        };
    };

    let left = (cx - dwm_rect.left).max(0) as u32;
    let top = (cy - dwm_rect.top).max(0) as u32;
    let width = cw.min(tex_w.saturating_sub(left));
    let height = ch.min(tex_h.saturating_sub(top));
    if width < 16 || height < 16 {
        return CropRect {
            x: 0,
            y: 0,
            width: tex_w,
            height: tex_h,
        };
    }

    CropRect {
        x: left,
        y: top,
        width,
        height,
    }
}

/// Adjusts an outer window origin `(win_x, win_y)` so its visible frame
/// (excluding invisible DWM resize borders given by `insets = (left, top, right, bottom)`)
/// stays inside `bounds = (left, top, right, bottom)`.
pub fn clamp_window_pos_to_bounds(
    win_x: i32,
    win_y: i32,
    win_w: i32,
    win_h: i32,
    insets: (i32, i32, i32, i32),
    bounds: (i32, i32, i32, i32),
) -> (i32, i32, bool) {
    let (inset_l, inset_t, inset_r, inset_b) = insets;
    let (b_left, b_top, b_right, b_bottom) = bounds;
    let vis_left = win_x + inset_l;
    let vis_top = win_y + inset_t;
    let vis_w = (win_w - inset_l - inset_r).max(0);
    let vis_h = (win_h - inset_t - inset_b).max(0);

    let max_left = (b_right - vis_w).max(b_left);
    let max_top = (b_bottom - vis_h).max(b_top);
    let new_vis_left = vis_left.clamp(b_left, max_left);
    let new_vis_top = vis_top.clamp(b_top, max_top);

    let new_win_x = new_vis_left - inset_l;
    let new_win_y = new_vis_top - inset_t;
    let moved = new_win_x != win_x || new_win_y != win_y;
    (new_win_x, new_win_y, moved)
}

fn get_window_frame_insets(hwnd: HWND, win_rect: &RECT) -> (i32, i32, i32, i32) {
    let mut dwm_rect = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut dwm_rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if !ok {
        return (0, 0, 0, 0);
    }
    (
        (dwm_rect.left - win_rect.left).max(0),
        (dwm_rect.top - win_rect.top).max(0),
        (win_rect.right - dwm_rect.right).max(0),
        (win_rect.bottom - dwm_rect.bottom).max(0),
    )
}

fn get_monitor_bounds(hwnd: HWND, use_work_area: bool) -> Option<(i32, i32, i32, i32)> {
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmon.0.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool() {
        return None;
    }
    let r = if use_work_area {
        info.rcWork
    } else {
        info.rcMonitor
    };
    Some((r.left, r.top, r.right, r.bottom))
}

/// Shifts a non-maximized, non-minimized window back onto its nearest monitor if
/// any edge of its visible DWM frame extends outside the monitor bounds (which
/// causes `Windows.Graphics.Capture` to clip/blank the offscreen region and
/// blocks `SetCursorPos` from reaching those controls).
pub fn ensure_window_on_monitor(hwnd: HWND) {
    if !is_window_valid(hwnd)
        || unsafe { IsIconic(hwnd) }.as_bool()
        || unsafe { IsZoomed(hwnd) }.as_bool()
    {
        return;
    }
    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return;
    }
    let Some(bounds) = get_monitor_bounds(hwnd, false) else {
        return;
    };
    let insets = get_window_frame_insets(hwnd, &win_rect);
    let win_w = win_rect.right - win_rect.left;
    let win_h = win_rect.bottom - win_rect.top;
    let (new_x, new_y, moved) =
        clamp_window_pos_to_bounds(win_rect.left, win_rect.top, win_w, win_h, insets, bounds);
    if moved {
        info!(
            hwnd = format_args!("0x{:x}", hwnd_to_u64(hwnd)),
            old_x = win_rect.left,
            old_y = win_rect.top,
            new_x,
            new_y,
            ?bounds,
            "shifting partially offscreen window back inside monitor bounds"
        );
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                new_x,
                new_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            )
        };
    }
}

pub fn resize_client_area(hwnd: HWND, target_w: u32, target_h: u32) -> Result<()> {
    if !is_window_valid(hwnd) {
        bail!("cannot resize closed window");
    }
    ensure_restored(hwnd);
    ensure_not_maximized(hwnd);
    let clamped_w = target_w.max(64) as i32;
    let clamped_h = target_h.max(64) as i32;

    let mut win_rect = RECT::default();
    let mut client_rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut win_rect) }.context("GetWindowRect")?;
    unsafe { GetClientRect(hwnd, &mut client_rect) }.context("GetClientRect")?;

    let nc_w = (win_rect.right - win_rect.left) - (client_rect.right - client_rect.left);
    let nc_h = (win_rect.bottom - win_rect.top) - (client_rect.bottom - client_rect.top);
    let new_win_w = clamped_w + nc_w.max(0);
    let new_win_h = clamped_h + nc_h.max(0);

    let (pos_x, pos_y, flags) = if !unsafe { IsZoomed(hwnd) }.as_bool()
        && let Some(work_bounds) = get_monitor_bounds(hwnd, true)
    {
        let insets = get_window_frame_insets(hwnd, &win_rect);
        let (clamped_x, clamped_y, moved) = clamp_window_pos_to_bounds(
            win_rect.left,
            win_rect.top,
            new_win_w,
            new_win_h,
            insets,
            work_bounds,
        );
        if moved {
            debug!(
                hwnd = format_args!("0x{:x}", hwnd_to_u64(hwnd)),
                old_x = win_rect.left,
                old_y = win_rect.top,
                new_x = clamped_x,
                new_y = clamped_y,
                new_win_w,
                new_win_h,
                ?work_bounds,
                "clamping resized window position inside monitor work area"
            );
            (
                clamped_x,
                clamped_y,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            )
        } else {
            (
                0,
                0,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            )
        }
    } else {
        (
            0,
            0,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
    };

    unsafe {
        SetWindowPos(
            hwnd,
            None,
            pos_x,
            pos_y,
            new_win_w,
            new_win_h,
            flags,
        )
    }
    .context("SetWindowPos resize")?;
    Ok(())
}

pub fn close_window(hwnd: HWND) {
    let _ = close_window_checked(hwnd);
}

pub fn close_window_checked(hwnd: HWND) -> Result<()> {
    if !is_window_valid(hwnd) {
        return Ok(());
    }
    let pid = get_window_pid(hwnd);
    let title = get_window_title(hwnd);
    let label = if title.trim().is_empty() {
        format!("0x{:x}", hwnd_to_u64(hwnd))
    } else {
        title
    };
    let target_elevated = is_process_elevated(pid);
    let host_elevated = is_current_process_elevated();
    if target_elevated && !host_elevated {
        return Err(uipi_close_error(&label, pid, "close"));
    }
    if let Err(err) = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) } {
        if is_access_denied(&err) {
            return Err(uipi_close_error(&label, pid, "close"));
        }
        return Err(err).with_context(|| format!("PostMessageW(WM_CLOSE) failed for '{label}'"));
    }
    Ok(())
}

pub fn close_windows_gracefully(hwnds: &[HWND], label: &str, timeout: Duration) -> Result<CloseResult> {
    let mut posted = Vec::new();
    let mut first_err: Option<anyhow::Error> = None;

    for &hwnd in hwnds {
        if !is_window_valid(hwnd) {
            continue;
        }
        match close_window_checked(hwnd) {
            Ok(()) => posted.push(hwnd),
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }

    if posted.is_empty() {
        if let Some(err) = first_err {
            return Err(err);
        }
        return Ok(CloseResult {
            closed_count: 0,
            forced: false,
            still_open: false,
            message: format!("'{label}' is not running"),
        });
    }

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if posted.iter().all(|&h| !is_window_valid(h)) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    let closed_count = posted.iter().filter(|&&h| !is_window_valid(h)).count() as u32;
    let remaining = posted.len() as u32 - closed_count;
    let still_open = remaining > 0;
    let message = if let Some(err) = first_err {
        format!("Closed {closed_count} window(s) of '{label}', but another failed: {err}")
    } else if !still_open {
        format!("Closed '{label}' ({closed_count} window(s))")
    } else {
        format!(
            "Sent close request to '{label}', but {remaining} window(s) remained open (unsaved prompt, tray-minimize, or hung app). Use Force Close to terminate it."
        )
    };
    Ok(CloseResult {
        closed_count,
        forced: false,
        still_open,
        message,
    })
}

pub fn force_terminate_pids(root_pids: &[u32], label: &str) -> Result<CloseResult> {
    let self_pid = std::process::id();
    let mut roots = Vec::new();
    let mut seen_roots = HashSet::new();
    for &pid in root_pids {
        if pid == 0 || !seen_roots.insert(pid) {
            continue;
        }
        if pid == self_pid {
            bail!("refusing to force-terminate window-control-host itself");
        }
        let exe = get_process_exe(pid);
        if is_protected_force_close_exe(&exe) {
            bail!(
                "refusing to force-terminate protected Windows process '{exe}' (PID {pid}); use graceful Close instead"
            );
        }
        roots.push(pid);
    }

    if roots.is_empty() {
        return Ok(CloseResult {
            closed_count: 0,
            forced: true,
            still_open: false,
            message: format!("'{label}' is not running"),
        });
    }

    let root_set: HashSet<u32> = roots.iter().copied().collect();
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    for &root in &roots {
        for pid in collect_process_tree_pids(root) {
            if pid == 0 || pid == self_pid || !seen.insert(pid) {
                continue;
            }
            let exe = get_process_exe(pid);
            if is_protected_force_close_exe(&exe) {
                continue;
            }
            targets.push((root_set.contains(&pid), pid));
        }
    }
    // Terminate descendants before root processes.
    targets.sort_by_key(|(is_root, pid)| (u8::from(*is_root), *pid));

    let host_elevated = is_current_process_elevated();
    let mut terminated = 0u32;
    let mut failed = 0u32;
    let mut first_err: Option<anyhow::Error> = None;

    for (_, pid) in targets {
        match unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) } {
            Ok(handle) => {
                let res = unsafe { TerminateProcess(handle, 1) };
                let _ = unsafe { CloseHandle(handle) };
                match res {
                    Ok(()) => terminated += 1,
                    Err(err) => {
                        failed += 1;
                        if first_err.is_none() {
                            first_err = Some(if is_access_denied(&err) && !host_elevated {
                                uipi_close_error(label, pid, "force-close")
                            } else {
                                anyhow!("TerminateProcess failed for '{label}' (PID {pid}): {err}")
                            });
                        }
                    }
                }
            }
            Err(err) => {
                if is_access_denied(&err) {
                    failed += 1;
                    if first_err.is_none() {
                        first_err = Some(if !host_elevated {
                            uipi_close_error(label, pid, "force-close")
                        } else {
                            anyhow!(
                                "Access denied terminating '{label}' (PID {pid}); it may be a protected system process"
                            )
                        });
                    }
                }
                // ERROR_INVALID_PARAMETER or similar typically means the process already exited.
            }
        }
    }

    if terminated == 0 {
        if let Some(err) = first_err {
            return Err(err);
        }
        return Ok(CloseResult {
            closed_count: 0,
            forced: true,
            still_open: false,
            message: format!("'{label}' already exited"),
        });
    }

    let message = if failed > 0 {
        format!(
            "Force-closed {terminated} process(es) of '{label}', but {failed} could not be terminated: {}",
            first_err.map(|e| e.to_string()).unwrap_or_default()
        )
    } else {
        format!("Force-closed '{label}' ({terminated} process(es))")
    };
    Ok(CloseResult {
        closed_count: terminated,
        forced: true,
        still_open: failed > 0,
        message,
    })
}

pub fn get_window_metadata(hwnd: HWND, include_icon: bool) -> Result<WindowMetadata> {
    if !is_window_valid(hwnd) {
        bail!("window no longer exists");
    }
    let pid = get_window_pid(hwnd);
    let title = get_window_title(hwnd);
    let exe = get_process_exe(pid);
    let (_, _, client_width, client_height) = get_client_rect_screen(hwnd).unwrap_or((0, 0, 0, 0));
    let icon = if include_icon {
        extract_window_icon(hwnd, &exe)
    } else {
        None
    };

    Ok(WindowMetadata {
        hwnd: hwnd_to_u64(hwnd),
        pid,
        title,
        client_width,
        client_height,
        icon,
    })
}

pub fn extract_window_icon(hwnd: HWND, exe_path: &str) -> Option<WindowIcon> {
    let mut borrowed_hicon: Option<HICON> = None;

    for icon_type in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
        let mut result = 0usize;
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(icon_type as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                150,
                Some(&mut result),
            )
        };
        if sent.0 != 0 && result != 0 {
            borrowed_hicon = Some(HICON(result as *mut std::ffi::c_void));
            break;
        }
    }

    if borrowed_hicon.is_none() {
        for idx in [GCLP_HICON, GCLP_HICONSM] {
            let ptr = unsafe { GetClassLongPtrW(hwnd, idx) };
            if ptr != 0 {
                borrowed_hicon = Some(HICON(ptr as *mut std::ffi::c_void));
                break;
            }
        }
    }

    if let Some(hicon) = borrowed_hicon
        && let Some(icon) = hicon_to_rgba(hicon)
    {
        return Some(icon);
    }

    extract_exe_icon(exe_path)
}

pub fn extract_exe_icon(exe_path: &str) -> Option<WindowIcon> {
    if exe_path.is_empty() {
        return None;
    }
    let wide: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut large = HICON::default();
    let count = unsafe {
        ExtractIconExW(
            windows::core::PCWSTR(wide.as_ptr()),
            0,
            Some(&mut large),
            None,
            1,
        )
    };
    if count > 0 && !large.0.is_null() {
        let icon = hicon_to_rgba(large);
        let _ = unsafe { DestroyIcon(large) };
        return icon;
    }
    None
}

pub fn extract_app_icon(exe_path: &str) -> Option<WindowIcon> {
    if let Some(hwnd) = best_window(exe_windows(exe_path))
        && let Some(icon) = extract_window_icon(hwnd, exe_path)
    {
        return Some(icon);
    }
    extract_exe_icon(exe_path)
}

fn hicon_to_rgba(hicon: HICON) -> Option<WindowIcon> {
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(hicon, &mut info) }.ok()?;
    let result = read_icon_bitmaps(&info);
    if !info.hbmColor.0.is_null() {
        let _ = unsafe { DeleteObject(HGDIOBJ(info.hbmColor.0)) };
    }
    if !info.hbmMask.0.is_null() {
        let _ = unsafe { DeleteObject(HGDIOBJ(info.hbmMask.0)) };
    }
    result
}

fn read_icon_bitmaps(info: &ICONINFO) -> Option<WindowIcon> {
    if info.hbmColor.0.is_null() {
        return None;
    }

    let mut bmp = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(info.hbmColor.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut bmp as *mut BITMAP).cast()),
        )
    };
    if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        return None;
    }
    let w = bmp.bmWidth as u32;
    let h = bmp.bmHeight as u32;

    let hdc = unsafe { GetDC(None) };
    if hdc.0.is_null() {
        return None;
    }

    let color_bytes = read_bitmap_bgra(hdc, info.hbmColor, w, h);
    let mask_bytes = if !info.hbmMask.0.is_null() {
        read_bitmap_bgra(hdc, info.hbmMask, w, h)
    } else {
        None
    };
    unsafe { ReleaseDC(None, hdc) };

    let mut bgra = color_bytes?;
    let all_zero_alpha = bgra.chunks_exact(4).all(|px| px[3] == 0);
    if all_zero_alpha {
        if let Some(mask) = mask_bytes {
            for (px, m) in bgra.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                // Mask pixels are white (255) where transparent and black (0) where opaque.
                px[3] = if m[0] > 127 { 0 } else { 255 };
            }
        } else {
            for px in bgra.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
    }

    let mut rgba = vec![0u8; bgra.len()];
    for (src, dst) in bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = src[3];
    }

    if w > 64 || h > 64 {
        let target_w = 48u32;
        let target_h = 48u32;
        let mut scaled = vec![0u8; (target_w * target_h * 4) as usize];
        for dy in 0..target_h {
            let sy = dy * h / target_h;
            for dx in 0..target_w {
                let sx = dx * w / target_w;
                let si = ((sy * w + sx) * 4) as usize;
                let di = ((dy * target_w + dx) * 4) as usize;
                scaled[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
            }
        }
        return Some(WindowIcon {
            width: target_w,
            height: target_h,
            rgba: scaled,
        });
    }

    Some(WindowIcon {
        width: w,
        height: h,
        rgba,
    })
}

fn read_bitmap_bgra(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    hbm: HBITMAP,
    w: u32,
    h: u32,
) -> Option<Vec<u8>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
    let lines = unsafe {
        GetDIBits(
            hdc,
            hbm,
            0,
            h,
            Some(pixels.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 { None } else { Some(pixels) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_health_helpers_handle_null_hwnd() {
        let null = HWND::default();
        assert_eq!(get_window_cloaked(null), 0);
        assert!(!is_window_responsive(null, 50));
        assert!(!is_window_owned_by_root(null, null));
    }

    #[test]
    fn clamp_window_pos_keeps_visible_frame_on_monitor() {
        // Exact GoodSync case on 5120x1440 monitor with 48px taskbar.
        assert_eq!(
            clamp_window_pos_to_bounds(3296, 16, 1936, 1150, (7, 0, 7, 7), (0, 0, 5120, 1392)),
            (3191, 16, true)
        );
        // Window already inside bounds does not move.
        assert_eq!(
            clamp_window_pos_to_bounds(100, 50, 1280, 720, (7, 0, 7, 7), (0, 0, 5120, 1392)),
            (100, 50, false)
        );
        // Overflow past left/top/bottom clamps cleanly accounting for invisible borders.
        assert_eq!(
            clamp_window_pos_to_bounds(-50, -20, 814, 1407, (7, 0, 7, 7), (0, 0, 5120, 1392)),
            (-7, 0, true)
        );
        assert_eq!(
            clamp_window_pos_to_bounds(100, 600, 814, 907, (7, 0, 7, 7), (0, 0, 5120, 1392)),
            (100, 492, true)
        );
        // Window larger than work area anchors visible top-left to bounds origin.
        assert_eq!(
            clamp_window_pos_to_bounds(200, 100, 2000, 1500, (7, 0, 7, 7), (0, 0, 1920, 1040)),
            (-7, 0, true)
        );
    }

    #[test]
    fn protected_force_close_exe_matches_shell_and_system_processes() {
        assert!(is_protected_force_close_exe(r"C:\Windows\explorer.exe"));
        assert!(is_protected_force_close_exe(r"C:\Windows\System32\dwm.exe"));
        assert!(is_protected_force_close_exe("EXPLORER.EXE"));
        assert!(!is_protected_force_close_exe(r"C:\Windows\System32\Taskmgr.exe"));
        assert!(!is_protected_force_close_exe(r"C:\Program Files\CrystalDiskInfo\DiskInfo64.exe"));
    }

    #[test]
    fn process_elevation_helpers_match_current_process() {
        let cur = is_current_process_elevated();
        assert_eq!(is_process_elevated(std::process::id()), cur);
        assert!(!is_process_elevated(0));
    }

    #[test]
    fn expand_process_tree_includes_descendants_and_handles_cycles() {
        let edges = [
            (100, 1),    // root -> shell
            (200, 100),  // msedgewebview2 manager
            (201, 200),  // renderer
            (202, 200),  // gpu/utility
            (203, 100),  // another child
            (100, 201),  // cycle back to root
            (300, 301),  // unrelated cycle
            (301, 300),
            (400, 0),    // parent 0 ignored
            (0, 100),    // pid 0 ignored
            (500, 500),  // self-cycle ignored
        ];
        let tree = expand_process_tree(100, &edges);
        assert_eq!(tree, HashSet::from([100, 200, 201, 202, 203]));
        assert!(expand_process_tree(0, &edges).is_empty());
    }
}
