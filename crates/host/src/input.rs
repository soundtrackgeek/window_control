use crate::window_mgr::{
    get_client_rect_screen, get_process_exe, get_root_owner, get_window_pid, get_window_rect_screen,
    get_window_title, hwnd_from_u64, is_current_process_elevated, is_process_elevated,
    is_sibling_main_window,
    is_window_valid,
};
use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};
use tracing::warn;
use window_control_protocol::{InputEvent, MouseButton};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClipCursor, GetForegroundWindow, GetSystemMetrics, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE,
    SWP_ASYNCWINDOWPOS, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetCursorPos, SetForegroundWindow,
    SetWindowPos, ShowWindowAsync,
};

const XBUTTON1_DATA: u32 = 1;
const XBUTTON2_DATA: u32 = 2;

/// Maps normalized `[0.0, 1.0]` client-area coordinates into physical virtual-desktop screen pixels.
pub fn client_norm_to_screen(
    nx: f32,
    ny: f32,
    cx: i32,
    cy: i32,
    cw: u32,
    ch: u32,
) -> (i32, i32) {
    let max_x = cw.saturating_sub(1) as f64;
    let max_y = ch.saturating_sub(1) as f64;
    let sx = cx + ((nx.clamp(0.0, 1.0) as f64) * max_x).round() as i32;
    let sy = cy + ((ny.clamp(0.0, 1.0) as f64) * max_y).round() as i32;
    (sx, sy)
}

/// Maps physical virtual-desktop pixel coordinates to Win32 `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`
/// normalized `[0, 65535]` coordinates.
pub fn screen_to_abs_virtual(sx: i32, sy: i32, vx: i32, vy: i32, vw: i32, vh: i32) -> (i32, i32) {
    let norm = |coord: i32, origin: i32, span: i32| -> i32 {
        if span <= 1 {
            return 0;
        }
        let frac = (f64::from(coord - origin) / f64::from(span - 1)).clamp(0.0, 1.0);
        (frac * 65535.0).round() as i32
    };
    (norm(sx, vx, vw), norm(sy, vy, vh))
}

pub struct InputInjector {
    pressed_scancodes: HashSet<u32>,
    last_cursor_warn: Option<Instant>,
    suppressed_cursor_warns: u64,
    last_send_warn: Option<Instant>,
    suppressed_send_warns: u64,
}

impl Default for InputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl InputInjector {
    pub fn new() -> Self {
        Self {
            pressed_scancodes: HashSet::new(),
            last_cursor_warn: None,
            suppressed_cursor_warns: 0,
            last_send_warn: None,
            suppressed_send_warns: 0,
        }
    }

    pub fn apply_event(
        &mut self,
        hwnd_raw: u64,
        event: InputEvent,
        window_mode: bool,
        allow_focus: bool,
    ) {
        self.apply_event_with_pids(hwnd_raw, event, window_mode, allow_focus, None);
    }

    pub fn apply_event_with_pids(
        &mut self,
        hwnd_raw: u64,
        event: InputEvent,
        window_mode: bool,
        allow_focus: bool,
        app_pids: Option<&HashSet<u32>>,
    ) {
        let hwnd = hwnd_from_u64(hwnd_raw);
        if !is_window_valid(hwnd) {
            return;
        }

        match event {
            InputEvent::MouseMove { nx, ny } => {
                let _ = self.move_cursor_to_target(hwnd, nx, ny, window_mode);
            }
            InputEvent::MouseButton {
                button,
                pressed,
                nx,
                ny,
            } => {
                if allow_focus && pressed && focus_window_with_app_pids(hwnd, app_pids) {
                    // Brief settle so WebView2/Chromium activates and async Z-order settles before button-down.
                    thread::sleep(Duration::from_millis(15));
                }
                if self.move_cursor_to_target(hwnd, nx, ny, window_mode) {
                    let (flags, data) = match (button, pressed) {
                        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                        (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1_DATA),
                        (MouseButton::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1_DATA),
                        (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2_DATA),
                        (MouseButton::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2_DATA),
                    };
                    self.send_mouse(data, flags);
                }
            }
            InputEvent::MouseWheel {
                delta_x,
                delta_y,
                nx,
                ny,
            } => {
                if self.move_cursor_to_target(hwnd, nx, ny, window_mode) {
                    if delta_y != 0 {
                        self.send_mouse(delta_y as u32, MOUSEEVENTF_WHEEL);
                    }
                    if delta_x != 0 {
                        self.send_mouse(delta_x as u32, MOUSEEVENTF_HWHEEL);
                    }
                }
            }
            InputEvent::Key { scancode, pressed } => {
                if pressed {
                    if allow_focus {
                        let _ = focus_window_with_app_pids(hwnd, app_pids);
                    }
                    self.pressed_scancodes.insert(scancode);
                } else {
                    self.pressed_scancodes.remove(&scancode);
                }
                self.send_scancode(scancode, pressed);
            }
            InputEvent::FocusChanged { focused } => {
                if focused {
                    if allow_focus {
                        let _ = focus_window_with_app_pids(hwnd, app_pids);
                    }
                } else {
                    self.release_all_keys();
                }
            }
            InputEvent::ReleaseAllKeys => {
                self.release_all_keys();
            }
        }
    }

