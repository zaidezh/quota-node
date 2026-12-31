use crate::motion::Mode;
use log::Level;
use quota_observe::{
    flight::{FlightRecorder, Metric},
    logger::{self, Logger},
    panic, paths,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        OnceLock,
        atomic::{AtomicU8, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
struct Diagnostics {
    root: PathBuf,
    session: String,
    log: Logger,
    flight: FlightRecorder,
}
static DIAG: OnceLock<Diagnostics> = OnceLock::new();
static STAGE: AtomicU8 = AtomicU8::new(0);
// Stage numbers match ui_stall::Stage. Only the UI thread changes the process stage.
thread_local! {
    static TASKBAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
// A background taskbar worker must not overwrite the UI thread's stage.
pub fn taskbar_thread() {
    TASKBAR.set(true);
}
fn current_stage() -> &'static str {
    if TASKBAR.get() {
        return "taskbar";
    }
    [
        "startup",
        "running",
        "paint",
        "ipc_apply",
        "layout",
        "taskbar",
        "shutdown",
    ][STAGE.load(Relaxed) as usize]
}
pub fn stage(id: u8) -> u8 {
    STAGE.swap(id, Relaxed)
}
pub fn init() {
    let root = paths::diag_dir(None);
    let session = quota_observe::id();
    panic::install_panic_hook("gpui", VERSION, &session, &root, current_stage);
    let log = Logger::new(root.clone(), "gpui", session.clone());
    let flight = FlightRecorder::new(root.clone(), Some(log.clone()));
    if logger::init_log_bridge(log.clone()).is_err() {
        log.emit(
            Level::Warn,
            "platform.warn",
            None,
            None,
            json!({"component":"log.warn"}),
        );
    }
    log.emit(
        Level::Info,
        "startup",
        None,
        None,
        json!({"version":VERSION}),
    );
    let _ = DIAG.set(Diagnostics {
        root,
        session,
        log,
        flight,
    });
}
pub fn running() {
    stage(1);
    if let Some(d) = DIAG.get() {
        d.log.emit(Level::Info, "running", None, None, json!({}));
    }
}
pub fn fatal() {
    if let Some(d) = DIAG.get() {
        d.log.emit(
            Level::Error,
            "platform.error",
            None,
            None,
            json!({"stage":"startup"}),
        );
        panic::record_fatal_exit("gpui", VERSION, &d.session, &d.root, 1, "startup");
    }
}
pub fn shutdown() {
    if let Some(d) = DIAG.get() {
        if stage(6) != 6 {
            d.log.emit(Level::Info, "shutdown", None, None, json!({}));
        }
        d.log.drain();
    }
}
pub fn record(seconds: u64) {
    if let Some(d) = DIAG.get() {
        if seconds == 0 {
            d.flight.stop_recording()
        } else {
            d.flight.start_recording(seconds)
        }
    }
}
pub fn remaining() -> u64 {
    DIAG.get().map_or(0, |d| d.flight.recording_remaining_sec())
}

const PRESENT: &str = "render.present_backpressure";
// Single UI producer, single watchdog consumer. A slot is a complete sample.
// No notification, mutex, heap allocation or retry on the paint path.
const N: usize = 256;
static FRAMES: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static WRITE: AtomicU64 = AtomicU64::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);
pub fn frame(dt: Duration, mode: Mode) {
    let budget = match mode {
        Mode::Fluid => 5000u64,
        Mode::Balanced => 16667,
        _ => return,
    };
    let us = micros(dt);
    let pos = WRITE.load(Relaxed);
    let slot = &FRAMES[pos as usize % N];
    if slot.load(Relaxed) != 0 {
        LOST.fetch_add(1, Relaxed);
        return;
    }
    slot.store((budget << 32) | u64::from(us), Relaxed);
    WRITE.store(pos.wrapping_add(1), Relaxed);
}
fn micros(dt: Duration) -> u32 {
    dt.as_micros().min(u32::MAX as u128) as u32
}

#[derive(Default)]
pub struct FrameWorker {
    recent: std::collections::VecDeque<u32>,
    late: u32,
    read: usize,
}
static STATS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
impl FrameWorker {
    // Histogram overruns follow the animation mode. Keep the existing
    // single-frame warning floor so 200 Hz jitter does not flood the log.
    fn classify(&mut self, us: u32, budget: u32) -> Option<bool> {
        self.late = if us > budget * 3 / 2 {
            self.late.saturating_add(1)
        } else {
            0
        };
        let incident = us > (4 * budget).max(25000) || self.late == 3;
        (incident || us > 16667).then_some(incident)
    }

    pub fn drain(&mut self) {
        let Some(d) = DIAG.get() else { return };
        let mut changed = false;
        for _ in 0..N {
            let sample = FRAMES[self.read].swap(0, Relaxed);
            if sample == 0 {
                break;
            }
            self.read = (self.read + 1) % N;
            let us = sample as u32;
            let budget = (sample >> 32) as u32;
            if self.recent.len() == N {
                self.recent.pop_front();
            }
            self.recent.push_back(us);
            changed = true;
            d.flight.sample_animation_frame(us, budget);
            if let Some(incident) = self.classify(us, budget) {
                let fields = json!({"value_us":us,"budget_us":budget,"frames":self.late});
                let id = if incident {
                    d.flight.trigger_incident(PRESENT, PRESENT, fields.clone())
                } else {
                    None
                };
                d.log.emit(Level::Warn, PRESENT, None, id, fields);
            }
        }
        if changed {
            let mut stats = STATS.lock().unwrap();
            stats.clear();
            stats.extend(self.recent.iter().copied());
        }
    }
}
static WARNINGS: AtomicU64 = AtomicU64::new(0);
static SEVERE: AtomicU64 = AtomicU64::new(0);
static MAX_STALL: AtomicU64 = AtomicU64::new(0);

pub fn stall(stage: u8, ms: u64, first: bool) {
    if first {
        WARNINGS.fetch_add(1, Relaxed);
    }
    MAX_STALL.fetch_max(ms, Relaxed);
    if ms > 500 {
        SEVERE.fetch_add(1, Relaxed);
    }
    if let Some(d) = DIAG.get() {
        let fields = json!({"stage":stage,"value_us":ms.saturating_mul(1000),"duration_ms":ms});
        if first {
            d.flight.record_error(false);
        }
        let id = if ms > 500 {
            d.flight.trigger_incident("gpui", PRESENT, fields.clone())
        } else {
            None
        };
        // Keep the 100 ms warning separate from severe stalls in the log limiter.
        let event = if ms > 500 { PRESENT } else { "gpui" };
        d.log.emit(Level::Warn, event, None, id, fields);
    }
}
// Stable numeric codes survive the shared redactor. No provider text or window names.
#[repr(u8)]
#[derive(Clone, Copy)]
pub enum ShellEvent {
    Probe = 1,
    UiaError,
    ExplorerRestart,
    TrayFailure,
}
pub fn shell(event: ShellEvent, elapsed: Duration, err: Option<i32>) {
    let Some(d) = DIAG.get() else { return };
    let (level, name) = match event {
        ShellEvent::Probe if elapsed <= Duration::from_millis(100) => return,
        ShellEvent::Probe => (Level::Warn, "platform.warn"),
        ShellEvent::ExplorerRestart => (Level::Info, "platform.info"),
        _ => (Level::Error, "platform.error"),
    };
    let fields = json!({"stage":5,"code":event as u8,"value_us":micros(elapsed)});
    d.flight.record_error(matches!(
        event,
        ShellEvent::ExplorerRestart | ShellEvent::TrayFailure
    ));
    let id = if matches!(event, ShellEvent::Probe) && elapsed > Duration::from_millis(500) {
        d.flight
            .trigger_incident(name, "platform.warn", fields.clone())
    } else {
        None
    };
    d.log.emit(level, name, err, id, fields);
}
pub fn ipc(metric: Metric, elapsed: Duration, error: Option<&std::io::Error>) {
    if let Some(d) = DIAG.get() {
        let us = micros(elapsed);
        let kind = metric as u8;
        d.flight.record_latency(metric, us);
        if let Some(e) = error {
            d.flight.record_error(false);
            let timeout = e.kind() == std::io::ErrorKind::TimedOut;
            d.log.emit(
                Level::Error,
                "ipc.error",
                e.raw_os_error(),
                None,
                json!({"kind":kind,"value_us":us,"flags":u8::from(timeout)}),
            );
        } else if remaining() > 0 {
            d.log.emit(
                Level::Debug,
                "log.debug",
                None,
                None,
                json!({"kind":kind,"value_us":us}),
            );
        }
    }
}

// Export worker only. rate is target Hz, mode is the index in Mode::ALL.
// Keep only shared redactor vocabulary and typed values, even in nested objects.
pub fn gpui_snapshot(mode: Mode, online: bool) -> Value {
    let mut frames = STATS.lock().unwrap().clone();
    frames.sort_unstable();
    let percentile = |p: usize| {
        frames
            .get(frames.len().saturating_sub(1) * p / 100)
            .copied()
    };
    let total: u64 = frames.iter().map(|&x| u64::from(x)).sum();
    let fps = frames.len() as u64 * 1_000_000 / total.max(1);
    let stalls = crate::ui_stall::summary();
    let d = DIAG.get();
    let f = d.map_or(Value::Null, |d| {
        d.log.drain();
        d.flight.summary()
    });
    json!({
        "version": VERSION,
        "session": d.map(|d| &d.session),
        "node": {"active": online},
        "rate": match mode { Mode::Fluid => 200, Mode::Balanced => 60, _ => 0 },
        "mode": mode as u8,
        "fps": fps,
        "frame_us": {
            "p50": percentile(50), "p95": percentile(95),
            "count": frames.len(), "dropped_count": LOST.load(Relaxed)
        },
        "gpui": {
            "total": WARNINGS.load(Relaxed), "over_budget": SEVERE.load(Relaxed),
            "duration_ms": MAX_STALL.load(Relaxed).max(stalls.max_stall_ms),
            "limit": stalls.threshold_ms, "count": stalls.total_stalls
        },
        "flight": {
            "sample_count": f["sample_count"].as_u64(), "peak_us": f["peak_us"].as_u64(),
            "dropped_count": f["dropped_count"].as_u64(),
            "suppressed_count": f["suppressed_count"].as_u64(),
            "peak_latency_us": f["peak_latency_us"].as_u64()
        },
        "dropped_count": d.map(|d| d.log.dropped_count()),
        "recording_remaining_sec": remaining()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_warning_per_frame_with_mode_specific_escalation() {
        let mut w = FrameWorker::default();
        assert_eq!(w.classify(5001, 5000), None);
        assert_eq!(w.classify(33305, 5000), Some(true));
        assert_eq!(w.classify(5000, 5000), None);
        assert_eq!(w.classify(18000, 16667), Some(false));
        assert_eq!(w.classify(33305, 16667), Some(false));
        assert_eq!(w.classify(33305, 16667), Some(false));
        assert_eq!(w.classify(33305, 16667), Some(true));
        assert_eq!(w.classify(16667, 16667), None);
        assert_eq!(w.classify(10000, 5000), None);
        assert_eq!(w.classify(10000, 5000), None);
        assert_eq!(w.classify(10000, 5000), Some(true));
    }

    #[test]
    fn snapshot_is_whitelisted_and_path_free() {
        let v = gpui_snapshot(Mode::Balanced, false);
        assert_eq!(v["rate"], 60);
        assert_eq!(v["node"]["active"], false);
        assert_eq!(v["version"], VERSION);
        let mut clean = v.clone();
        quota_observe::redact::Redactor::default().sanitize(&mut clean);
        assert_eq!(v, clean);
        let raw = v.to_string();
        assert!(!raw.contains(['\\', '/', '@']));
        for key in [
            "token", "password", "proxy", "path", "peer", "host", "user", "email", "prompt",
            "command", "address", "payload",
        ] {
            assert!(!raw.contains(key));
        }
    }
}
