use crate::connection::{
    ActiveViewerSession, ClientCommand, ViewerEvent, get_or_create_frame_slot,
};
use crate::streaming_badge::attach_streaming_badge;
use anyhow::{Context, Result};
use softbuffer::{Context as SoftContext, Surface};
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use window_control_protocol::{
    CursorShape, InputEvent, MouseButton, PopupInfo, RoutedInput, WindowMetadata,
    default_app_icon,
};
use window_control_video::{DecodedFrame, blit_fitted_xrgb, fit_rect};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::platform::windows::WindowAttributesExtWindows;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorIcon, Icon, Window, WindowAttributes, WindowId, WindowLevel};

/// Shown before the first frame and around frames whose aspect ratio differs from the window.
const BACKGROUND_XRGB: u32 = 0x0011_141A;

pub fn run_viewer(
    event_loop: EventLoop<ViewerEvent>,
    session: ActiveViewerSession,
    close_remote_on_exit: bool,
) -> Result<()> {
    let mut app = ViewerApp::new(session, close_remote_on_exit);
    event_loop.run_app(&mut app).context("run winit event loop")
}

struct MirroredWindow {
    // Declare surface before _sb_context before window so Rust drops them in valid order.
    surface: Surface<Arc<Window>, Arc<Window>>,
    _sb_context: SoftContext<Arc<Window>>,
    window: Arc<Window>,
    remote_hwnd: u64,
    is_primary: bool,
    decorated: bool,
    frame_slot: Arc<Mutex<Option<DecodedFrame>>>,
    last_frame: Option<DecodedFrame>,
    cursor_norm: (f32, f32),
    last_move_sent: Instant,
    last_remote_size: (u32, u32),
    pending_resize: Option<(u32, u32, Instant)>,
}

impl MirroredWindow {
    /// Part of the local client area covered by the remote picture: `(x, y, width, height)`.
    fn content_rect(&self) -> (u32, u32, u32, u32) {
        let size = self.window.inner_size();
        match &self.last_frame {
            Some(frame) => fit_rect(frame.width, frame.height, size.width, size.height),
            None => (0, 0, size.width, size.height),
        }
    }

    fn update_cursor_norm(&mut self, pos: PhysicalPosition<f64>) -> (f32, f32) {
        self.cursor_norm = normalize_cursor((pos.x, pos.y), self.content_rect());
        self.cursor_norm
    }

    fn routed_hwnd(&self) -> Option<u64> {
        if self.is_primary {
            None
        } else {
            Some(self.remote_hwnd)
        }
    }

    fn render_frame(&mut self) {
        if let Ok(mut guard) = self.frame_slot.lock()
            && let Some(fresh) = guard.take()
        {
            self.last_frame = Some(fresh);
        }

        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let Some(nz_w) = NonZeroU32::new(size.width) else {
            return;
        };
        let Some(nz_h) = NonZeroU32::new(size.height) else {
            return;
        };

        if let Err(err) = self.surface.resize(nz_w, nz_h) {
            warn!(?err, "softbuffer resize failed");
            return;
        }
        let mut buffer = match self.surface.buffer_mut() {
            Ok(b) => b,
            Err(err) => {
                warn!(?err, "softbuffer buffer_mut failed");
                return;
            }
        };

        if let Some(frame) = &self.last_frame {
            blit_fitted_xrgb(
                &frame.xrgb,
                frame.width,
                frame.height,
                &mut buffer,
                size.width,
                size.height,
                BACKGROUND_XRGB,
            );
        } else {
            buffer.fill(BACKGROUND_XRGB);
        }

        if let Err(err) = buffer.present() {
            warn!(?err, "softbuffer present failed");
        }
    }
}

struct ViewerApp {
    session: ActiveViewerSession,
    close_remote_on_exit: bool,
    windows: HashMap<WindowId, MirroredWindow>,
    remote_to_local: HashMap<u64, WindowId>,
    primary_id: Option<WindowId>,
    current_cursor: CursorShape,
}

impl ViewerApp {
    fn new(session: ActiveViewerSession, close_remote_on_exit: bool) -> Self {
        Self {
            session,
            close_remote_on_exit,
            windows: HashMap::new(),
            remote_to_local: HashMap::new(),
            primary_id: None,
            current_cursor: CursorShape::Default,
        }
    }