    pub fn release_all_keys(&mut self) {
        let codes: Vec<u32> = self.pressed_scancodes.drain().collect();
        for scancode in codes {
            self.send_scancode(scancode, false);
        }
    }

    fn move_cursor_to_target(&mut self, hwnd: HWND, nx: f32, ny: f32, window_mode: bool) -> bool {
        let rect = if window_mode {
            get_window_rect_screen(hwnd)
        } else {
            get_client_rect_screen(hwnd)
        };
        let Some((cx, cy, cw, ch)) = rect else {
            return false;
        };
        if cw == 0 || ch == 0 {
            return false;
        }
        let (sx, sy) = client_norm_to_screen(nx, ny, cx, cy, cw, ch);
        // Inject a real mouse move first: `SetCursorPos` only repositions the pointer, so apps that
        // hide it while typing (e.g. Windows Terminal) never see the movement and keep it hidden.
        // The order matters: moving to where the pointer already is produces no movement at all.
        let injected = self.send_mouse_move_abs(sx, sy);
        // Then pin the exact pixel. Its failure is also the only sign of a UIPI block, because
        // `SendInput` reports success even when the event is dropped.
        if let Err(err) = unsafe { SetCursorPos(sx, sy) } {
            if let Some(suppressed) =
                take_rate_limited_warn(&mut self.last_cursor_warn, &mut self.suppressed_cursor_warns)
            {
                let desktop_status = crate::screensaver::diagnose_input_desktop()
                    .unwrap_or_else(|| "Default (active)".into());
                let fg_and_clip = describe_foreground_and_clip();
                warn!(
                    ?err,
                    sx,
                    sy,
                    suppressed,
                    injected,
                    %desktop_status,
                    %fg_and_clip,
                    "SetCursorPos failed; relying on SendInput absolute move"
                );
            }
            return injected;
        }
        true
    }

    fn send_mouse_move_abs(&self, sx: i32, sy: i32) -> bool {
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
        if vw <= 0 || vh <= 0 {
            return false;
        }
        let (dx, dy) = screen_to_abs_virtual(sx, sy, vx, vy, vw, vh);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) > 0 }
    }

    fn send_mouse(&mut self, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        if sent == 0
            && let Some(suppressed) =
                take_rate_limited_warn(&mut self.last_send_warn, &mut self.suppressed_send_warns)
        {
            warn!(
                err = %std::io::Error::last_os_error(),
                ?flags,
                suppressed,
                "SendInput mouse returned 0 (blocked by UIPI/session/desktop)"
            );
        }
    }

    fn send_scancode(&mut self, scancode: u32, pressed: bool) {
        if scancode == 0 {
            return;
        }
        let mut flags: KEYBD_EVENT_FLAGS = KEYEVENTF_SCANCODE;
        if (scancode & 0xE000) == 0xE000 || scancode > 0xFF {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: (scancode & 0xFF) as u16,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        if sent == 0
            && let Some(suppressed) =
                take_rate_limited_warn(&mut self.last_send_warn, &mut self.suppressed_send_warns)
        {
            warn!(
                err = %std::io::Error::last_os_error(),
                scancode,
                pressed,
                suppressed,
                "SendInput keyboard returned 0 (blocked by UIPI/session/desktop)"
            );
        }
    }
}

