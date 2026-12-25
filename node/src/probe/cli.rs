//! Antigravity CLI lifecycle hints. Only transcripts can create debits.
use super::{
    agy_transcript_path, canonical_path_key, extract_bounded_lines, is_forbidden, name_eq,
    name_starts_with, record_timestamp, strip_name_suffix, unix_seconds, TailCursor,
    AGY_WAL_MAX_AGE_SEC, MAX_FUTURE_SKEW_SEC, MAX_LINE,
};
use chrono::{Datelike, Local, LocalResult, NaiveDateTime, TimeZone};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const MAX_LOGS: usize = 256;
const MAX_HISTORY: usize = 512;
const IDLE_SEC: f64 = 1800.0;
const MAX_LOG_LINE: usize = 8192;

pub(super) fn is_log_root(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| name_eq(s, "log"))
}

pub(super) fn is_cli_log(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name_starts_with(name, "cli-")
        && strip_name_suffix(name, ".log").is_some()
        && !is_forbidden(name)
        && path.parent().is_some_and(is_log_root)
}

fn log_date(path: &Path) -> Option<chrono::NaiveDate> {
    let name = path.file_name()?.to_str()?;
    // The caller already checked the cli- prefix and .log suffix.
    let stamp = name.get(4..name.len().checked_sub(4)?)?;
    if stamp.len() != 15 {
        return None;
    }
    Some(
        NaiveDateTime::parse_from_str(stamp, "%Y%m%d_%H%M%S")
            .ok()?
            .date(),
    )
}

// Filter standard dated names before looking up metadata. Nonstandard
// names still use the modification time as the source of truth.
pub(super) fn recent_logs(root: &Path, now: SystemTime) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let yesterday = chrono::DateTime::<Local>::from(now).date_naive().pred_opt();
    let mut recent = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_cli_log(&path)
            || log_date(&path)
                .zip(yesterday)
                .is_some_and(|(date, cutoff)| date < cutoff)
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if meta.is_file()
            && now
                .duration_since(modified)
                .unwrap_or_default()
                .as_secs_f64()
                <= AGY_WAL_MAX_AGE_SEC
        {
            recent.push((modified, path));
        }
    }
    recent.sort_unstable_by(|a, b| b.cmp(a));
    recent.into_iter().take(MAX_LOGS).map(|(_, p)| p).collect()
}

fn model_hint(line: &str) -> Option<&str> {
    let id = if let Some((_, rest)) = line.split_once("Print mode: starting (") {
        rest.split_once("model=\"")?.1.split_once('"')?.0.trim()
    } else {
        line.split_once("Resolving model ")?
            .1
            .split_whitespace()
            .next()?
    };
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
    .then_some(id)
}

fn conversation_id(rest: &str) -> Option<&str> {
    let id = rest.split([',', ' ', '\t']).next()?;
    (id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        }))
    .then_some(id)
}

// glog uses local time without a year. Resolve New Year's Eve against the
// file's modification time, including when the scan happens in January.
fn glog_time(line: &str, modified: f64, now: f64) -> Option<f64> {
    let stamp = line.get(1..21)?;
    let year = Local.timestamp_opt(modified as i64, 0).single()?.year();
    [year, year - 1, year + 1]
        .into_iter()
        .filter_map(|year| {
            let naive =
                NaiveDateTime::parse_from_str(&format!("{year}{stamp}"), "%Y%m%d %H:%M:%S%.f")
                    .ok()?;
            closest_local(
                Local
                    .from_local_datetime(&naive)
                    .map(|t| t.timestamp_micros() as f64 / 1e6),
                now,
            )
        })
        .min_by(|a, b| (a - modified).abs().total_cmp(&(b - modified).abs()))
}

fn closest_local(times: LocalResult<f64>, now: f64) -> Option<f64> {
    match times {
        LocalResult::None => None,
        LocalResult::Single(t) => Some(t),
        LocalResult::Ambiguous(a, b) => Some(if (a - now).abs() <= (b - now).abs() {
            a
        } else {
            b
        }),
    }
}

