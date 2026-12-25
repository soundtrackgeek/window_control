use crate::app_identity::is_other_web_app;
use crate::window_mgr::{
    collect_process_tree_pids, get_client_rect_screen, get_root_owner, get_window_class_name, get_window_cloaked,
    get_window_pid, get_window_rect_screen, get_window_title, has_caption, hwnd_from_u64, hwnd_to_u64,
    is_sibling_main_window, is_window_owned_by_root, is_window_responsive, is_window_valid,
};
use anyhow::{Context, Result};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::thread;
use tokio::sync::mpsc;
use tracing::debug;
use window_control_protocol::PopupInfo;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE,
    GetMessageW, GetWindow, GetWindowLongW, IsIconic, IsWindowVisible, KillTimer, MSG,
    OBJID_WINDOW, PostThreadMessageW, SetTimer, TranslateMessage, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_QUIT, WM_TIMER, WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::BOOL;

const MAX_MIRRORED_POPUPS: usize = 8;

#[derive(Debug, Clone)]
pub enum PopupChange {
    Opened(PopupInfo),
    Updated(PopupInfo),
    Closed(u64),
}

pub fn is_ignored_popup_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "IME"
            | "MSCTFIME UI"
            | "tooltips_class32"
            | "SysShadow"
            | "GDI+ Hook Window Class"
            | "OleMainThreadWndClass"
            | "ForegroundStaging"
            | "ApplicationFrameInputSinkWindow"
            | "Xaml_WindowedPopupClass"
    )
}

/// Classifies a top-level window as a trackable popup/dialog/menu returning `Some((decorated, skip_taskbar))`,
/// or `None` if the window is noise (child, tiny, system IME/tooltip/shadow, or click-through overlay).
pub fn classify_popup_window(
    style: u32,
    ex_style: u32,
    class_name: &str,
    width: u32,
    height: u32,
) -> Option<(bool, bool)> {
    if (style & WS_CHILD.0) != 0 {
        return None;
    }
    if width < 24 || height < 16 {
        return None;
    }
    if is_ignored_popup_class(class_name) {
        return None;
    }
    let decorated = (style & WS_CAPTION.0) == WS_CAPTION.0;
    if (ex_style & WS_EX_TRANSPARENT.0) != 0 && !decorated {
        return None;
    }
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 && !decorated {
        let is_popup_menu_or_dropdown = (style & WS_POPUP.0) != 0
            || class_name.starts_with("Chrome_WidgetWin_")
            || matches!(class_name, "#32768" | "ComboLBox" | "DropDown");
        if !is_popup_menu_or_dropdown {
            return None;
        }
    }
    let skip_taskbar = !decorated || (ex_style & WS_EX_APPWINDOW.0) == 0;
    Some((decorated, skip_taskbar))
}

thread_local! {
    static EVENT_FLAG: Cell<*const AtomicBool> = const { Cell::new(std::ptr::null()) };
    static TRACKED_PIDS: RefCell<HashSet<u32>> = RefCell::new(HashSet::new());
    static ACTIVE_POPUP_HWNDS: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
    static PRIMARY_HWND: Cell<u64> = const { Cell::new(0) };
}

unsafe extern "system" fn win_event_cb(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if id_object != OBJID_WINDOW.0 || hwnd.0.is_null() {
        return;
    }

    let hwnd_raw = hwnd_to_u64(hwnd);
    let already_tracked_popup = ACTIVE_POPUP_HWNDS
        .try_with(|cell| {
            cell.try_borrow()
                .ok()
                .is_some_and(|set| set.contains(&hwnd_raw))
        })
        .unwrap_or(false);

    let pid_matches = if !already_tracked_popup {
        let win_pid = get_window_pid(hwnd);
        win_pid != 0
            && TRACKED_PIDS
                .try_with(|cell| cell.try_borrow().ok().is_some_and(|pids| pids.contains(&win_pid)))
                .unwrap_or(false)
    } else {
        false
    };

    let owner_matches = !already_tracked_popup
        && !pid_matches
        && matches!(
            event,
            EVENT_OBJECT_CREATE | EVENT_OBJECT_DESTROY | EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE
        )
        && is_window_owned_by_root(hwnd, hwnd_from_u64(PRIMARY_HWND.get()));

    if !already_tracked_popup && !pid_matches && !owner_matches {
        return;
    }

    EVENT_FLAG.with(|cell| {
        let ptr = cell.get();
        if !ptr.is_null() {
            // SAFETY: `ptr` points to a live `Arc<AtomicBool>` owned by this thread until teardown.
            unsafe { (*ptr).store(true, Ordering::Release) };
        }
    });
}

