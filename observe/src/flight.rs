use crate::{logger::Logger, paths, redact::Redactor};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{sync_channel, SyncSender},
        Mutex,
    },
    time::Instant,
};

#[derive(Clone, Copy, Serialize, Default)]
pub struct TraceSample {
    pub rel_ms: u64,
    pub kind: u8,
    pub value_us: u32,
    pub aux: u32,
    pub flags: u16,
}
#[derive(Clone, Copy, Serialize, Default)]
pub struct Resource {
    pub ts_sec: i64,
    pub cpu_x100: u32,
    pub rss_kib: u32,
    pub private_kib: u32,
    pub handles: u32,
    pub peak_latency_us: u32,
}
#[derive(Clone, Copy, Default)]
pub struct FixedHistogram {
    bins: [u16; 24],
    count: u32,
    max: u32,
    over_budget: u32,
}
impl FixedHistogram {
    pub fn record(&mut self, us: u32, budget: u32) {
        let slot = (32 - us.leading_zeros()).min(23) as usize;
        self.bins[slot] = self.bins[slot].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.max = self.max.max(us);
        self.over_budget = self.over_budget.saturating_add(u32::from(us > budget))
    }
    fn quantile(&self, p: u64) -> u32 {
        let mut n = 0;
        for (i, b) in self.bins.iter().enumerate() {
            n += u64::from(*b);
            if n * 100 >= p * u64::from(self.count) {
                return ((1 << i) - 1).min(self.max);
            }
        }
        self.max
    }
    pub fn summary(&self) -> Value {
        json!({"count":self.count,"p50":self.quantile(50),"p95":self.quantile(95),"p99":self.quantile(99),"max":self.max,"over_budget":self.over_budget})
    }
}
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Metric {
    WalSync,
    LockWait,
    LockHold,
    Live,
    History,
    Telemetry,
    Frame,
}
const NAMES: [&str; 7] = [
    "storage.wal_sync_slow",
    "storage.lock_wait",
    "storage.lock_hold",
    "api.live",
    "api.history",
    "api.telemetry",
    "render.present_backpressure",
];
#[derive(Clone, Default)]
struct Second {
    ts_sec: i64,
    metrics: [FixedHistogram; 7],
    errors: u32,
    backoffs: u32,
    cpu_x100: u32,
}
impl Second {
    fn summary(&self) -> Value {
        let mut v = json!({"ts_sec":self.ts_sec,"errors":self.errors,"backoffs":self.backoffs,"cpu_x100":self.cpu_x100,"metrics":{}});
        for (k, m) in NAMES.iter().zip(&self.metrics) {
            if m.count > 0 {
                v["metrics"][k] = m.summary()
            }
        }
        v
    }
}
#[derive(Clone)]
struct Rings {
    trace: VecDeque<TraceSample>,
    seconds: VecDeque<Second>,
    resources: VecDeque<Resource>,
    peak: u32,
}
fn push<T>(q: &mut VecDeque<T>, cap: usize, v: T) {
    if q.len() == cap {
        q.pop_front();
    }
    q.push_back(v)
}
impl Rings {
    fn new() -> Self {
        Self {
            trace: VecDeque::with_capacity(1024),
            seconds: VecDeque::with_capacity(300),
            resources: VecDeque::with_capacity(1440),
            peak: 0,
        }
    }
    fn second(&mut self, ts: i64) -> &mut Second {
        if self.seconds.back().is_none_or(|s| s.ts_sec != ts) {
            push(
                &mut self.seconds,
                300,
                Second {
                    ts_sec: ts,
                    ..Default::default()
                },
            )
        }
        self.seconds.back_mut().unwrap()
    }
    fn snapshot(&self, ts: i64, incident: bool) -> Value {
        let seconds: Vec<_> = self
            .seconds
            .iter()
            .filter(|s| s.ts_sec > ts - 300)
            .map(Second::summary)
            .collect();
        let mut resources: Vec<_> = self
            .resources
            .iter()
            .rev()
            .filter(|r| r.ts_sec > ts - 86400)
            .take(if incident { 60 } else { 1440 })
            .collect();
        resources.reverse();
        json!({"trace":self.trace,"seconds":seconds,"resources":resources})
    }
}
struct Cooldown {
    kind: &'static str,
    at: Instant,
    count: u64,
    peak: u64,
}
struct Incident {
    process: &'static str,
    kind: &'static str,
    id: String,
    reason: &'static str,
    summary: Value,
    rings: Rings,
    ts: i64,
}
static SAMPLES: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);
pub fn emergency_summary() -> Value {
    json!({"sample_count":SAMPLES.load(Relaxed),"peak_us":PEAK.load(Relaxed)})
}
pub struct FlightRecorder {
    start: Instant,
    rings: Mutex<Rings>,
    cooldown: Mutex<Vec<Cooldown>>,
    tx: SyncSender<Incident>,
    until: AtomicU64,
    logger: Option<Logger>,
    missed: AtomicU64,
}
fn write_incidents(root: PathBuf, rx: std::sync::mpsc::Receiver<Incident>) {
    for i in rx {
        let Some(t) = chrono::DateTime::from_timestamp(i.ts, 0) else {
            continue;
        };
        let mut v = json!({"process":i.process,"incident_id":i.id,"kind":i.kind,"reason":i.reason,"ts":t.to_rfc3339(),"summary":i.summary,"flight":i.rings.snapshot(i.ts,true)});
        Redactor::default().sanitize(&mut v);
        let mut data = v.to_string();
        while data.len() > 512 * 1024 {
            let Some(seconds) = v["flight"]["seconds"].as_array_mut() else {
                break;
            };
            if seconds.is_empty() {
                break;
            }
            seconds.drain(..seconds.len().min(30));
            data = v.to_string()
        }
        if data.len() > 512 * 1024 || paths::prepare(&root).is_err() {
            continue;
        }
        let parent = root.join("incidents");
        let dir = parent.join(format!("{}-{}", t.format("%Y%m%d-%H%M%S"), i.id));
        if std::fs::create_dir(&dir).is_ok()
            && paths::atomic(&dir.join("snapshot.json"), data.as_bytes()).is_ok()
        {
            crate::counts::add(&root, "incidents", i.process, 1);
            paths::retain(&paths::entries(&parent), 5);
            let _ = paths::cleanup(&root);
        }
    }
}
impl FlightRecorder {
    pub fn new(root: PathBuf, logger: Option<Logger>) -> Self {
        let (tx, rx) = sync_channel::<Incident>(1);
        let _ = std::thread::Builder::new()
            .name("flight-recorder".into())
            .spawn(move || write_incidents(root, rx));
        Self {
            start: Instant::now(),
            rings: Mutex::new(Rings::new()),
            cooldown: Mutex::new(Vec::with_capacity(32)),
            tx,
            until: 0.into(),
            logger,
            missed: 0.into(),
        }
    }
    fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
    pub fn record_latency(&self, metric: Metric, us: u32) {
        self.record(metric, us, 0, 0)
    }
    pub fn record_frame(&self, us: u32, aux: u32, flags: u16) {
        self.record(Metric::Frame, us, aux, flags)
    }
    fn record(&self, metric: Metric, us: u32, aux: u32, flags: u16) {
        let (budget, critical) = match metric {
            Metric::History => (500000, 2000000),
            Metric::Live | Metric::Telemetry => (50000, 250000),
            Metric::Frame => (16667, 250000),
            _ => (50000, 200000),
        };
        self.sample(metric, us, aux, flags, budget);
        if us > budget {
            let event = NAMES[metric as usize];
            let id = if us > critical {
                self.trigger_incident(event, event, json!({"value_us":us}))
            } else {
                None
            };
            if let Some(l) = &self.logger {
                l.emit(
                    log::Level::Warn,
                    event,
                    None,
                    id,
                    json!({"value_us":us,"budget_us":budget}),
                )
            }
        }
    }
    /// Store a chart interval without also emitting a generic latency warning.
    /// The animation worker owns the streak policy and emits at most one event.
    pub fn sample_animation_frame(&self, us: u32, budget: u32) {
        self.sample(
            Metric::Frame,
            us,
            u32::from(budget == 5000),
            u16::from(us > budget),
            budget,
        );
    }

