mod config;
mod ipc_client;
mod telemetry;

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use config::UserConfig;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent,
};
use tauri_plugin_deskband11lib::{
    taskbar_window_builder, HostEvent, TaskbarContentHostOptions, TaskbarContentPlacement,
    TaskbarWindowController, TaskbarWindowHandle,
};
use telemetry::{CachedExtras, HistoryBundle, TelemetrySnapshot};

const FLYOUT_HEIGHT_DETAILED: f64 = 368.0;
const FLYOUT_HEIGHT_COMPACT: f64 = 376.0;

thread_local! {
    static ACTIVE_BAR_HANDLE: RefCell<Option<TaskbarWindowHandle<tauri::Wry>>> = const { RefCell::new(None) };
    static BAR_SEQ: RefCell<u64> = const { RefCell::new(0) };
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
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
    fn SetWindowsHookExW(
        id_hook: i32,
        lpfn: unsafe extern "system" fn(i32, usize, isize) -> isize,
        hmod: isize,
        dw_thread_id: u32,
    ) -> isize;
    fn CallNextHookEx(hhk: isize, n_code: i32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(lp_msg: *mut WinMsg, hwnd: isize, min: u32, max: u32) -> i32;
}

static BAR_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_APP: OnceLock<AppHandle> = OnceLock::new();

#[cfg(windows)]
fn sync_bar_hit_rect(win: &WebviewWindow) {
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
unsafe extern "system" fn low_level_mouse_proc(code: i32, wparam: usize, lparam: isize) -> isize {
    const WM_LBUTTONUP: usize = 0x0202;
    if code >= 0 && wparam == WM_LBUTTONUP && lparam != 0 {
        let info = &*(lparam as *const MsllHookStruct);
        let target_hwnd = BAR_HWND.load(Ordering::Relaxed);
        let tray_hwnd = TRAY_HWND.load(Ordering::Relaxed);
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
                            do_toggle_flyout(&app_c);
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
    std::thread::spawn(|| unsafe {
        const WH_MOUSE_LL: i32 = 14;
        let hmod = GetModuleHandleW(std::ptr::null());
        let _hook = SetWindowsHookExW(WH_MOUSE_LL, low_level_mouse_proc, hmod, 0);
        let mut msg = WinMsg::default();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {}
    });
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
fn notify_webview_position(win: &WebviewWindow) {
    let _ = win.with_webview(|wv| unsafe {
        let _ = wv.controller().NotifyParentWindowPositionChanged();
    });
}

#[cfg(not(windows))]
fn notify_webview_position(_win: &WebviewWindow) {}

#[cfg(windows)]
fn set_window_cloaked(win: &WebviewWindow, cloaked: bool) {
    if let Ok(hwnd) = win.hwnd() {
        let h = hwnd.0 as isize;
        unsafe {
            // DWMWA_TRANSITIONS_FORCEDISABLED = 3 -> 1 (disable show/hide/reparent animations)
            let disable_transitions: u32 = 1;
            DwmSetWindowAttribute(
                h,
                3,
                (&disable_transitions as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            // DWMWA_CLOAK = 13 -> 1 keeps HWND WS_VISIBLE for WebView2 init while 100% invisible on screen!
            let val: u32 = if cloaked { 1 } else { 0 };
            DwmSetWindowAttribute(
                h,
                13,
                (&val as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

#[cfg(not(windows))]
fn set_window_cloaked(_win: &WebviewWindow, _cloaked: bool) {}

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

struct AppState {
    latest: Arc<Mutex<TelemetrySnapshot>>,
    extras: Arc<Mutex<CachedExtras>>,
    config: Arc<Mutex<UserConfig>>,
    client: reqwest::Client,
    last_flyout_blur: Mutex<Option<Instant>>,
    last_flyout_show: Mutex<Option<Instant>>,
    bar_label: Mutex<Option<String>>,
}

fn placement_from_str(s: &str) -> TaskbarContentPlacement {
    match s {
        "left_start" => TaskbarContentPlacement::BeforeStartButton,
        "left_edge" => TaskbarContentPlacement::LeftEdge,
        "auto" => TaskbarContentPlacement::Auto,
        _ => TaskbarContentPlacement::BeforeNotificationArea,
    }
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

fn spawn_taskbar_controller(app: &AppHandle, cfg: &UserConfig) {
    ACTIVE_BAR_HANDLE.with(|cell| {
        if let Some(old) = cell.borrow_mut().take() {
            if let Some(old_win) = old.window() {
                set_window_cloaked(&old_win, true);
            }
            old.stop();
        }
    });

    let seq = BAR_SEQ.with(|c| {
        let next = *c.borrow() + 1;
        *c.borrow_mut() = next;
        next
    });
    let base_label = format!("taskbar-s{seq}");
    let width = cfg.preferred_bar_width();
    let placement = placement_from_str(&cfg.placement);

    let handle_for_ev = app.clone();
    let res = TaskbarWindowController::new(app, base_label, move |app, label| {
        if let Ok(mut g) = app.state::<AppState>().bar_label.lock() {
            *g = Some(label.to_string());
        }
        let win = taskbar_window_builder(app, label, WebviewUrl::App("index.html?view=bar".into()))
            .position(-32000.0, -32000.0)
            .transparent(true)
            .build()?;
        // Disable DWM show/reparent animations without cloaking so WebView2 initializes its surface cleanly.
        set_window_cloaked(&win, false);
        #[cfg(windows)]
        sync_bar_hit_rect(&win);
        Ok(win)
    })
    .options(TaskbarContentHostOptions {
        preferred_width: Some(width),
        preferred_height: Some(64.0),
        placement: Some(placement),
        allow_fixed_slot_resize: Some(true),
        animate_layout_changes: Some(false),
        track_taskbar_buttons: Some(true),
        track_notification_area: Some(true),
        ..Default::default()
    })
    .on_event(move |win, ev| match ev {
        HostEvent::Attached | HostEvent::ContentBoundsChanged { .. } => {
            notify_webview_position(win);
            #[cfg(windows)]
            sync_bar_hit_rect(win);
            let win_c = win.clone();
            let app_c = handle_for_ev.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(220));
                let _ = app_c.run_on_main_thread(move || {
                    notify_webview_position(&win_c);
                    #[cfg(windows)]
                    sync_bar_hit_rect(&win_c);
                });
            });
        }
        _ => {}
    })
    .start();

    if let Ok(h) = res {
        ACTIVE_BAR_HANDLE.with(|cell| {
            *cell.borrow_mut() = Some(h);
        });
    }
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

/// Atomically position & size the flyout in ONE Win32 SetWindowPos call, then show cleanly via Tauri (zero jitter, synced state).
fn position_and_show_flyout(app: &AppHandle, flyout: &WebviewWindow) {
    let scale = flyout.scale_factor().unwrap_or(1.0);
    let cfg = app
        .state::<AppState>()
        .config
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let bar_rect = app
        .state::<AppState>()
        .bar_label
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .and_then(|lbl| app.get_webview_window(&lbl))
        .and_then(|w| get_window_screen_rect(&w));

    let logical_h = if cfg.mode == "compact" {
        FLYOUT_HEIGHT_COMPACT
    } else {
        FLYOUT_HEIGHT_DETAILED
    };
    let fh = (logical_h * scale).round() as i32;

    let fw = if let Some(r) = bar_rect {
        (r.right - r.left).max((388.0 * scale).round() as i32)
    } else {
        (cfg.preferred_bar_width().max(388.0) * scale).round() as i32
    };

    let monitor = app
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| flyout.current_monitor().ok().flatten());

    let (target_x, target_y) = if let Some(mon) = monitor {
        let wa = mon.work_area();
        let wa_left = wa.position.x;
        let wa_top = wa.position.y;
        let wa_right = wa.position.x + wa.size.width as i32;
        let wa_bottom = wa.position.y + wa.size.height as i32;

        let x = if let Some(r) = bar_rect {
            r.left.clamp(wa_left, (wa_right - fw).max(wa_left))
        } else if cfg.placement == "right" {
            (wa_right - fw).max(wa_left)
        } else {
            wa_left
        };

        let y = if let Some(r) = bar_rect {
            if r.top >= wa_bottom - 4 {
                (r.top - fh).max(wa_top)
            } else {
                (wa_bottom - fh).max(wa_top)
            }
        } else {
            (wa_bottom - fh).max(wa_top)
        };
        (x, y)
    } else {
        (0, 0)
    };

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

fn do_toggle_flyout(app: &AppHandle) {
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
            if ts.elapsed() < Duration::from_millis(200) {
                return;
            }
        }
    }

    if let Ok(mut guard) = app.state::<AppState>().last_flyout_show.lock() {
        *guard = Some(Instant::now());
    }

    position_and_show_flyout(app, &flyout);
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
fn get_config(state: State<'_, AppState>) -> UserConfig {
    state.config.lock().map(|g| g.clone()).unwrap_or_default()
}

#[tauri::command]
async fn update_config(
    app: AppHandle,
    state: State<'_, AppState>,
    mut new_config: UserConfig,
) -> Result<UserConfig, String> {
    new_config.sanitize();
    let (layout_changed, material_changed, peer_mode_changed) = {
        let mut guard = state.config.lock().map_err(|_| "lock poisoned")?;
        let lc = guard.mode != new_config.mode || guard.placement != new_config.placement;
        let mc = guard.material != new_config.material;
        let pc = guard.peer_sync_mode != new_config.peer_sync_mode;
        *guard = new_config.clone();
        (lc, mc, pc)
    };
    config::save_config(&new_config);
    let _ = app.emit("config-updated", &new_config);
    if peer_mode_changed {
        let cl = state.client.clone();
        let pm = new_config.peer_sync_mode.clone();
        tauri::async_runtime::spawn(async move {
            telemetry::push_peer_sync_mode(&cl, &pm).await;
        });
    }

    if let Ok(mut snap_g) = state.latest.lock() {
        for acc in &mut snap_g.accounts {
            if acc.id == "openai" {
                acc.name = new_config.openai_name.clone();
            } else if acc.id == "google" {
                acc.name = new_config.google_name.clone();
            }
        }
        let _ = app.emit("telemetry-update", &*snap_g);
    }

    if material_changed {
        let app_c = app.clone();
        let mat = new_config.material.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(fly) = app_c.get_webview_window("flyout") {
                apply_flyout_material(&fly, &mat);
            }
        });
    }

    if layout_changed {
        let app_c = app.clone();
        let cfg_c = new_config.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(fly) = app_c.get_webview_window("flyout") {
                hide_flyout_win(&app_c, &fly);
            }
            spawn_taskbar_controller(&app_c, &cfg_c);
        });
    }

    Ok(new_config)
}

#[tauri::command]
async fn toggle_flyout(app: AppHandle) {
    let app_c = app.clone();
    let _ = app.run_on_main_thread(move || {
        do_toggle_flyout(&app_c);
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
    let (snap, new_ex) = telemetry::trigger_force_refresh(&state.client, &cfg, &ex).await;
    if let Some(error) = &snap.error {
        return Err(error.clone());
    }
    if let Some(e) = new_ex {
        if let Ok(mut eg) = state.extras.lock() {
            *eg = e;
        }
    }
    if let Ok(mut guard) = state.latest.lock() {
        *guard = snap.clone();
    }
    let _ = app.emit("telemetry-update", &snap);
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

    tauri::Builder::default()
        .plugin(tauri_plugin_deskband11lib::init())
        .manage(AppState {
            latest: shared_latest.clone(),
            extras: shared_extras.clone(),
            config: shared_cfg.clone(),
            client: client.clone(),
            last_flyout_blur: Mutex::new(None),
            last_flyout_show: Mutex::new(None),
            bar_label: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            get_telemetry,
            get_history,
            get_config,
            update_config,
            toggle_flyout,
            hide_flyout,
            open_dashboard,
            force_refresh,
            node_api_request,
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
            .inner_size(initial_cfg.preferred_bar_width(), FLYOUT_HEIGHT_DETAILED)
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

            // 2. Windows 11 Inline Taskbar Master Card
            #[cfg(windows)]
            start_taskbar_click_hook(handle.clone());
            spawn_taskbar_controller(app.handle(), &initial_cfg);

            // 3. System Tray Fallback & Quick Controls (100% pure Tauri — no external browser)
            let i_toggle = MenuItem::with_id(app, "toggle", "展开 / 收起面板", true, None::<&str>)?;
            let i_dash = MenuItem::with_id(app, "open_dash", "打开完整仪表盘", true, None::<&str>)?;
            let i_refresh = MenuItem::with_id(app, "refresh", "立即对账刷新", true, None::<&str>)?;
            let i_sep1 = PredefinedMenuItem::separator(app)?;
            let i_pos_r = MenuItem::with_id(
                app,
                "pos_right",
                "位置：右侧托盘前（默认）",
                true,
                None::<&str>,
            )?;
            let i_pos_ls = MenuItem::with_id(
                app,
                "pos_left_start",
                "位置：左侧靠开始菜单",
                true,
                None::<&str>,
            )?;
            let i_pos_le =
                MenuItem::with_id(app, "pos_left_edge", "位置：最左端", true, None::<&str>)?;
            let i_sep2 = PredefinedMenuItem::separator(app)?;
            let i_quit = MenuItem::with_id(app, "quit", "退出 Quota Bar", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &i_toggle, &i_dash, &i_refresh, &i_sep1, &i_pos_r, &i_pos_ls, &i_pos_le,
                    &i_sep2, &i_quit,
                ],
            )?;

            let tray_builder = TrayIconBuilder::with_id("main-tray")
                .tooltip("Quota Bar · 左键展开面板 / 右键菜单")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    let id = event.id().as_ref();
                    match id {
                        "toggle" => do_toggle_flyout(app),
                        "open_dash" => do_open_dashboard(app),
                        "refresh" => {
                            let app_c = app.clone();
                            tauri::async_runtime::spawn(async move {
                                let st = app_c.state::<AppState>();
                                let cfg = st.config.lock().map(|g| g.clone()).unwrap_or_default();
                                let ex = st.extras.lock().map(|g| g.clone()).unwrap_or_default();
                                let (snap, new_ex) =
                                    telemetry::trigger_force_refresh(&st.client, &cfg, &ex).await;
                                if let Some(e) = new_ex {
                                    if let Ok(mut eg) = st.extras.lock() {
                                        *eg = e;
                                    }
                                }
                                if let Ok(mut g) = st.latest.lock() {
                                    *g = snap.clone();
                                }
                                let _ = app_c.emit("telemetry-update", &snap);
                            });
                        }
                        "pos_right" | "pos_left_start" | "pos_left_edge" => {
                            let next_pos = match id {
                                "pos_left_start" => "left_start",
                                "pos_left_edge" => "left_edge",
                                _ => "right",
                            };
                            let cfg_opt = {
                                let st = app.state::<AppState>();
                                let mut res = None;
                                if let Ok(mut g) = st.config.lock() {
                                    g.placement = next_pos.to_string();
                                    config::save_config(&g);
                                    res = Some(g.clone());
                                }
                                res
                            };
                            if let Some(cfg_c) = cfg_opt {
                                let _ = app.emit("config-updated", &cfg_c);
                                spawn_taskbar_controller(app, &cfg_c);
                            }
                        }
                        "quit" => {
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        do_toggle_flyout(tray.app_handle());
                    }
                });

            let tray_builder = if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder.icon(icon)
            } else {
                tray_builder
            };
            let _tray = tray_builder.build(app)?;

            // Sync saved peer_sync_mode to daemon on boot
            let boot_cl = client.clone();
            let boot_pm = initial_cfg.peer_sync_mode.clone();
            tauri::async_runtime::spawn(async move {
                telemetry::push_peer_sync_mode(&boot_cl, &boot_pm).await;
            });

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
                    let (snap, opt_ex) =
                        telemetry::fetch_fast_telemetry(&poll_client, &cfg, &ex).await;
                    if let Some(new_ex) = opt_ex {
                        if let Ok(mut eg) = poll_extras.lock() {
                            *eg = new_ex;
                        }
                    }
                    if let Ok(mut guard) = poll_latest.lock() {
                        *guard = snap.clone();
                    }
                    let _ = poll_handle.emit("telemetry-update", &snap);

                    let period = Duration::from_secs(cfg.refresh_sec.clamp(1, 30));
                    let next_tick = tick_start + period;
                    let now_t = tokio::time::Instant::now();
                    if next_tick > now_t {
                        tokio::time::sleep_until(next_tick).await;
                    }
                }
            });

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Quota Bar");
}
