use crate::{api::ApiCtx, process_telemetry::ProcessMonitor};
use axum::extract::{Json, State};
use quota_observe::{
    bundle::{self, BundleOptions},
    flight::{FlightRecorder, Metric, Resource},
    logger::{self, Logger},
    panic, paths, Level,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering::Relaxed},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};
const VERSION: &str = env!("CARGO_PKG_VERSION");
static STAGE: AtomicU8 = AtomicU8::new(0);
static REQUESTS: AtomicU64 = AtomicU64::new(0);
struct Diagnostics {
    root: PathBuf,
    session: String,
    log: Logger,
    flight: FlightRecorder,
}
static DIAG: OnceLock<Diagnostics> = OnceLock::new();
fn stage() -> &'static str {
    match STAGE.load(Relaxed) {
        0 => "startup",
        1 => "storage",
        2 => "running",
        _ => "shutdown",
    }
}
pub fn set_stage(n: u8) {
    STAGE.store(n, Relaxed)
}
pub fn init() {
    let root = paths::diag_dir(None);
    let session = quota_observe::id();
    panic::install_panic_hook("node", VERSION, &session, &root, stage);
    let log = Logger::new(root.clone(), "node", session.clone());
    let _ = logger::init_log_bridge(log.clone());
    let flight = FlightRecorder::new(root.clone(), Some(log.clone()));
    let _ = DIAG.set(Diagnostics {
        root,
        session,
        log,
        flight,
    });
    event(Level::Info, "node.start", None)
}
pub fn event(level: Level, code: &'static str, os: Option<i32>) {
    if let Some(d) = DIAG.get() {
        if level == Level::Error {
            d.flight.record_error(false)
        }
        d.log.emit(level, code, os, None, json!({"stage":stage()}))
    }
}
pub fn warning(code: &'static str) {
    event(Level::Warn, code, None)
}
pub fn ipc_error(e: &std::io::Error, backoff: bool) {
    if let Some(d) = DIAG.get() {
        d.flight.record_error(backoff);
        d.log.emit(
            Level::Error,
            "ipc.error",
            e.raw_os_error(),
            None,
            json!({"backoffs":u8::from(backoff)}),
        )
    }
}
pub fn fatal(code: i32) -> ! {
    if let Some(d) = DIAG.get() {
        event(Level::Error, "node.fatal", None);
        panic::record_fatal_exit("node", VERSION, &d.session, &d.root, code, stage());
        d.log.drain()
    }
    std::process::exit(code)
}
pub fn shutdown() {
    event(Level::Info, "node.shutdown", None);
    if let Some(d) = DIAG.get() {
        d.log.drain()
    }
}
// Keep just the slowest completed history job for this process, independent
// of the warning limiter. Archive traversal includes the streaming merge and
// is a subset of build_us. No history data or request parameters are retained.
#[derive(Default, serde::Serialize)]
pub(crate) struct HistoryTiming {
    pub permit_us: u64,
    pub lock_us: u64,
    pub snapshot_us: u64,
    pub dispatch_us: u64,
    pub build_us: u64,
    // Same blocking thread throughout build + encode. Windows CPU accounting
    // is quantized, so use cumulative deltas for short requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_cpu_us: Option<u64>,
    pub archive_merge_us: u64,
    pub encode_us: u64,
    pub resume_us: u64,
    pub total_us: u64,
}

type HistoryPeak = std::sync::Mutex<Option<(String, HistoryTiming)>>;
static HISTORY_PEAK: HistoryPeak = std::sync::Mutex::new(None);

static HISTORY_ABANDONED: AtomicU64 = AtomicU64::new(0);
pub(crate) fn history_abandoned() {
    HISTORY_ABANDONED.fetch_add(1, Relaxed);
}

static HISTORY_CPU_US: AtomicU64 = AtomicU64::new(0);
static HISTORY_CPU_SAMPLES: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
pub(crate) fn worker_cpu_us() -> Option<u64> {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentThread, GetThreadTimes},
    };
    let [mut created, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // The pseudo-handle belongs to this thread and the output buffers are live.
    let ok = unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    (ok != 0).then(|| (ticks(kernel) + ticks(user)) / 10)
}

