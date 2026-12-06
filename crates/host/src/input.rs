use crate::window_mgr::{get_client_rect_screen, hwnd_from_u64, is_window_valid};
use std::collections::HashSet;
use window_control_protocol::{InputEvent, MouseButton};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SetForegroundWindow,
};

const XBUTTON1_DATA: u32 = 1;
const XBUTTON2_DATA: u32 = 2;

/// Maps physical virtual-desktop screen coordinates `(screen_x, screen_y)` into
/// Windows `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` coordinates `[0, 65535]`.
pub fn normalize_virtual_desktop(
    screen_x: i32,
    screen_y: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let w = vw.max(1) as f64;
    let h = vh.max(1) as f64;
    let ax = (((screen_x - vx) as f64 + 0.5) * 65536.0 / w)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let ay = (((screen_y - vy) as f64 + 0.5) * 65536.0 / h)
        .round()
        .clamp(0.0, 65535.0) as i32;
    (ax, ay)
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
                if let Some((ax, ay)) = normalized_client_to_virtual_desktop(hwnd, nx, ny) {
                    send_mouse(
                        ax,
                        ay,
                        0,
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    );
                }
            }
            InputEvent::MouseButton {
                button,
                pressed,
                nx,
                ny,
            } => {
                if pressed {
                    focus_window(hwnd);
                }
                if let Some((ax, ay)) = normalized_client_to_virtual_desktop(hwnd, nx, ny) {
                    let (mut flags, data) = match (button, pressed) {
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
                    flags |= MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
                    send_mouse(ax, ay, data, flags);
                }
            }
            InputEvent::MouseWheel {
                delta_x,
                delta_y,
                nx,
                ny,
            } => {
                if let Some((ax, ay)) = normalized_client_to_virtual_desktop(hwnd, nx, ny) {
                    if delta_y != 0 {
                        send_mouse(
                            ax,
                            ay,
                            delta_y as u32,
                            MOUSEEVENTF_WHEEL
                                | MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                        );
                    }
                    if delta_x != 0 {
                        send_mouse(
                            ax,
                            ay,
                            delta_x as u32,
                            MOUSEEVENTF_HWHEEL
                                | MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                        );
                    }
                }
            }
            InputEvent::Key { scancode, pressed } => {
                if pressed {
                    focus_window(hwnd);
                    self.pressed_scancodes.insert(scancode);
                } else {
                    self.pressed_scancodes.remove(&scancode);
                }
                send_scancode(scancode, pressed);
            }
            InputEvent::FocusChanged { focused } => {
                if focused {
                    focus_window(hwnd);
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

fn normalized_client_to_virtual_desktop(hwnd: HWND, nx: f32, ny: f32) -> Option<(i32, i32)> {
    let (cx, cy, cw, ch) = get_client_rect_screen(hwnd)?;
    if cw == 0 || ch == 0 {
        return None;
    }
    let nx = nx.clamp(0.0, 1.0) as f64;
    let ny = ny.clamp(0.0, 1.0) as f64;
    let screen_x = cx + (nx * ((cw - 1) as f64)).round() as i32;
    let screen_y = cy + (ny * ((ch - 1) as f64)).round() as i32;

    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    Some(normalize_virtual_desktop(screen_x, screen_y, vx, vy, vw, vh))
}

fn focus_window(hwnd: HWND) {
    let fg = unsafe { GetForegroundWindow() };
    if fg == hwnd {
        return;
    }
    let cur_tid = unsafe { GetCurrentThreadId() };
    let fg_tid = if !fg.0.is_null() {
        unsafe { GetWindowThreadProcessId(fg, None) }
    } else {
        0
    };
    let attached = fg_tid != 0 && fg_tid != cur_tid
        && unsafe { AttachThreadInput(cur_tid, fg_tid, true) }.as_bool();
    let _ = unsafe { SetForegroundWindow(hwnd) };
    let _ = unsafe { BringWindowToTop(hwnd) };
    if attached {
        let _ = unsafe { AttachThreadInput(cur_tid, fg_tid, false) };
    }
}

fn send_mouse(ax: i32, ay: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ax,
                dy: ay,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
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
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_desktop_normalization_handles_negative_offsets() {
        // Dual 1920x1080 monitors where secondary monitor sits to the left: x in [-1920, 1920)
        let (left_x, top_y) = normalize_virtual_desktop(-1920, 0, -1920, 0, 3840, 1080);
        assert!(left_x <= 20, "left edge should map near 0, got {left_x}");
        assert!(top_y <= 40, "top edge should map near 0, got {top_y}");

        let (mid_x, mid_y) = normalize_virtual_desktop(0, 540, -1920, 0, 3840, 1080);
        assert!((mid_x - 32776).abs() <= 20, "center seam got {mid_x}");
        assert!((mid_y - 32798).abs() <= 40, "vertical center got {mid_y}");

        let (right_x, bot_y) = normalize_virtual_desktop(1919, 1079, -1920, 0, 3840, 1080);
        assert!(right_x >= 65500, "right edge got {right_x}");
        assert!(bot_y >= 65450, "bottom edge got {bot_y}");
    }
}