pub struct PopupTracker {
    stop: Arc<AtomicBool>,
    thread_id: u32,
    join: Option<thread::JoinHandle<()>>,
}

impl PopupTracker {
    pub fn start(
        target_pid: u32,
        primary_hwnd: u64,
        tracked_pids: Arc<Mutex<HashSet<u32>>>,
        stop: Arc<AtomicBool>,
        tx: mpsc::UnboundedSender<PopupChange>,
    ) -> Result<Self> {
        let (tid_tx, tid_rx) = std_mpsc::sync_channel::<u32>(1);
        let stop_bg = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name(format!("wc-winevent-{target_pid}"))
            .spawn(move || {
                run_popup_tracker_loop(target_pid, primary_hwnd, tracked_pids, stop_bg, tx, tid_tx);
            })
            .context("spawn WinEvent popup tracker thread")?;

        let thread_id = tid_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("popup tracker thread exited before ready"))?;

        Ok(Self {
            stop,
            thread_id,
            join: Some(join),
        })
    }

    pub fn shutdown(mut self) {
        self.signal_stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    fn signal_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if self.thread_id != 0 {
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }
}

impl Drop for PopupTracker {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

fn run_popup_tracker_loop(
    target_pid: u32,
    primary_hwnd: u64,
    tracked_pids_shared: Arc<Mutex<HashSet<u32>>>,
    stop: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<PopupChange>,
    tid_tx: std_mpsc::SyncSender<u32>,
) {
    let tid = unsafe { GetCurrentThreadId() };
    let dirty = Arc::new(AtomicBool::new(true));
    let mut local_pids = collect_process_tree_pids(target_pid);
    if let Ok(mut shared) = tracked_pids_shared.lock() {
        *shared = local_pids.clone();
    }

    EVENT_FLAG.with(|cell| cell.set(Arc::as_ptr(&dirty)));
    PRIMARY_HWND.with(|cell| cell.set(primary_hwnd));
    TRACKED_PIDS.with(|cell| *cell.borrow_mut() = local_pids.clone());

    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_NAMECHANGE,
            None,
            Some(win_event_cb),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    let timer_id = unsafe { SetTimer(None, 0, 150, None) };
    let _ = tid_tx.send(tid);

    let mut siblings = find_existing_siblings(&local_pids, primary_hwnd);
    let mut tracked: HashMap<u64, PopupInfo> = HashMap::new();
    reconcile_popups(&local_pids, &mut siblings, primary_hwnd, &mut tracked, &tx);

    let mut msg = MSG::default();
    let mut timer_ticks: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if res.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if msg.message == WM_TIMER {
            timer_ticks = timer_ticks.wrapping_add(1);
            if timer_ticks.is_multiple_of(4) {
                let fresh = collect_process_tree_pids(target_pid);
                if fresh != local_pids {
                    local_pids = fresh;
                    TRACKED_PIDS.with(|cell| *cell.borrow_mut() = local_pids.clone());
                    if let Ok(mut shared) = tracked_pids_shared.lock() {
                        *shared = local_pids.clone();
                    }
                }
            }
        }
        if (dirty.swap(false, Ordering::AcqRel) || msg.message == WM_TIMER)
            && !reconcile_popups(&local_pids, &mut siblings, primary_hwnd, &mut tracked, &tx)
        {
            break;
        }
    }

    if timer_id != 0 {
        let _ = unsafe { KillTimer(None, timer_id) };
    }
    if !hook.0.is_null() {
        let _ = unsafe { UnhookWinEvent(hook) };
    }
    EVENT_FLAG.with(|cell| cell.set(std::ptr::null()));
    PRIMARY_HWND.with(|cell| cell.set(0));
    TRACKED_PIDS.with(|cell| cell.borrow_mut().clear());
    ACTIVE_POPUP_HWNDS.with(|cell| cell.borrow_mut().clear());
    drop(dirty);
    debug!(target_pid, "WinEvent popup tracker thread exited");
}