// Startup cursors sit at EOF, so their last live event tells us nothing
// about a terminal response already on disk. Check once when binding a run.
fn ended_on_disk(path: &Path, started_at: f64, now: f64) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(len) = file.seek(SeekFrom::End(0)) else {
        return false;
    };
    let start = len.saturating_sub(MAX_LINE as u64 + 2);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err()
        || file.take(len - start).read_to_end(&mut bytes).is_err()
    {
        return false;
    }
    let mut lines = bytes.rsplit(|&b| b == b'\n');
    let Some(row) = lines.find_map(|line| serde_json::from_slice::<Value>(line).ok()) else {
        return false;
    };
    row["type"] == "PLANNER_RESPONSE"
        && row["tool_calls"].as_array().is_none_or(Vec::is_empty)
        && record_timestamp(&row, false, now).is_some_and(|ts| ts.is_finite() && ts > started_at)
}

#[derive(Default)]
struct CliLog {
    raw_path: PathBuf,
    cursor: TailCursor,
    model: Option<(String, f64)>,
    cid: Option<String>,
    transcript: Option<PathBuf>,
    started: Option<f64>,
    last_send: Option<f64>,
    modified: f64,
}

impl CliLog {
    fn clear_run(&mut self) {
        self.started = None;
        self.last_send = None;
    }

    fn stop_at(&mut self, end: f64) {
        if self.started.is_some_and(|start| start <= end) {
            // Another log may report a stop between two sends in this batch.
            self.last_send = self.last_send.filter(|&send| send > end);
            self.started = self.last_send;
        }
    }

    // Return explicit stops immediately, before a subsequent line can rebind the CID.
    fn parse(&mut self, line: &str, now: f64) -> Option<(&str, f64)> {
        let hint = model_hint(line);
        let sending = line.split_once("Sending user message to conversation ");
        let binding = sending
            .or_else(|| line.split_once("Created conversation "))
            .or_else(|| line.split_once("Print mode: conversation="));
        let stop = line.contains("Stopping conversation stream")
            || line.contains("Print mode: error")
            || line.contains("Print mode: failed")
            || line
                .split_once("Stream goroutine exited for ")
                .and_then(|(_, rest)| conversation_id(rest))
                .is_some_and(|cid| Some(cid) == self.cid.as_deref());
        if hint.is_none() && binding.is_none() && !stop {
            return None;
        }
        let ts = glog_time(line, self.modified, now).unwrap_or(self.modified);
        if !ts.is_finite() || ts > now + MAX_FUTURE_SKEW_SEC {
            return None;
        }
        if let Some(id) = hint {
            self.model = Some((id.to_owned(), ts));
        }
        if let Some((_, rest)) = binding {
            let cid = conversation_id(rest)?;
            if self.cid.as_deref() != Some(cid) {
                self.cid = Some(cid.to_owned());
                self.clear_run();
            }
            if sending.is_some() {
                self.started.get_or_insert(ts);
                self.last_send = Some(self.last_send.unwrap_or(ts).max(ts));
            }
        }
        if stop {
            self.stop_at(ts);
            let cid = self.cid.as_deref()?;
            return Some((cid, ts));
        }
        None
    }

    fn tail(&mut self, now: f64, mut on_stop: impl FnMut(&str, f64)) -> std::io::Result<bool> {
        let mut file = File::open(&self.raw_path)?;
        let mut remaining = self.cursor.position(&mut file, None, false)?;
        if self.cursor.offset == 0 {
            self.model = None;
            self.cid = None;
            self.clear_run();
        }
        self.modified = self.cursor.last_modified.map(unix_seconds).unwrap_or(now);
        let changed = remaining > 0;
        let mut buf = [0; MAX_LOG_LINE];
        while remaining > 0 {
            let n = file.read(&mut buf[..remaining.min(MAX_LOG_LINE as u64) as usize])?;
            if n == 0 {
                break;
            }
            self.cursor.offset += n as u64;
            remaining -= n as u64;
            for line in extract_bounded_lines(&buf[..n], &mut self.cursor.lines, MAX_LOG_LINE) {
                if let Some((cid, end)) = self.parse(&line, now) {
                    on_stop(cid, end);
                }
            }
        }
        Ok(changed)
    }
}