#[cfg(all(test, windows))]
#[test]
fn history_worker_clock_is_monotone_on_one_thread() {
    let before = worker_cpu_us().unwrap();
    assert!(worker_cpu_us().unwrap() >= before);
}

impl HistoryTiming {
    // Record inside the blocking job, including work whose caller went away.
    #[cfg(windows)]
    pub fn record_cpu(&mut self, before: Option<u64>) {
        self.worker_cpu_us = before.and_then(|start| worker_cpu_us()?.checked_sub(start));
        if let Some(cpu) = self.worker_cpu_us {
            HISTORY_CPU_US.fetch_add(cpu, Relaxed);
            HISTORY_CPU_SAMPLES.fetch_add(1, Relaxed);
        }
    }

    pub fn finish(self) {
        if self.total_us > 500_000 && DIAG.get().is_some() {
            self.keep_peak(&HISTORY_PEAK);
        }
    }

    fn keep_peak(self, peak: &HistoryPeak) {
        let mut slot = peak.lock().unwrap_or_else(|e| e.into_inner());
        if slot
            .as_ref()
            .is_none_or(|(_, old)| old.total_us < self.total_us)
        {
            *slot = Some((quota_observe::timestamp(), self));
        }
    }
}

#[test]
fn history_peak_keeps_one_coherent_slow_request() {
    let peak = HistoryPeak::default();
    for (total_us, lock_us) in [(600000, 10), (1698010, 20), (750000, 30)] {
        HistoryTiming {
            total_us,
            lock_us,
            ..Default::default()
        }
        .keep_peak(&peak);
    }
    let (_, timing) = peak.into_inner().unwrap().unwrap();
    assert_eq!((timing.total_us, timing.lock_us), (1698010, 20));
}

