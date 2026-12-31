mod floating;
pub mod layout;
pub mod render;
mod tray;
mod win32_bar;
pub(crate) use win32_bar::shutdown_occupancy;

use crate::settings_store::TaskbarTray;
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskbarEngine {
    NativeLayered,
    LegacyDeskBand,
    TrayOnly,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskbarStyle {
    ClassicCard,
    PureTextEco,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionTier {
    Auto,
    Wide,
    Medium,
    Narrow,
    Mini,
    Minimal,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayStyle {
    Icon,
    Percent,
    MiniBars,
    StatusDot,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForecastBadge {
    Forecast,
    ResetConfirmed,
    BankedCredit,
    VerifiedLanded,
}
impl ForecastBadge {
    pub fn label(self) -> &'static str {
        match self {
            Self::VerifiedLanded => "✅已到账",
            Self::ResetConfirmed => "↻重置",
            Self::Forecast => "⚡预告",
            Self::BankedCredit => "🎁补偿",
        }
    }
}
impl crate::ipc::ResetRadarLive {
    pub fn unread(&self, i: usize) -> usize {
        match i {
            0 => self.unread_codex,
            1 => self.unread_gemini,
            2 => self.unread_claude,
            _ => 0,
        }
    }
    pub fn badge_label(&self, i: usize) -> Option<String> {
        let badge = self.badge(i)?;
        if badge != ForecastBadge::VerifiedLanded
            && let Some(pct) = self
                .active_notices
                .iter()
                .find(|n| !n.acknowledged && n.matches_pool(i))
                .and_then(|n| n.confidence_pct())
        {
            return Some(format!("{} {pct}%", badge.label()));
        }
        Some(badge.label().into())
    }

    pub fn badge(&self, i: usize) -> Option<ForecastBadge> {
        if self.unread(i) == 0 {
            return None;
        }
        let mut matched = self
            .active_notices
            .iter()
            .filter(|n| !n.acknowledged && n.matches_pool(i));
        let first = matched.next();
        Some(
            if first.is_some_and(|n| n.is_verified_for_pool(i))
                || matched.any(|n| n.is_verified_for_pool(i))
            {
                ForecastBadge::VerifiedLanded
            } else {
                match first.map(|n| n.kind.as_str()) {
                    Some("reset_confirmed") => ForecastBadge::ResetConfirmed,
                    Some("banked_credit") => ForecastBadge::BankedCredit,
                    _ => ForecastBadge::Forecast,
                }
            },
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PoolReading {
    pub label: String,
    pub short_label: String,
    pub rem_pct: Option<f64>,
    pub credits: Option<f64>,
    pub credits_mode: bool,
    pub pace_ratio: Option<f64>,
    pub rate_live: Option<f64>,
    pub hours_until_reset: Option<f64>,
    pub active_count: u64,
    pub peer_active_count: u64,
    pub peer_in_flight: bool,
    pub calls_1h: u64,
    pub window_5h_pct: Option<f64>,
    pub rate_remote: Option<f64>,
    pub alert_tag: Option<String>,
    pub active_model_summary: String,
    pub in_flight: u64,
    pub unread_forecast: usize,
    pub forecast_badge: Option<ForecastBadge>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct TaskbarSnapshot {
    pub online_peers: usize,
    pub total_flights: usize,
    pub online: bool,
    pub pools: [PoolReading; 3],
    pub radar_mode: String,
    pub radar_healthy: bool,
    pub radar_stale: bool,
    pub unread_total: usize,
    pub top_notice_summary: Option<String>,
    pub top_notice_url: Option<String>,
}
impl TaskbarSnapshot {
    pub fn with_radar(mut self, radar: &crate::ipc::ResetRadarLive) -> Self {
        self.radar_mode = radar.mode.clone();
        self.radar_healthy = radar.mode == "off" || radar.healthy;
        self.radar_stale = radar.mode != "off" && radar.stale;
        self.unread_total = radar.unread_count;
        for (i, pool) in self.pools.iter_mut().enumerate() {
            pool.unread_forecast = radar.unread(i);
            pool.forecast_badge = radar.badge(i);
        }
        let top = radar.active_notices.first();
        self.top_notice_summary = top.map(|n| {
            let text = if n.summary.is_empty() {
                &n.title
            } else {
                &n.summary
            };
            let details = n.window_details();
            let marker = if n.fully_verified() {
                "✅已到账"
            } else {
                "⚡"
            };
            if details.is_empty() {
                format!("{marker} {text}")
            } else {
                format!("{marker} {details} · {text}")
            }
        });
        self.top_notice_url = top
            .and_then(|n| crate::ipc::validate_external_url(&n.url))
            .map(str::to_owned);
        self
    }
}

impl Default for TaskbarSnapshot {
    fn default() -> Self {
        Self {
            online_peers: 0,
            total_flights: 0,
            online: false,
            pools: std::array::from_fn(|_| PoolReading::default()),
            radar_mode: "off".into(),
            radar_healthy: false,
            radar_stale: false,
            unread_total: 0,
            top_notice_summary: None,
            top_notice_url: None,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskbarPlacement {
    #[default]
    Right,
    LeftStart,
    LeftEdge,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskbarConfig {
    pub placement: TaskbarPlacement,
    pub engine: TaskbarEngine,
    pub style: TaskbarStyle,
    pub compression_tier: CompressionTier,
    pub tray_style: TrayStyle,
    pub tray_hover_card: bool,
    pub floating_bar: bool,
    pub floating_click_through: bool,
    pub floating_topmost: bool,
    pub dark_override: Option<bool>,
}
impl From<&TaskbarTray> for TaskbarConfig {
    fn from(t: &TaskbarTray) -> Self {
        Self {
            engine: match t.engine.as_str() {
                "deskband_compat" => TaskbarEngine::LegacyDeskBand,
                "tray_only" => TaskbarEngine::TrayOnly,
                _ => TaskbarEngine::NativeLayered,
            },
            style: if matches!(t.style.as_str(), "pure_text_eco" | "text") {
                TaskbarStyle::PureTextEco
            } else {
                TaskbarStyle::ClassicCard
            },
            placement: match t.placement.as_str() {
                "left_start" => TaskbarPlacement::LeftStart,
                "left_edge" => TaskbarPlacement::LeftEdge,
                _ => TaskbarPlacement::Right,
            },
            compression_tier: match t.compression_tier.as_str() {
                "wide" => CompressionTier::Wide,
                "medium" => CompressionTier::Medium,
                "narrow" => CompressionTier::Narrow,
                "mini" => CompressionTier::Mini,
                "minimal" => CompressionTier::Minimal,
                _ => CompressionTier::Auto,
            },
            tray_style: match t.tray_style.as_str() {
                "pct" | "percent" => TrayStyle::Percent,
                "bar" | "mini_bars" => TrayStyle::MiniBars,
                "status_dot" => TrayStyle::StatusDot,
                _ => TrayStyle::Icon,
            },
            tray_hover_card: t.tray_hover_card,
            floating_bar: t.floating_bar,
            floating_click_through: t.floating_click_through,
            floating_topmost: t.floating_topmost,
            dark_override: None,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub enum TaskbarCommand {
    ToggleMainWindow,
    ShowSettings,
    SwitchStyle(TaskbarStyle),
    SwitchEngine(TaskbarEngine),
    SwitchTier(CompressionTier),
    SwitchPlacement(TaskbarPlacement),
    SwitchTrayStyle(TrayStyle),
    ToggleFloating,
    AckResetRadar,
    ForceRefresh,
    Quit,
}
pub use TaskbarCommand as ShellEvent;
type Events = async_channel::Sender<ShellEvent>;
#[derive(Clone)]
struct Model {
    config: TaskbarConfig,
    snapshot: Arc<TaskbarSnapshot>,
    revision: u64,
}
struct State {
    model: Model,
    control: usize,
    closed: bool,
    done: bool,
    pending: bool,
}
impl State {
    fn post_change(&mut self, post: impl FnOnce(usize) -> bool) {
        // Before HWND creation the worker itself posts the initial wakeup.
        self.pending = self.control == 0 || post(self.control);
    }

    fn drain_into(&mut self, applied: &mut Model) {
        if self.pending || self.model.revision != applied.revision {
            self.pending = false;
            *applied = self.model.clone();
        }
    }
}
struct Mailbox {
    state: Mutex<State>,
    wake: Condvar,
    events: Events,
}
struct Worker(Arc<Mailbox>);
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bar,
    Tray,
    Floating,
}
impl Worker {
    fn start(kind: Kind, model: &Model, events: &Events, ready: Arc<AtomicBool>) -> Self {
        let shared = Arc::new(Mailbox {
            state: Mutex::new(State {
                model: model.clone(),
                control: 0,
                closed: false,
                done: false,
                pending: false,
            }),
            wake: Condvar::new(),
            events: events.clone(),
        });
        let thread = shared.clone();
        let name = match kind {
            Kind::Bar => "quota-taskbar",
            Kind::Tray => "quota-tray-events",
            Kind::Floating => "quota-floating",
        };
        if std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                win32_bar::run(kind, &thread, ready);
                thread.state.lock().unwrap().done = true;
                thread.wake.notify_all();
            })
            .is_err()
        {
            shared.state.lock().unwrap().done = true;
        }
        Self(shared)
    }
    fn send(&self, model: Option<&Model>) {
        let mut state = self.0.state.lock().unwrap();
        if let Some(m) = model {
            state.model = m.clone();
            if state.pending {
                return;
            }
            state.post_change(|hwnd| win32_bar::post(hwnd, false));
        } else {
            state.closed = true
        }
        let hwnd = state.control;
        drop(state);
        self.0.wake.notify_all();
        if model.is_none() && hwnd != 0 {
            win32_bar::post(hwnd, true);
        }
    }
    fn wait(&self, deadline: Instant) {
        let state = self.0.state.lock().unwrap();
        let _result = self.0.wake.wait_timeout_while(
            state,
            deadline.saturating_duration_since(Instant::now()),
            |s| !s.done,
        );
    }
}
type Win32TaskbarHandle = Worker;
type TrayWorkerHandle = Worker;
type FloatingBarHandle = Worker;
pub struct TaskbarRuntime {
    tray_ready: Arc<AtomicBool>,
    bar_ready: Arc<AtomicBool>,
    floating_ready: Arc<AtomicBool>,
    bar: Option<Win32TaskbarHandle>,
    tray: TrayWorkerHandle,
    floating: Option<FloatingBarHandle>,
    model: Model,
    events: Events,
}
impl TaskbarRuntime {
    pub fn start(config: TaskbarConfig, events: Events) -> Self {
        assert!(!cfg!(test) && std::env::var_os("QUOTA_GPUI_NO_SHELL").is_none());
        let model = Model {
            config,
            snapshot: Arc::default(),
            revision: 1,
        };
        let tray_ready = Arc::default();
        let mut rt = Self {
            bar: None,
            floating: None,
            tray: Worker::start(Kind::Tray, &model, &events, Arc::clone(&tray_ready)),
            tray_ready,
            bar_ready: Arc::default(),
            floating_ready: Arc::default(),
            model,
            events,
        };
        rt.reconcile();
        rt
    }
    pub fn has_restore_surface(&self) -> bool {
        self.tray_ready.load(Ordering::Acquire)
            || self.bar_ready.load(Ordering::Acquire)
            || self.floating_ready.load(Ordering::Acquire)
    }
    fn reconcile(&mut self) {
        for (slot, ready, kind, enabled) in [
            (
                &mut self.bar,
                &mut self.bar_ready,
                Kind::Bar,
                self.model.config.engine == TaskbarEngine::NativeLayered,
            ),
            (
                &mut self.floating,
                &mut self.floating_ready,
                Kind::Floating,
                self.model.config.floating_bar,
            ),
        ] {
            if enabled {
                slot.get_or_insert_with(|| {
                    Worker::start(kind, &self.model, &self.events, ready.clone())
                });
            } else if let Some(old) = slot.take() {
                // Shutdown is asynchronous. Ignore any late updates from the old worker.
                *ready = Arc::default();
                old.send(None)
            }
        }
    }
    fn workers(&self) -> impl Iterator<Item = &Worker> {
        self.bar
            .iter()
            .chain(self.floating.iter())
            .chain(std::iter::once(&self.tray))
    }
    fn broadcast(&mut self) {
        self.model.revision += 1;
        for w in self.workers() {
            w.send(Some(&self.model))
        }
    }
    pub fn apply_config(&mut self, config: TaskbarConfig) {
        if self.model.config != config {
            self.model.config = config;
            self.reconcile();
            self.broadcast()
        }
    }
    pub fn push_snapshot(&mut self, snapshot: TaskbarSnapshot) {
        if *self.model.snapshot != snapshot {
            self.model.snapshot = Arc::new(snapshot);
            self.broadcast()
        }
    }
}
impl Drop for TaskbarRuntime {
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(180);
        for w in self.workers() {
            w.send(None)
        }
        for w in self.workers() {
            w.wait(deadline)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_forecast_is_visible_with_external_sources_off() {
        let mut radar: crate::ipc::ResetRadarLive = serde_json::from_str(r#"{
            "mode":"off","healthy":false,"stale":true,"manual_count":1,
            "unread_count":1,"unread_claude":1,"active_notices":[{"pool":"claude",
            "origin":"manual","title":"测试","window_start":100,"window_end":3700,"confidence":0.95}]
        }"#).unwrap();
        let snapshot = TaskbarSnapshot::default().with_radar(&radar);
        assert!(snapshot.radar_healthy && !snapshot.radar_stale && !layout::health(&snapshot));
        assert_eq!(layout::marker(&snapshot.pools[0]), "");
        assert_eq!(layout::marker(&snapshot.pools[2]), "⚡");
        let text = String::from_utf16(&tray::tooltip(&snapshot)).unwrap();
        assert!(text.contains(&radar.active_notices[0].format_window_local().unwrap()));
        assert!(text.contains("95%"));
        radar.active_notices[0].verified_claude_at = Some(110);
        assert_eq!(radar.badge_label(2).as_deref(), Some("✅已到账"));
        let landed = snapshot.with_radar(&radar);
        assert_eq!(layout::marker(&landed.pools[2]), "✓");
        assert!(
            String::from_utf16(&tray::tooltip(&landed))
                .unwrap()
                .contains("✅已到账")
        );
    }

    // Workers here have no HWND or backing thread. They model an Explorer call
    // that never returns, including the case where the controller is starting.
    fn inert(model: &Model, events: &Events) -> Worker {
        Worker(Arc::new(Mailbox {
            state: Mutex::new(State {
                model: model.clone(),
                control: 0,
                closed: false,
                done: false,
                pending: false,
            }),
            wake: Condvar::new(),
            events: events.clone(),
        }))
    }
    fn model() -> Model {
        Model {
            config: (&TaskbarTray::default()).into(),
            snapshot: Arc::default(),
            revision: 1,
        }
    }
    #[test]
    fn one_deadline_for_three_unresponsive_workers() {
        let (events, _rx) = async_channel::unbounded();
        let model = model();
        let runtime = TaskbarRuntime {
            tray_ready: Arc::default(),
            bar_ready: Arc::default(),
            floating_ready: Arc::default(),
            bar: Some(inert(&model, &events)),
            floating: Some(inert(&model, &events)),
            tray: inert(&model, &events),
            model,
            events,
        };
        let boxes: Vec<_> = runtime.workers().map(|w| w.0.clone()).collect();
        let start = Instant::now();
        drop(runtime);
        assert!(start.elapsed() < Duration::from_millis(200));
        assert!(boxes.iter().all(|b| b.state.lock().unwrap().closed));
    }
    #[test]
    fn failed_wakeup_can_retry_and_timer_drains_lost_messages() {
        let (events, _rx) = async_channel::unbounded();
        let mut applied = model();
        let worker = inert(&applied, &events);
        let mut state = worker.0.state.lock().unwrap();
        state.control = 1;
        state.model.revision += 1;
        state.post_change(|_| false);
        assert!(!state.pending);
        state.drain_into(&mut applied);
        assert_eq!(applied.revision, 2);
        state.model.revision += 1;
        state.post_change(|_| true);
        assert!(state.pending);
        state.drain_into(&mut applied);
        assert!(!state.pending);
        assert_eq!(applied.revision, 3);
    }
    #[test]
    fn coalescing_and_detach() {
        let (events, _rx) = async_channel::unbounded();
        let model = model();
        let mut runtime = TaskbarRuntime {
            tray_ready: Arc::default(),
            bar_ready: Arc::default(),
            floating_ready: Arc::default(),
            bar: Some(inert(&model, &events)),
            floating: Some(inert(&model, &events)),
            tray: inert(&model, &events),
            model,
            events,
        };
        let bar = runtime.bar.as_ref().unwrap().0.clone();
        let float = runtime.floating.as_ref().unwrap().0.clone();
        assert!(!runtime.has_restore_surface());
        for ready in [
            &runtime.tray_ready,
            &runtime.bar_ready,
            &runtime.floating_ready,
        ] {
            ready.store(true, Ordering::Release);
            assert!(runtime.has_restore_surface());
            ready.store(false, Ordering::Release);
        }
        runtime.bar_ready.store(true, Ordering::Release);
        runtime.floating_ready.store(true, Ordering::Release);
        for engine in [TaskbarEngine::LegacyDeskBand, TaskbarEngine::TrayOnly] {
            runtime.apply_config(TaskbarConfig {
                engine,
                ..runtime.model.config
            });
            assert!(runtime.bar.is_none() && runtime.floating.is_none());
            assert!(!runtime.has_restore_surface());
        }
        assert!(bar.state.lock().unwrap().closed);
        assert!(float.state.lock().unwrap().closed);
        for i in 1..1000 {
            runtime.push_snapshot(TaskbarSnapshot {
                unread_total: i,
                ..Default::default()
            });
        }
        let mut state = runtime.tray.0.state.lock().unwrap();
        assert!(state.pending && !state.closed);
        assert_eq!(state.model.snapshot.unread_total, 999);
        assert_eq!(state.model.config.engine, TaskbarEngine::TrayOnly);
        state.done = true;
    }
}
