use std::cell::{Cell, RefCell};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use deskband11lib::{
    HostEvent, TaskbarContentHost, TaskbarContentHostOptions, TaskbarContentPlacement,
};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::config::UserConfig;
use crate::{
    notify_webview_position, rects_intersect, sync_bar_hit_rect, AppState, WinRect, BAR_HWND,
    LAYOUT_REV,
};

const MAX_ATTACH_RETRIES: u32 = 5;
const RECREATION_DELAY_MS: u64 = 1000;
const BAR_GUARD_SUBCLASS_ID: usize = 0x5142_4152; // "QBAR"
const HOST_LOG_MAX_BYTES: u64 = 64 * 1024;

static BAR_GEN: AtomicU64 = AtomicU64::new(0);
static BAR_WIN_EPOCH: AtomicU64 = AtomicU64::new(0);
static COMMITTED_LAYOUT_REV: AtomicU64 = AtomicU64::new(0);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

thread_local! {
    static ACTIVE_BAR: RefCell<Option<Rc<HostedBar>>> = const { RefCell::new(None) };
    static BAR_SEQ: RefCell<u64> = const { RefCell::new(0) };
    static WARMUP_ALLOWED_HWND: Cell<isize> = const { Cell::new(0) };
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct WindowPos {
    hwnd: isize,
    hwnd_insert_after: isize,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: u32,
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
    fn IsWindow(hwnd: isize) -> i32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn GetParent(hwnd: isize) -> isize;
    fn GetAncestor(hwnd: isize, ga_flags: u32) -> isize;
    fn GetWindowLongW(hwnd: isize, index: i32) -> i32;
    fn GetClassNameW(hwnd: isize, lp_class_name: *mut u16, n_max_count: i32) -> i32;
    fn MonitorFromRect(lprc: *const WinRect, dw_flags: u32) -> isize;
}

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
#[link(name = "comctl32")]
extern "system" {
    fn SetWindowSubclass(
        hwnd: isize,
        pfn_subclass: unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize,
        uid_subclass: usize,
        dw_ref_data: usize,
    ) -> i32;
    fn RemoveWindowSubclass(
        hwnd: isize,
        pfn_subclass: unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize,
        uid_subclass: usize,
    ) -> i32;
    fn DefSubclassProc(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
}

fn log_host_error(msg: &str) {
    eprintln!("{msg}");
    let Some(local_app) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = PathBuf::from(local_app).join("QuotaBar");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("taskbar-host.log");
    let truncate = fs::metadata(&path)
        .map(|m| m.len() >= HOST_LOG_MAX_BYTES)
        .unwrap_or(false);
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    if let Ok(mut f) = opts.open(&path) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

pub(crate) fn mark_shutting_down() {
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
}

pub(crate) fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::Acquire)
}

pub(crate) fn committed_layout_rev() -> u64 {
    COMMITTED_LAYOUT_REV.load(Ordering::Acquire)
}

pub(crate) fn mark_layout_rev_committed(rev: u64) {
    COMMITTED_LAYOUT_REV.fetch_max(rev, Ordering::AcqRel);
}

pub(crate) fn has_active_controller() -> bool {
    ACTIVE_BAR.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|b| {
                let st = b.state.borrow();
                !st.stopped && !st.failed && (st.host.is_some() || st.recreate_scheduled)
            })
            .unwrap_or(false)
    })
}

pub(crate) fn current_click_token() -> (u64, u64) {
    (
        BAR_GEN.load(Ordering::Acquire),
        BAR_WIN_EPOCH.load(Ordering::Acquire),
    )
}

pub(crate) fn is_click_token_valid(hwnd: isize, gen: u64, epoch: u64) -> bool {
    if hwnd == 0 || SHUTTING_DOWN.load(Ordering::Acquire) {
        return false;
    }
    BAR_HWND.load(Ordering::Acquire) == hwnd
        && BAR_GEN.load(Ordering::Acquire) == gen
        && BAR_WIN_EPOCH.load(Ordering::Acquire) == epoch
        && is_hwnd_parented_to_taskbar(hwnd)
}

fn placement_from_str(s: &str) -> TaskbarContentPlacement {
    match s {
        "left_start" => TaskbarContentPlacement::BeforeStartButton,
        "left_edge" => TaskbarContentPlacement::LeftEdge,
        "auto" => TaskbarContentPlacement::Auto,
        _ => TaskbarContentPlacement::BeforeNotificationArea,
    }
}

pub(crate) fn rect_outside_all_monitors(rect: WinRect, monitors: &[WinRect]) -> bool {
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return true;
    }
    monitors.iter().all(|m| !rects_intersect(rect, *m))
}

#[cfg(windows)]
fn rect_is_strictly_offscreen(rect: WinRect) -> bool {
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return true;
    }
    const MONITOR_DEFAULTTONULL: u32 = 0;
    unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) == 0 }
}

#[cfg(not(windows))]
fn rect_is_strictly_offscreen(_rect: WinRect) -> bool {
    false
}