pub(super) struct CliFlight {
    pub(super) raw_path: PathBuf,
    pub(super) started_at: f64,
    pub(super) last_send: f64,
}

#[derive(Default)]
pub(super) struct CliLogTracker {
    logs: HashMap<PathBuf, CliLog>,
    // Keying by the full transcript path scopes CIDs to their own profile.
    models: HashMap<PathBuf, (String, f64)>,
    pub(super) active: BTreeMap<PathBuf, CliFlight>,
    last_stopped: HashMap<PathBuf, f64>,
}

fn cap_history<T>(map: &mut HashMap<PathBuf, T>, limit: usize, timestamp: impl Fn(&T) -> f64) {
    if map.len() > limit {
        let oldest = map
            .iter()
            .min_by(|(_, a), (_, b)| timestamp(a).total_cmp(&timestamp(b)))
            .unwrap()
            .0
            .clone();
        map.remove(&oldest);
    }
}

impl CliLogTracker {
    pub(super) fn needs_refresh(&mut self, now: f64) -> bool {
        self.expire(now);
        !self.active.is_empty() || self.logs.values().any(|log| log.started.is_some())
    }

    fn expire(&mut self, now: f64) {
        self.logs.retain(|_, log| now - log.modified <= IDLE_SEC);
        self.models.retain(|_, (_, t)| now - *t <= IDLE_SEC);
        self.last_stopped.retain(|_, t| now - *t <= IDLE_SEC);
    }

    pub(super) fn apply_stop(&self, path: &Path, cur: &mut TailCursor) {
        if self
            .last_stopped
            .get(path)
            .is_some_and(|&end| cur.last_ev_ts < end)
        {
            // Only retire the stale transcript. A newer CLI run is emitted separately.
            cur.reset_flight();
        }
    }

    pub(super) fn finish(&mut self, path: &Path) {
        if self.active.remove(path).is_some() {
            for log in self.logs.values_mut() {
                if log.transcript.as_deref() == Some(path) {
                    log.clear_run();
                }
            }
        }
    }

    pub(super) fn refresh(&mut self, dirty: Vec<PathBuf>, since: f64, now: f64) {
        self.expire(now);
        self.active.clear();
        let mut paths: BTreeMap<_, _> = dirty
            .into_iter()
            .map(|path| (canonical_path_key(&path), path))
            .collect();
        for (key, log) in &self.logs {
            if log.started.is_some() {
                paths
                    .entry(key.clone())
                    .or_insert_with(|| log.raw_path.clone());
            }
        }
        for (key, path) in paths {
            let Some(profile) = path.parent().and_then(Path::parent) else {
                continue;
            };
            let log = self.logs.entry(key).or_default();
            log.raw_path.clone_from(&path);
            let previous_send = log.last_send;
            // Resolve once on the blocking worker. Retry an unreadable active
            // log on the next refresh without synthesizing a stop.
            let transcript = |cid: &str| agy_transcript_path(&profile.join("brain").join(cid));
            let changed = log
                .tail(now, |cid, end| {
                    if now - end <= IDLE_SEC {
                        self.last_stopped
                            .entry(canonical_path_key(&transcript(cid)))
                            .and_modify(|t| *t = t.max(end))
                            .or_insert(end);
                        cap_history(&mut self.last_stopped, MAX_HISTORY, |t| *t);
                    }
                })
                .ok();
            log.transcript = None;
            if let (Some(changed), Some(cid)) = (changed, &log.cid) {
                let raw = transcript(cid);
                let tr = canonical_path_key(&raw);
                if changed {
                    if let Some((model, hint_ts)) = &log.model {
                        let slot = self.models.entry(tr.clone()).or_default();
                        if *hint_ts >= slot.1 {
                            *slot = (model.clone(), *hint_ts);
                        }
                    }
                }
                if previous_send != log.last_send
                    && log
                        .last_send
                        .is_some_and(|send| ended_on_disk(&raw, send, now))
                {
                    log.clear_run();
                }
                log.transcript = Some(tr);
            }
            cap_history(&mut self.logs, MAX_LOGS, |log| log.modified);
            cap_history(&mut self.models, MAX_HISTORY, |(_, ts)| *ts);
        }
        // Build the active set only from retained logs, even during a burst.
        for log in self.logs.values_mut() {
            if let Some(&end) = log
                .transcript
                .as_ref()
                .and_then(|tr| self.last_stopped.get(tr))
            {
                log.stop_at(end);
            }
            let (Some(start), Some(cid), Some(tr)) = (log.started, &log.cid, &log.transcript)
            else {
                continue;
            };
            if !(-MAX_FUTURE_SKEW_SEC..=AGY_WAL_MAX_AGE_SEC).contains(&(now - start)) {
                log.clear_run();
                continue;
            }
            let Some(profile) = log.raw_path.parent().and_then(Path::parent) else {
                continue;
            };
            if log.modified >= since
                || now - log.modified <= 120.0
                || profile
                    .join("conversations")
                    .join(format!("{cid}.db-wal"))
                    .is_file()
            {
                let last_send = log.last_send.unwrap_or(start);
                if self
                    .active
                    .get(tr)
                    .is_none_or(|run| last_send > run.last_send)
                {
                    self.active.insert(
                        tr.clone(),
                        CliFlight {
                            raw_path: agy_transcript_path(&profile.join("brain").join(cid)),
                            started_at: start,
                            last_send,
                        },
                    );
                }
            }
        }
    }

