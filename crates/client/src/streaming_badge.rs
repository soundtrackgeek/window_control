//! Taskbar overlay badge marking a viewer window as streamed from another computer.
//!
//! An overlay is used rather than drawing on the window icon because pinned / configured apps can
//! take their taskbar icon from a `.lnk` shortcut, which would hide anything drawn on the window icon.

use crate::tray::rgba_to_hicon;
use anyhow::{Context, Result, bail};
use std::sync::OnceLock;
use tracing::warn;
use window_control_protocol::WindowIcon;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::{
    DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, DestroyIcon, GetSystemMetrics, HICON, MSGFLT_ALLOW,
    RegisterWindowMessageW, SM_CXSMICON, WM_NCDESTROY,
};
use windows::core::{HSTRING, w};

const SUBCLASS_ID: usize = 0x5743_4247;

struct Badge {
    icon: HICON,
    description: HSTRING,
}

fn taskbar_button_created_msg() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) })
}

/// Shows the streaming badge on the window's taskbar button whenever the button is (re)created.
///
/// Must be called on the window's own thread, before the window is first shown.
pub fn attach_streaming_badge(hwnd_raw: isize, host_name: &str) -> Result<()> {
    let hwnd = HWND(hwnd_raw as *mut _);
    let msg = taskbar_button_created_msg();
    if msg == 0 {
        bail!("RegisterWindowMessageW(TaskbarButtonCreated) failed");
    }
    // Lets a non-elevated Explorer deliver the message when this client runs elevated.
    let _ = unsafe { ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None) };

    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64) as u32;
    let badge = Box::into_raw(Box::new(Badge {
        icon: rgba_to_hicon(&streaming_badge_icon(size))?,
        description: HSTRING::from(format!("Streaming from {host_name}")),
    }));
    let ok = unsafe { SetWindowSubclass(hwnd, Some(badge_proc), SUBCLASS_ID, badge as usize) };
    if !ok.as_bool() {
        let badge = unsafe { Box::from_raw(badge) };
        let _ = unsafe { DestroyIcon(badge.icon) };
        bail!("SetWindowSubclass failed");
    }
    Ok(())
}

unsafe extern "system" fn badge_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let badge = data as *mut Badge;
    if msg == taskbar_button_created_msg() {
        if let Err(err) = apply_overlay(hwnd, unsafe { &*badge }) {
            warn!(?err, "failed to set streaming taskbar badge");
        }
    } else if msg == WM_NCDESTROY {
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(badge_proc), SUBCLASS_ID) };
        let badge = unsafe { Box::from_raw(badge) };
        let _ = unsafe { DestroyIcon(badge.icon) };
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

fn apply_overlay(hwnd: HWND, badge: &Badge) -> Result<()> {
    // winit has already initialized COM (OleInitialize) on the window thread.
    let taskbar: ITaskbarList3 =
        unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) }
            .context("create TaskbarList")?;
    unsafe { taskbar.HrInit() }.context("ITaskbarList3::HrInit")?;
    unsafe { taskbar.SetOverlayIcon(hwnd, badge.icon, &badge.description) }
        .context("ITaskbarList3::SetOverlayIcon")
}

/// Blue disc with a white "broadcast" glyph (a dot with two arcs), antialiased at any size.
fn streaming_badge_icon(size: u32) -> WindowIcon {
    const SAMPLES: u32 = 4;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut disc, mut glyph) = (0u32, 0u32);
            for s in 0..SAMPLES * SAMPLES {
                // Normalized to a 16x16 design grid.
                let scale = 16.0 / size as f32;
                let px = (x as f32 + ((s % SAMPLES) as f32 + 0.5) / SAMPLES as f32) * scale;
                let py = (y as f32 + ((s / SAMPLES) as f32 + 0.5) / SAMPLES as f32) * scale;
                if (px - 8.0).hypot(py - 8.0) > 8.0 {
                    continue;
                }
                disc += 1;
                let (dx, dy) = (px - 4.6, 11.4 - py);
                let r = dx.hypot(dy);
                let in_arc = dx >= -0.4
                    && dy >= -0.4
                    && ((3.2..=4.8).contains(&r) || (6.3..=7.9).contains(&r));
                if r <= 1.5 || in_arc {
                    glyph += 1;
                }
            }
            let mix = |bg: u32| {
                (255 * glyph + bg * (disc - glyph)).checked_div(disc).unwrap_or(0) as u8
            };
            let alpha = (disc * 255 / (SAMPLES * SAMPLES)) as u8;
            rgba.extend_from_slice(&[mix(0), mix(103), mix(214), alpha]);
        }
    }
    WindowIcon {
        width: size,
        height: size,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_has_transparent_corners_and_white_glyph_on_blue() {
        for size in [16u32, 20, 24, 32] {
            let icon = streaming_badge_icon(size);
            assert_eq!(icon.rgba.len(), (size * size * 4) as usize);
            assert_eq!(icon.rgba[3], 0);
            let has = |c: [u8; 4]| icon.rgba.chunks_exact(4).any(|px| px == c);
            assert!(has([255, 255, 255, 255]), "white glyph at {size}px");
            assert!(has([0, 103, 214, 255]), "blue disc at {size}px");
        }
    }

    #[test]
    fn badge_converts_to_hicon() {
        let icon = rgba_to_hicon(&streaming_badge_icon(16)).expect("create badge icon");
        unsafe { DestroyIcon(icon) }.expect("destroy badge icon");
    }
}
