use crate::connection::{ActiveViewerSession, ClientCommand, ViewerEvent};
use anyhow::{Context, Result};
use softbuffer::{Context as SoftContext, Surface};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use window_control_protocol::{InputEvent, MouseButton, WindowMetadata};
use window_control_video::{DecodedFrame, blit_scaled_xrgb};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::{Icon, Window, WindowAttributes, WindowId};

pub fn run_viewer(
    event_loop: EventLoop<ViewerEvent>,
    session: ActiveViewerSession,
    close_remote_on_exit: bool,
) -> Result<()> {
    let mut app = ViewerApp::new(session, close_remote_on_exit);
    event_loop.run_app(&mut app).context("run winit event loop")
}

struct ViewerApp {
    session: ActiveViewerSession,
    close_remote_on_exit: bool,
    window: Option<Arc<Window>>,
    _sb_context: Option<SoftContext<Arc<Window>>>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    last_frame: Option<DecodedFrame>,
    cursor_norm: (f32, f32),
    last_move_sent: Instant,
    last_remote_size: (u32, u32),
    pending_resize: Option<(u32, u32, Instant)>,
}

impl ViewerApp {
    fn new(session: ActiveViewerSession, close_remote_on_exit: bool) -> Self {
        let initial_w = session.metadata.client_width.max(320);
        let initial_h = session.metadata.client_height.max(240);
        Self {
            session,
            close_remote_on_exit,
            window: None,
            _sb_context: None,
            surface: None,
            last_frame: None,
            cursor_norm: (0.5, 0.5),
            last_move_sent: Instant::now() - Duration::from_secs(1),
            last_remote_size: (initial_w, initial_h),
            pending_resize: None,
        }
    }

    fn format_title(&self, remote_title: &str) -> String {
        format!("{remote_title} [{}]", self.session.host_name)
    }

    fn make_icon(meta: &WindowMetadata) -> Option<Icon> {
        let icon = meta.icon.as_ref()?;
        Icon::from_rgba(icon.rgba.clone(), icon.width, icon.height).ok()
    }

    fn send_cmd(&self, cmd: ClientCommand) {
        let _ = self.session.cmd_tx.send(cmd);
    }

    fn update_cursor_norm(&mut self, pos: PhysicalPosition<f64>) -> (f32, f32) {
        let Some(win) = &self.window else {
            return self.cursor_norm;
        };
        let size = win.inner_size();
        let w = size.width.max(1) as f64;
        let h = size.height.max(1) as f64;
        let nx = (pos.x / w).clamp(0.0, 1.0) as f32;
        let ny = (pos.y / h).clamp(0.0, 1.0) as f32;
        self.cursor_norm = (nx, ny);
        (nx, ny)
    }

    fn render_frame(&mut self) {
        if let Ok(mut guard) = self.session.latest_frame.lock()
            && let Some(fresh) = guard.take()
        {
            self.last_frame = Some(fresh);
        }

        let (Some(win), Some(surface)) = (&self.window, &mut self.surface) else {
            return;
        };
        let size = win.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let Some(nz_w) = NonZeroU32::new(size.width) else {
            return;
        };
        let Some(nz_h) = NonZeroU32::new(size.height) else {
            return;
        };

        if let Err(err) = surface.resize(nz_w, nz_h) {
            warn!(?err, "softbuffer resize failed");
            return;
        }
        let mut buffer = match surface.buffer_mut() {
            Ok(b) => b,
            Err(err) => {
                warn!(?err, "softbuffer buffer_mut failed");
                return;
            }
        };

        if let Some(frame) = &self.last_frame {
            blit_scaled_xrgb(
                &frame.xrgb,
                frame.width,
                frame.height,
                &mut buffer,
                size.width,
                size.height,
            );
        } else {
            buffer.fill(0x0011_141A);
        }

        if let Err(err) = buffer.present() {
            warn!(?err, "softbuffer present failed");
        }
    }
}

