use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use tracing::{debug, warn};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{SPI_GETSCREENSAVERRUNNING, SystemParametersInfoW};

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
        debug!("screensaver active; sending zero-delta mouse wake nudge");
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }
}