struct EnumSiblingsState<'a> {
    tracked_pids: &'a HashSet<u32>,
    primary_hwnd: u64,
    found: HashSet<u64>,
}

unsafe extern "system" fn enum_siblings_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut EnumSiblingsState<'_>) };
    let hwnd_raw = hwnd_to_u64(hwnd);
    if state.tracked_pids.contains(&get_window_pid(hwnd))
        && is_sibling_main_window(hwnd, hwnd_from_u64(state.primary_hwnd))
    {
        state.found.insert(hwnd_raw);
    }
    BOOL(1)
}

/// Finds main windows already open next to the primary one in the same process tree, such as
/// other browser or File Explorer windows. Minimized ones count, since they may be restored later.
fn find_existing_siblings(tracked_pids: &HashSet<u32>, primary_hwnd: u64) -> HashSet<u64> {
    let mut scan = EnumSiblingsState {
        tracked_pids,
        primary_hwnd,
        found: HashSet::new(),
    };
    let _ = unsafe {
        EnumWindows(
            Some(enum_siblings_cb),
            LPARAM(&mut scan as *mut EnumSiblingsState<'_> as isize),
        )
    };
    scan.found
}

struct EnumPopupsState<'a> {
    tracked_pids: &'a HashSet<u32>,
    siblings: &'a mut HashSet<u64>,
    primary_hwnd: u64,
    primary_cx: i32,
    primary_cy: i32,
    found: BTreeMap<u64, PopupInfo>,
}

unsafe extern "system" fn enum_popups_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut EnumPopupsState<'_>) };
    if state.found.len() >= MAX_MIRRORED_POPUPS {
        return BOOL(0);
    }
    let hwnd_raw = hwnd_to_u64(hwnd);
    if hwnd_raw == state.primary_hwnd {
        return BOOL(1);
    }
    let win_pid = get_window_pid(hwnd);
    let primary = hwnd_from_u64(state.primary_hwnd);
    if !state.tracked_pids.contains(&win_pid) && !is_window_owned_by_root(hwnd, primary) {
        return BOOL(1);
    }
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return BOOL(1);
    }
    if get_window_cloaked(hwnd) != 0 || !is_window_responsive(hwnd, 100) {
        return BOOL(1);
    }

    let Some((wx, wy, ww, wh)) = get_window_rect_screen(hwnd) else {
        return BOOL(1);
    };
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    let class_name = get_window_class_name(hwnd);

    let Some((decorated, mut skip_taskbar)) =
        classify_popup_window(style, ex_style, &class_name, ww, wh)
    else {
        return BOOL(1);
    };

    // Skip separate main windows along with their own menus and dialogs.
    let main_window = get_root_owner(hwnd);
    if main_window != primary && has_caption(main_window) {
        let main_raw = hwnd_to_u64(main_window);
        if state.siblings.contains(&main_raw) {
            return BOOL(1);
        }
        if is_other_web_app(main_window, primary) {
            state.siblings.insert(main_raw);
            return BOOL(1);
        }
    }

    if decorated && unsafe { GetWindow(hwnd, GW_OWNER) }.is_err() && (ex_style & WS_EX_APPWINDOW.0) != 0 {
        skip_taskbar = false;
    }

    let (x, y, width, height) = if decorated {
        if let Some((cx, cy, cw, ch)) = get_client_rect_screen(hwnd)
            && cw >= 24
            && ch >= 16
        {
            (cx, cy, cw, ch)
        } else {
            (wx, wy, ww, wh)
        }
    } else {
        (wx, wy, ww, wh)
    };

    let title = if decorated {
        let t = get_window_title(hwnd);
        if t.is_empty() { class_name } else { t }
    } else {
        String::new()
    };

    state.found.insert(
        hwnd_raw,
        PopupInfo {
            hwnd: hwnd_raw,
            title,
            rel_x: x - state.primary_cx,
            rel_y: y - state.primary_cy,
            width,
            height,
            decorated,
            skip_taskbar,
        },
    );
    BOOL(1)
}