    // The transcript may be temporarily unreadable. Prefer a newer hint for
    // display without mutating the cursor ahead of its next successful read.
    pub(super) fn flight_model<'a>(&'a self, path: &Path, cur: Option<&'a TailCursor>) -> &'a str {
        if let Some((model, ts)) = self.models.get(path) {
            if cur.is_none_or(|c| c.accepts_model(*ts)) {
                return model;
            }
        }
        cur.map_or("gemini", |c| c.model.as_str())
    }

    pub(super) fn hint(&self, path: &Path) -> Option<(&str, f64)> {
        self.models
            .get(path)
            .map(|(model, ts)| (model.as_str(), *ts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regression::TestDir;
    use std::io::Write;
    use std::time::{Duration, UNIX_EPOCH};

    const CID: &str = "00000000-0000-4000-8000-000000000001";

    fn log_file(dir: &TestDir, age: u64, text: &str) -> PathBuf {
        let root = dir.0.join("log");
        fs::create_dir_all(&root).unwrap();
        let path = root.join(format!("cli-{age}.log"));
        let mut f = File::create(&path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(10_000 - age))
            .unwrap();
        path
    }

    #[test]
    fn dated_log_scan_skips_old_names_even_with_fresh_modification_times() {
        let dir = TestDir::new();
        let root = dir.0.join("log");
        fs::create_dir_all(&root).unwrap();
        let now = Local
            .with_ymd_and_hms(2025, 1, 1, 0, 5, 0)
            .single()
            .unwrap();
        let names = [
            "cli-20241230_235959.log",
            "cli-20241230_custom.log",
            "cli-20241231_235959.log",
            "cli-20250101_000100.log",
            "cli-unusual.log",
        ];
        for name in names {
            File::create(root.join(name))
                .unwrap()
                .set_modified(now.into())
                .unwrap();
        }
        let mut recent = recent_logs(&root, now.into());
        recent.sort();
        assert_eq!(
            recent,
            names[1..].iter().map(|n| root.join(n)).collect::<Vec<_>>()
        );
    }

    fn glog_stamp(t: i64) -> String {
        Local
            .timestamp_opt(t, 0)
            .single()
            .unwrap()
            .format("I%m%d %H:%M:%S.000000")
            .to_string()
    }

    #[test]
    fn glog_fold_picks_nearest_instant_and_rejects_future_lifecycle_events() {
        let fold = LocalResult::Ambiguous(1000., 4600.);
        assert_eq!(closest_local(fold, 1100.), Some(1000.));
        assert_eq!(closest_local(fold, 4550.), Some(4600.));
        let mut log = CliLog {
            modified: 10_000.,
            ..Default::default()
        };
        let send = |t| {
            format!(
                "{} Sending user message to conversation {CID}",
                glog_stamp(t)
            )
        };
        log.parse(&send(10_003), 10_000.);
        assert!(log.started.is_none());
        log.parse(&send(10_002), 10_000.);
        assert_eq!(log.started, Some(10_002.));
        let stop = log.parse(
            &format!("{} Stopping conversation stream", glog_stamp(10_003)),
            10_000.,
        );
        assert_eq!(stop, None);
        assert_eq!(log.started, Some(10_002.));
    }

    #[test]
    fn glog_start_resolves_local_year_and_subseconds() {
        let stamp = Local
            .with_ymd_and_hms(2024, 12, 31, 23, 59, 40)
            .single()
            .unwrap()
            .timestamp() as f64;
        assert_eq!(
            glog_time("I1231 23:59:40.440758 send", stamp + 30., stamp + 30.),
            Some(stamp + 0.440758)
        );
    }

    #[test]
    fn only_valid_hints_and_conversation_sends_start_runs() {
        assert_eq!(
            model_hint("Print mode: starting (mode=print, model=\" opus_1.2-low \")"),
            Some("opus_1.2-low")
        );
        for id in ["", " ", "a/b", "a b", "a:b", "\u{e9}"] {
            assert!(model_hint(&format!("Print mode: starting (model=\"{id}\")")).is_none());
        }
        let mut log = CliLog {
            modified: 1000.,
            ..Default::default()
        };
        log.parse("Resolving model haiku", 999.);
        assert_eq!(log.model.as_ref().map(|(m, _)| m.as_str()), Some("haiku"));
        assert_eq!(log.started, None);
        log.parse("Sending user message to conversation ../other", 999.);
        assert!(log.cid.is_none());
        log.parse(&format!("Created conversation {CID}"), 999.);
        assert_eq!(log.cid.as_deref(), Some(CID));
        log.parse(
            &format!("Print mode: conversation={CID}, sending message"),
            999.,
        );
        assert_eq!(log.started, None);
        for end in [
            "Stopping conversation stream".into(),
            format!("Stream goroutine exited for {CID}"),
            "Print mode: error".into(),
            "Print mode: failed".into(),
        ] {
            log.parse(&format!("Sending user message to conversation {CID}"), 999.);
            log.parse(
                "error getting token source: You are not logged into Antigravity",
                999.,
            );
            log.parse("silent auth succeeded", 999.);
            assert_eq!(log.started, Some(1000.));
            assert_eq!(log.parse(&end, 999.), Some((CID, 1000.)));
            assert_eq!(log.started, None);
        }
    }

    #[test]
    fn startup_checks_freshness_wal_terminal_response_and_cap() {
        let dir = TestDir::new();
        let text = format!("Resolving model opus\nSending user message to conversation {CID}\n");
        let old = log_file(&dir, 901, &text);
        let path = log_file(&dir, 121, &text);
        let root = dir.0.join("log");
        fs::write(root.join("other.log"), &text).unwrap();
        let recent = recent_logs(&root, UNIX_EPOCH + Duration::from_secs(10_000));
        assert_eq!(recent.as_slice(), std::slice::from_ref(&path));
        let tr = canonical_path_key(&agy_transcript_path(&dir.0.join("brain").join(CID)));
        let mut tracker = CliLogTracker::default();
        tracker.refresh(recent, 10_000., 10_000.);
        assert!(tracker.active.is_empty());
        assert_eq!(tracker.flight_model(&tr, None), "opus");
        fs::create_dir_all(dir.0.join("conversations")).unwrap();
        fs::write(
            dir.0.join("conversations").join(format!("{CID}.db-wal")),
            "",
        )
        .unwrap();
        tracker.refresh(vec![old], 10_000., 10_000.);
        assert_eq!(tracker.active[&tr].started_at, 9879.);
        tracker.refresh(vec![], 10_000., 10_780.);
        assert!(tracker.active.is_empty());
        tracker.refresh(vec![], 10_000., 12_000.);
        assert!(tracker.logs.is_empty() && tracker.models.is_empty());

        let tr = agy_transcript_path(&dir.0.join("brain").join(CID));
        fs::create_dir_all(tr.parent().unwrap()).unwrap();
        fs::write(
            &tr,
            "{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"1970-01-01T02:44:39.001Z\"}\n",
        )
        .unwrap();
        tracker.refresh(vec![path], 10_000., 10_000.);
        assert!(tracker.active.is_empty());
    }

    #[test]
    fn disk_and_cached_responses_require_valid_current_turn_timestamps() {
        let dir = TestDir::new();
        let tr = dir.0.join("transcript.jsonl");
        for (stamp, ended) in [
            ("invalid", false),
            ("1970-01-01T00:16:40Z", false),
            ("1970-01-01T00:16:40.500Z", false),
            ("1970-01-01T00:16:40.501Z", true),
        ] {
            let row = serde_json::json!({"type":"PLANNER_RESPONSE","created_at":stamp});
            fs::write(&tr, format!("{row}\n")).unwrap();
            assert_eq!(ended_on_disk(&tr, 1000.5, 1001.), ended);
            let cur = TailCursor {
                last_terminal_ts: record_timestamp(&row, false, 1001.).unwrap_or(f64::NAN),
                ..Default::default()
            };
            assert_eq!(cur.ends_cli_run(1000.5), ended);
        }
    }

    #[test]
    fn expired_deleted_and_evicted_hints_leave_live_transcripts_running() {
        for reason in ["timeout", "deleted", "evicted"] {
            let dir = TestDir::new();
            let path = log_file(
                &dir,
                0,
                &format!("Sending user message to conversation {CID}\n"),
            );
            let mut tracker = CliLogTracker::default();
            tracker.refresh(vec![path.clone()], 10_000., 10_000.);
            let tr = tracker.active.keys().next().unwrap().clone();
            let now = if reason == "timeout" {
                10_901.
            } else {
                10_100.
            };
            let mut dirty = vec![];
            if reason == "deleted" {
                fs::remove_file(&path).unwrap();
            } else if reason == "evicted" {
                for n in 0..MAX_LOGS - 1 {
                    tracker.logs.insert(
                        dir.0.join(format!("log/cli-extra-{n}.log")),
                        CliLog {
                            modified: 10_001.,
                            ..Default::default()
                        },
                    );
                }
                let extra = log_file(&dir, 1, "other\n");
                File::options()
                    .write(true)
                    .open(&extra)
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(10_002))
                    .unwrap();
                dirty.push(extra);
            }
            tracker.refresh(dirty, 10_000., now);
            assert!(tracker.last_stopped.is_empty(), "{reason}");
            assert!(tracker.active.is_empty(), "{reason}");
            let mut cur = TailCursor {
                last_ev_type: "GENERIC".into(),
                last_ev_ts: now - 1.,
                flight_started_at: 10_000.,
                ..Default::default()
            };
            tracker.apply_stop(&tr, &mut cur);
            assert_eq!(cur.agy_flight(now, false), Some((10_000., true)));
        }
    }

    #[test]
    fn explicit_completion_uses_event_time_and_spares_newer_turns() {
        let dir = TestDir::new();
        let text = format!("{} Resolving model opus\n{} Sending user message to conversation {CID}\n{} Stopping conversation stream\n",
            glog_stamp(950), glog_stamp(951), glog_stamp(1000));
        let path = log_file(&dir, 8999, &text);
        let mut tracker = CliLogTracker::default();
        tracker.refresh(vec![path.clone()], 900., 1001.);
        let tr = canonical_path_key(&agy_transcript_path(&dir.0.join("brain").join(CID)));
        assert_eq!(tracker.last_stopped[&tr], 1000.);
        assert_eq!(tracker.models[&tr].1, 950.);
        for (ts, expected) in [(999., 0.), (1000., 1000.), (1000.5, 1000.5)] {
            let mut cur = TailCursor {
                last_ev_ts: ts,
                flight_started_at: ts,
                ..Default::default()
            };
            tracker.apply_stop(&tr, &mut cur);
            assert_eq!(cur.flight_started_at, expected);
        }
        tracker.refresh(vec![path], 900., 1002.);
        let mut delayed = TailCursor {
            last_ev_ts: 999.,
            flight_started_at: 999.,
            ..Default::default()
        };
        tracker.apply_stop(&tr, &mut delayed);
        assert_eq!(delayed.agy_flight(1002., true), None);
        tracker.expire(2801.);
        assert!(tracker.last_stopped.is_empty());
    }

    #[test]
    fn second_send_in_one_log_survives_an_intervening_stop_in_another() {
        let dir = TestDir::new();
        let send = format!("Sending user message to conversation {CID}\n");
        let a = log_file(
            &dir,
            9898,
            &format!("{} {send}{} {send}", glog_stamp(100), glog_stamp(102)),
        );
        let b = log_file(
            &dir,
            9899,
            &format!("Created conversation {CID}\nStopping conversation stream\n"),
        );
        let mut tracker = CliLogTracker::default();
        let log_key = canonical_path_key(&a);
        tracker.refresh(vec![a, b], 90., 102.);
        assert_eq!(tracker.logs[&log_key].last_send, Some(102.));
        let key = canonical_path_key(&agy_transcript_path(&dir.0.join("brain").join(CID)));
        assert_eq!(tracker.last_stopped[&key], 101.);
        assert_eq!(tracker.active[&key].started_at, 102.);
    }

    #[test]
    fn multiple_logs_require_a_strictly_newer_send_to_supersede_a_stop() {
        let dir = TestDir::new();
        let send = format!("Sending user message to conversation {CID}\n");
        let old = log_file(&dir, 9100, &send);
        let stop = log_file(
            &dir,
            9000,
            &format!("Created conversation {CID}\nStopping conversation stream\n"),
        );
        let same = log_file(&dir, 8999, &format!("{} {send}", glog_stamp(1000)));
        let mut tracker = CliLogTracker::default();
        tracker.refresh(vec![old.clone(), stop, same], 900., 1001.);
        let raw = agy_transcript_path(&dir.0.join("brain").join(CID));
        let key = canonical_path_key(&raw);
        assert_eq!(tracker.last_stopped[&key], 1000.);
        assert!(tracker.active.is_empty());
        tracker.refresh(vec![old], 900., 1001.);
        assert!(tracker.active.is_empty());

        fs::create_dir_all(raw.parent().unwrap()).unwrap();
        fs::write(
            &raw,
            "{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"1970-01-01T00:16:40Z\"}\n",
        )
        .unwrap();
        let resume = log_file(
            &dir,
            8998,
            &format!("{} {send}", glog_stamp(1000).replace(".000000", ".500000")),
        );
        tracker.refresh(vec![resume.clone()], 900., 1002.);
        assert_eq!(tracker.active[&key].started_at, 1000.5);
        assert_eq!(tracker.active[&key].raw_path, raw);
        assert_eq!(tracker.logs[&canonical_path_key(&resume)].raw_path, resume);
        assert_eq!(tracker.last_stopped[&key], 1000.);
    }

    #[test]
    fn same_batch_stops_survive_resumes_and_history_is_bounded() {
        let dir = TestDir::new();
        let mut text = String::new();
        for i in 0..=MAX_HISTORY {
            let cid = format!("00000000-0000-4000-8000-{i:012x}");
            let stamp = glog_stamp(1000 + i as i64);
            text.push_str(&format!(
                "{stamp} Created conversation {cid}\n{stamp} Stream goroutine exited for {cid}\n"
            ));
        }
        text.push_str(&format!("Sending user message to conversation {CID}\n"));
        let path = log_file(&dir, 8400, &text);
        let mut tracker = CliLogTracker::default();
        tracker.refresh(vec![path], 900., 1600.);
        let key =
            |id: &str| canonical_path_key(&agy_transcript_path(&dir.0.join("brain").join(id)));
        assert_eq!(tracker.last_stopped.len(), MAX_HISTORY);
        assert!(!tracker
            .last_stopped
            .contains_key(&key("00000000-0000-4000-8000-000000000000")));
        assert_eq!(tracker.last_stopped[&key(CID)], 1001.);
        assert_eq!(tracker.active[&key(CID)].started_at, 1600.);
    }

    #[test]
    fn terminal_response_retires_live_cli_and_specific_transcript_model_wins() {
        let dir = TestDir::new();
        let path = log_file(
            &dir,
            0,
            &format!("Resolving model opus\nSending user message to conversation {CID}\n"),
        );
        let tr = canonical_path_key(&agy_transcript_path(&dir.0.join("brain").join(CID)));
        let mut tracker = CliLogTracker::default();
        tracker.refresh(vec![path.clone()], 10_000., 10_000.);
        assert_eq!(tracker.active[&tr].started_at, 10_000.);
        let mut cur = TailCursor {
            model: "gemini".into(),
            model_is_default: true,
            ..Default::default()
        };
        assert_eq!(tracker.flight_model(&tr, Some(&cur)), "opus");
        let mut st = dir.boot();
        let row =
            r#"{"created_at":"1970-01-01T02:46:40Z","type":"PLANNER_RESPONSE","output_tokens":42}"#;
        super::super::parse_agy_lines(
            &[row.into()],
            &mut cur,
            10_000.,
            9990.,
            &mut st,
            tracker.hint(&tr),
        );
        assert_eq!(st.debits[0].model, "opus");
        assert!(cur.model_is_default);
        cur.set_model("gemini-4-pro", 10_000.);
        assert_eq!(tracker.flight_model(&tr, Some(&cur)), "opus");
        cur.set_model("gemini-4", 10_001.);
        assert_eq!(tracker.flight_model(&tr, Some(&cur)), "gemini-4");
        cur.set_model("gemini", 10_002.);
        assert_eq!(tracker.flight_model(&tr, Some(&cur)), "gemini");
        tracker.finish(&tr);
        tracker.refresh(vec![path], 10_000., 10_005.);
        assert!(tracker.active.is_empty());
    }

    #[test]
    fn incremental_logs_handle_partial_writes_rotation_and_stale_preboot_runs() {
        let dir = TestDir::new();
        let send = format!("Sending user message to conversation {CID}");
        let oversized = "x".repeat(MAX_LOG_LINE + 1);
        let path = log_file(
            &dir,
            100,
            &format!("{oversized}{send}\nResolving model sonnet\n{send}"),
        );
        let mut tracker = CliLogTracker::default();
        tracker.refresh(vec![path.clone()], 10_000., 10_000.);
        assert!(tracker.active.is_empty());
        let f = File::options().append(true).open(&path).unwrap();
        writeln!(&f).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(9900))
            .unwrap();
        drop(f);
        tracker.refresh(vec![path.clone()], 10_000., 10_000.);
        assert_eq!(tracker.active.len(), 1);
        tracker.refresh(vec![], 10_000., 10_021.);
        assert!(tracker.active.is_empty());
        fs::write(
            &path,
            format!("Sending user message to conversation {CID}\n"),
        )
        .unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(10_100))
            .unwrap();
        tracker.refresh(vec![path.clone()], 10_000., 10_100.);
        assert_eq!(tracker.active.len(), 1);
        tracker.refresh(vec![], 10_000., 10_999.);
        assert_eq!(tracker.active.len(), 1);
        writeln!(
            File::options().append(true).open(&path).unwrap(),
            "Stopping conversation stream"
        )
        .unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(11_000))
            .unwrap();
        tracker.refresh(vec![], 10_000., 11_000.);
        assert!(tracker.active.is_empty());
        assert_eq!(tracker.last_stopped.len(), 1);
    }
}