    fn sample(&self, metric: Metric, us: u32, aux: u32, flags: u16, budget: u32) {
        let index = metric as usize;
        SAMPLES.fetch_add(1, Relaxed);
        PEAK.fetch_max(us.into(), Relaxed);
        if let Ok(mut r) = self.rings.try_lock() {
            push(
                &mut r.trace,
                1024,
                TraceSample {
                    rel_ms: self.ms(),
                    kind: metric as u8,
                    value_us: us,
                    aux,
                    flags,
                },
            );
            r.peak = r.peak.max(us);
            r.second(chrono::Utc::now().timestamp()).metrics[index].record(us, budget);
        } else {
            self.missed.fetch_add(1, Relaxed);
        }
    }
    pub fn record_error(&self, backoff: bool) {
        if let Ok(mut r) = self.rings.try_lock() {
            let s = r.second(chrono::Utc::now().timestamp());
            s.errors = s.errors.saturating_add(1);
            s.backoffs = s.backoffs.saturating_add(backoff as u32)
        }
    }
    pub fn record_resource(&self, mut sample: Resource) {
        if let Ok(mut r) = self.rings.try_lock() {
            r.second(sample.ts_sec).cpu_x100 = sample.cpu_x100;
            r.peak = r.peak.max(sample.peak_latency_us);
            if let Some(last) = r
                .resources
                .back_mut()
                .filter(|p| p.ts_sec / 60 == sample.ts_sec / 60)
            {
                sample.peak_latency_us = last.peak_latency_us.max(sample.peak_latency_us);
                *last = sample;
            } else {
                push(&mut r.resources, 1440, sample)
            }
            let peak = std::mem::take(&mut r.peak);
            let last = r.resources.back_mut().unwrap();
            last.peak_latency_us = last.peak_latency_us.max(peak)
        }
    }
    pub fn trigger_incident(
        &self,
        kind: &'static str,
        reason: &'static str,
        mut summary: Value,
    ) -> Option<String> {
        let now = Instant::now();
        let peak = summary[match kind {
            "resource.cpu" => "cpu_x100",
            "resource.memory" => "rss_kib",
            "resource.handles" => "handles",
            _ => "value_us",
        }]
        .as_u64()
        .unwrap_or_default();
        let mut list = self.cooldown.try_lock().ok()?;
        if let Some(i) = list.iter().position(|c| c.kind == kind) {
            let c = &mut list[i];
            if c.at.elapsed().as_secs() < 600 {
                c.count += 1;
                c.peak = c.peak.max(peak);
                return None;
            }
            if summary.is_object() {
                summary["suppressed_count"] = c.count.into();
                summary["peak_us"] = c.peak.into()
            }
            list.swap_remove(i);
        }
        let id = crate::id();
        let rings = self.rings.try_lock().ok()?.clone();
        self.tx
            .try_send(Incident {
                process: self.logger.as_ref().map_or("node", Logger::process),
                kind,
                id: id.clone(),
                reason,
                summary,
                rings,
                ts: chrono::Utc::now().timestamp(),
            })
            .ok()?;
        if list.len() == 32 {
            list.remove(0);
        }
        list.push(Cooldown {
            kind,
            at: now,
            count: 0,
            peak: 0,
        });
        Some(id)
    }
    pub fn snapshot(&self) -> Value {
        let rings = self.rings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        rings.snapshot(chrono::Utc::now().timestamp(), false)
    }
    pub fn summary(&self) -> Value {
        let mut v = emergency_summary();
        v["dropped_count"] = self.missed.load(Relaxed).into();
        let list = self.cooldown.lock().unwrap_or_else(|e| e.into_inner());
        {
            v["suppressed_count"] = list.iter().map(|c| c.count).sum::<u64>().into();
            v["peak_latency_us"] = list.iter().map(|c| c.peak).max().unwrap_or_default().into()
        }
        v
    }
    pub fn start_recording(&self, duration_sec: u64) {
        let d = duration_sec.min(300);
        self.until.store(self.ms() + d * 1000, Relaxed);
        if let Some(l) = &self.logger {
            l.debug_for(d)
        }
    }
    pub fn stop_recording(&self) {
        self.start_recording(0)
    }
    pub fn recording_remaining_sec(&self) -> u64 {
        self.until
            .load(Relaxed)
            .saturating_sub(self.ms())
            .div_ceil(1000)
    }
}
#[test]
fn animation_budget_matches_trace_and_does_not_generate_generic_incidents() {
    let f = FlightRecorder::new(std::env::temp_dir().join(crate::id()), None);
    for (us, budget) in [(5001, 5000), (5001, 16667), (33305, 5000), (300000, 5000)] {
        f.sample_animation_frame(us, budget);
    }
    let r = f.rings.lock().unwrap();
    assert_eq!(
        r.trace.iter().map(|s| (s.aux, s.flags)).collect::<Vec<_>>(),
        [(1, 1), (0, 0), (1, 1), (1, 1)]
    );
    assert_eq!(
        r.seconds
            .iter()
            .map(|s| s.metrics[Metric::Frame as usize].over_budget)
            .sum::<u32>(),
        3
    );
    assert!(f.cooldown.lock().unwrap().is_empty());
}