fn reconcile_popups(
    tracked_pids: &HashSet<u32>,
    siblings: &mut HashSet<u64>,
    primary_hwnd: u64,
    tracked: &mut HashMap<u64, PopupInfo>,
    tx: &mpsc::UnboundedSender<PopupChange>,
) -> bool {
    let primary = hwnd_from_u64(primary_hwnd);
    let (primary_cx, primary_cy, _, _) = get_client_rect_screen(primary)
        .or_else(|| get_window_rect_screen(primary))
        .unwrap_or((0, 0, 0, 0));

    // Windows can reuse the handle of a closed window for a new one.
    siblings.retain(|&hwnd| is_window_valid(hwnd_from_u64(hwnd)));

    let mut scan = EnumPopupsState {
        tracked_pids,
        siblings,
        primary_hwnd,
        primary_cx,
        primary_cy,
        found: BTreeMap::new(),
    };
    let _ = unsafe {
        EnumWindows(
            Some(enum_popups_cb),
            LPARAM(&mut scan as *mut EnumPopupsState<'_> as isize),
        )
    };

    let closed_hwnds: Vec<u64> = tracked
        .keys()
        .copied()
        .filter(|h| !scan.found.contains_key(h))
        .collect();

    for hwnd in closed_hwnds {
        tracked.remove(&hwnd);
        if tx.send(PopupChange::Closed(hwnd)).is_err() {
            return false;
        }
    }

    for (hwnd, info) in scan.found {
        match tracked.get(&hwnd) {
            None => {
                tracked.insert(hwnd, info.clone());
                if tx.send(PopupChange::Opened(info)).is_err() {
                    return false;
                }
            }
            Some(prev) if prev != &info => {
                tracked.insert(hwnd, info.clone());
                if tx.send(PopupChange::Updated(info)).is_err() {
                    return false;
                }
            }
            Some(_) => {}
        }
    }

    ACTIVE_POPUP_HWNDS.with(|cell| {
        let mut set = cell.borrow_mut();
        set.clear();
        set.extend(tracked.keys().copied());
    });

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE;

    #[test]
    fn popup_classifier_filters_noise_and_identifies_dialogs_and_menus() {
        assert_eq!(classify_popup_window(0, 0, "IME", 200, 200), None);
        assert_eq!(
            classify_popup_window(0, 0, "tooltips_class32", 180, 30),
            None
        );
        assert_eq!(
            classify_popup_window(WS_CHILD.0 | WS_CAPTION.0, 0, "#32770", 400, 300),
            None
        );
        assert_eq!(classify_popup_window(0, 0, "#32768", 16, 12), None);
        assert_eq!(
            classify_popup_window(0, WS_EX_TRANSPARENT.0, "OverlayClass", 200, 200),
            None
        );
        assert_eq!(
            classify_popup_window(0x94000000, WS_EX_TOOLWINDOW.0, "Tao Thread Event Target", 16, 16),
            None
        );
        assert_eq!(
            classify_popup_window(0, WS_EX_TOOLWINDOW.0, "Overlay", 200, 100),
            None
        );

        // Undecorated Win32 right-click context menu (#32768)
        assert_eq!(
            classify_popup_window(0, 0, "#32768", 220, 320),
            Some((false, true))
        );

        // WebView2 / Chromium <select> dropdown (Chrome_WidgetWin_1 with WS_POPUP + WS_EX_TOOLWINDOW)
        assert_eq!(
            classify_popup_window(
                WS_POPUP.0,
                WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0,
                "Chrome_WidgetWin_1",
                360,
                220
            ),
            Some((false, true))
        );

        // Chromium click-through overlay/tooltip must still be ignored
        assert_eq!(
            classify_popup_window(
                WS_POPUP.0,
                WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0,
                "Chrome_WidgetWin_1",
                200,
                30
            ),
            None
        );

        // Win32 ComboBox dropdown (ComboLBox with WS_POPUP + WS_EX_TOOLWINDOW)
        assert_eq!(
            classify_popup_window(WS_POPUP.0, WS_EX_TOOLWINDOW.0, "ComboLBox", 240, 180),
            Some((false, true))
        );

        // Standard Win32/Total Commander dialog (#32770 with WS_CAPTION)
        assert_eq!(
            classify_popup_window(WS_CAPTION.0, 0, "#32770", 520, 280),
            Some((true, true))
        );
    }
}
