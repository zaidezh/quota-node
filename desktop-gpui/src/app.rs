use crate::taskbar::{
    CompressionTier, PoolReading, ShellEvent, TaskbarEngine, TaskbarPlacement, TaskbarRuntime,
    TaskbarSnapshot, TaskbarStyle, TrayStyle,
};
use crate::{
    graphics_guard::GraphicsGuard,
    heatmap_canvas::{self, Heatmap},
    ipc::{self, History, Live, Policy, Telemetry, Update},
    kpi::{self, Density},
    motion::{Mode, PaintMeter, WandMetrics, WandStyle},
    paint::*,
    settings_store::{AppSettings, SettingsStore},
    ui_stall,
};
use chrono::Local;
mod bars;
mod hints;
use crate::lanes::{self, CARD_WIDTH, DOCK, GAP, LaneWindow};
use bars::Menu;
use hints::{FollowHint, Hints};
#[path = "breakdown.rs"]
mod breakdown;
#[path = "pages/mod.rs"]
mod pages;
use crate::chart_canvas::{
    AxisMode, BucketDensity, BucketOptions, PreparedSeries, choose_bucket_sec, fmt_bucket_label,
};
use crate::{chart_canvas::Viewport, ipc::Command};
use ipc::diagnostics::{Action as DiagnosticAction, Reply as DiagnosticReply};
use chart_surface::Change;
use pages::settings::{Field, Inputs};
use serde_json::{Value, json};

#[path = "chart_surface.rs"]
mod chart_surface;
#[path = "cursor_fx.rs"]
mod cursor_fx;
use chart_surface::ChartSurface;
use gpui_kit::{prelude::FluentBuilder, *};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, mpsc::Sender},
    time::Instant,
};

use crate::layout_plan::{
    self, BANNER_HEIGHT, DrawerMode, LayoutInput, LayoutPlan, STATUS_HEIGHT, TITLE_HEIGHT,
};
const TOOLBAR_HEIGHT: f32 = 36.;
const BODY_PAD: f32 = 6.;

pub(crate) struct Hint(pub String);
impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .p(px(8.))
            .rounded(px(5.))
            .bg(rgb(CONTROL))
            .border_1()
            .border_color(rgb(LINE))
            .font_family(UI)
            .text_size(px(12.))
            .text_color(rgb(TEXT))
            .children(self.0.lines().map(|line| div().child(line.to_owned())))
    }
}

// A chart click ends the gesture. Only range selections survive a scope change.
fn chart_scope(mut v: Viewport) -> Viewport {
    v.pinned_frac = None;
    v
}

#[core::prelude::v1::test]
fn chart_click_discards_pin_without_changing_zoom_or_range() {
    let mut v = Viewport::default();
    v.set(0.2, 0.8);
    v.pinned_frac = Some(0.4);
    let result = chart_scope(v);
    assert_eq!(result.pinned_frac, None);
    assert_eq!(
        (result.view_start, result.view_end),
        (v.view_start, v.view_end)
    );
    v.selection = Some((0.3, 0.5));
    assert_eq!(chart_scope(v).selection, v.selection);
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Quota,
    Mesh,
    Models,
    Components,
    Settings,
    Diagnostics,
}
const PAGES: [Page; 6] = [
    Page::Quota,
    Page::Mesh,
    Page::Models,
    Page::Components,
    Page::Settings,
    Page::Diagnostics,
];
#[derive(Clone, Copy, PartialEq)]
enum QuotaView {
    Overlay,
    Buckets,
    Heatmap,
}
#[derive(Clone, Copy)]
enum Choice {
    Axis(AxisMode),
    Detail(usize),
    BucketSize(BucketDensity),
    Show5h,
    AutoZoom,
    View(QuotaView),
    Page(Page),
    Dev,
    Menu(Menu),
    Collapse,
    MoveLane(usize, isize),
    PageLanes(isize),
    Anomalies,
    Full,
    Hours(u16),
    Focus(f64, f64),
    Drawer,
    Peer(&'static str),
    Preview(usize),
    RadarPreview,
    Onboard(pages::onboarding::Action),
    Radar(pages::radar::Action),
    Updater(pages::updater::Action),
    Setting(usize),
    Refresh,
    Pause,
    Fetch,
    ExportZip,
    RecordDiagnostics,
    OpenLogs,
    OpenZip,
    Copy,
    Eco,
    Claude,
    Pace(u64),
    Mode(Mode),

    Pool(usize),
    Hud,
    Settings(pages::settings::Action),
    WandStyle(WandStyle),
    Probe,
    Replay,
    BenchLoop,
}

#[derive(Default)]
struct DiagnosticsPanel {
    polling: bool,
    refreshed: Option<Instant>,
    exporting: bool,
    recording_pending: bool,
    status: Option<ipc::diagnostics::Status>,
    file: Option<ipc::diagnostics::Export>,
    message: String,
}
impl DiagnosticsPanel {
    fn apply(&mut self, reply: DiagnosticReply) {
        match reply {
            DiagnosticReply::Status(status) => {
                self.polling = false;
                self.refreshed = Some(Instant::now());
                self.status = Some(status);
            }
            DiagnosticReply::Recorded(result) => {
                self.recording_pending = false;
                if let Err(reason) = result {
                    self.message = format!("录制设置失败 · {reason}");
                }
            }
            DiagnosticReply::Exported(result) => {
                self.exporting = false;
                match result {
                    Ok(file) => self.file = Some(file),
                    Err(reason) => self.message = format!("导出失败 · {reason}"),
                }
            }
            DiagnosticReply::Opened(false) => self.message = "目录不存在或无法安全打开".into(),
            DiagnosticReply::Opened(true) => {}
        }
    }
}

pub struct QuotaGpuiApp {
    explicit_quit: bool,
    shell: Option<TaskbarRuntime>,
    settings_store: SettingsStore,
    graphics: Rc<GraphicsGuard>,
    prefs: AppSettings,
    inherited_names: [String; 3],
    query: String,
    composition: String,
    hidden_since: Option<Instant>,
    searching: bool,
    feedback: String,
    settings_scroll: ScrollHandle,
    focus: FocusHandle,
    _visibility: Subscription,
    control: Sender<Command>,
    visible: bool,
    bucket_options: BucketOptions,
    show_faders: bool,
    view: QuotaView,
    page: Page,
    dev_mode: bool,
    menu: Option<Menu>,
    pending_pace: Option<crate::forecast::PendingWindow>,
    rail: bars::Rail,
    plan: LayoutPlan,
    lanes: LaneWindow,
    show_anomalies: bool,
    last_chart: QuotaView,
    viewport: Viewport,
    heat_hours: u16,
    chart_viewport: Viewport,
    show_breakdown: bool,
    preview: usize,
    onboarding_open: bool,
    onboarding_draft: pages::onboarding::OnboardingDraft,
    radar_preview: bool,
    strip_images: RefCell<Option<(TaskbarSnapshot, u32, Vec<Arc<Image>>)>>,
    radar: Option<Box<ipc::ResetRadarFull>>,
    radar_saving: bool,
    radar_ack_pending: Option<ipc::ResetRadarLive>,
    inputs: Inputs,
    network: pages::mesh::Network,
    compacting: bool,
    updater: pages::updater::Panel,
    radar_edit: Option<String>,
    setting: usize,
    paused: bool,
    events: Vec<Value>,
    events_error: bool,
    bundle: String,
    diagnostics: DiagnosticsPanel,
    notice: &'static str,
    anomalies: Vec<(f64, String)>,
    mode: Mode,
    density: Density,
    pool: usize,
    dev_hud: bool,
    mica: bool,
    names: [String; 3],
    live: Box<Live>,
    rtt: Option<f64>,
    telemetry: Option<Telemetry>,
    history: Arc<History>,
    history_error: bool,
    expanded: bool,
    detail: usize,
    surface: Entity<ChartSurface>,
    sections: [Entity<Section>; 9],
    hints: Entity<Hints>,
    cursor: Entity<cursor_fx::CursorFx>,
    client_cursor: gpui_platform_windows::ClientCursor,
    bench_loop: bool,
    wand_style: WandStyle,
    show_probe: bool,
    wand_metrics: Rc<Cell<WandMetrics>>,
    paint_meter: Rc<RefCell<PaintMeter>>,
}

fn should_hide_on_close(
    explicit_quit: bool,
    close_to_tray: bool,
    restore_surface_ready: bool,
) -> bool {
    !explicit_quit && close_to_tray && restore_surface_ready
}

#[cfg(test)]
mod close_tests {
    use super::should_hide_on_close;
    #[test]
    fn shell_without_a_ready_restore_surface_allows_close() {
        assert!(!should_hide_on_close(false, true, false));
    }