    fn format_title(&self, remote_title: &str) -> String {
        format!("{remote_title} [{}]", self.session.host_name)
    }

    /// Icon of the remote window, or the Window Control icon when the host sent none (or a bad one).
    fn make_icon(meta: &WindowMetadata) -> Option<Icon> {
        meta.icon
            .clone()
            .and_then(|icon| Icon::from_rgba(icon.rgba, icon.width, icon.height).ok())
            .or_else(|| {
                let icon = default_app_icon();
                Icon::from_rgba(icon.rgba, icon.width, icon.height).ok()
            })
    }

    fn send_cmd(&self, cmd: ClientCommand) {
        let _ = self.session.cmd_tx.send(cmd);
    }

    fn apply_cursor(&self, win: &Window) {
        apply_cursor_to_window(win, self.current_cursor);
    }

    fn create_mirrored_window(
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
        remote_hwnd: u64,
        is_primary: bool,
        decorated: bool,
        frame_slot: Arc<Mutex<Option<DecodedFrame>>>,
        remote_size: (u32, u32),
    ) -> Result<MirroredWindow> {
        let win = Arc::new(event_loop.create_window(attrs)?);
        let ctx = SoftContext::new(Arc::clone(&win))
            .map_err(|e| anyhow::anyhow!("create softbuffer context: {e}"))?;
        let surface = Surface::new(&ctx, Arc::clone(&win))
            .map_err(|e| anyhow::anyhow!("create softbuffer surface: {e}"))?;

        Ok(MirroredWindow {
            surface,
            _sb_context: ctx,
            window: win,
            remote_hwnd,
            is_primary,
            decorated,
            frame_slot,
            last_frame: None,
            cursor_norm: (0.5, 0.5),
            last_move_sent: Instant::now() - Duration::from_secs(1),
            last_remote_size: remote_size,
            pending_resize: None,
        })
    }

    fn popup_geometry(
        &self,
        event_loop: &ActiveEventLoop,
        popup: &PopupInfo,
    ) -> (i32, i32, u32, u32) {
        let fallback_w = popup.width.max(24);
        let fallback_h = popup.height.max(16);
        let Some(primary_id) = self.primary_id else {
            return (100, 100, fallback_w, fallback_h);
        };
        let Some(primary) = self.windows.get(&primary_id) else {
            return (100, 100, fallback_w, fallback_h);
        };
        let base_origin = primary
            .window
            .inner_position()
            .or_else(|_| primary.window.outer_position())
            .map(|p| (p.x, p.y))
            .unwrap_or((100, 100));
        let (content_x, content_y, content_w, content_h) = primary.content_rect();
        let mon_bounds = primary
            .window
            .current_monitor()
            .or_else(|| event_loop.primary_monitor())
            .map(|mon| {
                let p = mon.position();
                let s = mon.size();
                (p.x, p.y, s.width, s.height)
            });

        compute_popup_geometry(
            popup,
            (
                base_origin.0 + content_x as i32,
                base_origin.1 + content_y as i32,
            ),
            (content_w, content_h),
            primary.last_remote_size,
            mon_bounds,
        )
    }

    fn open_or_replace_popup(&mut self, event_loop: &ActiveEventLoop, popup: PopupInfo) {
        if let Some(old_id) = self.remote_to_local.remove(&popup.hwnd) {
            self.windows.remove(&old_id);
        }

        let (px, py, w, h) = self.popup_geometry(event_loop, &popup);

        let mut attrs = WindowAttributes::default()
            .with_title(popup.title.clone())
            .with_inner_size(PhysicalSize::new(w, h))
            .with_position(PhysicalPosition::new(px, py))
            .with_resizable(popup.decorated)
            .with_decorations(popup.decorated)
            .with_skip_taskbar(popup.skip_taskbar);

        if !popup.decorated {
            attrs = attrs
                .with_active(false)
                .with_window_level(WindowLevel::AlwaysOnTop);
        }
        if let Some(pid) = self.primary_id
            && let Some(primary) = self.windows.get(&pid)
            && let Some(owner_hwnd) = native_hwnd(&primary.window)
        {
            attrs = attrs.with_owner_window(owner_hwnd);
        }

        let slot = get_or_create_frame_slot(&self.session.popup_frame_slots, popup.hwnd);
        match Self::create_mirrored_window(
            event_loop,
            attrs,
            popup.hwnd,
            false,
            popup.decorated,
            slot,
            (w, h),
        ) {
            Ok(mw) => {
                self.apply_cursor(&mw.window);
                let id = mw.window.id();
                self.remote_to_local.insert(popup.hwnd, id);
                self.windows.insert(id, mw);
            }
            Err(err) => {
                warn!(
                    hwnd = format_args!("0x{:x}", popup.hwnd),
                    ?err,
                    "failed to create local popup window"
                );
            }
        }
    }

