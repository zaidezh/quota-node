use crate::{paths, redact::Redactor};
use log::{Level, Log, Metadata, Record};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc::{sync_channel, SyncSender},
        Arc,
    },
    time::{Duration, Instant},
};

const MAX: u64 = 1024 * 1024;
struct Event {
    at: Instant,
    ts: String,
    level: Level,
    event: &'static str,
    os_err: Option<i32>,
    incident: Option<String>,
    fields: Value,
}
enum Job {
    Line(Event),
    Flush(SyncSender<()>),
}
#[derive(Clone)]
pub struct Logger(Arc<Sender>);
struct Sender {
    process: &'static str,
    tx: SyncSender<Job>,
    queued: AtomicUsize,
    dropped: AtomicU64,
    debug_until: AtomicU64,
    start: Instant,
}
#[derive(Default)]
struct Limiter(HashMap<(&'static str, Option<i32>), Window>);
struct Window {
    level: Level,
    until: Instant,
    delay: u64,
    count: u64,
    peak: u64,
    peak_ts: Option<String>,
}
impl Limiter {
    // When the source goes silent, still publish the pending window.
    fn pending(&self) -> Option<Instant> {
        self.0
            .values()
            .filter(|w| w.count > 0)
            .map(|w| w.until)
            .min()
    }
    fn due(&mut self, now: Instant) -> Option<Event> {
        let (&(event, os_err), w) = self
            .0
            .iter_mut()
            .find(|(_, w)| w.count > 0 && w.until <= now)?;
        // The synthetic line accounts for the last suppressed occurrence.
        w.count -= 1;
        Some(Event {
            at: now,
            ts: crate::timestamp(),
            event,
            os_err,
            level: w.level,
            incident: None,
            fields: json!({"value_us":w.peak}),
        })
    }
    // Event codes include the component prefix.
    fn check(&mut self, e: &Event) -> Option<(u64, u64, Option<String>)> {
        let key = (e.event, e.os_err);
        let peak = e.fields["value_us"].as_u64().unwrap_or_default();
        if let Some(w) = self.0.get_mut(&key) {
            if e.at < w.until {
                w.count += 1;
                if peak > w.peak {
                    w.peak = peak;
                    w.peak_ts = Some(e.ts.clone());
                }
                return None;
            }
            let result = (w.count, w.peak, w.peak_ts.take());
            w.delay = if w.count == 0 && w.peak == 0 {
                60
            } else {
                (w.delay * 2).min(900)
            };
            w.until = e.at + Duration::from_secs(w.delay);
            w.count = 0;
            w.peak = 0;
            return Some(result);
        }
        if self.0.len() == 256 {
            if let Some(k) = self.0.iter().min_by_key(|(_, w)| w.until).map(|(k, _)| *k) {
                self.0.remove(&k);
            }
        }
        self.0.insert(
            key,
            Window {
                level: e.level,
                until: e.at + Duration::from_secs(60),
                delay: 60,
                count: 0,
                peak: 0,
                peak_ts: None,
            },
        );
        Some((0, 0, None))
    }
}
fn append(root: &Path, process: &str, line: &[u8]) -> io::Result<()> {
    let logs = root.join("logs");
    let file = logs.join(format!("{process}.jsonl"));
    if file.is_symlink() || logs.is_symlink() {
        return Err(io::Error::other("invalid log path"));
    }
    if file
        .metadata()
        .is_ok_and(|m| m.len() + line.len() as u64 > MAX)
    {
        let one = logs.join(format!("{process}.1.jsonl"));
        let two = logs.join(format!("{process}.2.jsonl"));
        if one.exists() {
            fs::rename(&one, two)?
        }
        fs::rename(&file, one)?;
    }
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(file)?
        .write_all(line)
}
fn write_events(
    root: PathBuf,
    process: &'static str,
    session: String,
    weak: std::sync::Weak<Sender>,
    rx: std::sync::mpsc::Receiver<Job>,
) {
    let mut limiter = Limiter::default();
    let mut retry = Instant::now();
    let mut backlog = VecDeque::new();
    let mut r = Redactor::default();
    let _ = paths::prepare(&root).and_then(|_| paths::cleanup(&root));
    loop {
        let deadline = limiter
            .pending()
            .into_iter()
            .chain((!backlog.is_empty()).then_some(retry))
            .min();
        let mut synthetic = false;
        let job = if let Some(deadline) = deadline {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(j) => Some(j),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    synthetic = true;
                    limiter.due(Instant::now()).map(Job::Line)
                }
                Err(_) => break,
            }
        } else {
            rx.recv().ok()
        };
        if let Some(job) = job {
            match job {
                Job::Flush(ack) => {
                    let _ = ack.try_send(());
                    continue;
                }
                Job::Line(mut e) => {
                    if !synthetic {
                        if let Some(s) = weak.upgrade() {
                            s.queued.fetch_sub(1, Relaxed);
                        }
                    }
                    let (count, peak, peak_ts) = if e.level == Level::Debug {
                        (0, 0, None)
                    } else if let Some(v) = limiter.check(&e) {
                        v
                    } else {
                        continue;
                    };
                    if let Some(obj) = e.fields.as_object_mut() {
                        obj.retain(|k, _| crate::redact::allowed_key(k));
                    } else {
                        e.fields = json!({})
                    }
                    let mut line = json!({"ts":e.ts,"process":process,"session":session,"level":e.level.as_str(),"event":e.event,"fields":e.fields});
                    if let Some(code) = e.os_err {
                        line["os_err"] = code.into()
                    }
                    if let Some(id) = e.incident {
                        line["incident"] = id.into()
                    }
                    if count > 0 || synthetic {
                        line["suppressed"] = count.into();
                        line["fields"]["suppressed_count"] = (count + u64::from(synthetic)).into();
                        line["fields"]["peak_us"] = peak.into();
                        if let Some(ts) = peak_ts {
                            line["fields"]["peak_ts"] = ts.into();
                        }
                    }
                    if e.level == Level::Error
                        && Instant::now() >= retry
                        && !root.join("logs").is_symlink()
                    {
                        crate::counts::add(&root, "errors", process, 1 + count)
                    }
                    r.sanitize(&mut line);
                    let mut data = line.to_string().into_bytes();
                    data.push(b'\n');
                    if data.len() > 16384 {
                        continue;
                    }
                    if backlog.len() == 64 {
                        backlog.pop_front();
                    }
                    backlog.push_back(data);
                }
            }
        } else if backlog.is_empty() {
            break;
        }
        if Instant::now() >= retry {
            while let Some(line) = backlog.front() {
                if append(&root, process, line).is_err() {
                    let _ = paths::prepare(&root);
                    retry = Instant::now() + Duration::from_secs(60);
                    break;
                }
                backlog.pop_front();
            }
            let _ = paths::cleanup(&root);
        }
    }
}
impl Logger {
    pub fn new(root: PathBuf, process: &'static str, session: String) -> Self {
        assert!(matches!(process, "node" | "gpui"));
        let (tx, rx) = sync_channel(256);
        let s = Self::sender(tx, process);
        let weak = Arc::downgrade(&s.0);
        let _ = std::thread::Builder::new()
            .name("diagnostic-log".into())
            .spawn(move || write_events(root, process, session, weak, rx));
        s
    }
    fn sender(tx: SyncSender<Job>, process: &'static str) -> Self {
        Self(Arc::new(Sender {
            process,
            tx,
            queued: 0.into(),
            dropped: 0.into(),
            debug_until: 0.into(),
            start: Instant::now(),
        }))
    }
    pub(crate) fn process(&self) -> &'static str {
        self.0.process
    }
    pub fn dropped_count(&self) -> u64 {
        self.0.dropped.load(Relaxed)
    }
    pub fn debug_for(&self, secs: u64) {
        self.0.debug_until.store(
            self.0.start.elapsed().as_millis() as u64 + secs.min(300) * 1000,
            Relaxed,
        )
    }
    pub fn emit(
        &self,
        level: Level,
        event: &'static str,
        os_err: Option<i32>,
        incident: Option<String>,
        fields: Value,
    ) {
        if level >= Level::Debug && !self.debugging() {
            return;
        }
        let n = self.0.queued.fetch_add(1, Relaxed);
        if (n >= 224 && level > Level::Warn)
            || self
                .0
                .tx
                .try_send(Job::Line(Event {
                    at: Instant::now(),
                    ts: crate::timestamp(),
                    level,
                    event,
                    os_err,
                    incident,
                    fields,
                }))
                .is_err()
        {
            self.0.queued.fetch_sub(1, Relaxed);
            self.0.dropped.fetch_add(1, Relaxed);
        }
    }
    fn debugging(&self) -> bool {
        self.0.debug_until.load(Relaxed) > self.0.start.elapsed().as_millis() as u64
    }
    /// Only for shutdown or a blocking export worker.
    pub fn drain(&self) {
        let (tx, rx) = sync_channel(1);
        if self.0.tx.try_send(Job::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
    }
}
impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        m.level() <= Level::Info || self.debugging()
    }
    fn log(&self, r: &Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let event = match r.level() {
            Level::Error if r.target().contains("renderer") => "renderer.error",
            Level::Error if r.target().contains("platform") => "platform.error",
            Level::Warn if r.target().contains("renderer") => "renderer.warn",
            Level::Warn if r.target().contains("platform") => "platform.warn",
            Level::Info if r.target().contains("renderer") => "renderer.info",
            Level::Info if r.target().contains("platform") => "platform.info",
            Level::Error => "log.error",
            Level::Warn => "log.warn",
            Level::Info => "log.info",
            _ => "log.debug",
        };
        let msg = r.args().as_str().unwrap_or("<redacted>");
        self.emit(
            r.level(),
            event,
            None,
            None,
            json!({"message":crate::redact::sanitize_log_message(r.target(),msg)}),
        )
    }
    fn flush(&self) {
        self.drain()
    }
}
pub fn init_log_bridge(logger: Logger) -> Result<(), log::SetLoggerError> {
    log::set_logger(Box::leak(Box::new(logger)))?;
    log::set_max_level(log::LevelFilter::Debug);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overflow() {
        let (tx, _rx) = sync_channel(256);
        let l = Logger::sender(tx, "node");
        for _ in 0..300 {
            l.emit(Level::Info, "node.start", None, None, Value::Null)
        }
        l.emit(Level::Error, "node.fatal", None, None, Value::Null);
        assert_eq!(l.dropped_count(), 76);
        assert_eq!(l.0.queued.load(Relaxed), 225)
    }
    #[test]
    fn rotation() {
        let root = std::env::temp_dir().join(crate::id());
        paths::prepare(&root).unwrap();
        for _ in 0..7 {
            append(&root, "node", &vec![0; MAX as usize]).unwrap()
        }
        assert_eq!(paths::entries(&root.join("logs")).len(), 3);
        fs::remove_dir_all(root).unwrap()
    }
    #[test]
    fn silent_window_reports_time_of_peak_before_restart() {
        let mut limiter = Limiter::default();
        let mut event = Event {
            at: Instant::now(),
            ts: crate::timestamp(),
            level: Level::Warn,
            event: "api.history",
            os_err: None,
            incident: None,
            fields: json!({"value_us":500001}),
        };
        limiter.check(&event).unwrap();
        let peak = "2026-12-31T12:33:24.525Z";
        event.ts = peak.into();
        event.fields = json!({"value_us":2681650});
        assert!(limiter.check(&event).is_none());
        event.ts = "2026-12-31T12:41:16.637Z".into();
        event.fields = json!({"value_us":1785617});
        assert!(limiter.check(&event).is_none());
        let due = limiter.due(event.at + Duration::from_secs(60)).unwrap();
        assert_eq!(limiter.check(&due), Some((1, 2681650, Some(peak.into()))));
        let mut fields = json!({"peak_ts":peak});
        crate::redact::Redactor::default().sanitize(&mut fields);
        assert_eq!(fields["peak_ts"], peak);
        assert!(limiter.pending().is_none());
    }

    #[test]
    fn backoff() {
        let mut l = Limiter::default();
        let mut e = Event {
            at: Instant::now(),
            ts: String::new(),
            level: Level::Warn,
            event: "ipc.error",
            os_err: None,
            incident: None,
            fields: json!({"value_us":9}),
        };
        assert!(l.check(&e).is_some());
        for n in [60, 120, 240, 480, 900, 900] {
            e.at += Duration::from_secs(n - 1);
            assert!(l.check(&e).is_none());
            e.at += Duration::from_secs(1);
            assert_eq!(l.check(&e), Some((1, 9, Some(e.ts.clone()))))
        }
    }
}