    #[test]
    fn ready_surface_allows_hiding_only_on_regular_close_with_preference_enabled() {
        assert!(should_hide_on_close(false, true, true));
        assert!(!should_hide_on_close(true, true, true));
        assert!(!should_hide_on_close(false, false, true));
    }
}

fn main_hwnd(window: &Window) -> Option<windows_sys::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as _),
        _ => None,
    }
}

fn show_main_window(window: &mut Window) {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    if let Some(hwnd) = main_hwnd(window) {
        unsafe { ShowWindowAsync(hwnd, SW_SHOW) };
    }
    window.activate_window();
}

fn after_visible_frame(window: &mut Window, guard: Rc<GraphicsGuard>) {
    window.on_next_frame(move |window, _| {
        if window.is_visible() {
            window.on_next_frame(move |window, _| {
                if window.is_visible() {
                    guard.disarm();
                }
            });
            window.refresh();
        }
    });
}
impl QuotaGpuiApp {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        settings_store: SettingsStore,
        graphics: Rc<GraphicsGuard>,
        enable_shell: bool,
    ) -> Self {
        let prefs = settings_store.current();
        #[cfg(not(test))]
        let prefs = if enable_shell {
            crate::autostart::reconcile_startup(&settings_store, prefs)
        } else {
            prefs
        };
        let shell =
            (enable_shell && !cfg!(test) && std::env::var_os("QUOTA_GPUI_NO_SHELL").is_none())
                .then(|| {
                    let (tx, rx) = async_channel::unbounded();
                    cx.spawn_in(window, async move |this, cx| {
                        while let Ok(event) = rx.recv().await {
                            if this
                                .update_in(cx, |app, window, cx| app.shell_event(event, window, cx))
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                    TaskbarRuntime::start((&prefs.taskbar_tray).into(), tx)
                });
        if let Some(specs) = window.gpu_specs() {
            graphics.report_adapter(specs.is_software_emulated);
        }
        after_visible_frame(window, graphics.clone());
        window.set_window_title(concat!("Quota Node · ", env!("CARGO_PKG_VERSION")));
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let visible = window.is_visible();
        let (control, rx) = ipc::start(Policy {
            visible,
            shell: shell.is_some(),
            refresh_sec: prefs.performance.fg_refresh_sec,
            hours: None,
        });
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                let (heatmap, series) = if let Update::History(hours, Some(history)) = &event {
                    let data = history.clone();
                    let hours = *hours;
                    cx.background_executor()
                        .spawn(async move {
                            let map = matches!(hours, 168 | 720).then(|| {
                                let days = usize::from(hours) / 24;
                                (
                                    Heatmap::aggregate(
                                        &data.bucket_events,
                                        Local::now().date_naive(),
                                        days,
                                    ),
                                    heatmap_canvas::anomalies(&data, days),
                                )
                            });
                            (map, Some(PreparedSeries::new(&data)))
                        })
                        .await
                } else {
                    (None, None)
                };
                if this
                    .update(cx, |app, cx| {
                        let _stage = ui_stall::enter(ui_stall::Stage::IpcApply);
                        app.update(event, heatmap, series, cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let visibility = cx.observe_window_visibility(window, |app, state, window, cx| {
            app.visible = state.is_visible();
            app.hidden_since = (!app.visible).then(Instant::now);
            if app.visible {
                after_visible_frame(window, app.graphics.clone());
            }
            app.surface.update(cx, |s, cx| {
                s.visibility(app.visible);
                if app.visible {
                    cx.notify();
                }
            });
            let _ = app.control.send(Command::SetPolicy(app.policy()));
            if app.visible {
                cx.notify();
            }
        });
        let names = ipc::pool_names();
        let paint_meter = Rc::new(RefCell::new(PaintMeter::new()));
        let wand_metrics = Rc::new(Cell::new(WandMetrics::default()));
        let root = cx.entity();
        let cursor = cx.new(|_| cursor_fx::CursorFx::new(root.downgrade()));
        let hints = cx.new(|_| Hints::default());
        let surface = cx.new(|_| {
            ChartSurface::new(
                hints.clone(),
                cursor.clone(),
                visible,
                names.clone(),
                paint_meter.clone(),
                wand_metrics.clone(),
            )
        });

        cx.subscribe(
            &surface,
            |app, surface, change: &Change, cx| match *change {
                Change::Scope(scope) => {
                    let v = chart_scope(scope);
                    if scope.pinned_frac.is_some() {
                        surface.update(cx, |s, _| s.history(v, app.history.clone(), None, None));
                    }
                    let was = (app.viewport.preset(), app.viewport.axis, app.bucket_step());
                    let old = app.policy();
                    app.viewport = v;
                    if old != app.policy() {
                        let _ = app.control.send(Command::SetPolicy(app.policy()));
                    }
                    if was.1 != v.axis || !surface.read(cx).adjusting() {
                        app.sections[1].update(cx, |_, cx| cx.notify());
                    }
                    if was != (v.preset(), v.axis, app.bucket_step()) {
                        app.sections[2].update(cx, |_, cx| cx.notify());
                    }

                    if app.show_breakdown {
                        app.sections[5].update(cx, |_, cx| cx.notify());
                    }
                }
                Change::AxisWidth => cx.notify(),
                Change::Settled => app.sections[1].update(cx, |_, cx| cx.notify()),
                Change::Focus(a, b) => {
                    app.focus_range(a, b, cx);
                }
            },
        )
        .detach();
        cx.spawn(async move |this, cx| {
            let mut last_remaining = 0;
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(2))
                    .await;
                if this
                    .update(cx, |app, cx| {
                        if app
                            .pending_pace
                            .as_ref()
                            .is_some_and(|p| p.started.elapsed().as_secs() >= 15)
                        {
                            app.pending_pace = None;
                            app.notice = "预测窗口未确认，已恢复节点值";
                            app.feedback = app.notice.into();
                            cx.notify();
                        }
                        let trim = app.prefs.performance.idle_trim_minutes;
                        if trim > 0
                            && app
                                .hidden_since
                                .is_some_and(|start| start.elapsed().as_secs() / 60 >= trim)
                        {
                            app.hidden_since = None;
                            app.history = Arc::default();
                            app.anomalies.clear();
                            app.surface
                                .update(cx, |s, _| s.configure(app, Choice::Full, true));
                        }
                        if app.visible && app.page == Page::Diagnostics {
                            if app.diagnostics.refreshed.is_none_or(|t| t.elapsed().as_secs() >= 10) {
                                app.refresh_diagnostics();
                            }
                            let remaining = crate::observe::remaining();
                            if remaining != last_remaining {
                                last_remaining = remaining;
                                app.sections[8].update(cx, |_, cx| cx.notify());
                            }
                        }
                        if app.visible && app.page == Page::Diagnostics && !app.paused {
                            let _ = app.control.send(Command::PollEvents {
                                since_seq: app.events.last().and_then(|v| v["seq"].as_u64()),
                            });
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let sections = [
            SectionKind::Top,
            SectionKind::Kpi,
            SectionKind::Header,
            SectionKind::Sidebar,
            SectionKind::Status,
            SectionKind::Breakdown,
            SectionKind::Anomalies,
            SectionKind::Navigation,
            SectionKind::PageBody,
        ]
        .map(|kind| {
            cx.new(|cx| {
                cx.observe(&root, |_, _, cx| cx.notify()).detach();
                if matches!(kind, SectionKind::Sidebar) {
                    // gpui-fps keeps its own readout clock private. Sample at the
                    // same cadence without invalidating the dashboard or chart.
                    cx.spawn(async move |this, cx| {
                        let mut previous = WandMetrics::default();
                        #[cfg(debug_assertions)]
                        let mut latency = [[0; 3]; 2];
                        loop {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(500))
                                .await;
                            if this
                                .update(cx, |section: &mut Section, cx| {
                                    if let Some(root) = section.root.upgrade() {
                                        let app = root.read(cx);
                                        let metrics = app.wand_metrics.get();
                                        if app.visible
                                            && app.dev_hud
                                            && (app.page == Page::Diagnostics
                                                || app.view != QuotaView::Heatmap)
                                            && (metrics != previous || {
                                                #[cfg(debug_assertions)]
                                                {
                                                    let next = app.client_cursor.latency_us();
                                                    std::mem::replace(&mut latency, next) != next
                                                }
                                                #[cfg(not(debug_assertions))]
                                                {
                                                    false
                                                }
                                            })
                                        {
                                            previous = metrics;
                                            cx.notify();
                                        }
                                    }
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                }
                Section {
                    root: root.downgrade(),
                    kind,
                }
            })
        });
        let mut app = Self {
            onboarding_open: !prefs.onboarding_completed && enable_shell,
            onboarding_draft: pages::onboarding::OnboardingDraft::new(&prefs),
            explicit_quit: false,
            shell,
            settings_store,
            prefs,
            graphics,
            inherited_names: names.clone(),
            query: String::new(),
            composition: String::new(),
            hidden_since: (!visible).then(Instant::now),
            searching: false,
            settings_scroll: ScrollHandle::new(),
            feedback: String::new(),
            focus,
            _visibility: visibility,
            control,
            visible,
            bucket_options: Default::default(),
            show_faders: true,
            view: QuotaView::Buckets,
            page: Page::Quota,
            viewport: Viewport::default(),
            heat_hours: 168,
            chart_viewport: Viewport::default(),
            show_breakdown: false,
            dev_mode: false,
            menu: None,
            pending_pace: None,
            rail: Default::default(),
            plan: LayoutPlan::default(),
            lanes: LaneWindow::default(),
            show_anomalies: false,
            last_chart: QuotaView::Buckets,
            preview: 0,
            radar_preview: false,
            strip_images: RefCell::default(),
            radar: None,
            radar_saving: false,
            radar_ack_pending: None,
            inputs: Inputs::default(),
            network: Default::default(),
            compacting: false,
            updater: Default::default(),
            radar_edit: None,
            setting: 0,
            paused: false,
            events: vec![],
            events_error: false,
            bundle: String::new(),
            diagnostics: DiagnosticsPanel::default(),
            notice: "",
            anomalies: Vec::new(),
            mode: Mode::Fluid,
            density: Density::Normal,
            pool: heatmap_canvas::ALL,
            dev_hud: false,
            mica: false,
            names,
            live: Box::default(),
            rtt: None,
            telemetry: None,
            history: Arc::default(),
            history_error: false,
            expanded: false,
            detail: 0,
            surface,
            hints,
            cursor,
            client_cursor: gpui_platform_windows::ClientCursor::for_window(window),
            sections,
            wand_style: WandStyle::default(),
            show_probe: false,
            bench_loop: false,
            wand_metrics,
            paint_meter,
        };
        app.sync_settings(window, true);
        app.surface
            .update(cx, |s, _| s.configure(&app, Choice::Full, true));
        let _ = app.control.send(Command::SetPolicy(app.policy()));
        app
    }
    pub fn should_close(&self, window: &Window) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        if should_hide_on_close(
            self.explicit_quit,
            self.prefs.taskbar_tray.close_to_tray,
            self.shell
                .as_ref()
                .is_some_and(TaskbarRuntime::has_restore_surface),
        ) && let Some(hwnd) = main_hwnd(window)
        {
            // Queue the hide outside GPUI's close callback to avoid reentrant updates.
            return unsafe { ShowWindowAsync(hwnd, SW_HIDE) == 0 };
        }
        true
    }

    fn shell_event(&mut self, event: ShellEvent, window: &mut Window, cx: &mut Context<Self>) {
        use ShellEvent::*;
        match event {
            ToggleMainWindow if window.is_visible() => window.minimize_window(),
            ToggleMainWindow => show_main_window(window),
            ShowSettings => {
                show_main_window(window);
                self.choose(Choice::Page(Page::Settings), window, cx);
            }
            ForceRefresh => self.choose(Choice::Refresh, window, cx),
            Quit => {
                self.explicit_quit = true;
                cx.quit();
            }
            AckResetRadar => self.choose(Choice::Radar(pages::radar::Action::Ack), window, cx),
            SwitchStyle(_) | SwitchEngine(_) | SwitchTier(_) | SwitchPlacement(_)
            | SwitchTrayStyle(_) | ToggleFloating => {
                match self.settings_store.update(|prefs| {
                    let t = &mut prefs.taskbar_tray;
                    match event {
                        SwitchStyle(style) => {
                            t.style = match style {
                                TaskbarStyle::ClassicCard => "card",
                                TaskbarStyle::PureTextEco => "pure_text_eco",
                            }
                            .into()
                        }
                        SwitchEngine(engine) => {
                            t.engine = match engine {
                                TaskbarEngine::NativeLayered => "native_layered",
                                TaskbarEngine::LegacyDeskBand => "deskband_compat",
                                TaskbarEngine::TrayOnly => "tray_only",
                            }
                            .into()
                        }
                        SwitchTier(v) => {
                            t.compression_tier = match v {
                                CompressionTier::Auto => "auto",
                                CompressionTier::Wide => "wide",
                                CompressionTier::Medium => "medium",
                                CompressionTier::Narrow => "narrow",
                                CompressionTier::Mini => "mini",
                                CompressionTier::Minimal => "minimal",
                            }
                            .into()
                        }
                        SwitchPlacement(v) => {
                            t.placement = match v {
                                TaskbarPlacement::Right => "right",
                                TaskbarPlacement::LeftStart => "left_start",
                                TaskbarPlacement::LeftEdge => "left_edge",
                            }
                            .into()
                        }
                        SwitchTrayStyle(v) => {
                            t.tray_style = match v {
                                TrayStyle::Icon => "icon",
                                TrayStyle::Percent => "pct",
                                TrayStyle::MiniBars => "bar",
                                TrayStyle::StatusDot => "status_dot",
                            }
                            .into()
                        }
                        ToggleFloating => t.floating_bar = !t.floating_bar,
                        _ => unreachable!(),
                    }
                }) {
                    Ok(prefs) => {
                        self.prefs = prefs;
                        self.sync_settings(window, false);
                    }
                    Err(e) => self.feedback = e,
                }
                cx.notify();
            }
        }
    }

    fn refresh_diagnostics(&mut self) {
        if !self.diagnostics.polling && !self.diagnostics.exporting {
            self.diagnostics.polling = self
                .control
                .send(Command::Diagnostics(DiagnosticAction::Status))
                .is_ok();
        }
    }

    fn publish_shell(&mut self) {
        let _stage = ui_stall::enter(ui_stall::Stage::Taskbar);
        let snapshot = self.taskbar_snapshot();
        if let Some(shell) = &mut self.shell {
            shell.push_snapshot(snapshot);
        }
    }

    fn taskbar_snapshot(&self) -> TaskbarSnapshot {
        let live = &self.live;
        let pools = [&live.codex, &live.gemini, &live.claude_agy];
        let radar = &live.reset_radar;
        TaskbarSnapshot {
            online_peers: live.online_peers(),
            total_flights: live.active_flights.len(),
            online: self.rtt.is_some(),
            pools: std::array::from_fn(|i| {
                let p = pools[i];
                let credits_mode = if i == 0 {
                    kpi::credits_mode(p)
                } else {
                    p.credits_mode.unwrap_or_default()
                };
                let label = if !self.prefs.appearance.pool_aliases[i].is_empty() {
                    self.names[i].as_str()
                } else {
                    match (i, self.names[i].as_str()) {
                        (0, "Codex" | "OpenAI Pro") => "龙娘",
                        (1, "Gemini" | "Google Ultra") => "哈基米",
                        (2, "Claude") => "大小姐",
                        (_, custom) => custom,
                    }
                };
                let (local, peer, active_model_summary) = flight_summary(live, i);
                PoolReading {
                    label: label.into(),
                    short_label: label.chars().take(1).collect(),
                    rem_pct: p.rem_pct,
                    credits: p.credits,
                    credits_mode,
                    pace_ratio: crate::forecast::Lane::new(
                        p,
                        credits_mode,
                        live.pace_window_sec.unwrap_or(300),
                        live.t.unwrap_or_default(),
                    )
                    .and_then(|f| f.window.ratio),
                    rate_live: if credits_mode {
                        p.credits_rate_live
                    } else {
                        p.rate_live
                    },
                    hours_until_reset: p.hours_until_reset,
                    in_flight: p.in_flight.unwrap_or_default(),
                    active_count: p.active_count.unwrap_or(local),
                    peer_active_count: p.peer_active_count.unwrap_or(peer),
                    peer_in_flight: p.peer_in_flight.unwrap_or_default() > 0,
                    calls_1h: p.calls_1h.unwrap_or_default(),
                    window_5h_pct: p.window_5h_pct,
                    rate_remote: p.rate_remote,
                    alert_tag: p.alert_tag.clone(),
                    active_model_summary,
                    ..Default::default()
                }
            }),
            ..Default::default()
        }
        .with_radar(radar)
    }

    fn sync_settings(&mut self, window: &mut Window, startup: bool) {
        let p = &self.prefs;
        let a = &p.appearance;
        self.lanes = LaneWindow::new(&lanes::sources(), &a.lane_order, self.lanes.offset);
        self.mica = a.mica;
        window.set_background_appearance(if self.mica {
            WindowBackgroundAppearance::MicaBackdrop
        } else {
            WindowBackgroundAppearance::Opaque
        });
        self.density = Density::ALL[match a.kpi_density.as_str() {
            "compact" => 1,
            "hidden" => 2,
            _ => 0,
        }];
        self.wand_style = WandStyle::ALL
            .get(a.wand_style)
            .copied()
            .unwrap_or_default();
        self.names = pages::settings::pool_names(&a.pool_aliases, &self.inherited_names);
        self.mode = match p.performance.render_mode.as_str() {
            "balanced" => Mode::Balanced,
            "eco" => Mode::Eco,
            "off" => Mode::Off,
            _ => Mode::Fluid,
        };
        if !self.mode.animated() {
            self.bench_loop = false;
        }
        self.dev_mode = p.developer.dev_mode;
        self.dev_hud = p.developer.dev_hud;
        self.preview = usize::from(matches!(
            p.taskbar_tray.style.as_str(),
            "pure_text_eco" | "text"
        ));
        ui_stall::configure(p.developer.stall_watchdog_ms);
        if startup {
            self.show_breakdown = a.show_breakdown_default;
            self.view = match a.default_quota_view.as_str() {
                "heatmap" => QuotaView::Heatmap,
                "overlay" => QuotaView::Overlay,
                _ => QuotaView::Buckets,
            };
            self.heat_hours = 168;
            if self.view == QuotaView::Heatmap {
                self.viewport.axis = AxisMode::Unified;
            }
        }
        if let Some(shell) = &mut self.shell {
            shell.apply_config((&p.taskbar_tray).into());
            self.publish_shell();
        }
    }
    fn bucket_step(&self) -> f64 {
        choose_bucket_sec(
            (self.viewport.duration() * self.viewport.span()).max(300.),
            self.bucket_options.density,
        )
    }
    fn policy(&self) -> Policy {
        Policy {
            shell: self.shell.is_some(),
            visible: self.visible || !self.prefs.performance.pause_on_hide_lock,
            refresh_sec: if !self.visible || self.mode == Mode::Eco {
                self.prefs.performance.bg_refresh_sec
            } else {
                self.prefs.performance.fg_refresh_sec
            },
            hours: (self.visible && self.mode != Mode::Off && self.page == Page::Quota)
                .then_some(self.viewport.fetch_hours()),
        }
    }
    fn focus_range(&mut self, a: f64, b: f64, cx: &mut Context<Self>) {
        let old = self.policy();
        self.viewport.focus(&self.history, a, b);
        if old != self.policy() {
            let _ = self.control.send(Command::SetPolicy(self.policy()));
        }
        let f = |t: f64| {
            (1. + (t - self.viewport.now(&self.history)) / self.viewport.duration()).clamp(0., 1.)
        };
        if f(b) > f(a) {
            self.viewport.selection = Some((f(a), f(b)));
        }
        self.view = QuotaView::Overlay;
        self.show_anomalies = false;
        self.surface.update(cx, |s, cx| {
            s.configure(self, Choice::Focus(a, b), false);
            cx.notify();
        });
        cx.notify();
    }
    fn update(
        &mut self,
        event: Update,
        heatmap: Option<(Heatmap, Vec<(f64, String)>)>,
        series: Option<PreparedSeries>,
        cx: &mut Context<Self>,
    ) {
        match event {
            Update::Updater { requested, result } => self.receive_update(requested, result),
            Update::Radar(result) => match result {
                Ok(full) => self.radar = Some(full),
                Err(e) => {
                    self.radar = None;
                    self.feedback = format!("无法读取预告配置 · {e}");
                }
            },
            Update::RadarSaved(result) => {
                self.radar_saving = false;
                self.radar = None;
                self.notice = if result.is_ok() {
                    "预告设置已保存"
                } else {
                    "预告设置失败"
                };
                self.feedback =
                    result.map_or_else(|e| format!("预告设置失败 · {e}"), |_| self.notice.into());
                let _ = self.control.send(Command::RadarRead);
            }
            Update::RadarClear(result) => {
                self.notice = if result.is_ok() {
                    let _ = self.control.send(Command::RadarRead);
                    "手动预告已删除"
                } else {
                    "删除手动预告失败"
                };
                self.feedback = self.notice.into();
            }
            Update::RadarAck(result) => {
                if let Some(before) = self.radar_ack_pending.take()
                    && result.is_err()
                {
                    self.live.reset_radar = before;
                    self.publish_shell();
                }
                if self.page == Page::Settings {
                    let _ = self.control.send(Command::RadarRead);
                }
                self.notice = if result.is_ok() {
                    "已全部标记为已读"
                } else {
                    "标记已读失败"
                };
                self.feedback = self.notice.into();
            }
            Update::Live(Some((mut live, rtt))) => {
                if self
                    .pending_pace
                    .as_ref()
                    .is_some_and(|p| p.confirmed(live.pace_window_sec))
                {
                    self.pending_pace = None;
                    self.notice = "预测窗口已生效";
                    self.feedback = self.notice.into();
                }
                if let Some(before) = &mut self.radar_ack_pending {
                    // An in-flight poll may arrive before the acknowledgement.
                    *before = live.reset_radar.take_unread();
                }
                if self.page == Page::Settings
                    && !self.radar_saving
                    && self.radar_edit.is_none()
                    && (self.live.reset_radar.last_checked_at != live.reset_radar.last_checked_at
                        || self.live.reset_radar.mode != live.reset_radar.mode
                        || self.live.reset_radar.manual_count != live.reset_radar.manual_count
                        || self.rtt.is_none())
                {
                    let _ = self.control.send(Command::RadarRead);
                }
                self.surface.update(cx, |s, cx| {
                    s.forecast(&live);
                    cx.notify();
                });
                self.viewport.sync(&self.history, &live);
                self.live = live;
                self.rtt = Some(rtt.as_secs_f64() * 1000.);
                self.publish_shell();
            }
            Update::Live(None) => {
                self.updater.status = None;
                if self.pending_pace.take().is_some() {
                    self.notice = "节点离线，窗口未确认";
                    self.feedback = self.notice.into();
                }
                self.rtt = None;
                self.surface.update(cx, |s, cx| {
                    s.forecast(&Live::default());
                    cx.notify();
                });
                self.publish_shell();
            }
            Update::Saved(_, ok) | Update::Ack(ok) => {
                if let Update::Saved(cmd, _) = event {
                    match cmd {
                        Command::PatchConfig(ref body) if body.get("pace_window_sec").is_some() => {
                            if ok {
                                if let Some(pending) = &mut self.pending_pace
                                    && body["pace_window_sec"].as_u64() == Some(pending.seconds)
                                {
                                    pending.saved = true;
                                }
                            } else {
                                self.pending_pace = None;
                            }
                        }
                        Command::CompactArchive => self.compacting = false,
                        Command::UpsertLink(_) => self.finish_link(ok),
                        Command::UpdateNodeProxy(_)
                            if ok && self.inputs.active != Some(Field::Proxy) =>
                        {
                            self.inputs.reset(Field::Proxy)
                        }
                        Command::UpdateAnchorLease(_)
                            if ok && self.inputs.active != Some(Field::Lease) =>
                        {
                            self.inputs.reset(Field::Lease)
                        }
                        _ => {}
                    }
                }
                self.notice = if ok && self.pending_pace.is_some() {
                    "预测窗口待生效"
                } else if ok {
                    "操作成功"
                } else {
                    "操作失败 · 请检查后端版本或连接"
                };
                if self.page == Page::Settings {
                    self.feedback = self.notice.into();
                }
            }
            Update::Events(result) => {
                let rows = result.as_ref().and_then(|v| {
                    v.as_array()
                        .or_else(|| v["events"].as_array())
                        .or_else(|| v["items"].as_array())
                });
                self.events_error = rows.is_none();
                if let Some(rows) = rows {
                    let mut rows = rows.clone();
                    rows.sort_by_key(|v| v["seq"].as_u64());
                    for row in rows {
                        if self
                            .events
                            .last()
                            .is_none_or(|last| last["seq"].as_u64() < row["seq"].as_u64())
                        {
                            self.events.push(row);
                        }
                    }
                    self.events.drain(..self.events.len().saturating_sub(240));
                }
            }
            Update::Diagnostics(reply) => self.diagnostics.apply(reply),
            Update::Bundle(bundle) => {
                self.bundle = bundle.unwrap_or_else(|reason| format!("抓取失败 · {reason}"))
            }
            Update::Telemetry(t) => {
                if let (Some(old), Some(new)) = (
                    self.telemetry.as_ref().and_then(|t| t.uptime_sec),
                    t.as_ref().and_then(|t| t.uptime_sec),
                ) && new < old
                {
                    self.events.clear();
                }
                self.telemetry = t;
            }
            Update::History(hours, result) if self.policy().hours == Some(hours) => {
                self.history_error = result.is_none();
                if let Some(data) = result {
                    self.viewport.rebase(&self.history, &data);
                    self.viewport.sync(&data, &self.live);

                    self.surface.update(cx, |s, cx| {
                        s.history(
                            self.viewport,
                            data.clone(),
                            series,
                            heatmap.map(|(map, items)| {
                                self.anomalies = items;
                                map
                            }),
                        );
                        cx.notify();
                    });
                    // Release the previous event strings and indexes away from paint.
                    let old = std::mem::replace(&mut self.history, data);
                    cx.background_executor()
                        .spawn(async move { drop(old) })
                        .detach();
                }
            }
            _ => {}
        }
    }

    fn choose(&mut self, choice: Choice, window: &mut Window, cx: &mut Context<Self>) {
        self.hints.update(cx, Hints::clear);
        let old = self.policy();

        let old_hours = self.viewport.fetch_hours();
        let node = self.telemetry.as_ref().map(|t| &t.node);
        let mut command = None;
        if let Choice::Menu(menu) = choice {
            if self.menu == Some(Menu::Pace) {
                self.inputs.reset(Field::Pace);
                self.composition.clear();
            }
            self.menu = (self.menu != Some(menu)).then_some(menu);
            cx.notify();
            return;
        }
        self.menu = None;
        let choice = match choice {
            Choice::Updater(pages::updater::Action::Show) => {
                self.query = "软件更新".into();
                self.setting = 9;
                self.settings_scroll.set_offset(Default::default());
                Choice::Page(Page::Settings)
            }
            Choice::Page(Page::Quota) if self.view == QuotaView::Heatmap => {
                Choice::View(self.last_chart)
            }
            other => other,
        };
        self.inputs.active = None;
        self.composition.clear();
        match choice {
            Choice::Page(p) => {
                if p == Page::Diagnostics && self.page != p {
                    self.refresh_diagnostics();
                    let _ = self.control.send(Command::PollEvents {
                        since_seq: self.events.last().and_then(|v| v["seq"].as_u64()),
                    });
                }
                self.page = p;
                self.radar_edit = None;
                if p == Page::Settings {
                    self.update_action(pages::updater::Action::Read);
                    let _ = self.control.send(Command::RadarRead);
                }
                self.searching = false;
                self.composition.clear();
            }
            Choice::Dev => {
                self.dev_mode = !self.dev_mode;
                self.dev_hud = self.dev_mode;
                if !self.dev_mode {
                    self.bench_loop = false;
                    self.show_probe = false;
                    if self.page == Page::Diagnostics {
                        self.page = Page::Quota;
                    }
                }
            }
            Choice::Menu(_) => unreachable!(),
            Choice::Anomalies => self.show_anomalies = !self.show_anomalies,
            Choice::Collapse => self.rail.toggle(self.prefs.performance.reduce_motion),
            Choice::PageLanes(delta) => {
                self.lanes = LaneWindow::new(
                    &lanes::sources(),
                    &self.lanes.order,
                    self.lanes.shift(delta),
                );
            }
            Choice::MoveLane(slot, delta) => {
                if let Some((order, offset)) = self.lanes.moved(slot, delta) {
                    match self
                        .settings_store
                        .update(|p| p.appearance.lane_order = order)
                    {
                        Ok(prefs) => {
                            self.lanes = LaneWindow::new(
                                &lanes::sources(),
                                &prefs.appearance.lane_order,
                                offset,
                            );
                            self.prefs = prefs;
                        }
                        Err(e) => {
                            self.feedback = e;
                            self.notice = "泳道排序保存失败";
                        }
                    }
                }
            }
            Choice::Drawer => self.show_breakdown = !self.show_breakdown,
            Choice::Full => {
                if self.density == Density::Hidden {
                    self.density = Density::Normal;
                    self.expanded = false;
                } else {
                    self.expanded = !self.expanded;
                }
            }
            Choice::Detail(i) => self.detail = i,
            Choice::Axis(axis) => {
                self.viewport = Viewport {
                    axis,
                    ..Default::default()
                };
            }

            Choice::Focus(a, b) => return self.focus_range(a, b, cx),
            Choice::Hours(h) => {
                self.viewport = Viewport {
                    hours: h,
                    axis: AxisMode::Unified,
                    ..Default::default()
                };
                if self.view == QuotaView::Heatmap {
                    self.heat_hours = h;
                }
            }
            Choice::BucketSize(d) => self.bucket_options.density = d,
            Choice::Show5h => self.bucket_options.show_5h ^= true,
            Choice::AutoZoom => self.bucket_options.auto_zoom ^= true,

            Choice::View(v) => {
                self.page = Page::Quota;
                self.radar_edit = None;
                self.searching = false;
                if v != self.view {
                    if v == QuotaView::Heatmap {
                        self.last_chart = self.view;
                        self.chart_viewport = self.viewport;
                        self.viewport = Viewport {
                            hours: self.heat_hours,
                            axis: AxisMode::Unified,
                            ..Default::default()
                        };
                    } else if self.view == QuotaView::Heatmap {
                        self.viewport = self.chart_viewport;
                    }
                    self.view = v;
                }
            }
            Choice::Preview(i) => self.shell_event(
                ShellEvent::SwitchStyle(if i == 0 {
                    TaskbarStyle::ClassicCard
                } else {
                    TaskbarStyle::PureTextEco
                }),
                window,
                cx,
            ),
            Choice::RadarPreview => self.radar_preview = !self.radar_preview,
            Choice::Onboard(a) => self.onboard(a, window, cx),
            Choice::Updater(a) => self.update_action(a),
            Choice::Radar(a) => self.radar_action(a, window, cx),
            Choice::Setting(i) => {
                self.radar_edit = None;
                self.setting = i;
                self.query.clear();
                self.searching = false;
                self.composition.clear();
                self.settings_scroll.set_offset(Default::default());
            }
            Choice::Pause => self.paused = !self.paused,
            Choice::Copy => {
                if !self.bundle.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(self.bundle.clone()));
                    self.notice = "已复制";
                }
            }
            Choice::Fetch => command = Some(Command::FetchDiagnostics),
            Choice::ExportZip | Choice::RecordDiagnostics | Choice::OpenLogs | Choice::OpenZip => {
                let panel = &mut self.diagnostics;
                let action = match choice {
                    Choice::ExportZip if !panel.exporting => {
                        panel.exporting = true;
                        panel.file = None;
                        let mode = if self.prefs.performance.reduce_motion && self.mode.animated() {
                            Mode::Eco
                        } else {
                            self.mode
                        };
                        DiagnosticAction::Export(mode, self.rtt.is_some())
                    }
                    Choice::RecordDiagnostics if !panel.recording_pending => {
                        panel.recording_pending = true;
                        DiagnosticAction::Record(crate::observe::remaining() > 0)
                    }
                    Choice::OpenLogs => DiagnosticAction::Open(None),
                    Choice::OpenZip => {
                        let Some(file) = &panel.file else { return };
                        DiagnosticAction::Open(Some(file.path.clone()))
                    }
                    _ => return,
                };
                panel.message.clear();
                if self.control.send(Command::Diagnostics(action)).is_err() {
                    panel.message = "诊断服务不可用".into();
                    panel.exporting = false;
                    panel.recording_pending = false;
                }
                cx.notify();
                return;
            }
            Choice::Refresh => command = Some(Command::Refresh),
            Choice::Peer(m) => command = Some(Command::SetPeerMode(m.to_string())),
            Choice::Eco => {
                command = Some(Command::Eco(!node.and_then(|n| n.eco_qos).unwrap_or(false)))
            }
            Choice::Claude => {
                command = Some(Command::PatchConfig(
                    json!({"claude_auto_start_cycle":!node.and_then(|n|n.claude_auto_start_cycle).unwrap_or(false)}),
                ))
            }
            Choice::Pace(n) => {
                if self.pending_pace.is_some() || self.rtt.is_none() {
                    return;
                }
                self.pending_pace = Some(crate::forecast::PendingWindow {
                    seconds: n,
                    started: Instant::now(),
                    saved: false,
                });
                self.inputs.reset(Field::Pace);
                command = Some(Command::PatchConfig(json!({"pace_window_sec":n})))
            }
            Choice::Mode(m) => {
                self.mode = m;
                if !m.animated() {
                    self.bench_loop = false;
                }
            }

            Choice::Pool(p) => self.pool = p,
            Choice::Hud => self.dev_hud = !self.dev_hud,
            Choice::Settings(action) => {
                self.feedback = self
                    .settings_action(action, window, cx)
                    .unwrap_or_else(|e| e);
            }
            Choice::WandStyle(style) => self.wand_style = style,
            Choice::Probe => self.show_probe = !self.show_probe,
            Choice::Replay => self.bench_loop = false,
            Choice::BenchLoop => {
                self.bench_loop = !self.bench_loop;
                if self.bench_loop && !self.mode.animated() {
                    self.mode = Mode::Fluid;
                }
            }
        }
        if matches!(
            choice,
            Choice::Dev | Choice::Hud | Choice::Mode(_) | Choice::WandStyle(_)
        ) {
            let result = self.settings_store.update(|s| match choice {
                Choice::Dev => {
                    s.developer.dev_mode = self.dev_mode;
                    s.developer.dev_hud = self.dev_hud;
                }
                Choice::Hud => s.developer.dev_hud = self.dev_hud,
                Choice::Mode(m) => {
                    s.performance.render_mode =
                        ["fluid", "balanced", "eco", "off"][m as usize].into()
                }

                Choice::WandStyle(w) => s.appearance.wand_style = w as usize,
                _ => {}
            });
            match result {
                Ok(new) => {
                    self.prefs = new;
                    self.feedback = "已应用".into()
                }
                Err(e) => {
                    self.feedback = e;
                    self.sync_settings(window, false);
                }
            }
        }
        if let Some(cmd) = command {
            self.notice = "";
            if self.page == Page::Settings {
                self.feedback = "正在写入后端…".into();
            }
            if self.control.send(cmd).is_err() && matches!(choice, Choice::Pace(_)) {
                self.pending_pace = None;
                self.notice = "窗口更新失败";
                self.feedback = self.notice.into();
            }
        }
        if matches!(choice, Choice::Replay | Choice::BenchLoop) {
            self.page = Page::Quota;
            if self.view == QuotaView::Heatmap {
                self.view = QuotaView::Overlay;
            }
            if !self.mode.animated() {
                self.mode = Mode::Fluid;
            }
        }
        let policy = self.policy();
        let reset = old_hours != self.viewport.fetch_hours();
        if reset {
            self.anomalies.clear();

            self.history = Arc::default();
            self.history_error = false;
        }
        self.viewport.sync(&self.history, &self.live);
        self.surface.update(cx, |s, cx| {
            s.configure(self, choice, reset);
            cx.notify();
        });
        if old != policy {
            let _ = self.control.send(Command::SetPolicy(policy));
        }
        cx.notify();
    }

    fn floating_anomalies(&self, window: &Window) -> bool {
        self.dev_hud && window.viewport_size().width < px(1280.)
    }

    fn cards_visible(&self) -> bool {
        !self.expanded && self.density != Density::Hidden
    }

    fn drawer(&self) -> bool {
        self.page == Page::Quota && self.show_breakdown && self.mode != Mode::Off
    }

    fn banner(&self) -> bool {
        self.page == Page::Quota && !self.live.reset_radar.active_notices.is_empty()
    }

    fn layout_input(&self, window: &Window, wide_axis: bool) -> LayoutInput {
        let size = window.viewport_size();
        LayoutInput {
            width: size.width.into(),
            height: size.height.into(),
            collapsed: self.rail.collapsed,
            animated_nav: Some(self.rail.width),
            hud: self.dev_hud && self.page == Page::Quota,
            banner: self.banner(),
            drawer: self.drawer(),
            wide_axis,
            count: self.lanes.visible().len(),
            pager: self.lanes.order.len() > lanes::VISIBLE,
            popup: self.menu == Some(Menu::Pace),
            hidden: !self.cards_visible(),
            chart_off: self.mode == Mode::Off,
            overlay: self.page == Page::Quota && self.view == QuotaView::Overlay,
        }
    }

    fn reorder(&self, slot: usize, cx: &Context<Self>) -> Div {
        let index = self.lanes.offset + slot;
        let mut row = div().flex().flex_none();
        for (up, label) in [(true, "↑"), (false, "↓")] {
            let enabled = if up {
                index > 0
            } else {
                index + 1 < self.lanes.order.len()
            };
            row = row.child(
                div()
                    .id(("reorder", slot * 2 + usize::from(up)))
                    .hint(&self.hints, if up { "上移泳道" } else { "下移泳道" })
                    .w(px(layout_plan::REORDER))
                    .h(px(layout_plan::REORDER))
                    .line_height(px(layout_plan::REORDER))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
                    .child(label)
                    .when(!enabled, |d| d.opacity(0.25))
                    .when(enabled, |d| {
                        d.cursor_pointer()
                            .on_mouse_move(cursor_fx::track(
                                &self.cursor,
                                ("reorder", slot * 2 + usize::from(up)),
                            ))
                            .hover(|s| s.bg(rgb(HOVER)).text_color(rgb(ACCENT)))
                            .on_click(cx.listener(move |app, _, window, cx| {
                                app.choose(
                                    Choice::MoveLane(slot, if up { -1 } else { 1 }),
                                    window,
                                    cx,
                                )
                            }))
                    }),
            );
        }
        row
    }

    fn surface(&self) -> Div {
        let active = self.mode != Mode::Off;
        let cards = self.cards_visible();
        let buckets = self.view == QuotaView::Buckets;
        let count = self.lanes.visible().len();
        let plan = self.plan;
        let dock = || self.sections[2].clone().cached(row_style(DOCK));
        let mut row = div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(rgb(CANVAS));
        if active {
            // One uninterrupted backdrop. Cards and plots leave these strips exposed.
            row = row.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        let r: Rect = bounds.into();
                        let mut p = Painter { window, cx };
                        let h = plan.lane_h;
                        for i in 1..=count {
                            let width = if i == count || buckets {
                                r.w
                            } else if cards {
                                CARD_WIDTH
                            } else {
                                0.
                            };
                            if width == 0. {
                                continue;
                            }
                            let y = r.y + (h + GAP) * i as f32 - GAP;
                            p.rect(Rect::new(r.x, y, width, GAP), 0., 0x090b0e);
                            for dy in [0., GAP - 1.] {
                                p.rect(Rect::new(r.x, y + dy, width, 1.), 0., LINE_STRONG);
                            }
                        }
                    },
                )
                .absolute()
                .inset_0()
                .size_full(),
            );
        }
        if cards {
            row = row.child(
                div()
                    .flex_none()
                    .w(px(plan.card_w))
                    .flex()
                    .flex_col()
                    .h_full()
                    .child(
                        self.sections[1]
                            .clone()
                            .cached(StyleRefinement::default().flex_1().min_h_0().w_full()),
                    )
                    .when(active, |d| {
                        d.child(div().flex_none().h(px(GAP + plan.local_gap())))
                            .child(dock())
                    }),
            );
        }
        if !active {
            return row.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(MUTED))
                    .child("绘图已关闭   ·   历史采集已暂停   ·   实时监测继续运行"),
            );
        }
        row.child(
            self.surface.clone().cached(
                StyleRefinement::default()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .h_full(),
            ),
        )
        .when(!cards, |d| {
            d.child(
                div()
                    .absolute()
                    .left_0()
                    .bottom_0()
                    .occlude()
                    .w(px(CARD_WIDTH))
                    .h(px(DOCK))
                    .child(dock()),
            )
        })
    }
}

#[core::prelude::v1::test]
fn flush_quota_workspace() {
    for (height, row) in [(760., 604. / 3.), (860., 704. / 3.), (540., 128.)] {
        let plan = LayoutInput {
            width: layout_plan::MIN_W,
            height,
            count: 3,
            ..Default::default()
        }
        .plan();
        assert_eq!(plan.lane_h, row);
    }
}

// GPUI still traverses the root on child invalidation. Give each sibling a
// fixed layout slot so its contents can replay until the dashboard changes.
enum SectionKind {
    Top,
    Kpi,
    Header,
    Sidebar,
    Status,
    Breakdown,

    Anomalies,
    Navigation,
    PageBody,
}

struct Section {
    root: WeakEntity<QuotaGpuiApp>,
    kind: SectionKind,
}

fn row_style(height: f32) -> StyleRefinement {
    StyleRefinement::default()
        .flex_none()
        .w_full()
        .h(px(height))
}

impl Render for Section {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.root
            .update(cx, |app, cx| {
                let content = match self.kind {
                    SectionKind::PageBody => app.page_body(window.scale_factor(), cx),
                    SectionKind::Top => app.top(window, cx),
                    SectionKind::Navigation => app.navigation(window, cx),
                    SectionKind::Kpi => kpi::strip(
                        &app.live,
                        &app.names,
                        kpi::CardLayout {
                            capacity: app.plan.card_capacity,
                            density: app.density,
                            horizontal: app.mode == Mode::Off || app.view != QuotaView::Buckets,
                        },
                        &app.lanes,
                        (app.mode != Mode::Off && app.view == QuotaView::Buckets)
                            .then_some((&*app.history, app.viewport)),
                        |slot| app.reorder(slot, cx),
                        |i| app.pace_button(i, cx),
                        app.rtt.is_some(),
                        &app.prefs.quota_alerts,
                        std::array::from_fn(|i| app.live.reset_radar.badge_label(i)),
                    ),
                    SectionKind::Header => app.header(window, cx),
                    SectionKind::Sidebar => app.sidebar(window, cx),
                    SectionKind::Status => app.status(cx),
                    SectionKind::Anomalies => app.anomaly_panel(cx),
                    SectionKind::Breakdown => breakdown::panel(app, cx),
                };
                content.size_full()
            })
            .unwrap_or_else(|_| div())
    }
}

impl Render for QuotaGpuiApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _layout = ui_stall::enter(ui_stall::Stage::Layout);
        if self.rail.advance(Instant::now()) {
            window.request_animation_frame();
        }
        let wide = self.surface.read(cx).wide_axis();
        let mut plan = self.layout_input(window, wide).plan();
        if self.page == Page::Diagnostics && self.dev_hud {
            plan.hud_w = layout_plan::HUD;
        }
        if self.page == Page::Quota && self.surface.read(cx).needs_layout(plan) {
            self.surface.update(cx, |s, cx| {
                s.set_layout(plan);
                cx.notify();
            });
        }
        self.plan = plan;
        let mut body = div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .when(self.page != Page::Quota, |d| d.gap(px(10.)))
            .when(self.page == Page::Quota, |d| d.child(self.surface()))
            .when(self.page == Page::Diagnostics, |d| {
                d.child(
                    self.sections[8]
                        .clone()
                        .cached(StyleRefinement::default().flex_1().min_w_0().min_h_0()),
                )
            });
        if self.page == Page::Quota
            && self.view == QuotaView::Heatmap
            && !self.floating_anomalies(window)
            && self.mode != Mode::Off
        {
            body = body.child(
                self.sections[6]
                    .clone()
                    .cached(StyleRefinement::default().w(px(270.)).flex_none().h_full()),
            );
        }
        if self.dev_hud && matches!(self.page, Page::Quota | Page::Diagnostics) {
            body = body.child(
                self.sections[3].clone().cached(
                    StyleRefinement::default()
                        .flex_none()
                        .w(px(plan.hud_w))
                        .h_full(),
                ),
            );
        }
        if self.page == Page::Quota
            && self.mode != Mode::Off
            && self.view == QuotaView::Heatmap
            && self.floating_anomalies(window)
            && self.show_anomalies
        {
            body = body.child(
                div()
                    .absolute()
                    .right_0()
                    .top_0()
                    .bottom_0()
                    .w(px(270.))
                    .occlude()
                    .bg(rgb(PANEL))
                    .child(
                        self.sections[6]
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    ),
            );
        }
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(rgba(if self.mica {
                0x111215a8
            } else {
                (BG << 8) | 255
            }))
            .text_size(px(12.))
            .font_family(UI)
            .text_color(rgb(TEXT))
            .whitespace_nowrap()
            .track_focus(&self.focus)
            .on_modifiers_changed(cx.listener(|app, _, _, cx| {
                if app.cursor.read(cx).uses_fine_scale() {
                    app.cursor.update(cx, |_, cx| cx.notify());
                }
            }))
            .on_key_down(cx.listener(|app, e: &KeyDownEvent, window, cx| {
                if app.menu.is_some() && e.keystroke.key == "escape" {
                    if app.menu == Some(Menu::Pace) {
                        app.inputs.reset(Field::Pace);
                        app.composition.clear();
                    }
                    app.menu = None;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if app.onboarding_open {
                    cx.stop_propagation();
                    return;
                }
                let k = &e.keystroke;
                if app.input_key(k, window, cx) || app.search_key(k, cx) {
                    return;
                }
                if !e.is_held
                    && k.modifiers.control
                    && k.modifiers.shift
                    && k.key.eq_ignore_ascii_case("d")
                {
                    app.choose(Choice::Dev, window, cx);
                } else if !e.is_held
                    && k.modifiers.control
                    && let [digit @ b'1'..=b'6'] = k.key.as_bytes()
                    && (*digit != b'6' || app.dev_mode)
                {
                    app.choose(Choice::Page(PAGES[(digit - b'1') as usize]), window, cx);
                } else if !e.is_held
                    && app.dev_mode
                    && app.page == Page::Quota
                    && app.view != QuotaView::Heatmap
                    && !k.modifiers.control
                    && !k.modifiers.alt
                    && !k.modifiers.shift
                    && let [digit @ b'0'..=b'7'] = k.key.as_bytes()
                {
                    app.choose(
                        Choice::WandStyle(WandStyle::ALL[(digit - b'0') as usize]),
                        window,
                        cx,
                    );
                }
            }))
            .child(self.titlebar())
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        self.sections[7].clone().cached(
                            StyleRefinement::default()
                                .flex_none()
                                .w(window.pixel_snap(px(plan.nav_w)))
                                .h_full(),
                        ),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .when(self.page != Page::Quota, |d| d.px(px(10.)).py(px(BODY_PAD)))
                            .overflow_hidden()
                            .when(self.page == Page::Quota, |d| {
                                d.when_some(self.live.reset_radar.active_notices.first(), |d, n| {
                                    d.child(
                                        div()
                                            .flex_none()
                                            .h(px(BANNER_HEIGHT))
                                            .child(self.radar_banner(n, cx)),
                                    )
                                })
                            })
                            .when(!matches!(self.page, Page::Quota | Page::Settings), |d| {
                                d.child(self.sections[2].clone().cached(row_style(TOOLBAR_HEIGHT)))
                            })
                            .when(matches!(self.page, Page::Quota | Page::Diagnostics), |d| {
                                d.child(body)
                            })
                            .when(!matches!(self.page, Page::Quota | Page::Diagnostics), |d| {
                                d.child(
                                    self.sections[8].clone().cached(
                                        StyleRefinement::default()
                                            .flex_1()
                                            .min_w_0()
                                            .min_h_0()
                                            .w_full(),
                                    ),
                                )
                            })
                            .when(self.drawer(), |d| {
                                let r = plan.drawer_rect;
                                d.child(
                                    div()
                                        .flex_none()
                                        .h(px(r.h))
                                        .w(px(r.w))
                                        .when(plan.drawer_mode == DrawerMode::Local, |d| {
                                            d.absolute()
                                                .left(px(r.x - plan.nav_w))
                                                .top(px(r.y - TITLE_HEIGHT))
                                                .occlude()
                                        })
                                        .overflow_hidden()
                                        .bg(rgb(PANEL))
                                        .child(self.sections[5].clone().cached(row_style(r.h))),
                                )
                            }),
                    ),
            )
            .child(self.sections[4].clone().cached(row_style(STATUS_HEIGHT)))
            .when_some(self.menu, |d, menu| {
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .top(px(TITLE_HEIGHT))
                        .when(menu == Menu::Pace, |d| {
                            d.left(px(plan.nav_w + CARD_WIDTH))
                                .bottom(px(STATUS_HEIGHT + DOCK + GAP + plan.drawer_rect.h))
                        })
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|app, _, _, cx| {
                                if app.menu == Some(Menu::Pace) {
                                    app.inputs.reset(Field::Pace);
                                    app.composition.clear();
                                }
                                app.menu = None;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
                .child(self.popup(menu, cx))
            })
            .when(self.onboarding_open, |d| {
                d.child(self.onboarding(cx).top(px(TITLE_HEIGHT)))
            })
            .child(self.hints.clone())
            .child(self.cursor.clone())
    }
}

fn flight_summary(live: &Live, index: usize) -> (u64, u64, String) {
    let mut models = std::collections::BTreeMap::new();
    let mut counts = [0; 2];
    for f in live
        .active_flights
        .iter()
        .filter(|f| f.pool_index() == index)
    {
        counts[usize::from(!f.peer_id.is_empty())] += 1;
        let short = f.short_name.trim();
        let label = if short.is_empty() {
            let model = f.model.trim();
            let tail = model
                .strip_prefix("gpt-")
                .or_else(|| model.strip_prefix("gemini-"))
                .unwrap_or(model);
            tail.chars().take(6).collect::<String>()
        } else {
            short.to_owned()
        };
        *models.entry(label).or_insert(0usize) += 1;
    }
    let mut models: Vec<_> = models.into_iter().collect();
    models.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let summary = models
        .iter()
        .take(3)
        .map(|(name, n)| format!("{n} {name}"))
        .collect::<Vec<_>>()
        .join("  ");
    (counts[0], counts[1], summary)
}

#[cfg(test)]
mod taskbar_tests {
    use super::{Live, flight_summary};
    #[test]
    fn taskbar_flights_group_local_and_remote_by_pool() {
        let live: Live = serde_json::from_str(
            r#"{"active_flights":[
        {"model":"gpt-6.3-as","short_name":"6.3-as"},
        {"channel":"c","short_name":"6.3-as","peer_id":"remote"},
        {"channel":"agy","short_name":"4neon-"},
        {"model":"claude","short_name":"Cld"}]}"#,
        )
        .unwrap();
        assert_eq!(flight_summary(&live, 0), (1, 1, "2 6.3-as".into()));
        assert_eq!(flight_summary(&live, 1), (1, 0, "1 4neon-".into()));
        assert_eq!(flight_summary(&live, 2), (1, 0, "1 Cld".into()));
    }
}