/// Computes an off-screen park point strictly outside every monitor rect while staying strictly
/// within Win32 16-bit signed coordinate limits (`-30000..=30000`) so `SetWindowPos` and `WM_MOVE`
/// never wrap across multi-monitor offsets.
pub(crate) fn compute_offscreen_park_point(
    monitors: &[WinRect],
    width: i32,
    height: i32,
) -> (i32, i32) {
    let w = width.clamp(1, 4096);
    let h = height.clamp(1, 4096);
    if monitors.is_empty() {
        return (-24000, -24000);
    }

    let min_left = monitors.iter().map(|m| m.left).min().unwrap_or(0);
    let min_top = monitors.iter().map(|m| m.top).min().unwrap_or(0);
    let max_right = monitors.iter().map(|m| m.right).max().unwrap_or(1920);
    let max_bottom = monitors.iter().map(|m| m.bottom).max().unwrap_or(1080);

    let candidates = [
        (
            min_left.saturating_sub(w).saturating_sub(8192),
            min_top.saturating_sub(h).saturating_sub(8192),
        ),
        (
            max_right.saturating_add(8192),
            max_bottom.saturating_add(8192),
        ),
        (
            min_left.saturating_sub(w).saturating_sub(1024),
            min_top.saturating_sub(h).saturating_sub(1024),
        ),
        (
            max_right.saturating_add(1024),
            max_bottom.saturating_add(1024),
        ),
        (min_left, min_top.saturating_sub(h).saturating_sub(512)),
        (min_left, max_bottom.saturating_add(512)),
        (-24000, -24000),
        (24000, 24000),
    ];

    for (x, y) in candidates {
        if x < -30000 || y < -30000 || x.saturating_add(w) > 30000 || y.saturating_add(h) > 30000 {
            continue;
        }
        let candidate_rect = WinRect {
            left: x,
            top: y,
            right: x.saturating_add(w),
            bottom: y.saturating_add(h),
        };
        if rect_outside_all_monitors(candidate_rect, monitors) {
            return (x, y);
        }
    }

    // Bounded fallback inside -30000..=30000; callers still verify via MonitorFromRect.
    (
        min_left.clamp(-30000, 30000 - w),
        min_top
            .saturating_sub(h)
            .saturating_sub(512)
            .clamp(-30000, 30000 - h),
    )
}

fn collect_monitor_rects(app: &AppHandle) -> Vec<WinRect> {
    let mut rects = Vec::new();
    if let Ok(mons) = app.available_monitors() {
        for m in mons {
            let p = m.position();
            let s = m.size();
            rects.push(WinRect {
                left: p.x,
                top: p.y,
                right: p.x + s.width as i32,
                bottom: p.y + s.height as i32,
            });
        }
    }
    if rects.is_empty() {
        if let Ok(Some(m)) = app.primary_monitor() {
            let p = m.position();
            let s = m.size();
            rects.push(WinRect {
                left: p.x,
                top: p.y,
                right: p.x + s.width as i32,
                bottom: p.y + s.height as i32,
            });
        }
    }
    rects
}

#[cfg(windows)]
fn cloak_hwnd(hwnd: isize, cloaked: bool) -> bool {
    if hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    unsafe {
        // DWMWA_TRANSITIONS_FORCEDISABLED = 3 -> 1 (disable DWM show/hide/reparent animations)
        let disable_transitions: u32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            3,
            (&disable_transitions as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        // DWMWA_CLOAK = 13 -> 1 hides a top-level HWND from DWM composition; returns HRESULT >= 0 (S_OK) on success.
        let val: u32 = if cloaked { 1 } else { 0 };
        let hr = DwmSetWindowAttribute(
            hwnd,
            13,
            (&val as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        hr >= 0
    }
}

#[cfg(not(windows))]
fn cloak_hwnd(_hwnd: isize, _cloaked: bool) -> bool {
    false
}

#[cfg(windows)]
fn is_taskbar_class_name(name: &str) -> bool {
    name == "Shell_TrayWnd" || name == "Shell_SecondaryTrayWnd"
}

#[cfg(windows)]
fn is_hwnd_parented_to_taskbar(hwnd: isize) -> bool {
    if hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    const GWL_STYLE: i32 = -16;
    const WS_CHILD: u32 = 0x4000_0000;
    const GA_PARENT: u32 = 1;
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    if (style & WS_CHILD) == 0 {
        return false;
    }
    let parent = unsafe { GetAncestor(hwnd, GA_PARENT) };
    if parent == 0 || parent != unsafe { GetParent(hwnd) } || unsafe { IsWindow(parent) } == 0 {
        return false;
    }
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(parent, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return false;
    }
    let cls = String::from_utf16_lossy(&buf[..len as usize]);
    is_taskbar_class_name(&cls)
}

#[cfg(not(windows))]
fn is_hwnd_parented_to_taskbar(_hwnd: isize) -> bool {
    false
}

#[cfg(windows)]
fn window_has_nonzero_rect(hwnd: isize) -> bool {
    if hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    let mut rect = WinRect::default();
    let ok = unsafe { GetWindowRect(hwnd, &mut rect) } != 0;
    ok && (rect.right - rect.left) > 1 && (rect.bottom - rect.top) > 1
}

#[cfg(not(windows))]
fn window_has_nonzero_rect(_hwnd: isize) -> bool {
    false
}

/// Kernel-level Win32 `WM_WINDOWPOSCHANGING` guard installed on every hosted bar HWND.
///
/// Synchronously intercepts every `SetWindowPos` / `ShowWindow` call before Win32 moves or reveals
/// a single pixel:
/// - Whenever `hwnd` is NOT genuinely parented to `Shell_TrayWnd` or `Shell_SecondaryTrayWnd`
///   (except during our explicit cloaked/off-screen 1-shot warmup), it strips `SWP_SHOWWINDOW`,
///   forces `SWP_HIDEWINDOW`, and blocks any move targeting on-screen coordinates (verified via
///   `MonitorFromRect(..., MONITOR_DEFAULTTONULL)`).
/// - This closes the native `Deskband11Lib` Explorer-recreation `RefreshLayout()` window AND failed
///   `SetParent()` layout window synchronously inside `SetWindowPos`, before any native callback even
///   reaches Rust.
#[cfg(windows)]
unsafe extern "system" fn bar_guard_subclass_proc(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
    uid_subclass: usize,
    _ref_data: usize,
) -> isize {
    const WM_WINDOWPOSCHANGING: u32 = 0x0046;
    const WM_NCDESTROY: u32 = 0x0082;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SWP_HIDEWINDOW: u32 = 0x0080;

    if msg == WM_WINDOWPOSCHANGING && lparam != 0 {
        let warmup_allowed = WARMUP_ALLOWED_HWND.with(|c| c.get() == hwnd);
        if !warmup_allowed && !is_hwnd_parented_to_taskbar(hwnd) {
            let wp = &mut *(lparam as *mut WindowPos);
            wp.flags &= !SWP_SHOWWINDOW;
            wp.flags |= SWP_HIDEWINDOW;
            if (wp.flags & SWP_NOMOVE) == 0 {
                let dims = if (wp.flags & SWP_NOSIZE) != 0 {
                    let mut cur = WinRect::default();
                    if GetWindowRect(hwnd, &mut cur) != 0
                        && cur.right > cur.left
                        && cur.bottom > cur.top
                    {
                        Some((cur.right - cur.left, cur.bottom - cur.top))
                    } else {
                        None
                    }
                } else {
                    Some((wp.cx.max(1), wp.cy.max(1)))
                };
                match dims {
                    Some((target_w, target_h)) => {
                        let target = WinRect {
                            left: wp.x,
                            top: wp.y,
                            right: wp.x.saturating_add(target_w),
                            bottom: wp.y.saturating_add(target_h),
                        };
                        if !rect_is_strictly_offscreen(target) {
                            wp.flags |= SWP_NOMOVE | SWP_NOSIZE;
                        }
                    }
                    None => {
                        wp.flags |= SWP_NOMOVE | SWP_NOSIZE;
                    }
                }
            }
        }
    } else if msg == WM_NCDESTROY {
        let _ = RemoveWindowSubclass(hwnd, bar_guard_subclass_proc, uid_subclass);
    }

    DefSubclassProc(hwnd, msg, wparam, lparam)
}

#[cfg(windows)]
fn install_desktop_flash_guard(hwnd: isize) -> bool {
    if hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    unsafe { SetWindowSubclass(hwnd, bar_guard_subclass_proc, BAR_GUARD_SUBCLASS_ID, 0) != 0 }
}

#[cfg(not(windows))]
fn install_desktop_flash_guard(_hwnd: isize) -> bool {
    true
}

struct WarmupScope;
impl WarmupScope {
    fn enter(hwnd: isize) -> Self {
        WARMUP_ALLOWED_HWND.with(|c| c.set(hwnd));
        Self
    }
}
impl Drop for WarmupScope {
    fn drop(&mut self) {
        WARMUP_ALLOWED_HWND.with(|c| c.set(0));
    }
}

/// Moves a top-level window to an off-screen park position and verifies via Win32
/// `MonitorFromRect(..., MONITOR_DEFAULTTONULL) == 0` that the actual resulting rectangle does not
/// intersect ANY monitor on the virtual desktop.
#[cfg(windows)]
fn park_hwnd_offscreen_verified(
    hwnd: isize,
    monitors: &[WinRect],
    width: i32,
    height: i32,
) -> bool {
    if hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    let (px, py) = compute_offscreen_park_point(monitors, width, height);
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            0,
            px,
            py,
            width.max(1),
            height.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE,
        ) != 0
    };
    if !ok {
        return false;
    }
    let mut actual = WinRect::default();
    if unsafe { GetWindowRect(hwnd, &mut actual) } == 0 {
        return false;
    }
    rect_is_strictly_offscreen(actual)
        && (monitors.is_empty() || rect_outside_all_monitors(actual, monitors))
}

/// Hides and parks an HWND (child or top-level) off-screen at 1x1, optionally cloaking it when top-level.
#[cfg(windows)]
fn hide_and_park_hwnd_offscreen(hwnd: isize, monitors: &[WinRect], cloak: bool) -> bool {
    if hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    if cloak {
        let _ = cloak_hwnd(hwnd, true);
    }
    let (px, py) = compute_offscreen_park_point(monitors, 1, 1);
    const SW_HIDE: i32 = 0;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_HIDEWINDOW: u32 = 0x0080;
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
        SetWindowPos(
            hwnd,
            0,
            px,
            py,
            1,
            1,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_HIDEWINDOW,
        ) != 0
    }
}