#[test]
fn contention_counts_missed_trace_samples_only() {
    let f = FlightRecorder::new(std::env::temp_dir().join(crate::id()), None);
    let guard = f.rings.lock().unwrap();
    f.record_latency(Metric::Live, 500);
    f.record_latency(Metric::Telemetry, 500);
    drop(guard);
    f.record_latency(Metric::History, 1000);
    assert_eq!(f.summary()["dropped_count"], 2);
    assert_eq!(f.rings.lock().unwrap().trace.len(), 1);
}

#[test]
fn rings_and_cooldown() {
    let root = std::env::temp_dir().join(crate::id());
    let f = FlightRecorder::new(root.clone(), None);
    for n in 0..1500 {
        f.record_latency(Metric::Live, n);
        f.record_resource(Resource {
            ts_sec: n as i64 * 60,
            ..Default::default()
        })
    }
    let r = f.rings.lock().unwrap();
    assert_eq!(
        (r.trace.len(), r.seconds.len(), r.resources.len()),
        (1024, 300, 1440)
    );
    assert_eq!(r.trace[0].value_us, 476);
    drop(r);
    f.start_recording(500);
    assert_eq!(f.recording_remaining_sec(), 300);
    f.stop_recording();
    assert_eq!(f.recording_remaining_sec(), 0);
    f.record_latency(Metric::WalSync, 210000);
    f.record_latency(Metric::WalSync, 250000);
    assert_eq!(f.summary()["suppressed_count"], 1);
    for _ in 0..200 {
        if paths::entries(&root.join("incidents"))
            .iter()
            .any(|p| p.join("snapshot.json").exists())
            && crate::counts::total(&root, "incidents") == 1
        {
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10))
    }
    panic!("snapshot not written")
}

#[test]
fn histogram_and_budget() {
    let mut h = FixedHistogram::default();
    for us in 1..=100 {
        h.record(us, 80)
    }
    assert_eq!(
        h.summary(),
        json!({"count":100,"p50":63,"p95":100,"p99":100,"max":100,"over_budget":20})
    );
    let bytes =
        1024 * size_of::<TraceSample>() + 300 * size_of::<Second>() + 1440 * size_of::<Resource>();
    assert!(bytes < 256 * 1024);
}
