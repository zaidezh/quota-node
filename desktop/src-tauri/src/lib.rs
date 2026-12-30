mod config;
mod ipc_client;
mod taskbar_host;
mod telemetry;

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use config::{UserConfig, UserConfigPatch};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, Position, Rect, Size, State, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use telemetry::{CachedExtras, HistoryBundle, TelemetrySnapshot};

const FLYOUT_HEIGHT_DETAILED: f64 = 368.0;
const FLYOUT_HEIGHT_COMPACT: f64 = 376.0;
const TRAY_ID: &str = "main-tray";
const WIN_TOOLTIP_MAX_UTF16: usize = 127;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WinRect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct WinPoint {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct MsllHookStruct {
    pt: WinPoint,
    mouse_data: u32,
    flags: u32,
    time: u32,
    extra_info: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct WinMsg {
    hwnd: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: WinPoint,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    fn GetCurrentThreadId() -> u32;
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn GetWindowRect(hwnd: isize, lp_rect: *mut WinRect) -> i32;
    fn SetWindowPos(
        hwnd: isize,
        hwnd_insert_after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn WindowFromPoint(pt: WinPoint) -> isize;
    fn GetParent(hwnd: isize) -> isize;
    fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> isize;
    fn FindWindowExW(
        hwnd_parent: isize,
        hwnd_child_after: isize,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
    ) -> isize;
    fn SetWindowsHookExW(
        id_hook: i32,
        lpfn: unsafe extern "system" fn(i32, usize, isize) -> isize,
        hmod: isize,
        dw_thread_id: u32,
    ) -> isize;
    fn CallNextHookEx(hhk: isize, n_code: i32, wparam: usize, lparam: isize) -> isize;
    fn UnhookWindowsHookEx(hhk: isize) -> i32;
    fn GetMessageW(lp_msg: *mut WinMsg, hwnd: isize, min: u32, max: u32) -> i32;
    fn PeekMessageW(lp_msg: *mut WinMsg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
    fn PostThreadMessageW(id_thread: u32, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn GetDoubleClickTime() -> u32;
}

pub(crate) static BAR_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_APP: OnceLock<AppHandle> = OnceLock::new();
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static HOOK_DESIRED: AtomicBool = AtomicBool::new(false);
static HOOK_LIFECYCLE_LOCK: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static CONFIG_REV: AtomicU64 = AtomicU64::new(0);
pub(crate) static LAYOUT_REV: AtomicU64 = AtomicU64::new(0);
static MATERIAL_REV: AtomicU64 = AtomicU64::new(0);
static PEER_MODE_REV: AtomicU64 = AtomicU64::new(0);
static MENU_REV: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
fn system_double_click_ms() -> u64 {
    let raw = unsafe { GetDoubleClickTime() } as u64;
    if raw == 0 {
        500
    } else {
        raw.min(5000)
    }
}

#[cfg(not(windows))]
fn system_double_click_ms() -> u64 {
    500
}

#[cfg(windows)]
pub(crate) fn sync_bar_hit_rect(win: &WebviewWindow) {
    if let Ok(hwnd) = win.hwnd() {
        BAR_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    }
    let cls: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    let tray = unsafe { FindWindowW(cls.as_ptr(), std::ptr::null()) };
    if tray != 0 {
        TRAY_HWND.store(tray, Ordering::Relaxed);
    }
}

#[cfg(windows)]
fn get_visible_window_rect(hwnd: isize) -> Option<WinRect> {
    if hwnd == 0 || unsafe { IsWindowVisible(hwnd) } == 0 {
        return None;
    }
    let mut rect = WinRect::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) } != 0
        && rect.right > rect.left
        && rect.bottom > rect.top
    {
        Some(rect)
    } else {
        None
    }
}

/// Discovers the visible taskbar (`Shell_TrayWnd` on primary, `Shell_SecondaryTrayWnd` on secondary monitors)
/// intersecting `monitor_rect` so auto-hide taskbars on ANY monitor are respected.
#[cfg(windows)]
fn get_taskbar_rect_for_monitor(monitor_rect: WinRect) -> Option<WinRect> {
    let primary_cls: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    let primary = unsafe { FindWindowW(primary_cls.as_ptr(), std::ptr::null()) };
    if primary != 0 {
        TRAY_HWND.store(primary, Ordering::Relaxed);
        if let Some(r) = get_visible_window_rect(primary) {
            if rects_intersect(r, monitor_rect) {
                return Some(r);
            }
        }
    }

    let sec_cls: Vec<u16> = "Shell_SecondaryTrayWnd\0".encode_utf16().collect();
    let mut prev: isize = 0;
    for _ in 0..32 {
        let hwnd = unsafe { FindWindowExW(0, prev, sec_cls.as_ptr(), std::ptr::null()) };
        if hwnd == 0 {
            break;
        }
        prev = hwnd;
        if let Some(r) = get_visible_window_rect(hwnd) {
            if rects_intersect(r, monitor_rect) {
                return Some(r);
            }
        }
    }
    None
}

#[cfg(not(windows))]
fn get_taskbar_rect_for_monitor(_monitor_rect: WinRect) -> Option<WinRect> {
    None
}

#[cfg(windows)]
unsafe extern "system" fn low_level_mouse_proc(code: i32, wparam: usize, lparam: isize) -> isize {
    const WM_LBUTTONUP: usize = 0x0202;
    if code >= 0 && wparam == WM_LBUTTONUP && lparam != 0 {
        let info = &*(lparam as *const MsllHookStruct);
        let target_hwnd = BAR_HWND.load(Ordering::Acquire);
        let tray_hwnd = TRAY_HWND.load(Ordering::Relaxed);
        let (click_gen, click_epoch) = taskbar_host::current_click_token();
        if target_hwnd != 0 {
            let mut rect = WinRect::default();
            if GetWindowRect(target_hwnd, &mut rect) != 0
                && rect.right > rect.left
                && info.pt.x >= rect.left
                && info.pt.x < rect.right
                && info.pt.y >= rect.top
                && info.pt.y < rect.bottom
            {
                // Transparent WebView2 inside Shell_TrayWnd may pass WindowFromPoint through to Shell_TrayWnd;
                // accepting either BAR_HWND or Shell_TrayWnd keeps clicks 100% responsive while still blocking fullscreen apps!
                let mut h = WindowFromPoint(info.pt);
                let mut is_ours = false;
                for _ in 0..10 {
                    if h == 0 {
                        break;
                    }
                    if h == target_hwnd || (tray_hwnd != 0 && h == tray_hwnd) {
                        is_ours = true;
                        break;
                    }
                    h = GetParent(h);
                }
                if is_ours {
                    if let Some(app) = HOOK_APP.get() {
                        let app_c = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            if taskbar_host::is_click_token_valid(
                                target_hwnd,
                                click_gen,
                                click_epoch,
                            ) {
                                do_toggle_flyout_with_anchor(&app_c, None);
                            }
                        });
                    }
                }
            }
        }
    }
    CallNextHookEx(0, code, wparam, lparam)
}

#[cfg(windows)]
fn start_taskbar_click_hook(app: AppHandle) {
    let _ = HOOK_APP.set(app);
    let Ok(mut handle_slot) = HOOK_LIFECYCLE_LOCK.lock() else {
        return;
    };
    HOOK_DESIRED.store(true, Ordering::SeqCst);
    if let Some(existing) = handle_slot.as_ref() {
        if existing.is_finished() {
            if let Some(old) = handle_slot.take() {
                let _ = old.join();
            }
        } else {
            // An existing worker is still active (or still initializing with HOOK_DESIRED = true);
            // never spawn a second concurrent worker or overwrite its JoinHandle.
            return;
        }
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let join_handle = std::thread::spawn(move || unsafe {
        const WH_MOUSE_LL: i32 = 14;
        const PM_NOREMOVE: u32 = 0x0000;
        let mut msg = WinMsg::default();
        // Force Win32 message queue creation BEFORE publishing tid so PostThreadMessageW never misses.
        PeekMessageW(&mut msg, 0, 0, 0, PM_NOREMOVE);
        let tid = GetCurrentThreadId();
        // Dekker SeqCst publish tid BEFORE checking HOOK_DESIRED: either we see false or stopper sees tid & posts WM_QUIT.
        if HOOK_THREAD_ID
            .compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            let _ = tx.send(false);
            return;
        }
        if !HOOK_DESIRED.load(Ordering::SeqCst) {
            let _ = HOOK_THREAD_ID.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::SeqCst);
            let _ = tx.send(false);
            return;
        }
        let hmod = GetModuleHandleW(std::ptr::null());
        let hook = SetWindowsHookExW(WH_MOUSE_LL, low_level_mouse_proc, hmod, 0);
        if hook == 0 {
            let _ = HOOK_THREAD_ID.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::SeqCst);
            let _ = tx.send(false);
            return;
        }
        let _ = tx.send(true);
        if HOOK_DESIRED.load(Ordering::SeqCst) {
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                if !HOOK_DESIRED.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
        UnhookWindowsHookEx(hook);
        let _ = HOOK_THREAD_ID.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::SeqCst);
    });
    let _ = rx.recv_timeout(Duration::from_secs(2));
    *handle_slot = Some(join_handle);
}

#[cfg(not(windows))]
fn start_taskbar_click_hook(_app: AppHandle) {}

#[cfg(windows)]
fn stop_taskbar_click_hook() {
    let Ok(mut handle_slot) = HOOK_LIFECYCLE_LOCK.lock() else {
        return;
    };
    HOOK_DESIRED.store(false, Ordering::SeqCst);
    let tid = HOOK_THREAD_ID.load(Ordering::SeqCst);
    if tid != 0 {
        const WM_QUIT: u32 = 0x0012;
        unsafe {
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
        }
    }
    // Wait for worker thread to finish UnhookWindowsHookEx before clearing slot so rapid restart cannot overlap hooks.
    if let Some(h) = handle_slot.take() {
        let _ = h.join();
    }
    HOOK_THREAD_ID.store(0, Ordering::SeqCst);
}

#[cfg(not(windows))]
fn stop_taskbar_click_hook() {}

#[cfg(windows)]
#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: isize,
        dw_attribute: u32,
        pv_attribute: *const std::ffi::c_void,
        cb_attribute: u32,
    ) -> i32;
}

#[cfg(windows)]
fn get_window_screen_rect(win: &WebviewWindow) -> Option<WinRect> {
    let hwnd = win.hwnd().ok()?.0 as isize;
    let mut rect = WinRect::default();
    let ok = unsafe { GetWindowRect(hwnd, &mut rect) };
    if ok != 0 && (rect.right - rect.left) > 20 && (rect.bottom - rect.top) > 10 {
        Some(rect)
    } else {
        None
    }
}

#[cfg(not(windows))]
fn get_window_screen_rect(_win: &WebviewWindow) -> Option<WinRect> {
    None
}

#[cfg(windows)]
pub(crate) fn notify_webview_position(win: &WebviewWindow) {
    let _ = win.with_webview(|wv| unsafe {
        let _ = wv.controller().NotifyParentWindowPositionChanged();
    });
}

#[cfg(not(windows))]
pub(crate) fn notify_webview_position(_win: &WebviewWindow) {}