#[cfg(not(windows))]
fn hide_and_park_hwnd_offscreen(_hwnd: isize, _monitors: &[WinRect], _cloak: bool) -> bool {
    false
}

#[cfg(windows)]
fn hide_and_park_window_offscreen(win: &WebviewWindow, monitors: &[WinRect], cloak: bool) {
    // Turn off WebView2 DirectComposition visual first so zero content paints during teardown/detach.
    let _ = win.with_webview(|wv| unsafe {
        let _ = wv.controller().SetIsVisible(false);
    });
    if let Ok(hwnd) = win.hwnd() {
        let _ = hide_and_park_hwnd_offscreen(hwnd.0 as isize, monitors, cloak);
    }
}

#[cfg(not(windows))]
fn hide_and_park_window_offscreen(_win: &WebviewWindow, _monitors: &[WinRect], _cloak: bool) {}

/// Core Win32 one-shot hidden warm-up step (extracted for direct unit-test verification).
/// Returns `Ok(())` only when:
/// 1. Either off-screen placement (verified via `MonitorFromRect == 0`) or DWM cloak succeeded;
/// 2. If DWM cloak was enabled, clearing DWM cloak succeeded while still top-level & hidden;
/// 3. Both `GWL_STYLE & WS_VISIBLE == 0` AND `IsWindowVisible(hwnd) == 0` hold before returning.
#[cfg(windows)]
fn warmup_hwnd_then_verify_hidden<F>(
    hwnd: isize,
    monitors: &[WinRect],
    init_w: i32,
    init_h: i32,
    on_shown: F,
) -> Result<(), String>
where
    F: FnOnce(),
{
    const SW_HIDE: i32 = 0;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const GWL_STYLE: i32 = -16;
    const WS_VISIBLE: u32 = 0x1000_0000;

    let offscreen_ok = park_hwnd_offscreen_verified(hwnd, monitors, init_w, init_h);
    let cloak_ok = cloak_hwnd(hwnd, true);

    if !offscreen_ok && !cloak_ok {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return Err("failed both verified off-screen parking and DWM cloaking before warm-up".into());
    }

    {
        let _guard = WarmupScope::enter(hwnd);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        on_shown();
    }

    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }

    if cloak_ok && !cloak_hwnd(hwnd, false) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return Err("failed to clear DWM cloak while top-level and hidden".into());
    }

    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    if (style & WS_VISIBLE) != 0 || unsafe { IsWindowVisible(hwnd) } != 0 {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        let style_after = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        if (style_after & WS_VISIBLE) != 0 || unsafe { IsWindowVisible(hwnd) } != 0 {
            return Err("window remained WS_VISIBLE after warm-up hide".into());
        }
    }

    Ok(())
}

