use crate::window_mgr::{get_client_rect_screen, hwnd_from_u64, is_window_valid};
use std::collections::HashSet;
use std::thread;
use std::time::Duration;
use tracing::warn;
use window_control_protocol::{InputEvent, MouseButton};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST,
    IsIconic, SW_RESTORE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetCursorPos,
    SetForegroundWindow, SetWindowPos, ShowWindow,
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

pub struct InputInjector {
    pressed_scancodes: HashSet<u32>,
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
        }
    }

    pub fn apply_event(&mut self, hwnd_raw: u64, event: InputEvent) {
        let hwnd = hwnd_from_u64(hwnd_raw);
        if !is_window_valid(hwnd) {
            return;
        }

        match event {
            InputEvent::MouseMove { nx, ny } => {
                let _ = move_cursor_to_client(hwnd, nx, ny);
            }
            InputEvent::MouseButton {
                button,
                pressed,
                nx,
                ny,
            } => {
                if pressed && focus_window(hwnd) {
                    // Brief settle so WebView2/Chromium activates before receiving button-down.
                    thread::sleep(Duration::from_millis(5));
                }
                if move_cursor_to_client(hwnd, nx, ny) {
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
                    send_mouse(data, flags);
                }
            }
            InputEvent::MouseWheel {
                delta_x,
                delta_y,
                nx,
                ny,
            } => {
                if move_cursor_to_client(hwnd, nx, ny) {
                    if delta_y != 0 {
                        send_mouse(delta_y as u32, MOUSEEVENTF_WHEEL);
                    }
                    if delta_x != 0 {
                        send_mouse(delta_x as u32, MOUSEEVENTF_HWHEEL);
                    }
                }
            }
            InputEvent::Key { scancode, pressed } => {
                if pressed {
                    let _ = focus_window(hwnd);
                    self.pressed_scancodes.insert(scancode);
                } else {
                    self.pressed_scancodes.remove(&scancode);
                }
                send_scancode(scancode, pressed);
            }
            InputEvent::FocusChanged { focused } => {
                if focused {
                    let _ = focus_window(hwnd);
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
            send_scancode(scancode, false);
        }
    }
}

impl Drop for InputInjector {
    fn drop(&mut self) {
        self.release_all_keys();
    }
}

fn move_cursor_to_client(hwnd: HWND, nx: f32, ny: f32) -> bool {
    let Some((cx, cy, cw, ch)) = get_client_rect_screen(hwnd) else {
        return false;
    };
    if cw == 0 || ch == 0 {
        return false;
    }
    let (sx, sy) = client_norm_to_screen(nx, ny, cx, cy, cw, ch);
    if let Err(err) = unsafe { SetCursorPos(sx, sy) } {
        warn!(?err, sx, sy, "SetCursorPos failed");
        return false;
    }
    true
}

/// Restores and brings `hwnd` to the foreground on the active desktop, returning `true` if focus changed.
pub fn focus_window(hwnd: HWND) -> bool {
    if !is_window_valid(hwnd) {
        return false;
    }
    if unsafe { IsIconic(hwnd) }.as_bool() {
        let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
    }
    let fg = unsafe { GetForegroundWindow() };
    if fg == hwnd {
        return false;
    }

    let cur_tid = unsafe { GetCurrentThreadId() };
    let fg_tid = if !fg.0.is_null() {
        unsafe { GetWindowThreadProcessId(fg, None) }
    } else {
        0
    };
    let target_tid = unsafe { GetWindowThreadProcessId(hwnd, None) };

    let attached_fg = fg_tid != 0
        && fg_tid != cur_tid
        && unsafe { AttachThreadInput(cur_tid, fg_tid, true) }.as_bool();
    let attached_target = target_tid != 0
        && target_tid != cur_tid
        && target_tid != fg_tid
        && unsafe { AttachThreadInput(cur_tid, target_tid, true) }.as_bool();

    // Lift above covering windows (e.g. terminals or browsers) without staying pinned on top.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        )
    };
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        )
    };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    let _ = unsafe { BringWindowToTop(hwnd) };

    if attached_target {
        let _ = unsafe { AttachThreadInput(cur_tid, target_tid, false) };
    }
    if attached_fg {
        let _ = unsafe { AttachThreadInput(cur_tid, fg_tid, false) };
    }
    true
}

fn send_mouse(mouse_data: u32, flags: MOUSE_EVENT_FLAGS) {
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
    if sent == 0 {
        warn!(
            err = %std::io::Error::last_os_error(),
            ?flags,
            "SendInput mouse returned 0 (blocked by UIPI/session/desktop)"
        );
    }
}

fn send_scancode(scancode: u32, pressed: bool) {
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
    if sent == 0 {
        warn!(
            err = %std::io::Error::last_os_error(),
            scancode,
            pressed,
            "SendInput keyboard returned 0 (blocked by UIPI/session/desktop)"
        );
    }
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
}
