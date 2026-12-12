use crate::window_mgr::{get_window_pid, get_window_rect_screen, hwnd_from_u64};
use std::collections::HashSet;
use tracing::debug;
use window_control_protocol::CursorShape;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetForegroundWindow, HCURSOR, IDC_APPSTARTING,
    IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW,
    IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, LoadCursorW,
};
use windows::core::PCWSTR;

pub struct CursorTracker {
    shapes: Vec<(HCURSOR, CursorShape)>,
    last_shape: Option<CursorShape>,
}

impl Default for CursorTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorTracker {
    pub fn new() -> Self {
        let specs: &[(PCWSTR, CursorShape)] = &[
            (IDC_ARROW, CursorShape::Default),
            (IDC_IBEAM, CursorShape::Text),
            (IDC_HAND, CursorShape::Pointer),
            (IDC_CROSS, CursorShape::Crosshair),
            (IDC_WAIT, CursorShape::Wait),
            (IDC_APPSTARTING, CursorShape::Progress),
            (IDC_NO, CursorShape::NotAllowed),
            (IDC_SIZEALL, CursorShape::Move),
            (IDC_SIZEWE, CursorShape::EwResize),
            (IDC_SIZENS, CursorShape::NsResize),
            (IDC_SIZENWSE, CursorShape::NwseResize),
            (IDC_SIZENESW, CursorShape::NeswResize),
            (IDC_HELP, CursorShape::Help),
        ];

        let mut shapes = Vec::with_capacity(specs.len());
        for &(idc, shape) in specs {
            if let Ok(hcur) = unsafe { LoadCursorW(None, idc) }
                && !hcur.0.is_null()
            {
                shapes.push((hcur, shape));
            }
        }
        debug!(loaded = shapes.len(), "loaded standard Windows cursor handles");
        Self {
            shapes,
            last_shape: None,
        }
    }

    pub fn current_shape_with_pos(&self) -> Option<(CursorShape, i32, i32)> {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetCursorInfo(&mut ci) }.ok()?;
        let shape = if (ci.flags.0 & CURSOR_SHOWING.0) == 0 {
            CursorShape::Hidden
        } else {
            self.shapes
                .iter()
                .find(|&&(handle, _)| handle == ci.hCursor)
                .map(|&(_, s)| s)
                .unwrap_or(CursorShape::Default)
        };
        Some((shape, ci.ptScreenPos.x, ci.ptScreenPos.y))
    }

    pub fn poll_shape(&mut self) -> Option<CursorShape> {
        self.poll_if_targeting(None, None)
    }

    /// Polls cursor shape and returns `Some(shape)` when it changed while active for `target_pids`.
    /// When `target_pids` is `None`, always checks changes (used in tests).
    pub fn poll_if_targeting(
        &mut self,
        target_pids: Option<&HashSet<u32>>,
        tracked_hwnds: Option<&[u64]>,
    ) -> Option<CursorShape> {
        let (shape, px, py) = self.current_shape_with_pos()?;
        if let Some(pids) = target_pids {
            let fg = unsafe { GetForegroundWindow() };
            let fg_matches = !fg.0.is_null() && pids.contains(&get_window_pid(fg));
            let over_tracked = fg_matches
                || tracked_hwnds.is_some_and(|hwnds| {
                    hwnds.iter().any(|&raw| {
                        get_window_rect_screen(hwnd_from_u64(raw)).is_some_and(|(x, y, w, h)| {
                            px >= x && px < x + w as i32 && py >= y && py < y + h as i32
                        })
                    })
                });
            if !over_tracked {
                return None;
            }
        }
        if self.last_shape != Some(shape) {
            self.last_shape = Some(shape);
            Some(shape)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_tracker_loads_and_polls_without_panic() {
        let mut tracker = CursorTracker::new();
        assert!(!tracker.shapes.is_empty());
        let first = tracker.poll_shape();
        let second = tracker.poll_shape();
        // Second immediate poll should suppress duplicate if first succeeded and cursor stayed still.
        if first.is_some() {
            let _ = second;
        }
    }
}