#[cfg(windows)]
fn warmup_surface_then_hide_before_attach(
    win: &WebviewWindow,
    hwnd: isize,
    monitors: &[WinRect],
    init_w: i32,
    init_h: i32,
) -> Result<(), String> {
    warmup_hwnd_then_verify_hidden(hwnd, monitors, init_w, init_h, || {
        let _ = win.with_webview(|wv| unsafe {
            let _ = wv.controller().SetIsVisible(true);
        });
    })
}

#[cfg(not(windows))]
fn warmup_surface_then_hide_before_attach(
    _win: &WebviewWindow,
    _hwnd: isize,
    _monitors: &[WinRect],
    _init_w: i32,
    _init_h: i32,
) -> Result<(), String> {
    Ok(())
}

struct HostedBarState {
    window: Option<WebviewWindow>,
    hwnd: isize,
    win_epoch: u64,
    host: Option<TaskbarContentHost>,
    attached_seen: bool,
    revealed: bool,
    stopped: bool,
    failed: bool,
    recreate_scheduled: bool,
    retry_count: u32,
    next_window_number: u64,
}

impl Default for HostedBarState {
    fn default() -> Self {
        Self {
            window: None,
            hwnd: 0,
            win_epoch: 0,
            host: None,
            attached_seen: false,
            revealed: false,
            stopped: false,
            failed: false,
            recreate_scheduled: false,
            retry_count: 0,
            next_window_number: 1,
        }
    }
}

struct HostedBar {
    gen: u64,
    expected_layout_rev: u64,
    app: AppHandle,
    base_label: String,
    options: TaskbarContentHostOptions,
    state: RefCell<HostedBarState>,
}

impl HostedBar {
    fn is_stale(&self) -> bool {
        let st = self.state.borrow();
        SHUTTING_DOWN.load(Ordering::Acquire)
            || BAR_GEN.load(Ordering::Acquire) != self.gen
            || LAYOUT_REV.load(Ordering::Acquire) != self.expected_layout_rev
            || st.stopped
            || st.failed
    }

    fn create(self: &Rc<Self>) -> Result<(), String> {
        if self.is_stale() {
            return Ok(());
        }

        let win_num = {
            let mut st = self.state.borrow_mut();
            let n = st.next_window_number;
            st.next_window_number = n + 1;
            n
        };
        let label = format!("{}-{win_num}", self.base_label);
        let logical_w = self.options.preferred_width.unwrap_or(324.0).clamp(48.0, 640.0);

        let win = WebviewWindowBuilder::new(
            &self.app,
            &label,
            WebviewUrl::App("index.html?view=bar".into()),
        )
        .visible(false)
        .focused(false)
        .focusable(false)
        .decorations(false)
        .skip_taskbar(true)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .shadow(false)
        .transparent(true)
        .inner_size(logical_w, 48.0)
        .build()
        .map_err(|e| format!("failed to build taskbar webview window: {e}"))?;

        if self.is_stale() {
            let _ = win.destroy();
            return Ok(());
        }

        #[cfg(windows)]
        let hwnd = match win.hwnd() {
            Ok(h) if h.0 as isize != 0 => h.0 as isize,
            Ok(_) => {
                let _ = win.destroy();
                return Err("taskbar window returned null hwnd".to_string());
            }
            Err(e) => {
                let _ = win.destroy();
                return Err(format!("failed to obtain taskbar hwnd: {e}"));
            }
        };
        #[cfg(not(windows))]
        let hwnd: isize = 0;

        let monitors = collect_monitor_rects(&self.app);

        // Install synchronous WM_WINDOWPOSCHANGING guard BEFORE warm-up and attach so no desktop-parented
        // SetWindowPos (failed SetParent, Explorer recreation RefreshLayout, or Detach) can ever show
        // or place this window on any monitor.
        if !install_desktop_flash_guard(hwnd) {
            hide_and_park_window_offscreen(&win, &monitors, true);
            let _ = win.destroy();
            return Err("failed to install WM_WINDOWPOSCHANGING desktop flash guard".to_string());
        }

        let scale = win.scale_factor().unwrap_or(1.0).clamp(1.0, 4.0);
        let phys_w = (logical_w * scale).round().clamp(48.0, 2000.0) as i32;
        let phys_h = (48.0 * scale).round().clamp(24.0, 256.0) as i32;

        if let Err(err) = warmup_surface_then_hide_before_attach(&win, hwnd, &monitors, phys_w, phys_h)
        {
            hide_and_park_window_offscreen(&win, &monitors, true);
            let _ = win.destroy();
            return Err(err);
        }

        let host = match TaskbarContentHost::new(hwnd, &self.options) {
            Ok(h) => h,
            Err(err) => {
                hide_and_park_window_offscreen(&win, &monitors, true);
                let _ = win.destroy();
                return Err(format!("TaskbarContentHost::new failed: {err}"));
            }
        };

        let win_epoch = BAR_WIN_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
        let weak = Rc::downgrade(self);
        let win_for_ev = win.clone();
        host.set_event_handler(move |ev| {
            if let Some(bar) = weak.upgrade() {
                bar.on_host_event(&win_for_ev, hwnd, win_epoch, ev);
            }
        });

        if self.is_stale() {
            hide_and_park_window_offscreen(&win, &monitors, true);
            drop(host);
            let _ = hide_and_park_hwnd_offscreen(hwnd, &monitors, true);
            let _ = win.destroy();
            return Ok(());
        }

        if let Err(err) = host.attach_when_layout_ready() {
            hide_and_park_window_offscreen(&win, &monitors, true);
            drop(host);
            let _ = hide_and_park_hwnd_offscreen(hwnd, &monitors, true);
            let _ = win.destroy();
            return Err(format!("attach_when_layout_ready failed: {err}"));
        }

        // Revalidate again immediately after initiating attach and BEFORE committing state.
        if self.is_stale() {
            hide_and_park_window_offscreen(&win, &monitors, true);
            drop(host);
            let _ = hide_and_park_hwnd_offscreen(hwnd, &monitors, true);
            let _ = win.destroy();
            return Ok(());
        }

        {
            let mut st = self.state.borrow_mut();
            st.window = Some(win);
            st.hwnd = hwnd;
            st.win_epoch = win_epoch;
            st.host = Some(host);
            st.attached_seen = false;
            st.revealed = false;
        }

        Ok(())
    }