pub fn timing(metric: Metric, start: Instant) {
    if let Some(d) = DIAG.get() {
        if matches!(metric, Metric::Live | Metric::History | Metric::Telemetry) {
            REQUESTS.fetch_add(1, Relaxed);
        }
        d.flight.record_latency(
            metric,
            start.elapsed().as_micros().min(u32::MAX as u128) as u32,
        )
    }
}
pub async fn monitor(process: Arc<ProcessMonitor>) {
    let Some(d) = DIAG.get() else { return };
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut idle_hot = 0;
    let mut ticks = 0;
    let mut prev = Resource::default();
    let mut growth = [0; 2];
    loop {
        interval.tick().await;
        let p = process.clone();
        let Ok(s) = tokio::task::spawn_blocking(move || p.sample()).await else {
            continue;
        };
        let kib = |n: Option<u64>| (n.unwrap_or_default() / 1024).min(u32::MAX as u64) as u32;
        let row = Resource {
            ts_sec: chrono::Utc::now().timestamp(),
            cpu_x100: (s.cpu_pct_1core.unwrap_or_default() * 100.) as u32,
            rss_kib: kib(s.rss_bytes),
            private_kib: kib(s.private_bytes.or(s.commit_bytes)),
            handles: s.handles.unwrap_or_default(),
            peak_latency_us: 0,
        };
        d.flight.record_resource(row);
        if d.flight.recording_remaining_sec() > 0 {
            d.log
                .emit(Level::Debug, "resource.cpu", None, None, json!(row))
        }
        idle_hot = if REQUESTS.swap(0, Relaxed) == 0 && row.cpu_x100 > 2500 {
            idle_hot + 1
        } else {
            0
        };
        if idle_hot >= 30 {
            d.flight
                .trigger_incident("resource.cpu", "resource.cpu", json!(row));
            idle_hot = 0
        }
        if ticks == 0 {
            for (i, (name, growing)) in [
                (
                    "resource.memory",
                    row.rss_kib > prev.rss_kib.saturating_add(1024)
                        || row.private_kib > prev.private_kib.saturating_add(1024),
                ),
                (
                    "resource.handles",
                    row.handles > prev.handles.saturating_add(8),
                ),
            ]
            .into_iter()
            .enumerate()
            {
                growth[i] = if prev.ts_sec > 0 && growing {
                    growth[i] + 1
                } else {
                    0
                };
                if growth[i] >= 5 {
                    d.flight.trigger_incident(name, name, json!(row));
                    growth[i] = 0
                }
            }
            prev = row;
        }
        ticks = (ticks + 1) % 60;
    }
}
fn failure(msg: &str) -> Json<Value> {
    Json(json!({"ok":false,"error":msg}))
}
pub async fn status() -> Json<Value> {
    let Some(d) = DIAG.get() else {
        return failure("diagnostics unavailable");
    };
    let Ok(health) = tokio::task::spawn_blocking(|| bundle::health_summary(&d.root)).await else {
        return failure("diagnostics unavailable");
    };
    let mut flight = d.flight.summary();
    if let Some((ts, timing)) = HISTORY_PEAK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        flight["slow_history"] = json!({"ts":ts, "timing":timing});
    }
    flight["history_abandoned"] = HISTORY_ABANDONED.load(Relaxed).into();
    let samples = HISTORY_CPU_SAMPLES.load(Relaxed);
    if samples != 0 {
        flight["history_worker_cpu_us"] = HISTORY_CPU_US.load(Relaxed).into();
        flight["history_worker_samples"] = samples.into();
    }
    flight["log_dropped_count"] = d.log.dropped_count().into();
    Json(json!({
        "ok":true,"diag_dir":d.root,"node_session":d.session,
        "recording_remaining_sec":d.flight.recording_remaining_sec(),
        "incidents_24h":health["incidents_24h"],"crashes_24h":health["crashes_24h"],
        "errors_24h":health["errors_24h"],"flight":flight,"health_summary":health
    }))
}
pub async fn record(Json(body): Json<Value>) -> Json<Value> {
    let Some(d) = DIAG.get() else {
        return failure("diagnostics unavailable");
    };
    if body.as_object().is_none_or(|m| m.len() != 1) {
        return failure("expected duration_sec or stop");
    }
    if body["stop"] == true {
        d.flight.stop_recording()
    } else if let Some(n) = body["duration_sec"].as_u64().filter(|&n| n > 0) {
        d.flight.start_recording(n)
    } else {
        return failure("invalid recording request");
    }
    Json(json!({"ok":true,"recording_remaining_sec":d.flight.recording_remaining_sec()}))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    output_path: Option<PathBuf>,
    gpui_snapshot: Option<Value>,
}
pub async fn export(State(ctx): State<ApiCtx>, Json(body): Json<Value>) -> Json<Value> {
    let Some(d) = DIAG.get() else {
        return failure("diagnostics unavailable");
    };
    let Ok(req) = serde_json::from_value::<Export>(body) else {
        return failure("invalid export request");
    };
    static EXPORT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(permit) = EXPORT.try_acquire() else {
        return failure("export in progress");
    };
    // Export must still work while a stalled WAL flush holds the state lock.
    let config = if let Ok(state) = ctx.state.try_read() {
        let c = &state.config;
        json!({
            "eco_qos":c.eco_qos,"pace_window_sec":c.effective_pace_window_sec(),
            "anchor_lease_sec":c.anchor_lease_sec,"links_count":c.links.len(),
            "ipc_enabled":!c.ipc_endpoint.is_empty(),"http_enabled":!c.api_bind.is_empty()
        })
    } else {
        json!({})
    };
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        d.log.drain();
        bundle::export_support_bundle(BundleOptions {
            root: &d.root,
            output: req.output_path.as_deref(),
            version: VERSION,
            flight: Some(d.flight.snapshot()),
            config,
            gpui_snapshot: req.gpui_snapshot,
        })
    })
    .await
    {
        Ok(Ok(v)) => Json(v),
        _ => failure("cannot export diagnostics to a new local .zip"),
    }
}
pub fn offline(output: Option<PathBuf>) -> std::io::Result<Value> {
    bundle::export_support_bundle(BundleOptions {
        root: &paths::diag_dir(None),
        output: output.as_deref(),
        version: VERSION,
        flight: None,
        config: json!({}),
        gpui_snapshot: None,
    })
}
