use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use tracing::{debug, warn};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS,
    EnumDesktopWindows, GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenDesktopW,
    OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindowVisible, PostMessageW, SPI_GETSCREENSAVERRUNNING, SystemParametersInfoW, WM_CLOSE,
};
use windows::core::{BOOL, w};

/// Coordinates waking any running screensaver and keeping the display awake while
/// at least one remote session is active.
///
/// `SetThreadExecutionState` applies per-thread, so all state toggles run on a
/// single dedicated background thread.
pub struct ScreensaverManager {
    active_sessions: AtomicUsize,
    awake: Arc<(Mutex<bool>, Condvar)>,
    shutdown: Arc<AtomicBool>,
    _worker: Option<thread::JoinHandle<()>>,
}

impl ScreensaverManager {
    pub fn new() -> Arc<Self> {
        let awake = Arc::new((Mutex::new(false), Condvar::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let awake_bg = Arc::clone(&awake);
        let shutdown_bg = Arc::clone(&shutdown);

        let worker = thread::Builder::new()
            .name("wc-keep-awake".into())
            .spawn(move || {
                let (lock, cv) = &*awake_bg;
                let mut currently_awake = false;
                let mut guard = lock.lock().expect("keep-awake mutex poisoned");
                while !shutdown_bg.load(Ordering::Relaxed) {
                    let want_awake = *guard;
                    if want_awake != currently_awake {
                        currently_awake = want_awake;
                        if want_awake {
                            wake_screensaver_if_running();
                            let prev = unsafe {
                                SetThreadExecutionState(
                                    ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
                                )
                            };
                            debug!(?prev, "enabled display keep-awake for active session");
                        } else {
                            let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
                            debug!(?prev, "cleared display keep-awake");
                        }
                    }
                    guard = cv.wait(guard).expect("keep-awake condvar poisoned");
                }
                if currently_awake {
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
                }
            })
            .ok();

        Arc::new(Self {
            active_sessions: AtomicUsize::new(0),
            awake,
            shutdown,
            _worker: worker,
        })
    }

    pub fn acquire(self: &Arc<Self>) -> ScreensaverGuard {
        let prev = self.active_sessions.fetch_add(1, Ordering::SeqCst);
        if prev == 0 {
            wake_screensaver_if_running();
            self.set_awake(true);
        }
        ScreensaverGuard {
            mgr: Arc::clone(self),
        }
    }

    fn release(&self) {
        let prev = self.active_sessions.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            self.set_awake(false);
        }
    }

    fn set_awake(&self, want: bool) {
        let (lock, cv) = &*self.awake;
        if let Ok(mut guard) = lock.lock() {
            *guard = want;
            cv.notify_all();
        }
    }
}

impl Drop for ScreensaverManager {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.awake.1.notify_all();
    }
}

pub struct ScreensaverGuard {
    mgr: Arc<ScreensaverManager>,
}

impl Drop for ScreensaverGuard {
    fn drop(&mut self) {
        self.mgr.release();
    }
}

fn desktop_name(hdesk: HDESK) -> Option<String> {
    if hdesk.0.is_null() {
        return None;
    }
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            Some(&mut needed),
        )
    }
    .ok()?;
    let chars = ((needed as usize) / 2).min(buf.len());
    let name = String::from_utf16_lossy(&buf[..chars]);
    Some(name.trim_end_matches('\0').to_string())
}

/// Checks whether Windows' active input desktop matches this process's interactive desktop.
/// Returns a human-readable reason when blocked (for example Lock Screen, UAC, or minimized RDP).
pub fn diagnose_input_desktop() -> Option<String> {
    let thread_name = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
        .ok()
        .and_then(desktop_name);
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(input_desk) => {
            let input_name = desktop_name(input_desk);
            let _ = unsafe { CloseDesktop(input_desk) };
            match (input_name, thread_name) {
                (Some(in_name), Some(th_name)) if !in_name.eq_ignore_ascii_case(&th_name) => {
                    Some(format!(
                        "active input desktop is '{in_name}', not host desktop '{th_name}'"
                    ))
                }
                _ => None,
            }
        }
        Err(err) => Some(format!(
            "active input desktop is inaccessible ({err}); host may be locked, showing UAC, or in a minimized/disconnected RDP session"
        )),
    }
}

unsafe extern "system" fn close_visible_desktop_window(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    BOOL(1)
}

fn wake_screensaver_if_running() {
    let mut running: i32 = 0;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETSCREENSAVERRUNNING,
            0,
            Some((&mut running as *mut i32).cast()),
            Default::default(),
        )
    };
    if let Err(err) = ok {
        warn!(?err, "SPI_GETSCREENSAVERRUNNING failed");
        return;
    }
    if running != 0 {
        debug!("screensaver active; dismissing Screen-saver desktop and sending wake input");
        if let Ok(ss_desk) = unsafe {
            OpenDesktopW(
                w!("Screen-saver"),
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0,
            )
        } {
            let _ = unsafe {
                EnumDesktopWindows(Some(ss_desk), Some(close_visible_desktop_window), LPARAM(0))
            };
            let _ = unsafe { CloseDesktop(ss_desk) };
        }
        let inputs = [
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 1,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: -1,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ];
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnose_input_desktop_runs_without_panic() {
        let _ = diagnose_input_desktop();
    }
}