    fn on_host_event(
        self: &Rc<Self>,
        win: &WebviewWindow,
        hwnd: isize,
        win_epoch: u64,
        ev: &HostEvent,
    ) {
        let matches_active_window = {
            let st = self.state.borrow();
            !st.stopped && !st.failed && st.win_epoch == win_epoch && st.hwnd == hwnd
        };
        if !matches_active_window || self.is_stale() {
            return;
        }

        match ev {
            HostEvent::Attached | HostEvent::ContentBoundsChanged { .. } => {
                let is_attached_ev = matches!(ev, HostEvent::Attached);
                if is_attached_ev {
                    self.state.borrow_mut().attached_seen = true;
                }

                if !is_hwnd_parented_to_taskbar(hwnd) {
                    // Failed reparenting guard: keep hidden AND recover via bounded recreation so
                    // an unparented bar can never flash at (x, 0) OR stay permanently stranded hidden.
                    #[cfg(windows)]
                    unsafe {
                        const SW_HIDE: i32 = 0;
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    let _ = BAR_HWND.compare_exchange(hwnd, 0, Ordering::AcqRel, Ordering::Relaxed);
                    let should_recover = {
                        let mut st = self.state.borrow_mut();
                        st.revealed = false;
                        is_attached_ev || st.attached_seen
                    };
                    if should_recover {
                        log_host_error(
                            "taskbar parent verification failed after attach; scheduling bounded recovery",
                        );
                        self.schedule_recreation(true);
                    }
                    return;
                }

                let bounds_ready = match ev {
                    HostEvent::ContentBoundsChanged { width, height, .. } => {
                        *width > 1.0 && *height > 1.0
                    }
                    _ => window_has_nonzero_rect(hwnd),
                };
                if !bounds_ready {
                    return;
                }

                let (need_reveal, attached_confirmed) = {
                    let st = self.state.borrow();
                    (!st.revealed, st.attached_seen)
                };

                if need_reveal {
                    #[cfg(windows)]
                    let reveal_ok = {
                        const SW_SHOWNOACTIVATE: i32 = 4;
                        const GWL_STYLE: i32 = -16;
                        const WS_VISIBLE: u32 = 0x1000_0000;
                        unsafe {
                            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        }
                        let wv_ok = std::sync::Arc::new(AtomicBool::new(false));
                        let wv_ok_c = wv_ok.clone();
                        let dispatch_ok = win
                            .with_webview(move |wv| unsafe {
                                if wv.controller().SetIsVisible(true).is_ok() {
                                    wv_ok_c.store(true, Ordering::Release);
                                }
                            })
                            .is_ok();
                        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
                        dispatch_ok
                            && wv_ok.load(Ordering::Acquire)
                            && (style & WS_VISIBLE) != 0
                            && is_hwnd_parented_to_taskbar(hwnd)
                    };
                    #[cfg(not(windows))]
                    let reveal_ok = true;

                    if !reveal_ok {
                        log_host_error(
                            "taskbar reveal verification failed (WS_VISIBLE or WebView2 visibility); scheduling recovery",
                        );
                        let _ = BAR_HWND.compare_exchange(
                            hwnd,
                            0,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        );
                        self.schedule_recreation(true);
                        return;
                    }

                    self.state.borrow_mut().revealed = true;
                }

                // Reset retry counter ONLY after confirmed HostEvent::Attached + verified taskbar
                // parentage + usable bounds + verified reveal (prevents ContentBoundsChanged -> AttachFailed loop bypass).
                if attached_confirmed {
                    let mut st = self.state.borrow_mut();
                    if st.revealed {
                        st.retry_count = 0;
                    }
                }

                if let Ok(mut g) = self.app.state::<AppState>().bar_label.lock() {
                    *g = Some(win.label().to_string());
                }
                notify_webview_position(win);
                #[cfg(windows)]
                sync_bar_hit_rect(win);

                let my_gen = self.gen;
                let expected_layout_rev = self.expected_layout_rev;
                let win_c = win.clone();
                let app_c = self.app.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(220));
                    if SHUTTING_DOWN.load(Ordering::Acquire)
                        || BAR_GEN.load(Ordering::Acquire) != my_gen
                        || BAR_WIN_EPOCH.load(Ordering::Acquire) != win_epoch
                        || LAYOUT_REV.load(Ordering::Acquire) != expected_layout_rev
                    {
                        return;
                    }
                    let _ = app_c.run_on_main_thread(move || {
                        if SHUTTING_DOWN.load(Ordering::Acquire)
                            || BAR_GEN.load(Ordering::Acquire) != my_gen
                            || BAR_WIN_EPOCH.load(Ordering::Acquire) != win_epoch
                            || LAYOUT_REV.load(Ordering::Acquire) != expected_layout_rev
                        {
                            return;
                        }
                        #[cfg(windows)]
                        let still_same_hwnd = win_c
                            .hwnd()
                            .map(|h| h.0 as isize == hwnd && is_hwnd_parented_to_taskbar(hwnd))
                            .unwrap_or(false);
                        #[cfg(not(windows))]
                        let still_same_hwnd = false;
                        if !still_same_hwnd {
                            return;
                        }
                        notify_webview_position(&win_c);
                        #[cfg(windows)]
                        sync_bar_hit_rect(&win_c);
                    });
                });
            }
            HostEvent::TaskbarDpiChanged
            | HostEvent::TaskbarWindowDisappeared
            | HostEvent::TaskbarWindowRecreated => {
                let _ = BAR_HWND.compare_exchange(hwnd, 0, Ordering::AcqRel, Ordering::Relaxed);
                self.state.borrow_mut().revealed = false;
                let monitors = collect_monitor_rects(&self.app);
                hide_and_park_window_offscreen(win, &monitors, true);
            }
            HostEvent::TaskbarWindowRecreationRequired => {
                self.schedule_recreation(false);
            }
            HostEvent::AttachFailed(err) => {
                log_host_error(&format!("taskbar attach failed: {err}"));
                self.schedule_recreation(true);
            }
            HostEvent::LayoutError(err) => {
                log_host_error(&format!("taskbar layout error: {err}"));
            }
            _ => {}
        }
    }

    fn schedule_recreation(self: &Rc<Self>, is_attach_failure: bool) {
        if self.is_stale() {
            self.release();
            clear_active_if_gen(self.gen);
            return;
        }
        let delay_ms = {
            let mut st = self.state.borrow_mut();
            if st.stopped || st.failed || st.recreate_scheduled {
                return;
            }
            let delay = if is_attach_failure {
                st.retry_count = st.retry_count.saturating_add(1);
                if st.retry_count > MAX_ATTACH_RETRIES {
                    st.failed = true;
                    drop(st);
                    log_host_error(&format!(
                        "taskbar attach exceeded max retries ({MAX_ATTACH_RETRIES}); marking controller failed until next layout change"
                    ));
                    self.release();
                    clear_active_if_gen(self.gen);
                    return;
                }
                let shift = (st.retry_count - 1).min(3);
                (RECREATION_DELAY_MS << shift).min(5000)
            } else {
                st.retry_count = 0;
                RECREATION_DELAY_MS
            };
            st.recreate_scheduled = true;
            delay
        };

        self.release();

        let app_c = self.app.clone();
        let my_gen = self.gen;
        let expected_layout_rev = self.expected_layout_rev;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(delay_ms));
            if SHUTTING_DOWN.load(Ordering::Acquire)
                || BAR_GEN.load(Ordering::Acquire) != my_gen
                || LAYOUT_REV.load(Ordering::Acquire) != expected_layout_rev
            {
                return;
            }
            let _ = app_c.run_on_main_thread(move || {
                recreate_active_if_matches(my_gen, expected_layout_rev);
            });
        });
    }

    /// Synchronously hides & parks the window BEFORE `drop(host)`, drops `host`, then synchronously
    /// cloaks & hides the detached top-level HWND AFTER `drop(host)` and BEFORE `window.destroy()`.
    fn release(&self) {
        let (host, window, hwnd) = {
            let mut st = self.state.borrow_mut();
            st.attached_seen = false;
            st.revealed = false;
            let h = st.hwnd;
            st.hwnd = 0;
            st.win_epoch = BAR_WIN_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
            (st.host.take(), st.window.take(), h)
        };

        if hwnd != 0 {
            let _ = BAR_HWND.compare_exchange(hwnd, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
        if let Some(ref w) = window {
            if let Ok(mut g) = self.app.state::<AppState>().bar_label.lock() {
                if g.as_deref() == Some(w.label()) {
                    *g = None;
                }
            }
        }

        let monitors = collect_monitor_rects(&self.app);
        if let Some(ref w) = window {
            hide_and_park_window_offscreen(w, &monitors, true);
        }
        // Dropping TaskbarContentHost runs Deskband11Lib::Detach(). Because we hid before attaching,
        // _originalWindowStyle has WS_VISIBLE == 0, hwnd is parked 1x1 off-screen, AND the
        // WM_WINDOWPOSCHANGING subclass blocks any desktop-parented on-screen move or show.
        drop(host);
        if hwnd != 0 {
            let _ = hide_and_park_hwnd_offscreen(hwnd, &monitors, true);
        }
        if let Some(w) = window {
            let _ = w.destroy();
        }
    }

    fn stop(&self) {
        self.state.borrow_mut().stopped = true;
        self.release();
    }
}

fn finalize_create_outcome(bar: &Rc<HostedBar>, res: Result<(), String>, context: &str) {
    if let Err(err) = res {
        log_host_error(&format!("{context}: {err}"));
        if bar.is_stale() {
            bar.stop();
            clear_active_if_gen(bar.gen);
        } else {
            bar.schedule_recreation(true);
        }
    } else if bar.is_stale() {
        bar.stop();
        clear_active_if_gen(bar.gen);
    }
}

fn recreate_active_if_matches(my_gen: u64, expected_layout_rev: u64) {
    let maybe_bar = ACTIVE_BAR.with(|cell| {
        cell.borrow()
            .as_ref()
            .filter(|b| b.gen == my_gen && b.expected_layout_rev == expected_layout_rev)
            .cloned()
    });
    let Some(bar) = maybe_bar else {
        return;
    };
    {
        let mut st = bar.state.borrow_mut();
        st.recreate_scheduled = false;
        if st.stopped || st.failed {
            return;
        }
    }
    if bar.is_stale() {
        bar.stop();
        clear_active_if_gen(my_gen);
        return;
    }
    let res = bar.create();
    finalize_create_outcome(&bar, res, "taskbar recreation failed");
}

fn clear_active_if_gen(my_gen: u64) {
    ACTIVE_BAR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().map(|b| b.gen == my_gen).unwrap_or(false) {
            *slot = None;
        }
    });
}