impl ApplicationHandler<ViewerEvent> for ViewerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let mut target_w = self.session.metadata.client_width.max(320);
        let mut target_h = self.session.metadata.client_height.max(240);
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
            .with_resizable(true);
        if let Some(icon) = Self::make_icon(&self.session.metadata) {
            attrs = attrs.with_window_icon(Some(icon));
        }

        let win = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                warn!(?err, "failed to create viewer window");
                event_loop.exit();
                return;
            }
        };

        let ctx = match SoftContext::new(Arc::clone(&win)) {
            Ok(c) => c,
            Err(err) => {
                warn!(?err, "failed to create softbuffer context");
                event_loop.exit();
                return;
            }
        };
        let surface = match Surface::new(&ctx, Arc::clone(&win)) {
            Ok(s) => s,
            Err(err) => {
                warn!(?err, "failed to create softbuffer surface");
                event_loop.exit();
                return;
            }
        };

        self.window = Some(win);
        self._sb_context = Some(ctx);
        self.surface = Some(surface);

        // Sync remote size if client window had to clamp to laptop screen.
        if (target_w, target_h) != self.last_remote_size {
            self.send_cmd(ClientCommand::Resize {
                width: target_w,
                height: target_h,
            });
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: ViewerEvent) {
        match event {
            ViewerEvent::FrameReady => {
                if let Some(win) = &self.window {
                    win.request_redraw();
                }
            }
            ViewerEvent::MetadataUpdated {
                title,
                client_width,
                client_height,
            } => {
                self.last_remote_size = (client_width, client_height);
                if let Some(win) = &self.window {
                    win.set_title(&self.format_title(&title));
                }
            }
            ViewerEvent::Disconnected { reason } => {
                info!(%reason, "remote session disconnected");
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::RedrawRequested => {
                self.render_frame();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (nx, ny) = self.update_cursor_norm(position);
                let now = Instant::now();
                if now.saturating_duration_since(self.last_move_sent) >= Duration::from_millis(8) {
                    self.last_move_sent = now;
                    self.send_cmd(ClientCommand::Input(InputEvent::MouseMove { nx, ny }));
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
                if let Some(btn) = mapped {
                    let (nx, ny) = self.cursor_norm;
                    self.send_cmd(ClientCommand::Input(InputEvent::MouseButton {
                        button: btn,
                        pressed: state == ElementState::Pressed,
                        nx,
                        ny,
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
                if dx != 0 || dy != 0 {
                    let (nx, ny) = self.cursor_norm;
                    self.send_cmd(ClientCommand::Input(InputEvent::MouseWheel {
                        delta_x: dx,
                        delta_y: dy,
                        nx,
                        ny,
                    }));
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let Some(scancode) = event.physical_key.to_scancode() {
                    self.send_cmd(ClientCommand::Input(InputEvent::Key {
                        scancode,
                        pressed: event.state == ElementState::Pressed,
                    }));
                }
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.send_cmd(ClientCommand::Input(InputEvent::ReleaseAllKeys));
                }
                self.send_cmd(ClientCommand::Input(InputEvent::FocusChanged { focused }));
            }
            WindowEvent::Resized(new_size) => {
                if new_size.width >= 64
                    && new_size.height >= 64
                    && (new_size.width, new_size.height) != self.last_remote_size
                {
                    self.pending_resize = Some((
                        new_size.width,
                        new_size.height,
                        Instant::now() + Duration::from_millis(120),
                    ));
                }
                if let Some(win) = &self.window {
                    win.request_redraw();
                }
            }
            WindowEvent::CloseRequested => {
                self.send_cmd(ClientCommand::Close {
                    close_remote_window: self.close_remote_on_exit,
                });
                event_loop.exit();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some((w, h, deadline)) = self.pending_resize {
            let now = Instant::now();
            if now >= deadline {
                self.pending_resize = None;
                self.last_remote_size = (w, h);
                self.send_cmd(ClientCommand::Resize {
                    width: w,
                    height: h,
                });
                event_loop.set_control_flow(ControlFlow::Wait);
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            }
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}