fn describe_foreground_and_clip() -> String {
    let fg = unsafe { GetForegroundWindow() };
    let host_elev = is_current_process_elevated();
    let fg_desc = if fg.0.is_null() {
        "none".to_string()
    } else {
        let pid = get_window_pid(fg);
        let title = get_window_title(fg);
        let exe = get_process_exe(pid);
        let fg_elev = is_process_elevated(pid);
        format!(
            "hwnd=0x{:x} pid={pid} elevated={fg_elev} title='{title}' exe='{exe}'",
            fg.0 as usize
        )
    };
    let mut clip = RECT::default();
    let clip_desc = if unsafe { GetClipCursor(&mut clip) }.is_ok() {
        format!("({},{})..({},{})", clip.left, clip.top, clip.right, clip.bottom)
    } else {
        "<unavailable>".to_string()
    };
    format!("host_elevated={host_elev} fg=[{fg_desc}] clip={clip_desc}")
}

fn take_rate_limited_warn(last: &mut Option<Instant>, suppressed: &mut u64) -> Option<u64> {
    let now = Instant::now();
    if last.is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(5)) {
        *last = Some(now);
        Some(std::mem::take(suppressed))
    } else {
        *suppressed += 1;
        None
    }
}

impl Drop for InputInjector {
    fn drop(&mut self) {
        self.release_all_keys();
    }
}

/// Restores and brings `hwnd` to the foreground on the active desktop, returning `true` if focus changed.
pub fn focus_window(hwnd: HWND) -> bool {
    focus_window_with_app_pids(hwnd, None)
}

/// Like [`focus_window`], but avoids stealing foreground focus away from an already-focused
/// window in the same application process tree (such as an open WebView2 `<select>` dropdown).
/// Separate main windows of that process, such as another browser window, do not count.
pub fn focus_window_with_app_pids(hwnd: HWND, app_pids: Option<&HashSet<u32>>) -> bool {
    if !is_window_valid(hwnd) {
        return false;
    }
    if unsafe { IsIconic(hwnd) }.as_bool() {
        let _ = unsafe { ShowWindowAsync(hwnd, SW_RESTORE) };
    }
    let fg = unsafe { GetForegroundWindow() };
    if fg == hwnd {
        return false;
    }
    if !fg.0.is_null()
        && let Some(pids) = app_pids
        && pids.contains(&get_window_pid(fg))
        && !is_sibling_main_window(get_root_owner(fg), hwnd)
    {
        return false;
    }

    // Lift above covering windows asynchronously without staying pinned on top,
    // avoiding AttachThreadInput / synchronous SetWindowPos deadlocks on non-UI threads.
    let async_flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS;
    let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, async_flags) };
    let _ = unsafe { SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, async_flags) };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_norm_to_screen_handles_positive_and_negative_monitors() {
        // Primary monitor: client rect at (100, 50), size 1440x900
        assert_eq!(client_norm_to_screen(0.0, 0.0, 100, 50, 1440, 900), (100, 50));
        assert_eq!(
            client_norm_to_screen(1.0, 1.0, 100, 50, 1440, 900),
            (1539, 949)
        );
        assert_eq!(
            client_norm_to_screen(0.5, 0.5, 100, 50, 1440, 900),
            (820, 500)
        );

        // Secondary monitor to the left: client rect at (-1820, -200), size 1200x800
        assert_eq!(
            client_norm_to_screen(0.0, 0.0, -1820, -200, 1200, 800),
            (-1820, -200)
        );
        assert_eq!(
            client_norm_to_screen(1.0, 1.0, -1820, -200, 1200, 800),
            (-621, 599)
        );
        // Out-of-range values clamp safely to bounds
        assert_eq!(
            client_norm_to_screen(-0.5, 1.5, -1820, -200, 1200, 800),
            (-1820, 599)
        );
    }

    #[test]
    fn screen_to_abs_virtual_maps_edges_and_negative_origin() {
        assert_eq!(screen_to_abs_virtual(0, 0, 0, 0, 1920, 1080), (0, 0));
        assert_eq!(
            screen_to_abs_virtual(1919, 1079, 0, 0, 1920, 1080),
            (65535, 65535)
        );
        assert_eq!(
            screen_to_abs_virtual(-1920, -1080, -1920, -1080, 3840, 2160),
            (0, 0)
        );
        assert_eq!(
            screen_to_abs_virtual(1919, 1079, -1920, -1080, 3840, 2160),
            (65535, 65535)
        );
    }
}