#[cfg(windows)]
fn style_sharp_win11_flyout(win: &WebviewWindow) {
    if let Ok(hwnd) = win.hwnd() {
        let h = hwnd.0 as isize;
        unsafe {
            // DWMWA_TRANSITIONS_FORCEDISABLED = 3 -> 1: disables Windows DWM show/hide zoom animation (zero double-jitter!)
            let disable_transitions: u32 = 1;
            DwmSetWindowAttribute(
                h,
                3,
                (&disable_transitions as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            // DWMWA_WINDOW_CORNER_PREFERENCE = 33, DWMWCP_DONOTROUND = 1 (crisp sharp rectangle matching master card)
            let corner_pref: u32 = 1;
            DwmSetWindowAttribute(
                h,
                33,
                (&corner_pref as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            // DWMWA_BORDER_COLOR = 34, dark hairline COLORREF 0x003B3028 (#28303B)
            let border_color: u32 = 0x003B_3028;
            DwmSetWindowAttribute(
                h,
                34,
                (&border_color as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

#[cfg(not(windows))]
fn style_sharp_win11_flyout(_win: &WebviewWindow) {}

#[cfg(windows)]
fn style_dark_titlebar(win: &WebviewWindow) {
    if let Ok(hwnd) = win.hwnd() {
        let h = hwnd.0 as isize;
        unsafe {
            // DWMWA_USE_IMMERSIVE_DARK_MODE = 20 -> 1
            let dark: u32 = 1;
            DwmSetWindowAttribute(
                h,
                20,
                (&dark as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            // DWMWA_CAPTION_COLOR = 35 -> #0D1016 (COLORREF 0x0016100D)
            let cap_color: u32 = 0x0016_100D;
            DwmSetWindowAttribute(
                h,
                35,
                (&cap_color as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

#[cfg(not(windows))]
fn style_dark_titlebar(_win: &WebviewWindow) {}

#[derive(Default, Debug)]
struct TrayClickState {
    pending_seq: u64,
    consume_next_left_up: bool,
    press_closed_flyout: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum LeftUpAction {
    ConsumedDoubleClickRelease,
    ScheduleSingleClick(u64),
    ClosedExistingFlyout,
}

impl TrayClickState {
    fn on_left_down(&mut self, flyout_was_open: bool) {
        // Clear any leftover double-click release guard (e.g. drag-off) and record whether this press closed an open flyout.
        self.consume_next_left_up = false;
        self.press_closed_flyout = flyout_was_open;
    }

    fn on_left_up(&mut self, closing_existing_flyout: bool) -> LeftUpAction {
        let was_close = self.press_closed_flyout || closing_existing_flyout;
        self.press_closed_flyout = false;
        if self.consume_next_left_up {
            self.consume_next_left_up = false;
            return LeftUpAction::ConsumedDoubleClickRelease;
        }
        if was_close {
            self.pending_seq = self.pending_seq.wrapping_add(1);
            return LeftUpAction::ClosedExistingFlyout;
        }
        self.pending_seq = self.pending_seq.wrapping_add(1);
        LeftUpAction::ScheduleSingleClick(self.pending_seq)
    }

    fn on_left_double_click(&mut self) {
        // Cancel any pending single-click toggle and explicitly consume the trailing WM_LBUTTONUP.
        self.pending_seq = self.pending_seq.wrapping_add(1);
        self.consume_next_left_up = true;
        self.press_closed_flyout = false;
    }

    fn should_fire_pending(&self, seq: u64) -> bool {
        self.pending_seq == seq && !self.consume_next_left_up
    }
}

pub(crate) struct AppState {
    latest: Arc<Mutex<TelemetrySnapshot>>,
    extras: Arc<Mutex<CachedExtras>>,
    config: Arc<Mutex<UserConfig>>,
    config_apply_lock: Mutex<()>,
    config_emit_lock: Mutex<()>,
    last_emitted_config_rev: AtomicU64,
    last_layout_config_rev: AtomicU64,
    config_persist_lock: Mutex<()>,
    last_persisted_config_rev: AtomicU64,
    tray_ipc_lock: Mutex<()>,
    last_applied_menu_rev: AtomicU64,
    peer_sync_lock: Arc<tokio::sync::Mutex<()>>,
    last_synced_peer_rev: Arc<AtomicU64>,
    peer_boot_synced: Arc<AtomicBool>,
    peer_sync_in_flight: Arc<AtomicBool>,
    client: reqwest::Client,
    last_flyout_blur: Mutex<Option<Instant>>,
    last_flyout_show: Mutex<Option<Instant>>,
    tray_click: Mutex<TrayClickState>,
    last_tray_anchor: Mutex<Option<WinRect>>,
    last_tray_tooltip: Mutex<String>,
    pub(crate) bar_label: Mutex<Option<String>>,
}

fn emit_flyout_state(app: &AppHandle, open: bool) {
    let _ = app.emit("flyout-state", open);
}

fn apply_flyout_material(win: &WebviewWindow, mode: &str) {
    #[cfg(windows)]
    {
        let _ = window_vibrancy::clear_acrylic(win);
        let _ = window_vibrancy::clear_mica(win);
        if mode == "acrylic" {
            let _ = window_vibrancy::apply_acrylic(win, Some((15, 18, 24, 205)));
        }
    }
    let _ = win.emit("material-changed", mode);
}

fn teardown_taskbar_controller(app: &AppHandle, uninstall_hook: bool) {
    taskbar_host::teardown(app);
    if uninstall_hook {
        stop_taskbar_click_hook();
    }
}

fn sync_taskbar_controller(app: &AppHandle, cfg: &UserConfig, expected_layout_rev: u64) {
    if taskbar_host::is_shutting_down() || LAYOUT_REV.load(Ordering::Acquire) != expected_layout_rev
    {
        return;
    }
    if cfg.is_tray_only() {
        teardown_taskbar_controller(app, true);
        taskbar_host::mark_layout_rev_committed(expected_layout_rev);
        return;
    }
    start_taskbar_click_hook(app.clone());
    taskbar_host::start_or_replace(app, cfg, expected_layout_rev);
}

fn is_flyout_visible(flyout: &WebviewWindow) -> bool {
    #[cfg(windows)]
    if let Ok(hwnd) = flyout.hwnd() {
        return unsafe { IsWindowVisible(hwnd.0 as isize) != 0 };
    }
    flyout.is_visible().unwrap_or(false)
}

fn hide_flyout_win(app: &AppHandle, flyout: &WebviewWindow) {
    let _ = flyout.hide();
    #[cfg(windows)]
    if let Ok(hwnd) = flyout.hwnd() {
        const SW_HIDE: i32 = 0;
        unsafe {
            ShowWindow(hwnd.0 as isize, SW_HIDE);
        }
    }
    emit_flyout_state(app, false);
}

fn tray_rect_to_win_rect(
    rect: &Rect,
    fallback_pos: PhysicalPosition<f64>,
    scale: f64,
) -> Option<WinRect> {
    let safe_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let (left, top) = match rect.position {
        Position::Physical(p) => (p.x, p.y),
        Position::Logical(p) => (
            (p.x * safe_scale).round() as i32,
            (p.y * safe_scale).round() as i32,
        ),
    };
    let (w, h) = match rect.size {
        Size::Physical(s) => (s.width as i32, s.height as i32),
        Size::Logical(s) => (
            (s.width * safe_scale).round() as i32,
            (s.height * safe_scale).round() as i32,
        ),
    };
    if w > 0 && h > 0 {
        Some(WinRect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        })
    } else if fallback_pos.x.is_finite()
        && fallback_pos.y.is_finite()
        && (fallback_pos.x.abs() > 0.5 || fallback_pos.y.abs() > 0.5)
    {
        let cx = fallback_pos.x.round() as i32;
        let cy = fallback_pos.y.round() as i32;
        let half = (12.0 * safe_scale).round() as i32;
        Some(WinRect {
            left: cx - half,
            top: cy - half,
            right: cx + half,
            bottom: cy + half,
        })
    } else {
        None
    }
}

fn remember_tray_anchor(
    app: &AppHandle,
    rect: &Rect,
    pos: PhysicalPosition<f64>,
) -> Option<WinRect> {
    let scale = app
        .available_monitors()
        .ok()
        .and_then(|mons| {
            let px = pos.x.round() as i32;
            let py = pos.y.round() as i32;
            mons.into_iter().find(|m| {
                let p = m.position();
                let s = m.size();
                px >= p.x && px < p.x + s.width as i32 && py >= p.y && py < p.y + s.height as i32
            })
        })
        .or_else(|| app.primary_monitor().ok().flatten())
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let anchor = tray_rect_to_win_rect(rect, pos, scale);
    if let Some(r) = anchor {
        if let Ok(mut g) = app.state::<AppState>().last_tray_anchor.lock() {
            *g = Some(r);
        }
    }
    anchor
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskbarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

pub(crate) fn rects_intersect(a: WinRect, b: WinRect) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn usable_area_and_edge(
    monitor_rect: WinRect,
    work_area: WinRect,
    taskbar_rect: Option<WinRect>,
) -> (WinRect, TaskbarEdge) {
    let mut usable = work_area;
    if let Some(tb) = taskbar_rect
        .filter(|r| r.right > r.left && r.bottom > r.top && rects_intersect(*r, monitor_rect))
    {
        let tb_w = tb.right - tb.left;
        let tb_h = tb.bottom - tb.top;
        let mon_mid_x = monitor_rect.left + (monitor_rect.right - monitor_rect.left) / 2;
        let mon_mid_y = monitor_rect.top + (monitor_rect.bottom - monitor_rect.top) / 2;
        let tb_mid_x = tb.left + tb_w / 2;
        let tb_mid_y = tb.top + tb_h / 2;

        let edge = if tb_w >= tb_h {
            if tb_mid_y < mon_mid_y {
                TaskbarEdge::Top
            } else {
                TaskbarEdge::Bottom
            }
        } else if tb_mid_x < mon_mid_x {
            TaskbarEdge::Left
        } else {
            TaskbarEdge::Right
        };

        // Exclude revealed taskbar bounds even when auto-hide leaves work_area == monitor_rect.
        match edge {
            TaskbarEdge::Bottom => {
                if tb.top > usable.top {
                    usable.bottom = usable.bottom.min(tb.top);
                }
            }
            TaskbarEdge::Top => {
                if tb.bottom < usable.bottom {
                    usable.top = usable.top.max(tb.bottom);
                }
            }
            TaskbarEdge::Left => {
                if tb.right < usable.right {
                    usable.left = usable.left.max(tb.right);
                }
            }
            TaskbarEdge::Right => {
                if tb.left > usable.left {
                    usable.right = usable.right.min(tb.left);
                }
            }
        }
        return (usable, edge);
    }

    let edge = if work_area.top > monitor_rect.top {
        TaskbarEdge::Top
    } else if work_area.left > monitor_rect.left {
        TaskbarEdge::Left
    } else if work_area.right < monitor_rect.right {
        TaskbarEdge::Right
    } else {
        TaskbarEdge::Bottom
    };
    (usable, edge)
}

/// Pure, unit-testable flyout bounds calculation (physical pixels).
/// Guarantees zero taskbar overlap by bounding flyout dimensions to the usable work area
/// and docking against the detected taskbar edge (including top/side/auto-hide/overflow cases).
fn compute_flyout_rect(
    anchor: Option<WinRect>,
    from_tray: bool,
    monitor_rect: WinRect,
    work_area: WinRect,
    taskbar_rect: Option<WinRect>,
    desired_fw: i32,
    desired_fh: i32,
    placement: &str,
) -> WinRect {
    let (usable, edge) = usable_area_and_edge(monitor_rect, work_area, taskbar_rect);
    let usable_w = (usable.right - usable.left).max(1);
    let usable_h = (usable.bottom - usable.top).max(1);
    let fw = desired_fw.max(1).min(usable_w);
    let fh = desired_fh.max(1).min(usable_h);

    let max_x = (usable.right - fw).max(usable.left);
    let max_y = (usable.bottom - fh).max(usable.top);

    let (x, y) = match edge {
        TaskbarEdge::Bottom | TaskbarEdge::Top => {
            let x = if let Some(r) = anchor {
                let anchor_w = r.right - r.left;
                let raw_x = if !from_tray && anchor_w >= fw {
                    r.left
                } else {
                    (r.left + r.right - fw) / 2
                };
                raw_x.clamp(usable.left, max_x)
            } else if matches!(placement, "left_start" | "left_edge") {
                usable.left
            } else {
                max_x
            };
            let y = match edge {
                TaskbarEdge::Top => usable.top,
                _ => max_y,
            };
            (x, y)
        }
        TaskbarEdge::Left | TaskbarEdge::Right => {
            let x = if edge == TaskbarEdge::Left {
                usable.left
            } else {
                max_x
            };
            let y = if let Some(r) = anchor {
                ((r.top + r.bottom - fh) / 2).clamp(usable.top, max_y)
            } else {
                max_y
            };
            (x, y)
        }
    };

    WinRect {
        left: x,
        top: y,
        right: x + fw,
        bottom: y + fh,
    }
}

struct MonitorBounds {
    full: WinRect,
    work: WinRect,
    scale: f64,
}

fn find_monitor_bounds(
    app: &AppHandle,
    flyout: &WebviewWindow,
    anchor: Option<WinRect>,
) -> Option<MonitorBounds> {
    let mon = if let Some(r) = anchor {
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        app.available_monitors()
            .ok()
            .and_then(|mons| {
                mons.into_iter().find(|m| {
                    let pos = m.position();
                    let size = m.size();
                    cx >= pos.x
                        && cx < pos.x + size.width as i32
                        && cy >= pos.y
                        && cy < pos.y + size.height as i32
                })
            })
            .or_else(|| app.primary_monitor().ok().flatten())
            .or_else(|| flyout.current_monitor().ok().flatten())
    } else {
        app.primary_monitor()
            .ok()
            .flatten()
            .or_else(|| flyout.current_monitor().ok().flatten())
    };

    mon.map(|m| {
        let pos = m.position();
        let size = m.size();
        let wa = m.work_area();
        MonitorBounds {
            full: WinRect {
                left: pos.x,
                top: pos.y,
                right: pos.x + size.width as i32,
                bottom: pos.y + size.height as i32,
            },
            work: WinRect {
                left: wa.position.x,
                top: wa.position.y,
                right: wa.position.x + wa.size.width as i32,
                bottom: wa.position.y + wa.size.height as i32,
            },
            scale: m.scale_factor(),
        }
    })
}

/// Atomically position & size the flyout in ONE Win32 SetWindowPos call, then show cleanly via Tauri (zero jitter, synced state).
fn position_and_show_flyout(
    app: &AppHandle,
    flyout: &WebviewWindow,
    explicit_anchor: Option<(WinRect, bool)>,
) {
    let cfg = app
        .state::<AppState>()
        .config
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let (anchor, from_tray) = if let Some((rect, is_tray)) = explicit_anchor {
        (Some(rect), is_tray)
    } else {
        let bar_rect = app
            .state::<AppState>()
            .bar_label
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .and_then(|lbl| app.get_webview_window(&lbl))
            .and_then(|w| get_window_screen_rect(&w));
        if let Some(r) = bar_rect {
            (Some(r), false)
        } else {
            let tray_cached = app
                .state::<AppState>()
                .last_tray_anchor
                .lock()
                .ok()
                .and_then(|g| *g);
            (tray_cached, tray_cached.is_some())
        }
    };

    let monitor_info = find_monitor_bounds(app, flyout, anchor);
    let scale = monitor_info
        .as_ref()
        .map(|m| m.scale)
        .unwrap_or_else(|| flyout.scale_factor().unwrap_or(1.0));

    let logical_h = if cfg.mode == "compact" {
        FLYOUT_HEIGHT_COMPACT
    } else {
        FLYOUT_HEIGHT_DETAILED
    };
    let desired_fh = (logical_h * scale).round() as i32;

    let min_fw = (cfg.preferred_flyout_width() * scale).round() as i32;
    let desired_fw = if !from_tray {
        if let Some(r) = anchor {
            (r.right - r.left).max(min_fw)
        } else {
            min_fw
        }
    } else {
        min_fw
    };

    let target = if let Some(m) = monitor_info {
        let taskbar_rect = get_taskbar_rect_for_monitor(m.full);
        compute_flyout_rect(
            anchor,
            from_tray,
            m.full,
            m.work,
            taskbar_rect,
            desired_fw,
            desired_fh,
            &cfg.placement,
        )
    } else {
        WinRect {
            left: 0,
            top: 0,
            right: desired_fw,
            bottom: desired_fh,
        }
    };
    let target_x = target.left;
    let target_y = target.top;
    let fw = (target.right - target.left).max(1);
    let fh = (target.bottom - target.top).max(1);

    #[cfg(windows)]
    if let Ok(hwnd) = flyout.hwnd() {
        const HWND_TOPMOST: isize = -1;
        const SWP_NOACTIVATE: u32 = 0x0010;
        const SWP_NOOWNERZORDER: u32 = 0x0200;
        unsafe {
            SetWindowPos(
                hwnd.0 as isize,
                HWND_TOPMOST,
                target_x,
                target_y,
                fw,
                fh,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
        let _ = flyout.show();
        unsafe {
            SetForegroundWindow(hwnd.0 as isize);
        }
        let _ = flyout.set_focus();
        return;
    }

    let _ = flyout.show();
    let _ = flyout.set_focus();
}

fn do_toggle_flyout_with_anchor(app: &AppHandle, explicit_anchor: Option<(WinRect, bool)>) {
    let Some(flyout) = app.get_webview_window("flyout") else {
        return;
    };

    if is_flyout_visible(&flyout) {
        if let Ok(mut guard) = app.state::<AppState>().last_flyout_blur.lock() {
            *guard = Some(Instant::now());
        }
        hide_flyout_win(app, &flyout);
        return;
    }

    if let Ok(guard) = app.state::<AppState>().last_flyout_blur.lock() {
        if let Some(ts) = *guard {
            if ts.elapsed() < Duration::from_millis(220) {
                return;
            }
        }
    }

    if let Ok(mut guard) = app.state::<AppState>().last_flyout_show.lock() {
        *guard = Some(Instant::now());
    }

    position_and_show_flyout(app, &flyout, explicit_anchor);
    emit_flyout_state(app, true);
}

fn do_show_flyout_with_anchor(app: &AppHandle, explicit_anchor: Option<(WinRect, bool)>) {
    let Some(flyout) = app.get_webview_window("flyout") else {
        return;
    };
    if is_flyout_visible(&flyout) {
        return;
    }
    if let Ok(mut guard) = app.state::<AppState>().last_flyout_show.lock() {
        *guard = Some(Instant::now());
    }
    position_and_show_flyout(app, &flyout, explicit_anchor);
    emit_flyout_state(app, true);
}

fn do_open_dashboard(app: &AppHandle) {
    if let Some(flyout) = app.get_webview_window("flyout") {
        hide_flyout_win(app, &flyout);
    }

    if let Some(win) = app.get_webview_window("dashboard") {
        let _ = win.unminimize();
        let _ = win.show();
        #[cfg(windows)]
        if let Ok(hwnd) = win.hwnd() {
            unsafe {
                SetForegroundWindow(hwnd.0 as isize);
            }
        }
        let _ = win.set_focus();
        return;
    }

    if let Ok(win) = WebviewWindowBuilder::new(
        app,
        "dashboard",
        WebviewUrl::App("index.html?view=dashboard".into()),
    )
    .title("Quota Monitor · 全平台额度与速率仪表盘")
    .inner_size(1380.0, 880.0)
    .min_inner_size(940.0, 620.0)
    .center()
    .decorations(true)
    .resizable(true)
    .visible(true)
    .build()
    {
        style_dark_titlebar(&win);
        let _ = win.set_focus();
    }
}

fn shorten_tooltip_name(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "openai pro" || lower == "openai" {
        return "GPT".to_string();
    }
    if lower == "google ultra" || lower == "google" {
        return "GEM".to_string();
    }
    if lower == "claude" {
        return "CLD".to_string();
    }
    let first = trimmed.split_whitespace().next().unwrap_or(trimmed);
    let chars: Vec<char> = first.chars().collect();
    if chars.len() <= max_chars {
        first.to_string()
    } else {
        chars[..max_chars].iter().collect()
    }
}

fn fmt_reset_brief(hours: Option<f64>) -> String {
    let Some(h) = hours.filter(|v| v.is_finite() && *v > 0.0) else {
        return String::new();
    };
    let d = (h / 24.0).floor() as u64;
    let rem_h = (h % 24.0).floor() as u64;
    if d > 0 {
        format!(" ({d}d{rem_h}h)")
    } else if rem_h >= 1 {
        format!(" ({rem_h}h)")
    } else {
        format!(" ({}m)", (h * 60.0).round().max(1.0) as u64)
    }
}

fn truncate_utf16(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in s.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

/// Compact, Windows-127-UTF16-safe dynamic tray hover summary.
fn format_tray_tooltip(snapshot: &TelemetrySnapshot, cfg: &UserConfig) -> String {
    let is_en = cfg.lang == "en";
    let mut prefix = String::new();
    if snapshot.reset_radar.unread_count > 0 {
        if let Some(n) = snapshot.reset_radar.active_notices.first() {
            prefix = format!("⚡ {}\n", truncate_utf16(&n.title, 48));
        }
    }
    if snapshot.accounts.is_empty() {
        let text = if snapshot.source == "none" {
            if is_en {
                "Quota Bar · Connecting...\nClick: Panel | Double-Click: Dashboard"
            } else {
                "Quota Bar · 正在连接遥测总线…\n左键面板 · 双击仪表盘 · 右键设置"
            }
        } else if is_en {
            "Quota Bar · No quota data yet"
        } else {
            "Quota Bar · 暂无额度数据"
        };
        return truncate_utf16(&(prefix + text), WIN_TOOLTIP_MAX_UTF16);
    }

    let flights = snapshot.active_flights.len();
    let online_peers = snapshot.peers.iter().filter(|p| p.online).count();
    let mut header = if snapshot.source == "none" {
        if is_en {
            "Quota · Offline".to_string()
        } else {
            "Quota · 离线".to_string()
        }
    } else if flights > 0 {
        if is_en {
            format!("Quota · {flights} active")
        } else {
            format!("Quota · {flights}在途")
        }
    } else if is_en {
        "Quota · Idle".to_string()
    } else {
        "Quota · 空闲".to_string()
    };
    if online_peers > 0 {
        if is_en {
            header.push_str(&format!(" · {online_peers}P"));
        } else {
            header.push_str(&format!(" · {online_peers}联动"));
        }
    }

    let mut lines = Vec::with_capacity(4);
    lines.push(header);

    for acc in &snapshot.accounts {
        for (idx, pool) in acc.pools.iter().enumerate() {
            if lines.len() >= 4 {
                break;
            }
            let raw_name = if idx == 0 {
                acc.name.as_str()
            } else if !pool.label.trim().is_empty() {
                pool.label.as_str()
            } else {
                "Claude"
            };
            let name = shorten_tooltip_name(raw_name, 5);
            if pool.uses_credits() {
                let balance = match pool.credits.filter(|v| v.is_finite() && *v >= 0.0) {
                    Some(v) if v >= 100.0 => format!("{}cr", v.round() as u64),
                    Some(v) if v >= 10.0 => format!("{:.1}cr", (v * 10.0).round() / 10.0),
                    Some(v) => format!("{:.2}cr", (v * 100.0).round() / 100.0),
                    None => "--cr".to_string(),
                };
                let tail = match pool.credits_rate_live.filter(|r| r.is_finite()) {
                    Some(r) if r >= 10_000.0 => format!(" -{:.1}kcr/h", (r / 100.0).round() / 10.0),
                    Some(r) if r >= 10.0 => format!(" -{}cr/h", r.round() as u64),
                    Some(r) if r >= 0.05 => format!(" -{:.1}cr/h", (r * 10.0).round() / 10.0),
                    _ if pool.in_flight || pool.peer_in_flight => " ···".to_string(),
                    _ => fmt_reset_brief(pool.hours_until_reset),
                };
                lines.push(format!("{name} {balance}{tail}"));
                continue;
            }
            let pct = match pool.rem_pct {
                Some(v) if v.is_finite() => format!("{v:.1}%"),
                _ => "--%".to_string(),
            };
            let local_r = pool.rate_live.unwrap_or(0.0);
            let remote_r = pool.rate_remote.unwrap_or(0.0);
            let tail = if local_r >= 0.005 {
                format!(" -{local_r:.1}/h")
            } else if pool.in_flight {
                " ···".to_string()
            } else if remote_r >= 0.005 {
                format!(" ☁-{remote_r:.1}")
            } else if pool.peer_in_flight {
                " ☁···".to_string()
            } else {
                fmt_reset_brief(pool.hours_until_reset)
            };
            lines.push(format!("{name} {pct}{tail}"));
        }
    }

    truncate_utf16(&(prefix + &lines.join("\n")), WIN_TOOLTIP_MAX_UTF16)
}

fn patch_snapshot_account_names(snap: &mut TelemetrySnapshot, cfg: &UserConfig) {
    let eff_claude = cfg.effective_claude_name();
    let mut changed = false;
    for acc in &mut snap.accounts {
        if acc.id == "openai" {
            if acc.name != cfg.openai_name {
                acc.name = cfg.openai_name.clone();
                changed = true;
            }
        } else if acc.id == "google" {
            if acc.name != cfg.google_name {
                acc.name = cfg.google_name.clone();
                changed = true;
            }
            if let Some(p1) = acc.pools.get_mut(1) {
                if p1.label != eff_claude {
                    p1.label = eff_claude.clone();
                    changed = true;
                }
            }
        }
    }
    if changed && snap.fetched_at_ms > 0 {
        snap.fetched_at_ms = snap.fetched_at_ms.saturating_add(1);
    }
}

/// Strictly serialized, latest-wins tooltip sync off the main thread.
/// Always formats from the latest snapshot + latest config so in-flight polls can never restore stale language/names.
fn schedule_tray_tooltip_sync(app: &AppHandle) {
    let app_c = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_c.state::<AppState>();
        let _ipc_guard = match st.tray_ipc_lock.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let cfg = st.config.lock().map(|g| g.clone()).unwrap_or_default();
        let mut snap = st
            .latest
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| TelemetrySnapshot::empty(None));
        patch_snapshot_account_names(&mut snap, &cfg);
        let next = format_tray_tooltip(&snap, &cfg);

        let unchanged = st
            .last_tray_tooltip
            .lock()
            .map(|g| *g == next)
            .unwrap_or(false);
        if unchanged {
            return;
        }
        if let Some(tray) = app_c.tray_by_id(TRAY_ID) {
            if tray.set_tooltip(Some(next.clone())).is_ok() {
                if let Ok(mut g) = st.last_tray_tooltip.lock() {
                    *g = next;
                }
            }
        }
    });
}

fn build_tray_menu(app: &AppHandle, cfg: &UserConfig) -> tauri::Result<Menu<tauri::Wry>> {
    let en = cfg.lang == "en";

    let i_toggle = MenuItem::with_id(
        app,
        "toggle",
        if en {
            "Toggle Quick Panel"
        } else {
            "展开 / 收起面板"
        },
        true,
        None::<&str>,
    )?;
    let i_dash = MenuItem::with_id(
        app,
        "open_dash",
        if en {
            "Open Full Dashboard"
        } else {
            "打开完整仪表盘"
        },
        true,
        None::<&str>,
    )?;
    let i_refresh = MenuItem::with_id(
        app,
        "refresh",
        if en {
            "Refresh Quota Now"
        } else {
            "立即对账刷新"
        },
        true,
        None::<&str>,
    )?;
    let sep1 = PredefinedMenuItem::separator(app)?;

    let m_detailed = CheckMenuItem::with_id(
        app,
        "mode_detailed",
        if en {
            "Max Bar: 3-Row Detailed (488px)"
        } else {
            "最大状态：3行详尽 (488px)"
        },
        true,
        cfg.mode == "detailed",
        None::<&str>,
    )?;
    let m_compact = CheckMenuItem::with_id(
        app,
        "mode_compact",
        if en {
            "Max Bar: 2-Row Compact (324px)"
        } else {
            "最大状态：2行极简 (324px)"
        },
        true,
        cfg.mode == "compact",
        None::<&str>,
    )?;
    let m_stacked = CheckMenuItem::with_id(
        app,
        "mode_stacked",
        if en {
            "Max Bar: 3-Row Stacked (184px)"
        } else {
            "最大状态：3行叠条 (184px)"
        },
        true,
        cfg.mode == "stacked",
        None::<&str>,
    )?;
    let m_mini = CheckMenuItem::with_id(
        app,
        "mode_mini",
        if en {
            "Max Bar: Mini Slim Bars (96px)"
        } else {
            "最大状态：迷你细条 (96px)"
        },
        true,
        cfg.mode == "mini",
        None::<&str>,
    )?;
    let m_icon = CheckMenuItem::with_id(
        app,
        "mode_icon",
        if en {
            "Max Bar: Mini Icon (48px)"
        } else {
            "最大状态：迷你图标 (48px)"
        },
        true,
        cfg.mode == "icon",
        None::<&str>,
    )?;
    let m_tray = CheckMenuItem::with_id(
        app,
        "mode_tray",
        if en {
            "Tray Only (Hide Taskbar Bar)"
        } else {
            "仅托盘 · 隐藏底栏"
        },
        true,
        cfg.mode == "tray",
        None::<&str>,
    )?;

    let sep2 = PredefinedMenuItem::separator(app)?;

    // Submenu: Taskbar Dock Placement
    let p_right = CheckMenuItem::with_id(
        app,
        "pos_right",
        if en {
            "Before Notification Area (Default)"
        } else {
            "右侧托盘前（默认）"
        },
        true,
        cfg.placement == "right",
        None::<&str>,
    )?;
    let p_ls = CheckMenuItem::with_id(
        app,
        "pos_left_start",
        if en {
            "Left Near Start Button"
        } else {
            "左侧靠开始菜单"
        },
        true,
        cfg.placement == "left_start",
        None::<&str>,
    )?;
    let p_le = CheckMenuItem::with_id(
        app,
        "pos_left_edge",
        if en { "Far Left Edge" } else { "最左端" },
        true,
        cfg.placement == "left_edge",
        None::<&str>,
    )?;
    let p_auto = CheckMenuItem::with_id(
        app,
        "pos_auto",
        if en { "Auto" } else { "自动" },
        true,
        cfg.placement == "auto",
        None::<&str>,
    )?;
    let sub_pos = Submenu::with_items(
        app,
        if en { "Taskbar Dock" } else { "底栏位置" },
        true,
        &[&p_right, &p_ls, &p_le, &p_auto],
    )?;

    // Submenu: Refresh Tick
    let t_1 = CheckMenuItem::with_id(
        app,
        "tick_1",
        "1s",
        true,
        cfg.refresh_sec == 1,
        None::<&str>,
    )?;
    let t_2 = CheckMenuItem::with_id(
        app,
        "tick_2",
        "2s",
        true,
        cfg.refresh_sec == 2,
        None::<&str>,
    )?;
    let t_5 = CheckMenuItem::with_id(
        app,
        "tick_5",
        "5s",
        true,
        cfg.refresh_sec == 5,
        None::<&str>,
    )?;
    let t_10 = CheckMenuItem::with_id(
        app,
        "tick_10",
        "10s",
        true,
        cfg.refresh_sec == 10,
        None::<&str>,
    )?;
    let custom_tick_item = if !matches!(cfg.refresh_sec, 1 | 2 | 5 | 10) {
        let lbl = if en {
            format!("Custom ({}s)", cfg.refresh_sec)
        } else {
            format!("自定义 ({}s)", cfg.refresh_sec)
        };
        Some(CheckMenuItem::with_id(
            app,
            "tick_custom",
            lbl,
            false,
            true,
            None::<&str>,
        )?)
    } else {
        None
    };
    let sub_tick = if let Some(ref custom) = custom_tick_item {
        let sep_tick = PredefinedMenuItem::separator(app)?;
        Submenu::with_items(
            app,
            if en { "Refresh Tick" } else { "刷新周期" },
            true,
            &[&t_1, &t_2, &t_5, &t_10, &sep_tick, custom],
        )?
    } else {
        Submenu::with_items(
            app,
            if en { "Refresh Tick" } else { "刷新周期" },
            true,
            &[&t_1, &t_2, &t_5, &t_10],
        )?
    };

    // Submenu: Material
    let mat_solid = CheckMenuItem::with_id(
        app,
        "mat_solid",
        if en { "Solid" } else { "实色" },
        true,
        cfg.material == "solid",
        None::<&str>,
    )?;
    let mat_acrylic = CheckMenuItem::with_id(
        app,
        "mat_acrylic",
        if en { "Acrylic Glass" } else { "磨砂" },
        true,
        cfg.material == "acrylic",
        None::<&str>,
    )?;
    let sub_mat = Submenu::with_items(
        app,
        if en { "Panel Material" } else { "浮窗材质" },
        true,
        &[&mat_solid, &mat_acrylic],
    )?;

    // Submenu: Peer Sync Protocol
    let s_low = CheckMenuItem::with_id(
        app,
        "sync_low_bw",
        if en {
            "Low-BW (Default)"
        } else {
            "低流量（默认）"
        },
        true,
        cfg.peer_sync_mode == "low_bw",
        None::<&str>,
    )?;
    let s_rt = CheckMenuItem::with_id(
        app,
        "sync_realtime",
        if en { "Turbo Realtime" } else { "极速实时" },
        true,
        cfg.peer_sync_mode == "realtime",
        None::<&str>,
    )?;
    let s_eco = CheckMenuItem::with_id(
        app,
        "sync_eco",
        if en { "Eco Saver" } else { "超省流" },
        true,
        cfg.peer_sync_mode == "eco",
        None::<&str>,
    )?;
    let sub_sync = Submenu::with_items(
        app,
        if en { "Mesh Sync" } else { "联动协议" },
        true,
        &[&s_low, &s_rt, &s_eco],
    )?;

    // Submenu: Language
    let l_zh =
        CheckMenuItem::with_id(app, "lang_zh", "中文", true, cfg.lang != "en", None::<&str>)?;
    let l_en = CheckMenuItem::with_id(
        app,
        "lang_en",
        "English",
        true,
        cfg.lang == "en",
        None::<&str>,
    )?;
    let sub_lang = Submenu::with_items(
        app,
        if en { "Language" } else { "界面语言" },
        true,
        &[&l_zh, &l_en],
    )?;

    let sep3 = PredefinedMenuItem::separator(app)?;
    let i_quit = MenuItem::with_id(
        app,
        "quit",
        if en {
            "Quit Quota Bar"
        } else {
            "退出 Quota Bar"
        },
        true,
        None::<&str>,
    )?;

    Menu::with_items(
        app,
        &[
            &i_toggle,
            &i_dash,
            &i_refresh,
            &sep1,
            &m_detailed,
            &m_compact,
            &m_stacked,
            &m_mini,
            &m_icon,
            &m_tray,
            &sep2,
            &sub_pos,
            &sub_tick,
            &sub_mat,
            &sub_sync,
            &sub_lang,
            &sep3,
            &i_quit,
        ],
    )
}

/// Strictly serialized, monotonic latest-wins tray menu rebuild off the main thread.
fn schedule_tray_menu_sync(app: &AppHandle) {
    let app_c = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_c.state::<AppState>();
        let _ipc_guard = match st.tray_ipc_lock.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let target_rev = MENU_REV.load(Ordering::Acquire);
        if st.last_applied_menu_rev.load(Ordering::Acquire) >= target_rev {
            return;
        }
        let cfg = st.config.lock().map(|g| g.clone()).unwrap_or_default();
        if let (Some(tray), Ok(menu)) = (app_c.tray_by_id(TRAY_ID), build_tray_menu(&app_c, &cfg)) {
            if tray.set_menu(Some(menu)).is_ok() {
                st.last_applied_menu_rev
                    .store(target_rev, Ordering::Release);
            }
        }
    });
}

fn flush_config_persist_sync(app: &AppHandle) {
    let st = app.state::<AppState>();
    let _persist_guard = match st.config_persist_lock.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    let target_rev = CONFIG_REV.load(Ordering::Acquire);
    if st.last_persisted_config_rev.load(Ordering::Acquire) >= target_rev {
        return;
    }
    let cfg = st.config.lock().map(|g| g.clone()).unwrap_or_default();
    if let Err(err) = config::save_config(&cfg) {
        eprintln!("config save failed: {err}");
        return;
    }
    st.last_persisted_config_rev
        .store(target_rev, Ordering::Release);
}

fn schedule_config_persist(app: &AppHandle) {
    let app_c = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        flush_config_persist_sync(&app_c);
    });
}

fn emit_latest_telemetry(app: &AppHandle) {
    let st = app.state::<AppState>();
    let _emit_guard = match st.config_emit_lock.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    let snap = st.latest.lock().ok().map(|g| g.clone());
    if let Some(s) = snap {
        let _ = app.emit("telemetry-update", &s);
    }
}

fn emit_latest_config_and_telemetry(app: &AppHandle) {
    let st = app.state::<AppState>();
    let _emit_guard = match st.config_emit_lock.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    let prev_emitted_rev = st.last_emitted_config_rev.load(Ordering::Acquire);
    // Capture config, its exact rev, and layout rev atomically under state.config.lock()
    // so a concurrent writer cannot advance layout between the filter check and cloning cfg.
    let (cfg, target_rev, latest_layout_rev, latest_layout_cfg_rev) = {
        let guard = match st.config.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let c = guard.clone();
        let cfg_rev = c.rev.max(CONFIG_REV.load(Ordering::Acquire));
        let l_rev = LAYOUT_REV.load(Ordering::Acquire);
        let l_cfg_rev = st.last_layout_config_rev.load(Ordering::Acquire);
        (c, cfg_rev, l_rev, l_cfg_rev)
    };
    if prev_emitted_rev >= target_rev {
        return;
    }
    // Exclude retiring taskbar-* WebViews while a layout replacement is still pending OR
    // any rev in (prev_emitted_rev, target_rev] changed taskbar layout.
    let skip_taskbar_windows = latest_layout_rev > taskbar_host::committed_layout_rev()
        || latest_layout_cfg_rev > prev_emitted_rev;
    let snap = st.latest.lock().ok().map(|g| g.clone());
    if skip_taskbar_windows {
        for (lbl, _) in app.webview_windows() {
            if lbl.starts_with("taskbar-") {
                continue;
            }
            let _ = app.emit_to(&lbl, "config-updated", &cfg);
            if let Some(ref s) = snap {
                let _ = app.emit_to(&lbl, "telemetry-update", s);
            }
        }
    } else {
        let _ = app.emit("config-updated", &cfg);
        if let Some(s) = snap {
            let _ = app.emit("telemetry-update", &s);
        }
    }
    st.last_emitted_config_rev
        .store(target_rev, Ordering::Release);
}

fn canonical_peer_sync_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "turbo" | "realtime" => "turbo",
        "eco" => "eco",
        _ => "low_bw",
    }
}

fn peer_sync_modes_match(daemon_mode: &str, desktop_mode: &str) -> bool {
    canonical_peer_sync_mode(daemon_mode) == canonical_peer_sync_mode(desktop_mode)
}

/// Strictly serialized, latest-wins daemon peer-sync-mode push (covers boot sync, live mutations, and reconnect recovery).
/// Advances acknowledged revision ONLY after daemon confirms Ok(()).
fn schedule_peer_mode_sync(app: &AppHandle, force_reconcile: bool) {
    let st_ref = app.state::<AppState>();
    if st_ref
        .peer_sync_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let app_c = app.clone();
    tauri::async_runtime::spawn(async move {
        let st = app_c.state::<AppState>();
        let peer_lock = st.peer_sync_lock.clone();
        let last_synced = st.last_synced_peer_rev.clone();
        let boot_synced = st.peer_boot_synced.clone();
        let in_flight = st.peer_sync_in_flight.clone();
        let client = st.client.clone();

        let _guard = peer_lock.lock().await;
        let mut force_once = force_reconcile;
        let mut last_ok = false;
        loop {
            let target_rev = PEER_MODE_REV.load(Ordering::Acquire);
            let already_done = !force_once
                && if target_rev == 0 {
                    boot_synced.load(Ordering::Acquire)
                } else {
                    last_synced.load(Ordering::Acquire) >= target_rev
                };
            if already_done {
                break;
            }
            force_once = false;
            let latest_mode = app_c
                .state::<AppState>()
                .config
                .lock()
                .map(|g| g.peer_sync_mode.clone())
                .unwrap_or_else(|_| "low_bw".to_string());
            match telemetry::push_peer_sync_mode(&client, &latest_mode).await {
                Ok(()) => {
                    last_ok = true;
                    boot_synced.store(true, Ordering::Release);
                    if target_rev > 0 {
                        last_synced.store(target_rev, Ordering::Release);
                    }
                    if PEER_MODE_REV.load(Ordering::Acquire) == target_rev {
                        break;
                    }
                }
                Err(_) => {
                    last_ok = false;
                    // Leave revision unacknowledged so reconnect reconciliation retries automatically.
                    break;
                }
            }
        }
        in_flight.store(false, Ordering::Release);
        // If a newer peer-mode change arrived right before we cleared in_flight and the daemon was reachable, re-trigger once.
        let latest_rev = PEER_MODE_REV.load(Ordering::Acquire);
        if last_ok && latest_rev > 0 && last_synced.load(Ordering::Acquire) < latest_rev {
            schedule_peer_mode_sync(&app_c, false);
        }
    });
}

fn mutate_config<F>(app: &AppHandle, mutator: F) -> Result<UserConfig, String>
where
    F: FnOnce(&mut UserConfig),
{
    let state = app.state::<AppState>();
    // Strictly in-memory mutation only under config_apply_lock (zero disk I/O, zero IPC, zero event emit).
    let (new_config, layout_rev, material_rev, peer_changed) = {
        let _apply_guard = state
            .config_apply_lock
            .lock()
            .map_err(|_| "config apply lock poisoned")?;

        let (next, l_rev, m_rev, pc) = {
            let mut guard = state.config.lock().map_err(|_| "lock poisoned")?;
            let mut next = guard.clone();
            mutator(&mut next);
            next.sanitize();
            let lc = guard.mode != next.mode
                || (!next.is_tray_only() && guard.placement != next.placement);
            let mc = guard.material != next.material;
            let pc = guard.peer_sync_mode != next.peer_sync_mode;
            let rev = CONFIG_REV.fetch_add(1, Ordering::AcqRel) + 1;
            next.rev = rev;
            *guard = next.clone();

            let l_rev = if lc {
                state.last_layout_config_rev.store(rev, Ordering::Release);
                Some(LAYOUT_REV.fetch_add(1, Ordering::AcqRel) + 1)
            } else {
                None
            };
            let m_rev = if mc {
                Some(MATERIAL_REV.fetch_add(1, Ordering::AcqRel) + 1)
            } else {
                None
            };
            if pc {
                PEER_MODE_REV.fetch_add(1, Ordering::AcqRel);
            }
            MENU_REV.fetch_add(1, Ordering::AcqRel);
            (next, l_rev, m_rev, pc)
        };

        if let Ok(mut snap_g) = state.latest.lock() {
            patch_snapshot_account_names(&mut snap_g, &next);
        }
        (next, l_rev, m_rev, pc)
    };

    // All side effects run off config_apply_lock with monotonic latest-wins serialization.
    emit_latest_config_and_telemetry(app);
    schedule_config_persist(app);
    schedule_tray_tooltip_sync(app);
    schedule_tray_menu_sync(app);

    if peer_changed {
        schedule_peer_mode_sync(app, false);
    }

    if let Some(expected_mat_rev) = material_rev {
        let app_c = app.clone();
        let _ = app.run_on_main_thread(move || {
            if taskbar_host::is_shutting_down()
                || MATERIAL_REV.load(Ordering::Acquire) != expected_mat_rev
            {
                return;
            }
            let latest_mat = app_c
                .state::<AppState>()
                .config
                .lock()
                .map(|g| g.material.clone())
                .unwrap_or_else(|_| "solid".to_string());
            if let Some(fly) = app_c.get_webview_window("flyout") {
                apply_flyout_material(&fly, &latest_mat);
            }
        });
    }

    if let Some(expected_layout_rev) = layout_rev {
        let app_c = app.clone();
        let _ = app.run_on_main_thread(move || {
            if taskbar_host::is_shutting_down()
                || LAYOUT_REV.load(Ordering::Acquire) != expected_layout_rev
            {
                return;
            }
            let latest_cfg = app_c
                .state::<AppState>()
                .config
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            if let Some(fly) = app_c.get_webview_window("flyout") {
                hide_flyout_win(&app_c, &fly);
            }
            sync_taskbar_controller(&app_c, &latest_cfg, expected_layout_rev);
        });
    }

    Ok(new_config)
}

fn apply_config_change(app: &AppHandle, new_config: UserConfig) -> Result<UserConfig, String> {
    mutate_config(app, move |cfg| {
        *cfg = new_config;
    })
}

fn apply_config_patch(app: &AppHandle, patch: UserConfigPatch) -> Result<UserConfig, String> {
    mutate_config(app, move |cfg| {
        cfg.apply_patch(patch);
    })
}

fn trigger_tray_refresh(app: &AppHandle) {
    let app_c = app.clone();
    tauri::async_runtime::spawn(async move {
        let st = app_c.state::<AppState>();
        let cfg = st.config.lock().map(|g| g.clone()).unwrap_or_default();
        let ex = st.extras.lock().map(|g| g.clone()).unwrap_or_default();
        let (mut snap, new_ex) = telemetry::trigger_force_refresh(&st.client, &cfg, &ex).await;
        if let Some(e) = new_ex {
            if let Ok(mut eg) = st.extras.lock() {
                *eg = e;
            }
        }
        let fresh_cfg = st.config.lock().map(|g| g.clone()).unwrap_or(cfg);
        patch_snapshot_account_names(&mut snap, &fresh_cfg);
        if let Ok(mut g) = st.latest.lock() {
            *g = snap.clone();
        }
        emit_latest_telemetry(&app_c);
        schedule_tray_tooltip_sync(&app_c);
    });
}

#[tauri::command]
fn get_telemetry(state: State<'_, AppState>) -> TelemetrySnapshot {
    state
        .latest
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| TelemetrySnapshot::empty(None))
}

#[tauri::command]
async fn get_history(state: State<'_, AppState>, hours: f64) -> Result<HistoryBundle, String> {
    telemetry::fetch_history_bundle(&state.client, hours).await
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Result<UserConfig, String> {
    state
        .config
        .lock()
        .map(|g| g.clone())
        .map_err(|_| "config state lock poisoned".to_string())
}

#[tauri::command]
async fn update_config(app: AppHandle, new_config: UserConfig) -> Result<UserConfig, String> {
    apply_config_change(&app, new_config)
}

#[tauri::command]
async fn patch_config(app: AppHandle, patch: UserConfigPatch) -> Result<UserConfig, String> {
    apply_config_patch(&app, patch)
}

#[tauri::command]
async fn toggle_flyout(app: AppHandle) {
    let app_c = app.clone();
    let _ = app.run_on_main_thread(move || {
        do_toggle_flyout_with_anchor(&app_c, None);
    });
}

#[tauri::command]
async fn hide_flyout(app: AppHandle) {
    let app_c = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(flyout) = app_c.get_webview_window("flyout") {
            hide_flyout_win(&app_c, &flyout);
        }
    });
}

#[tauri::command]
async fn open_dashboard(app: AppHandle) -> Result<(), String> {
    let app_c = app.clone();
    let _ = app.run_on_main_thread(move || {
        do_open_dashboard(&app_c);
    });
    Ok(())
}

#[tauri::command]
async fn ack_reset_radar(
    state: State<'_, AppState>,
    keys: Vec<String>,
    all: bool,
) -> Result<serde_json::Value, String> {
    ipc_client::post_radar(
        &state.client,
        "/api/node/reset-radar/ack",
        serde_json::json!({"keys":keys,"all":all}),
    )
    .await
}

#[tauri::command]
async fn refresh_reset_radar(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    ipc_client::post_radar(
        &state.client,
        "/api/node/reset-radar/refresh",
        serde_json::json!({}),
    )
    .await
}

fn external_url(raw: &str) -> Result<reqwest::Url, String> {
    let invalid = "Invalid external URL";
    if raw.chars().count() > 4096
        || raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '\\'))
        || !matches!(raw.strip_prefix("https://").or_else(|| raw.strip_prefix("http://")),
            Some(rest) if !rest.starts_with('/'))
    {
        return Err(invalid.into());
    }
    let url = reqwest::Url::parse(raw).map_err(|_| invalid)?;
    if !url.has_host() {
        return Err(invalid.into());
    }
    Ok(url)
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    let parsed = external_url(&url)?;
    #[cfg(windows)]
    {
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: isize,
                verb: *const u16,
                file: *const u16,
                params: *const u16,
                dir: *const u16,
                show: i32,
            ) -> isize;
        }
        let target: Vec<u16> = parsed.as_str().encode_utf16().chain(Some(0)).collect();
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let null = std::ptr::null();
        if unsafe { ShellExecuteW(0, verb.as_ptr(), target.as_ptr(), null, null, 1) } > 32 {
            return Ok(());
        }
    }
    #[cfg(not(windows))]
    let _ = parsed;
    Err("Cannot open URL".into())
}

#[tauri::command]
async fn node_api_request(
    state: State<'_, AppState>,
    method: String,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let (mut data, transport) =
        ipc_client::request(&state.client, &method, &path, body, 2500).await?;
    if let Some(obj) = data.as_object_mut() {
        obj.insert("transport".into(), transport.into());
    }
    Ok(data)
}

#[tauri::command]
async fn force_refresh(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<TelemetrySnapshot, String> {
    let cfg = state.config.lock().map(|g| g.clone()).unwrap_or_default();
    let ex = state.extras.lock().map(|g| g.clone()).unwrap_or_default();
    let (mut snap, new_ex) = telemetry::trigger_force_refresh(&state.client, &cfg, &ex).await;
    if let Some(error) = &snap.error {
        return Err(error.clone());
    }
    if let Some(e) = new_ex {
        if let Ok(mut eg) = state.extras.lock() {
            *eg = e;
        }
    }
    let fresh_cfg = state.config.lock().map(|g| g.clone()).unwrap_or(cfg);
    patch_snapshot_account_names(&mut snap, &fresh_cfg);
    if let Ok(mut guard) = state.latest.lock() {
        *guard = snap.clone();
    }
    emit_latest_telemetry(&app);
    schedule_tray_tooltip_sync(&app);
    Ok(snap)
}

pub fn run() {
    let client = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(4)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let initial_cfg = config::load_config();
    let shared_cfg = Arc::new(Mutex::new(initial_cfg.clone()));
    let shared_latest = Arc::new(Mutex::new(TelemetrySnapshot::empty(None)));
    let shared_extras = Arc::new(Mutex::new(CachedExtras::default()));
    let initial_tip = format_tray_tooltip(&TelemetrySnapshot::empty(None), &initial_cfg);

    tauri::Builder::default()
        .manage(AppState {
            latest: shared_latest.clone(),
            extras: shared_extras.clone(),
            config: shared_cfg.clone(),
            config_apply_lock: Mutex::new(()),
            config_emit_lock: Mutex::new(()),
            last_emitted_config_rev: AtomicU64::new(0),
            last_layout_config_rev: AtomicU64::new(0),
            config_persist_lock: Mutex::new(()),
            last_persisted_config_rev: AtomicU64::new(0),
            tray_ipc_lock: Mutex::new(()),
            last_applied_menu_rev: AtomicU64::new(0),
            peer_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_synced_peer_rev: Arc::new(AtomicU64::new(0)),
            peer_boot_synced: Arc::new(AtomicBool::new(false)),
            peer_sync_in_flight: Arc::new(AtomicBool::new(false)),
            client: client.clone(),
            last_flyout_blur: Mutex::new(None),
            last_flyout_show: Mutex::new(None),
            tray_click: Mutex::new(TrayClickState::default()),
            last_tray_anchor: Mutex::new(None),
            last_tray_tooltip: Mutex::new(initial_tip.clone()),
            bar_label: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            get_telemetry,
            get_history,
            get_config,
            update_config,
            patch_config,
            toggle_flyout,
            hide_flyout,
            open_dashboard,
            force_refresh,
            node_api_request,
            ack_reset_radar,
            refresh_reset_radar,
            open_external_url,
        ])
        .setup(move |app| {
            let handle = app.handle().clone();

            // 1. Pre-warmed hidden upward-extending Flyout window (zero DWM transition, zero shadow frame)
            let flyout = WebviewWindowBuilder::new(
                app,
                "flyout",
                WebviewUrl::App("index.html?view=flyout".into()),
            )
            .title("Quota Monitor")
            .inner_size(initial_cfg.preferred_flyout_width(), FLYOUT_HEIGHT_DETAILED)
            .visible(false)
            .decorations(false)
            .transparent(true)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(false)
            .shadow(false)
            .build()?;

            style_sharp_win11_flyout(&flyout);
            apply_flyout_material(&flyout, &initial_cfg.material);

            let flyout_handle = handle.clone();
            let flyout_clone = flyout.clone();
            flyout.on_window_event(move |event| {
                if let WindowEvent::Focused(false) = event {
                    if let Ok(show_guard) =
                        flyout_handle.state::<AppState>().last_flyout_show.lock()
                    {
                        if let Some(ts) = *show_guard {
                            if ts.elapsed() < Duration::from_millis(380) {
                                return;
                            }
                        }
                    }
                    if let Ok(mut guard) = flyout_handle.state::<AppState>().last_flyout_blur.lock()
                    {
                        *guard = Some(Instant::now());
                    }
                    hide_flyout_win(&flyout_handle, &flyout_clone);
                }
            });

            // 2. Windows 11 Inline Taskbar Master Card (skipped cleanly when user selected pure tray mode)
            let boot_layout_rev = LAYOUT_REV.load(Ordering::Acquire);
            sync_taskbar_controller(app.handle(), &initial_cfg, boot_layout_rev);

            // 3. Enhanced System Tray: dynamic live tooltip, single/double/middle-click gestures, quick settings menu
            let menu = build_tray_menu(app.handle(), &initial_cfg)?;
            let tray_builder = TrayIconBuilder::with_id(TRAY_ID)
                .tooltip(initial_tip)
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    let id = event.id().as_ref();
                    match id {
                        "toggle" => {
                            let explicit = {
                                let st = app.state::<AppState>();
                                let tray_only =
                                    st.config.lock().map(|g| g.is_tray_only()).unwrap_or(false);
                                if tray_only {
                                    st.last_tray_anchor
                                        .lock()
                                        .ok()
                                        .and_then(|g| *g)
                                        .map(|r| (r, true))
                                } else {
                                    None
                                }
                            };
                            do_toggle_flyout_with_anchor(app, explicit);
                        }
                        "open_dash" => do_open_dashboard(app),
                        "refresh" => trigger_tray_refresh(app),
                        "mode_detailed" | "mode_compact" | "mode_stacked" | "mode_mini"
                        | "mode_icon" | "mode_tray" => {
                            let next_mode = id.trim_start_matches("mode_").to_string();
                            let _ = mutate_config(app, move |cfg| {
                                cfg.mode = next_mode;
                            });
                        }
                        "pos_right" | "pos_left_start" | "pos_left_edge" | "pos_auto" => {
                            let next_pos = id.trim_start_matches("pos_").to_string();
                            let _ = mutate_config(app, move |cfg| {
                                cfg.placement = next_pos;
                            });
                        }
                        "tick_1" | "tick_2" | "tick_5" | "tick_10" => {
                            if let Ok(sec) = id.trim_start_matches("tick_").parse::<u64>() {
                                let _ = mutate_config(app, move |cfg| {
                                    cfg.refresh_sec = sec;
                                });
                            }
                        }
                        "mat_solid" | "mat_acrylic" => {
                            let next_mat = id.trim_start_matches("mat_").to_string();
                            let _ = mutate_config(app, move |cfg| {
                                cfg.material = next_mat;
                            });
                        }
                        "sync_low_bw" | "sync_realtime" | "sync_eco" => {
                            let next_sync = id.trim_start_matches("sync_").to_string();
                            let _ = mutate_config(app, move |cfg| {
                                cfg.peer_sync_mode = next_sync;
                            });
                        }
                        "lang_zh" | "lang_en" => {
                            let next_lang = id.trim_start_matches("lang_").to_string();
                            let _ = mutate_config(app, move |cfg| {
                                cfg.lang = next_lang;
                            });
                        }
                        "quit" => {
                            taskbar_host::mark_shutting_down();
                            teardown_taskbar_controller(app, true);
                            flush_config_persist_sync(app);
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    let app = tray.app_handle();
                    match event {
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Down,
                            position,
                            rect,
                            ..
                        } => {
                            let _ = remember_tray_anchor(app, &rect, position);
                            let flyout_open = app
                                .get_webview_window("flyout")
                                .map(|w| is_flyout_visible(&w))
                                .unwrap_or(false);
                            let recently_blurred = app
                                .state::<AppState>()
                                .last_flyout_blur
                                .lock()
                                .ok()
                                .and_then(|g| *g)
                                .map(|ts| ts.elapsed() < Duration::from_millis(260))
                                .unwrap_or(false);
                            if let Ok(mut tc) = app.state::<AppState>().tray_click.lock() {
                                tc.on_left_down(flyout_open || recently_blurred);
                            }
                        }
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            position,
                            rect,
                            ..
                        } => {
                            let anchor = remember_tray_anchor(app, &rect, position);
                            let flyout_currently_open = app
                                .get_webview_window("flyout")
                                .map(|w| is_flyout_visible(&w))
                                .unwrap_or(false);
                            let recently_blurred = app
                                .state::<AppState>()
                                .last_flyout_blur
                                .lock()
                                .ok()
                                .and_then(|g| *g)
                                .map(|ts| ts.elapsed() < Duration::from_millis(260))
                                .unwrap_or(false);
                            let closing_existing = flyout_currently_open || recently_blurred;

                            let action = app
                                .state::<AppState>()
                                .tray_click
                                .lock()
                                .map(|mut tc| tc.on_left_up(closing_existing))
                                .unwrap_or(LeftUpAction::ConsumedDoubleClickRelease);

                            match action {
                                LeftUpAction::ConsumedDoubleClickRelease => {}
                                LeftUpAction::ClosedExistingFlyout => {
                                    if flyout_currently_open {
                                        if let Some(flyout) = app.get_webview_window("flyout") {
                                            if let Ok(mut g) =
                                                app.state::<AppState>().last_flyout_blur.lock()
                                            {
                                                *g = Some(Instant::now());
                                            }
                                            hide_flyout_win(app, &flyout);
                                        }
                                    }
                                }
                                LeftUpAction::ScheduleSingleClick(seq) => {
                                    let app_c = app.clone();
                                    let wait_ms = system_double_click_ms();
                                    tauri::async_runtime::spawn(async move {
                                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                                        let still_pending = app_c
                                            .state::<AppState>()
                                            .tray_click
                                            .lock()
                                            .map(|tc| tc.should_fire_pending(seq))
                                            .unwrap_or(false);
                                        if still_pending {
                                            let app_m = app_c.clone();
                                            let _ = app_c.run_on_main_thread(move || {
                                                let confirmed = app_m
                                                    .state::<AppState>()
                                                    .tray_click
                                                    .lock()
                                                    .map(|tc| tc.should_fire_pending(seq))
                                                    .unwrap_or(false);
                                                if confirmed {
                                                    do_show_flyout_with_anchor(
                                                        &app_m,
                                                        anchor.map(|r| (r, true)),
                                                    );
                                                }
                                            });
                                        }
                                    });
                                }
                            }
                        }
                        TrayIconEvent::DoubleClick {
                            button: MouseButton::Left,
                            position,
                            rect,
                            ..
                        } => {
                            let _ = remember_tray_anchor(app, &rect, position);
                            if let Ok(mut tc) = app.state::<AppState>().tray_click.lock() {
                                tc.on_left_double_click();
                            }
                            do_open_dashboard(app);
                        }
                        TrayIconEvent::Click {
                            button: MouseButton::Middle,
                            button_state: MouseButtonState::Up,
                            ..
                        } => {
                            trigger_tray_refresh(app);
                        }
                        TrayIconEvent::Enter { position, rect, .. }
                        | TrayIconEvent::Move { position, rect, .. } => {
                            let _ = remember_tray_anchor(app, &rect, position);
                        }
                        _ => {}
                    }
                });

            let tray_builder = if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder.icon(icon)
            } else {
                tray_builder
            };
            let _tray = tray_builder.build(app)?;

            // Sync saved peer_sync_mode to daemon on boot through the serialized revision gate
            schedule_peer_mode_sync(app.handle(), true);

            // 4A. Dedicated background Sparkline refresher (every 20s) — NEVER blocks the 1s live channel!
            let ex_client = client.clone();
            let ex_store = shared_extras.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    if let Some(ex) = telemetry::fetch_extras(&ex_client).await {
                        if let Ok(mut eg) = ex_store.lock() {
                            *eg = ex;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(20)).await;
                }
            });

            // 4B. Strict cadence 1s zero-disk-IO live fast poller (exact deadline alignment, zero drift!)
            let poll_handle = handle.clone();
            let poll_latest = shared_latest.clone();
            let poll_extras = shared_extras.clone();
            let poll_cfg = shared_cfg.clone();
            let poll_client = client.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let tick_start = tokio::time::Instant::now();
                    let cfg = poll_cfg.lock().map(|g| g.clone()).unwrap_or_default();
                    let ex = poll_extras.lock().map(|g| g.clone()).unwrap_or_default();
                    let (mut snap, opt_ex) =
                        telemetry::fetch_fast_telemetry(&poll_client, &cfg, &ex).await;
                    if let Some(new_ex) = opt_ex {
                        if let Ok(mut eg) = poll_extras.lock() {
                            *eg = new_ex;
                        }
                    }
                    let fresh_cfg = poll_cfg.lock().map(|g| g.clone()).unwrap_or(cfg);
                    patch_snapshot_account_names(&mut snap, &fresh_cfg);
                    let need_peer_reconcile = snap.source == "live_mem" && {
                        let st = poll_handle.state::<AppState>();
                        let target_rev = PEER_MODE_REV.load(Ordering::Acquire);
                        let unsynced = if target_rev == 0 {
                            !st.peer_boot_synced.load(Ordering::Acquire)
                        } else {
                            st.last_synced_peer_rev.load(Ordering::Acquire) < target_rev
                        };
                        let drifted = !snap.peer_sync_mode.is_empty()
                            && !peer_sync_modes_match(
                                &snap.peer_sync_mode,
                                &fresh_cfg.peer_sync_mode,
                            );
                        unsynced || drifted
                    };
                    if let Ok(mut guard) = poll_latest.lock() {
                        *guard = snap.clone();
                    }
                    emit_latest_telemetry(&poll_handle);
                    schedule_tray_tooltip_sync(&poll_handle);
                    if need_peer_reconcile {
                        schedule_peer_mode_sync(&poll_handle, true);
                    }

                    let period = Duration::from_secs(fresh_cfg.refresh_sec.clamp(1, 30));
                    let next_tick = tick_start + period;
                    let now_t = tokio::time::Instant::now();
                    if next_tick > now_t {
                        tokio::time::sleep_until(next_tick).await;
                    }
                }
            });

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Quota Bar")
        .run(|app, event| match event {
            tauri::RunEvent::ExitRequested { code: Some(_), .. } | tauri::RunEvent::Exit => {
                taskbar_host::mark_shutting_down();
                teardown_taskbar_controller(app, true);
                flush_config_persist_sync(app);
            }
            tauri::RunEvent::ExitRequested {
                code: None, api, ..
            } => {
                flush_config_persist_sync(app);
                if taskbar_host::has_active_controller() {
                    api.prevent_exit();
                }
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use telemetry::{AccountCardData, ActiveFlightBrief, PeerNodeSummary, QuotaPoolData};

    fn make_pool(
        id: &str,
        label: &str,
        rem_pct: Option<f64>,
        rate_live: Option<f64>,
        rate_remote: Option<f64>,
        hours_until_reset: Option<f64>,
    ) -> QuotaPoolData {
        QuotaPoolData {
            forecast_fields: Default::default(),
            id: id.to_string(),
            label: label.to_string(),
            short_tag: id.to_string(),
            bg_base: "#10141c".to_string(),
            bg_fill: "#1d4ed8".to_string(),
            edge_color: "#60a5fa".to_string(),
            accent: "#60a5fa".to_string(),
            rem_pct,
            state_rev: None,
            last_anchor_ts: None,
            last_anchor_rem_pct: None,
            est_uncertainty_pct: None,
            sub_int_pct: None,
            window_5h_pct: None,
            in_flight: false,
            peer_in_flight: false,
            active_count: 0,
            peer_active_count: 0,
            active_model: None,
            active_models: vec![],
            calls_1h: 0,
            credits: None,
            credits_mode: Some(false),
            credits_rate_live: None,
            credits_rate_sustained: None,
            credits_rate_1h: None,
            credits_rate_6h: None,
            credits_rate_24h: None,
            credits_eta_hours: None,
            credits_pace_ratio: None,
            alert_tag: None,
            rate_live,
            rate_remote,
            rate_peer: None,
            rate_cloud: None,
            rate_sustained: None,
            rate_1h: None,
            rate_6h: None,
            rate_24h: None,
            pace_ratio: None,
            eta_exhaust_hours: None,
            hours_until_reset,
            reset_time: None,
            bp_to_next_step: None,
            sparkline: vec![],
        }
    }

    #[test]
    fn tray_tooltip_formats_live_summary_within_windows_utf16_limit() {
        let cfg = UserConfig::default();
        let snap = TelemetrySnapshot {
            t: None,
            forecast_schema_version: None,
            reset_radar: TelemetrySnapshot::empty(None).reset_radar,
            daemon_gen: None,
            pace_window_sec: None,
            source: "live_mem".to_string(),
            transport: Some("IPC".to_string()),
            fetched_at_ms: 1,
            updated_at: None,
            error: None,
            peer_sync_mode: "low_bw".to_string(),
            peers: vec![PeerNodeSummary {
                peer_id: "vps".to_string(),
                addr: "ssh".to_string(),
                online: true,
                age_sec: 1.0,
                mode: "low_bw".to_string(),
                rx_packets: 1,
                rx_bytes: 64,
                active_flights: 0,
                models: vec![],
            }],
            accounts: vec![
                AccountCardData {
                    id: "openai".to_string(),
                    name: "OpenAI Pro".to_string(),
                    active_count: 1,
                    active_model: None,
                    active_models: vec![],
                    calls_1h: 5,
                    calls_6h: 10,
                    credits: None,
                    alert_tag: None,
                    pools: vec![make_pool(
                        "codex",
                        "Codex",
                        Some(65.43),
                        Some(1.25),
                        None,
                        Some(120.0),
                    )],
                },
                AccountCardData {
                    id: "google".to_string(),
                    name: "Google Ultra".to_string(),
                    active_count: 0,
                    active_model: None,
                    active_models: vec![],
                    calls_1h: 2,
                    calls_6h: 4,
                    credits: None,
                    alert_tag: None,
                    pools: vec![
                        make_pool(
                            "gemini",
                            "Gemini",
                            Some(81.20),
                            Some(0.0),
                            Some(0.85),
                            Some(96.0),
                        ),
                        make_pool(
                            "claude",
                            "Claude",
                            Some(96.80),
                            Some(0.0),
                            None,
                            Some(144.0),
                        ),
                    ],
                },
            ],
            active_flights: vec![ActiveFlightBrief {
                flight_id: "f1".to_string(),
                project_name: "p".to_string(),
                model: "gpt".to_string(),
                short_name: "gpt".to_string(),
                role: "worker".to_string(),
                elapsed_sec: 3.0,
                channel: "codex".to_string(),
                peer_id: "local".to_string(),
            }],
        };

        let tip = format_tray_tooltip(&snap, &cfg);
        assert!(tip.encode_utf16().count() <= WIN_TOOLTIP_MAX_UTF16);
        assert!(tip.contains("1在途"));
        assert!(tip.contains("1联动"));
        assert!(tip.contains("GPT 65.4% -1.2/h") || tip.contains("GPT 65.4% -1.3/h"));
        assert!(tip.contains("GEM 81.2% ☁-0.8") || tip.contains("GEM 81.2% ☁-0.9"));
        assert!(tip.contains("CLD 96.8% (6d0h)"));

        // Long custom names must still fit the Windows UTF-16 limit.
        let mut long_snap = snap.clone();
        long_snap.accounts[0].name = "超长自定义测试账号名称一二三四五六七八九十".to_string();
        long_snap.accounts[1].name = "另一个极长的自定义名称测试测试测试".to_string();
        long_snap.accounts[1].pools[1].label = "第三个非常非常长的名称测试测试测试".to_string();
        let long_tip = format_tray_tooltip(&long_snap, &cfg);
        assert!(long_tip.encode_utf16().count() <= WIN_TOOLTIP_MAX_UTF16);
    }

    fn tray_credits_snapshot() -> TelemetrySnapshot {
        let mut snap = TelemetrySnapshot::empty(None);
        let mut pool = make_pool("codex", "Codex", Some(0.), Some(1.), None, Some(120.));
        pool.credits_mode = Some(true);
        snap.accounts.push(AccountCardData {
            id: "openai".into(),
            name: "OpenAI".into(),
            active_count: 0,
            active_model: None,
            active_models: vec![],
            calls_1h: 0,
            calls_6h: 0,
            credits: None,
            alert_tag: None,
            pools: vec![pool],
        });
        snap
    }

    #[test]
    fn r25_05_tray_credit_rates_round_half_away_from_zero() {
        let cfg = UserConfig::default();
        let mut snap = tray_credits_snapshot();
        for (rate, expected) in [
            (100.5, "-101cr/h"),
            (12.5, "-13cr/h"),
            (9.45, "-9.5cr/h"),
            (12450., "-12.5kcr/h"),
            (10., "-10cr/h"),
            (10000., "-10.0kcr/h"),
            (f64::INFINITY, "(5d0h)"),
        ] {
            snap.accounts[0].pools[0].credits_rate_live = Some(rate);
            let tip = format_tray_tooltip(&snap, &cfg);
            assert!(tip.contains(expected), "{rate}: {tip}");
        }
    }

    #[test]
    fn tray_credits_show_balance_burn_activity_and_reset() {
        let cfg = UserConfig::default();
        let mut snap = tray_credits_snapshot();
        for (balance, rate, active, expected) in [
            (5331.82, 842., false, "5332cr -842cr/h"),
            (100.50, 0., false, "101cr"),
            (10.25, 0., false, "10.3cr"),
            (1.125, 0., false, "1.13cr"),
            (0., 0., false, "0.00cr"),
            (0.04, 0.4, false, "0.04cr -0.4cr/h"),
            (1.32, 0.05, true, "1.32cr -0.1cr/h"),
            (1.32, 0.04, true, "1.32cr ···"),
            (42.5, 0.1, false, "42.5cr -0.1cr/h"),
            (42.5, 0., true, "42.5cr ···"),
            (42.5, 0., false, "42.5cr (5d0h)"),
        ] {
            let pool = &mut snap.accounts[0].pools[0];
            pool.credits = Some(balance);
            pool.credits_rate_live = Some(rate);
            pool.in_flight = active;
            let tip = format_tray_tooltip(&snap, &cfg);
            assert!(tip.contains(expected), "{tip}");
            assert!(tip.encode_utf16().count() <= 127);
        }
        let pool = &mut snap.accounts[0].pools[0];
        pool.peer_in_flight = true;
        pool.credits_rate_live = Some(0.04);
        assert!(format_tray_tooltip(&snap, &cfg).contains("42.5cr ···"));
    }

    #[test]
    fn unread_title_precedes_quota_in_tray() {
        let mut snap = tray_credits_snapshot();
        snap.reset_radar
            .active_notices
            .push(telemetry::ResetNoticeItem {
                key: "k".into(),
                pool: "codex".into(),
                kind: "forecast".into(),
                title: "Tomorrow".into(),
                source_url: None,
                verified_landed_at: None,
                verified_codex_at: None,
                verified_gemini_at: None,
            });
        let cfg = UserConfig::default();
        assert!(!format_tray_tooltip(&snap, &cfg).contains("Tomorrow"));
        snap.reset_radar.unread_count = 1;
        let tip = format_tray_tooltip(&snap, &cfg);
        assert!(tip.starts_with("⚡ Tomorrow"));
        assert!(tip.encode_utf16().count() <= WIN_TOOLTIP_MAX_UTF16);
    }

    #[test]
    fn validates_external_urls_without_launching() {
        assert!(external_url("https://example.org/?a=1&b=2").is_ok());
        for raw in [
            "file:///foo",
            "https://",
            "http:///x",
            "http://x a",
            "http://x\n",
            "https://x/'",
            "http://x/\"",
        ] {
            assert!(external_url(raw).is_err());
        }
        assert!(external_url(&format!("http://x/{}", "a".repeat(4096))).is_err());
    }

    #[test]
    fn tray_click_state_machine_handles_double_click_long_hold_and_drag_off() {
        let mut st = TrayClickState::default();

        // 1. Standard double-click sequence: Down -> Up (pending) -> DoubleClick (cancels pending + arms consume) -> Up (consumed)
        st.on_left_down(false);
        let seq = match st.on_left_up(false) {
            LeftUpAction::ScheduleSingleClick(s) => s,
            other => panic!("expected pending single click, got {other:?}"),
        };
        assert!(st.should_fire_pending(seq));
        st.on_left_double_click();
        assert!(!st.should_fire_pending(seq));
        // Even if the 2nd press is held for > 450ms (e.g. 5 seconds), its release is still consumed!
        assert_eq!(
            st.on_left_up(false),
            LeftUpAction::ConsumedDoubleClickRelease
        );

        // 2. Subsequent single-click works cleanly
        st.on_left_down(false);
        let seq2 = match st.on_left_up(false) {
            LeftUpAction::ScheduleSingleClick(s) => s,
            other => panic!("expected single click, got {other:?}"),
        };
        assert!(st.should_fire_pending(seq2));

        // 3. Double-click where user drags off tray icon before releasing (so Up never arrives on tray)
        st.on_left_double_click();
        // Next fresh Left Down resets consume_next_left_up so future clicks never get eaten
        st.on_left_down(false);
        assert!(matches!(
            st.on_left_up(false),
            LeftUpAction::ScheduleSingleClick(_)
        ));

        // 4. Clicking tray while flyout is open and holding > 260ms before release NEVER reopens flyout!
        st.on_left_down(true);
        assert_eq!(st.on_left_up(false), LeftUpAction::ClosedExistingFlyout);
    }

    #[test]
    fn compute_flyout_rect_aligns_precisely_and_never_overlaps_taskbar() {
        let mon = WinRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let wa = WinRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let tb_bottom = WinRect {
            left: 0,
            top: 1032,
            right: 1920,
            bottom: 1080,
        };

        // 1. Bottom taskbar tray icon near right edge -> centered & clamped flush above taskbar
        let tray_right = WinRect {
            left: 1780,
            top: 1044,
            right: 1804,
            bottom: 1068,
        };
        let r1 = compute_flyout_rect(
            Some(tray_right),
            true,
            mon,
            wa,
            Some(tb_bottom),
            420,
            368,
            "right",
        );
        assert_eq!(
            (r1.left, r1.top, r1.right, r1.bottom),
            (1500, 664, 1920, 1032)
        );

        // 2. Tray icon closer to center -> centered directly over icon, flush above taskbar
        let tray_mid = WinRect {
            left: 1300,
            top: 1044,
            right: 1324,
            bottom: 1068,
        };
        let r2 = compute_flyout_rect(
            Some(tray_mid),
            true,
            mon,
            wa,
            Some(tb_bottom),
            420,
            368,
            "right",
        );
        assert_eq!(
            (r2.left, r2.top, r2.right, r2.bottom),
            (1102, 664, 1522, 1032)
        );

        // 3. Tray overflow drawer (^) above bottom taskbar -> keeps horizontal alignment, docks flush at bottom
        let tray_overflow = WinRect {
            left: 1680,
            top: 900,
            right: 1704,
            bottom: 924,
        };
        let r3 = compute_flyout_rect(
            Some(tray_overflow),
            true,
            mon,
            wa,
            Some(tb_bottom),
            420,
            368,
            "right",
        );
        assert_eq!(
            (r3.left, r3.top, r3.right, r3.bottom),
            (1482, 664, 1902, 1032)
        );

        // 4. Compressed narrow DeskBand (75px wide) -> centers flyout over compressed bar
        let squeezed_bar = WinRect {
            left: 1200,
            top: 1032,
            right: 1275,
            bottom: 1080,
        };
        let r4 = compute_flyout_rect(
            Some(squeezed_bar),
            false,
            mon,
            wa,
            Some(tb_bottom),
            420,
            368,
            "right",
        );
        assert_eq!(
            (r4.left, r4.top, r4.right, r4.bottom),
            (1027, 664, 1447, 1032)
        );

        // 5. Wide DeskBand (488px) -> flush left-aligned with DeskBand
        let wide_bar = WinRect {
            left: 1100,
            top: 1032,
            right: 1588,
            bottom: 1080,
        };
        let r5 = compute_flyout_rect(
            Some(wide_bar),
            false,
            mon,
            wa,
            Some(tb_bottom),
            488,
            368,
            "right",
        );
        assert_eq!(
            (r5.left, r5.top, r5.right, r5.bottom),
            (1100, 664, 1588, 1032)
        );

        // 6. High-DPI compact display (1366x768 @ 200%, 96px taskbar -> work_area height 672, desired fh 736)
        // MUST clamp height to 672 so bottom == 672 (0px taskbar overlap!)
        let mon_768 = WinRect {
            left: 0,
            top: 0,
            right: 1366,
            bottom: 768,
        };
        let wa_768 = WinRect {
            left: 0,
            top: 0,
            right: 1366,
            bottom: 672,
        };
        let tb_768 = WinRect {
            left: 0,
            top: 672,
            right: 1366,
            bottom: 768,
        };
        let tray_768 = WinRect {
            left: 1280,
            top: 700,
            right: 1312,
            bottom: 732,
        };
        let r6 = compute_flyout_rect(
            Some(tray_768),
            true,
            mon_768,
            wa_768,
            Some(tb_768),
            840,
            736,
            "right",
        );
        assert_eq!(r6.top, 0);
        assert_eq!(r6.bottom, 672);
        assert_eq!(r6.right, 1366);
        assert!(r6.bottom <= tb_768.top);

        // 7. Top taskbar + top overflow drawer (interior anchor) -> docks flush BELOW top taskbar (y = 48)!
        let wa_top = WinRect {
            left: 0,
            top: 48,
            right: 1920,
            bottom: 1080,
        };
        let tb_top = WinRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 48,
        };
        let tray_top_overflow = WinRect {
            left: 1680,
            top: 120,
            right: 1704,
            bottom: 144,
        };
        let r7 = compute_flyout_rect(
            Some(tray_top_overflow),
            true,
            mon,
            wa_top,
            Some(tb_top),
            420,
            368,
            "right",
        );
        assert_eq!(r7.top, 48);
        assert_eq!(r7.bottom, 416);

        // 8. Revealed auto-hide bottom taskbar (work_area == full monitor, taskbar_rect visible at bottom) -> 0px overlap!
        let r8 = compute_flyout_rect(
            Some(tray_mid),
            true,
            mon,
            mon,
            Some(tb_bottom),
            420,
            368,
            "right",
        );
        assert_eq!(r8.bottom, 1032);
        assert_eq!(r8.top, 664);

        // 9. Right-edge vertical taskbar -> docks flush to left of taskbar
        let wa_right_tb = WinRect {
            left: 0,
            top: 0,
            right: 1858,
            bottom: 1080,
        };
        let tb_right = WinRect {
            left: 1858,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let tray_side = WinRect {
            left: 1872,
            top: 960,
            right: 1896,
            bottom: 984,
        };
        let r9 = compute_flyout_rect(
            Some(tray_side),
            true,
            mon,
            wa_right_tb,
            Some(tb_right),
            420,
            368,
            "right",
        );
        assert_eq!(r9.right, 1858);
        assert_eq!(r9.bottom, 1080);

        // 10. Secondary monitor shifted right (+1920..+3840) with reduced work area
        let mon_sec = WinRect {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let wa_sec = WinRect {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1032,
        };
        let tb_sec_bottom = WinRect {
            left: 1920,
            top: 1032,
            right: 3840,
            bottom: 1080,
        };
        let tray_sec = WinRect {
            left: 3600,
            top: 1044,
            right: 3624,
            bottom: 1068,
        };
        let r10 = compute_flyout_rect(
            Some(tray_sec),
            true,
            mon_sec,
            wa_sec,
            Some(tb_sec_bottom),
            420,
            368,
            "right",
        );
        assert_eq!(
            (r10.left, r10.top, r10.right, r10.bottom),
            (3402, 664, 3822, 1032)
        );

        // 11. Secondary monitor with revealed auto-hide secondary taskbar (work_area == full monitor) -> 0px overlap!
        let r11 = compute_flyout_rect(
            Some(tray_sec),
            true,
            mon_sec,
            mon_sec,
            Some(tb_sec_bottom),
            420,
            368,
            "right",
        );
        assert_eq!(
            (r11.left, r11.top, r11.right, r11.bottom),
            (3402, 664, 3822, 1032)
        );
        assert!(r11.bottom <= tb_sec_bottom.top);
    }

    #[test]
    fn peer_sync_mode_drift_canonicalizes_realtime_and_turbo() {
        assert!(peer_sync_modes_match("turbo", "realtime"));
        assert!(peer_sync_modes_match("realtime", "realtime"));
        assert!(peer_sync_modes_match("TURBO", "realtime"));
        assert!(peer_sync_modes_match("low_bw", "low_bw"));
        assert!(peer_sync_modes_match("eco", "eco"));
        assert!(!peer_sync_modes_match("turbo", "low_bw"));
        assert!(!peer_sync_modes_match("low_bw", "realtime"));
        assert!(!peer_sync_modes_match("eco", "realtime"));
    }
}
