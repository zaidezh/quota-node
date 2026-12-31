#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

#[cfg(all(windows, target_arch = "x86_64"))]
mod adapter;
mod app;
mod autostart;
mod chart_canvas;
#[cfg(test)]
#[path = "../patches/gpui_platform_windows/src/frame_demand.rs"]
mod frame_demand;
mod graphics_guard;
mod heatmap_canvas;
mod forecast;
mod ipc;
mod knurled_fader;
mod kpi;
mod lanes;
mod layout_plan;
mod motion;
mod observe;
mod paint;
#[cfg(test)]
#[path = "../patches/gpui_renderer_d3d11/src/recovery.rs"]
mod recovery;
mod settings_store;
pub mod taskbar;
mod ui_stall;

use app::QuotaGpuiApp;
use gpui_kit::*;

fn main() {
    if std::env::var_os("GPUI_DISABLE_DIRECT_COMPOSITION").is_none() {
        // SAFETY: before the diagnostics workers or any other threads start.
        unsafe { std::env::set_var("GPUI_DISABLE_DIRECT_COMPOSITION", "1") };
    }
    observe::init();
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::HiDpi::*;
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let enable_shell = !cfg!(test)
        && std::env::var_os("QUOTA_GPUI_NO_SHELL").is_none()
        && !std::env::args_os().any(|arg| arg == "--no-shell");
    let store = settings_store::SettingsStore::load();
    let prefs = store.current();
    let hidden = enable_shell && std::env::args_os().any(|arg| arg == "--hidden");
    let graphics = std::rc::Rc::new(graphics_guard::GraphicsGuard::begin(
        settings_store::directory(),
        prefs.developer.crash_guard_enabled
            && prefs.performance.hardware_accel
            && prefs.performance.gpu_preference != "warp",
    ));
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let preference = if graphics.fallback_active || !prefs.performance.hardware_accel {
            "warp"
        } else {
            &prefs.performance.gpu_preference
        };
        if matches!(preference, "igpu" | "dgpu" | "warp") {
            adapter::select(preference);
        }
    }
    gpui_kit::application().run(move |cx: &mut App| {
        gpui_kit::init(cx);
        let shutdown_guard = graphics.clone();
        cx.on_app_quit(move |_| {
            observe::shutdown();
            taskbar::shutdown_occupancy();
            if !std::thread::panicking() {
                shutdown_guard.disarm();
            }
            std::future::ready(())
        })
        .detach();
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                appears_transparent: true,
                ..Default::default()
            }),
            show: !hidden,
            focus: !hidden,
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1240.), px(760.)),
                cx,
            ))),
            window_min_size: Some(size(px(layout_plan::MIN_W), px(layout_plan::MIN_H))),
            ..Default::default()
        };
        let opening = gpui_kit::open_window(options, cx, move |window, cx| {
            if !hidden {
                window.activate_window();
            }
            window.set_window_title("Quota Node 0.9");
            let app = cx.new(|cx| QuotaGpuiApp::new(window, cx, store, graphics, enable_shell));
            let weak = app.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                weak.upgrade()
                    .is_none_or(|app| app.read(cx).should_close(window))
            });
            app
        });
        cx.spawn(async move |cx| {
            if opening.await.is_err() {
                observe::fatal();
                cx.update(|cx| cx.quit());
            } else {
                observe::running();
            }
        })
        .detach();
    });
    observe::shutdown();
}