pub(crate) fn teardown(app: &AppHandle) {
    BAR_GEN.fetch_add(1, Ordering::AcqRel);
    BAR_WIN_EPOCH.fetch_add(1, Ordering::AcqRel);
    BAR_HWND.store(0, Ordering::Relaxed);
    if let Ok(mut g) = app.state::<AppState>().bar_label.lock() {
        *g = None;
    }
    // Extract outside ACTIVE_BAR.with so no mutable RefCell borrow is held across Win32/WebView2 teardown.
    let old = ACTIVE_BAR.with(|cell| cell.borrow_mut().take());
    if let Some(old) = old {
        old.stop();
    }
}

pub(crate) fn start_or_replace(app: &AppHandle, cfg: &UserConfig, expected_layout_rev: u64) {
    if SHUTTING_DOWN.load(Ordering::Acquire)
        || LAYOUT_REV.load(Ordering::Acquire) != expected_layout_rev
    {
        return;
    }

    teardown(app);

    if SHUTTING_DOWN.load(Ordering::Acquire)
        || LAYOUT_REV.load(Ordering::Acquire) != expected_layout_rev
    {
        return;
    }

    let my_gen = BAR_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let seq = BAR_SEQ.with(|c| {
        let next = *c.borrow() + 1;
        *c.borrow_mut() = next;
        next
    });
    let base_label = format!("taskbar-s{seq}");
    let width = cfg.preferred_bar_width().max(40.0);
    let placement = placement_from_str(&cfg.placement);

    let bar = Rc::new(HostedBar {
        gen: my_gen,
        expected_layout_rev,
        app: app.clone(),
        base_label,
        options: TaskbarContentHostOptions {
            preferred_width: Some(width),
            preferred_height: Some(64.0),
            placement: Some(placement),
            allow_fixed_slot_resize: Some(true),
            animate_layout_changes: Some(false),
            track_taskbar_buttons: Some(true),
            track_notification_area: Some(true),
            ..Default::default()
        },
        state: RefCell::new(HostedBarState::default()),
    });

    ACTIVE_BAR.with(|cell| {
        *cell.borrow_mut() = Some(bar.clone());
    });

    let res = bar.create();
    finalize_create_outcome(&bar, res, "taskbar controller start error");
    mark_layout_rev_committed(expected_layout_rev);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_offscreen_park_point_avoids_all_monitors_including_negative_coords() {
        let monitors = vec![
            WinRect { left: 0, top: 0, right: 1920, bottom: 1080 },
            WinRect { left: -2560, top: -360, right: 0, bottom: 1080 },
            WinRect { left: 0, top: -1080, right: 1920, bottom: 0 },
        ];
        let (x, y) = compute_offscreen_park_point(&monitors, 488, 48);
        let rect = WinRect { left: x, top: y, right: x + 488, bottom: y + 48 };
        assert!(rect_outside_all_monitors(rect, &monitors));
        assert!(x >= -30000 && x + 488 <= 30000);
        assert!(y >= -30000 && y + 48 <= 30000);

        let extreme = vec![WinRect { left: -25000, top: -25000, right: -23080, bottom: -23920 }];
        let (ex, ey) = compute_offscreen_park_point(&extreme, 488, 48);
        let er = WinRect { left: ex, top: ey, right: ex + 488, bottom: ey + 48 };
        assert!(rect_outside_all_monitors(er, &extreme));
        assert!(ex >= -30000 && ex + 488 <= 30000);
        assert!(ey >= -30000 && ey + 48 <= 30000);

        // Even if the entire -30000..30000 space were hypothetically covered, fallback remains strictly within bounds.
        let giant = vec![WinRect { left: -30000, top: -30000, right: 30000, bottom: 30000 }];
        let (gx, gy) = compute_offscreen_park_point(&giant, 488, 48);
        assert!(gx >= -30000 && gx + 488 <= 30000);
        assert!(gy >= -30000 && gy + 48 <= 30000);
    }

    #[cfg(windows)]
    #[test]
    fn win32_production_warmup_dpi_detach_forced_visible_park_and_subclass_guard_proof() {
        #[link(name = "user32")]
        extern "system" {
            fn CreateWindowExW(
                ex_style: u32,
                class_name: *const u16,
                window_name: *const u16,
                style: u32,
                x: i32,
                y: i32,
                width: i32,
                height: i32,
                parent: isize,
                menu: isize,
                instance: isize,
                param: *mut std::ffi::c_void,
            ) -> isize;
            fn SetParent(child: isize, new_parent: isize) -> isize;
            fn SetWindowLongW(hwnd: isize, index: i32, new_long: i32) -> i32;
            fn DestroyWindow(hwnd: isize) -> i32;
        }

        const WS_POPUP: u32 = 0x8000_0000;
        const WS_CHILD: u32 = 0x4000_0000;
        const WS_VISIBLE: u32 = 0x1000_0000;
        const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
        const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
        const GWL_STYLE: i32 = -16;
        const GA_PARENT: u32 = 1;
        const SW_HIDE: i32 = 0;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        const SWP_FRAMECHANGED: u32 = 0x0020;
        const SWP_SHOWWINDOW: u32 = 0x0040;

        let cls: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let empty: Vec<u16> = "\0".encode_utf16().collect();
        let monitors = vec![WinRect { left: 0, top: 0, right: 1920, bottom: 1080 }];

        let parent = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                cls.as_ptr(),
                empty.as_ptr(),
                WS_POPUP,
                0,
                1032,
                1920,
                48,
                0,
                0,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(parent, 0);

        let create_popup = || -> isize {
            let h = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    cls.as_ptr(),
                    empty.as_ptr(),
                    WS_POPUP,
                    -24000,
                    -24000,
                    324,
                    48,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(h, 0);
            h
        };

        let attach_to_parent = |h: isize| unsafe {
            let _ = SetParent(h, parent);
            SetWindowLongW(h, GWL_STYLE, (WS_CHILD | WS_VISIBLE) as i32);
            assert_eq!(GetAncestor(h, GA_PARENT), parent);
            assert_eq!(GetParent(h), parent);
            assert_ne!(
                SetWindowPos(h, 0, 320, 0, 324, 48, SWP_NOZORDER | SWP_NOACTIVATE),
                0
            );
        };

        // --- 1. NEGATIVE CONTROL: old visible-before-attach sequence reproduces (320, 0) VISIBLE flash ---
        let bad = create_popup();
        attach_to_parent(bad);
        unsafe {
            ShowWindow(bad, SW_HIDE);
            SetWindowLongW(bad, GWL_STYLE, WS_POPUP as i32);
            SetWindowPos(
                bad,
                0,
                0,
                0,
                0,
                0,
                SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
            SetWindowLongW(bad, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as i32);
            SetParent(bad, 0);
            SetWindowPos(
                bad,
                0,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
            let vis = IsWindowVisible(bad);
            let mut r = WinRect::default();
            assert_ne!(GetWindowRect(bad, &mut r), 0);
            ShowWindow(bad, SW_HIDE);
            DestroyWindow(bad);
            assert_ne!(vis, 0, "negative control must reproduce WS_VISIBLE restore");
            assert_eq!(r.top, 0, "negative control must reproduce y=0 top-of-screen jump");
            assert_eq!(r.left, 320);
        }

        // --- 2. PRODUCTION WARM-UP + DPI DETACH PROOF ---
        // Run the ACTUAL production warmup_hwnd_then_verify_hidden(), capture the REAL post-warmup
        // GWL_STYLE (just like Deskband11Lib::AttachCore()), attach, then simulate native DLL DPI Detach
        // restoring that exact captured style WITHOUT pre-parking!
        let dpi_h = create_popup();
        let mut shown_during_warmup = false;
        warmup_hwnd_then_verify_hidden(dpi_h, &monitors, 324, 48, || {
            shown_during_warmup = true;
        })
        .expect("production warmup must succeed and leave window hidden");
        assert!(shown_during_warmup);
        let captured_orig_style = unsafe { GetWindowLongW(dpi_h, GWL_STYLE) };
        assert_eq!(
            (captured_orig_style as u32) & WS_VISIBLE,
            0,
            "captured _originalWindowStyle must have WS_VISIBLE == 0"
        );
        attach_to_parent(dpi_h);
        unsafe {
            ShowWindow(dpi_h, SW_HIDE);
            SetWindowLongW(dpi_h, GWL_STYLE, captured_orig_style);
            SetParent(dpi_h, 0);
            SetWindowPos(
                dpi_h,
                0,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
            assert_eq!(
                IsWindowVisible(dpi_h),
                0,
                "restoring production captured _originalWindowStyle must NEVER show window"
            );
            DestroyWindow(dpi_h);
        }

        // --- 3. FORCED VISIBLE RESTORATION + PRE-PARKING PROOF ---
        // Even if Detach() explicitly forced WS_VISIBLE = 1, pre-parking keeps the window 1x1 strictly
        // off-screen mid-detach, and post-detach parking hides it before DestroyWindow.
        let parked = create_popup();
        attach_to_parent(parked);
        assert!(hide_and_park_hwnd_offscreen(parked, &monitors, true));
        unsafe {
            SetWindowLongW(parked, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as i32);
            SetParent(parked, 0);
            SetWindowPos(
                parked,
                0,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
            let mut mid = WinRect::default();
            assert_ne!(GetWindowRect(parked, &mut mid), 0);
            assert!(rect_is_strictly_offscreen(mid));
            assert!(rect_outside_all_monitors(mid, &monitors));
            assert_eq!(mid.right - mid.left, 1);
            assert_eq!(mid.bottom - mid.top, 1);
        }
        assert!(hide_and_park_hwnd_offscreen(parked, &monitors, true));
        unsafe {
            assert_eq!(IsWindowVisible(parked), 0);
            DestroyWindow(parked);
        }

        // --- 4. EXPLORER RECREATION / FAILED REPARENT WM_WINDOWPOSCHANGING SUBCLASS PROOF ---
        // Install our production WM_WINDOWPOSCHANGING subclass on a desktop-parented visible window
        // (simulating surviving HWND during Explorer recreation RefreshLayout or failed SetParent)
        // and attempt Deskband11Lib::ApplyLayoutSnapshot() SetWindowPos(320, 0, 324, 48, SWP_SHOWWINDOW).
        // The subclass MUST synchronously hide it AND refuse the on-screen move!
        let guarded = create_popup();
        assert!(install_desktop_flash_guard(guarded));
        unsafe {
            // Even if WS_VISIBLE were somehow set on a desktop-parented window...
            SetWindowLongW(guarded, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as i32);
            // Simulate ApplyLayoutSnapshot trying to move to (320, 0) and show on desktop
            let _ = SetWindowPos(
                guarded,
                0,
                320,
                0,
                324,
                48,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
            assert_eq!(
                IsWindowVisible(guarded),
                0,
                "WM_WINDOWPOSCHANGING guard must synchronously hide desktop-parented bar"
            );
            let mut gr = WinRect::default();
            assert_ne!(GetWindowRect(guarded, &mut gr), 0);
            assert!(
                rect_is_strictly_offscreen(gr),
                "WM_WINDOWPOSCHANGING guard must block moving desktop-parented bar onto screen: {gr:?}"
            );
            // Also verify SWP_NOSIZE move that partially overlaps primary monitor ((-100, 0) with width 324 -> right=224!)
            let _ = SetWindowPos(
                guarded,
                0,
                -100,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
            );
            let mut gr2 = WinRect::default();
            assert_ne!(GetWindowRect(guarded, &mut gr2), 0);
            assert!(
                rect_is_strictly_offscreen(gr2),
                "WM_WINDOWPOSCHANGING guard must check actual width/height on SWP_NOSIZE partial overlap: {gr2:?}"
            );
            DestroyWindow(guarded);
            DestroyWindow(parent);
        }
    }
}