    fn close_local_popup(&mut self, remote_hwnd: u64) {
        if let Some(id) = self.remote_to_local.remove(&remote_hwnd) {
            self.windows.remove(&id);
        }
        if let Ok(mut slots) = self.session.popup_frame_slots.lock() {
            slots.remove(&remote_hwnd);
        }
    }
}

impl ApplicationHandler<ViewerEvent> for ViewerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.primary_id.is_some() {
            return;
        }

        let mut target_w = self.session.metadata.client_width.max(320);
        let mut target_h = self.session.metadata.client_height.max(240);
        let remote_size = (target_w, target_h);
        if let Some(mon) = event_loop.primary_monitor() {
            let mon_size = mon.size();
            let max_w = ((mon_size.width as f64) * 0.92) as u32;
            let max_h = ((mon_size.height as f64) * 0.90) as u32;
            target_w = target_w.min(max_w.max(320));
            target_h = target_h.min(max_h.max(240));
        }

        let title = self.format_title(&self.session.metadata.title);
        let mut attrs = WindowAttributes::default()
            .with_title(title)
            .with_inner_size(PhysicalSize::new(target_w, target_h))
            .with_resizable(true)
            // Shown below, once the streaming badge is listening for its taskbar button.
            .with_visible(false);
        if let Some(icon) = Self::make_icon(&self.session.metadata) {
            // winit maps these to ICON_SMALL (title bar) and ICON_BIG (taskbar / Alt+Tab) separately.
            attrs = attrs
                .with_window_icon(Some(icon.clone()))
                .with_taskbar_icon(Some(icon));
        }

        let remote_hwnd = self.session.metadata.hwnd;
        let mw = match Self::create_mirrored_window(
            event_loop,
            attrs,
            remote_hwnd,
            true,
            true,
            Arc::clone(&self.session.latest_frame),
            remote_size,
        ) {
            Ok(w) => w,
            Err(err) => {
                warn!(?err, "failed to create primary viewer window");
                event_loop.exit();
                return;
            }
        };

        if let Some(hwnd) = native_hwnd(&mw.window)
            && let Err(err) = attach_streaming_badge(hwnd, &self.session.host_name)
        {
            warn!(?err, "failed to attach streaming taskbar badge");
        }
        mw.window.set_visible(true);

        self.apply_cursor(&mw.window);
        let id = mw.window.id();
        self.primary_id = Some(id);
        self.remote_to_local.insert(remote_hwnd, id);
        self.windows.insert(id, mw);

        if (target_w, target_h) != remote_size {
            self.send_cmd(ClientCommand::Resize {
                width: target_w,
                height: target_h,
            });
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: ViewerEvent) {
        match event {
            ViewerEvent::FrameReady { hwnd } => {
                if let Some(&id) = self.remote_to_local.get(&hwnd)
                    && let Some(mw) = self.windows.get(&id)
                {
                    mw.window.request_redraw();
                }
            }
            ViewerEvent::MetadataUpdated {
                title,
                client_width,
                client_height,
            } => {
                let formatted = self.format_title(&title);
                let mut refit = None;
                if let Some(pid) = self.primary_id
                    && let Some(mw) = self.windows.get_mut(&pid)
                {
                    mw.last_remote_size = (client_width, client_height);
                    mw.window.set_title(&formatted);
                    let local = mw.window.inner_size();
                    if mw.pending_resize.is_none()
                        && remote_outgrew_viewer(
                            (client_width, client_height),
                            (local.width, local.height),
                        )
                    {
                        refit = Some((local.width, local.height));
                    }
                }
                // The host only reports size changes, so an app that refuses to shrink is asked
                // once per change rather than in a loop.
                if let Some((width, height)) = refit {
                    info!(
                        client_width,
                        client_height,
                        width,
                        height,
                        "remote window outgrew the viewer; fitting it again"
                    );
                    self.send_cmd(ClientCommand::Resize { width, height });
                }
            }
            ViewerEvent::PopupOpened { popup } => {
                self.open_or_replace_popup(event_loop, popup);
            }
            ViewerEvent::PopupUpdated { popup } => {
                let (px, py, new_w, new_h) = self.popup_geometry(event_loop, &popup);
                if let Some(&id) = self.remote_to_local.get(&popup.hwnd)
                    && let Some(mw) = self.windows.get_mut(&id)
                {
                    if popup.decorated {
                        mw.window.set_title(&popup.title);
                    } else {
                        mw.window.set_outer_position(PhysicalPosition::new(px, py));
                    }
                    let new_size = (new_w, new_h);
                    if mw.last_remote_size != new_size {
                        mw.last_remote_size = new_size;
                        let _ = mw
                            .window
                            .request_inner_size(PhysicalSize::new(new_size.0, new_size.1));
                    }
                }
            }
            ViewerEvent::PopupClosed { hwnd } => {
                self.close_local_popup(hwnd);
            }
            ViewerEvent::CursorChanged { shape } => {
                self.current_cursor = shape;
                for mw in self.windows.values() {
                    apply_cursor_to_window(&mw.window, shape);
                }
            }
            ViewerEvent::Disconnected { reason } => {
                info!(%reason, "remote session disconnected");
                self.windows.clear();
                self.remote_to_local.clear();
                self.primary_id = None;
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::RedrawRequested => {
                if let Some(mw) = self.windows.get_mut(&window_id) {
                    mw.render_frame();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let msg = if let Some(mw) = self.windows.get_mut(&window_id) {
                    let (nx, ny) = mw.update_cursor_norm(position);
                    let now = Instant::now();
                    if now.saturating_duration_since(mw.last_move_sent) >= Duration::from_millis(8) {
                        mw.last_move_sent = now;
                        Some(RoutedInput {
                            hwnd: mw.routed_hwnd(),
                            event: InputEvent::MouseMove { nx, ny },
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(routed) = msg {
                    self.send_cmd(ClientCommand::Input(routed));
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let mapped = match button {
                    WinitMouseButton::Left => Some(MouseButton::Left),
                    WinitMouseButton::Right => Some(MouseButton::Right),
                    WinitMouseButton::Middle => Some(MouseButton::Middle),
                    WinitMouseButton::Back => Some(MouseButton::X1),
                    WinitMouseButton::Forward => Some(MouseButton::X2),
                    _ => None,
                };
                if let Some(btn) = mapped
                    && let Some(mw) = self.windows.get(&window_id)
                {
                    let (nx, ny) = mw.cursor_norm;
                    self.send_cmd(ClientCommand::Input(RoutedInput {
                        hwnd: mw.routed_hwnd(),
                        event: InputEvent::MouseButton {
                            button: btn,
                            pressed: state == ElementState::Pressed,
                            nx,
                            ny,
                        },
                    }));
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        ((x * 120.0).round() as i32, (y * 120.0).round() as i32)
                    }
                    MouseScrollDelta::PixelDelta(pos) => {
                        ((pos.x * 3.0).round() as i32, (pos.y * 3.0).round() as i32)
                    }
                };
                if (dx != 0 || dy != 0)
                    && let Some(mw) = self.windows.get(&window_id)
                {
                    let (nx, ny) = mw.cursor_norm;
                    self.send_cmd(ClientCommand::Input(RoutedInput {
                        hwnd: mw.routed_hwnd(),
                        event: InputEvent::MouseWheel {
                            delta_x: dx,
                            delta_y: dy,
                            nx,
                            ny,
                        },
                    }));
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let Some(scancode) = event.physical_key.to_scancode()
                    && let Some(mw) = self.windows.get(&window_id)
                {
                    self.send_cmd(ClientCommand::Input(RoutedInput {
                        hwnd: mw.routed_hwnd(),
                        event: InputEvent::Key {
                            scancode,
                            pressed: event.state == ElementState::Pressed,
                        },
                    }));
                }
            }
            WindowEvent::Focused(focused) => {
                if let Some(mw) = self.windows.get(&window_id) {
                    let target = mw.routed_hwnd();
                    if !focused {
                        self.send_cmd(ClientCommand::Input(RoutedInput {
                            hwnd: target,
                            event: InputEvent::ReleaseAllKeys,
                        }));
                    }
                    self.send_cmd(ClientCommand::Input(RoutedInput {
                        hwnd: target,
                        event: InputEvent::FocusChanged { focused },
                    }));
                }
            }
            WindowEvent::Resized(new_size) => {
                if let Some(mw) = self.windows.get_mut(&window_id) {
                    if new_size.width >= 64
                        && new_size.height >= 64
                        && (mw.is_primary || mw.decorated)
                        && (new_size.width, new_size.height) != mw.last_remote_size
                    {
                        mw.pending_resize = Some((
                            new_size.width,
                            new_size.height,
                            Instant::now() + Duration::from_millis(120),
                        ));
                    }
                    mw.window.request_redraw();
                }
            }
            WindowEvent::CloseRequested => {
                let info = self
                    .windows
                    .get(&window_id)
                    .map(|mw| (mw.is_primary, mw.remote_hwnd));
                match info {
                    Some((true, _)) => {
                        self.windows.clear();
                        self.remote_to_local.clear();
                        self.primary_id = None;
                        self.send_cmd(ClientCommand::Close {
                            close_remote_window: self.close_remote_on_exit,
                        });
                        event_loop.exit();
                    }
                    Some((false, remote_hwnd)) => {
                        self.close_local_popup(remote_hwnd);
                        self.send_cmd(ClientCommand::ClosePopup { hwnd: remote_hwnd });
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let mut cmds: Vec<ClientCommand> = Vec::new();
        let mut earliest: Option<Instant> = None;

        for mw in self.windows.values_mut() {
            if let Some((w, h, deadline)) = mw.pending_resize {
                if now >= deadline {
                    mw.pending_resize = None;
                    mw.last_remote_size = (w, h);
                    if mw.is_primary {
                        cmds.push(ClientCommand::Resize {
                            width: w,
                            height: h,
                        });
                    } else if mw.decorated {
                        cmds.push(ClientCommand::ResizePopup {
                            hwnd: mw.remote_hwnd,
                            width: w,
                            height: h,
                        });
                    }
                } else {
                    earliest = Some(match earliest {
                        Some(prev) => prev.min(deadline),
                        None => deadline,
                    });
                }
            }
        }

        for cmd in cmds {
            self.send_cmd(cmd);
        }

        match earliest {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

fn native_hwnd(win: &Window) -> Option<isize> {
    let handle = win.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

fn apply_cursor_to_window(win: &Window, shape: CursorShape) {
    match shape {
        CursorShape::Hidden => win.set_cursor_visible(false),
        visible => {
            win.set_cursor_visible(true);
            let icon = match visible {
                CursorShape::Default => CursorIcon::Default,
                CursorShape::Text => CursorIcon::Text,
                CursorShape::Pointer => CursorIcon::Pointer,
                CursorShape::Crosshair => CursorIcon::Crosshair,
                CursorShape::Wait => CursorIcon::Wait,
                CursorShape::Progress => CursorIcon::Progress,
                CursorShape::NotAllowed => CursorIcon::NotAllowed,
                CursorShape::Move => CursorIcon::Move,
                CursorShape::EwResize => CursorIcon::EwResize,
                CursorShape::NsResize => CursorIcon::NsResize,
                CursorShape::NwseResize => CursorIcon::NwseResize,
                CursorShape::NeswResize => CursorIcon::NeswResize,
                CursorShape::Help => CursorIcon::Help,
                CursorShape::Hidden => CursorIcon::Default,
            };
            win.set_cursor(icon);
        }
    }
}

/// Maps a local cursor position to 0..=1 coordinates within the displayed remote picture.
fn normalize_cursor(pos: (f64, f64), content: (u32, u32, u32, u32)) -> (f32, f32) {
    let (x, y, w, h) = content;
    let nx = (pos.0 - f64::from(x)) / f64::from(w.max(1));
    let ny = (pos.1 - f64::from(y)) / f64::from(h.max(1));
    (nx.clamp(0.0, 1.0) as f32, ny.clamp(0.0, 1.0) as f32)
}

/// Whether the remote window became larger than the viewer, e.g. because it was maximized on a
/// bigger host monitor. A minimized (or tiny) viewer never triggers this.
fn remote_outgrew_viewer(remote: (u32, u32), local: (u32, u32)) -> bool {
    local.0 >= 64 && local.1 >= 64 && (remote.0 > local.0 || remote.1 > local.1)
}

fn compute_popup_geometry(
    popup: &PopupInfo,
    primary_origin: (i32, i32),
    primary_local_size: (u32, u32),
    primary_remote_size: (u32, u32),
    monitor_bounds: Option<(i32, i32, u32, u32)>,
) -> (i32, i32, u32, u32) {
    let scale_x = if primary_remote_size.0 > 0 && primary_local_size.0 > 0 {
        f64::from(primary_local_size.0) / f64::from(primary_remote_size.0)
    } else {
        1.0
    };
    let scale_y = if primary_remote_size.1 > 0 && primary_local_size.1 > 0 {
        f64::from(primary_local_size.1) / f64::from(primary_remote_size.1)
    } else {
        1.0
    };

    let scaled_rel_x = (f64::from(popup.rel_x) * scale_x).round() as i32;
    let scaled_rel_y = (f64::from(popup.rel_y) * scale_y).round() as i32;

    let (w, h) = if popup.decorated {
        (popup.width.max(24), popup.height.max(16))
    } else {
        let sw = (f64::from(popup.width) * scale_x).round() as u32;
        let sh = (f64::from(popup.height) * scale_y).round() as u32;
        (sw.max(24), sh.max(16))
    };

    let mut px = primary_origin.0 + scaled_rel_x;
    let mut py = primary_origin.1 + scaled_rel_y;
    if let Some((mx, my, mw, mh)) = monitor_bounds {
        let max_x = (mx + mw as i32 - w as i32).max(mx);
        let max_y = (my + mh as i32 - h as i32).max(my);
        px = px.clamp(mx, max_x);
        py = py.clamp(my, max_y);
    }
    (px, py, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_cursor_accounts_for_letterbox_bars() {
        let content = (0, 243, 1920, 522);
        assert_eq!(normalize_cursor((960.0, 504.0), content), (0.5, 0.5));
        assert_eq!(normalize_cursor((0.0, 243.0), content), (0.0, 0.0));
        // Positions on the bars clamp to the nearest edge.
        assert_eq!(normalize_cursor((1920.0, 1000.0), content), (1.0, 1.0));
        assert_eq!(normalize_cursor((0.0, 10.0), content), (0.0, 0.0));
    }

    #[test]
    fn remote_outgrew_viewer_only_when_larger_than_visible_viewer() {
        assert!(remote_outgrew_viewer((5120, 1392), (1920, 1009)));
        assert!(remote_outgrew_viewer((1920, 1392), (1920, 1009)));
        assert!(!remote_outgrew_viewer((1920, 1009), (1920, 1009)));
        assert!(!remote_outgrew_viewer((800, 600), (1920, 1009)));
        assert!(!remote_outgrew_viewer((5120, 1392), (0, 0)));
    }

    #[test]
    fn compute_popup_geometry_scales_undecorated_dropdowns_and_clamps_to_monitor() {
        let dropdown = PopupInfo {
            hwnd: 0x1234,
            title: String::new(),
            rel_x: 400,
            rel_y: 200,
            width: 300,
            height: 200,
            decorated: false,
            skip_taskbar: true,
        };

        // 50% viewer scale shrinks undecorated popup position and size proportionally.
        let (x, y, w, h) = compute_popup_geometry(
            &dropdown,
            (100, 50),
            (960, 540),
            (1920, 1080),
            Some((0, 0, 1920, 1080)),
        );
        assert_eq!((x, y, w, h), (300, 150, 150, 100));

        // Near bottom-right monitor edge clamps cleanly inside monitor bounds.
        let (cx, cy, cw, ch) = compute_popup_geometry(
            &PopupInfo {
                rel_x: 1850,
                rel_y: 1000,
                ..dropdown.clone()
            },
            (0, 0),
            (1920, 1080),
            (1920, 1080),
            Some((0, 0, 1920, 1080)),
        );
        assert_eq!((cx, cy, cw, ch), (1620, 880, 300, 200));

        // Decorated dialogs scale their relative position but preserve native client size.
        let dialog = PopupInfo {
            decorated: true,
            ..dropdown
        };
        let (dx, dy, dw, dh) = compute_popup_geometry(
            &dialog,
            (100, 50),
            (960, 540),
            (1920, 1080),
            Some((0, 0, 1920, 1080)),
        );
        assert_eq!((dx, dy, dw, dh), (300, 150, 300, 200));
    }
}
