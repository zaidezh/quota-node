//! OS file notifications with periodic root discovery and active-flight expiry.
//! Billable records must carry a timestamp at or after the current activation.
//! AGY and Codex check remote anchor leases independently before polling.

mod cli;

use crate::codec::PoolCode;
use crate::config::NodeRole;
use crate::state::{ActiveFlight, ClaudePingState, NodeState, PingPhase};
use crate::storage::AnchorRecord;
use cli::CliLogTracker;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;
use tokio::sync::{mpsc, RwLock};
use tokio::time::Instant;

const FORBIDDEN_FILES: &[&str] = &[
    "auth.json",
    ".credentials.json",
    "cookies",
    "cookies.sqlite",
];

#[derive(Default)]
struct TailCursor {
    offset: u64,
    last_modified: Option<SystemTime>,
    /// Incomplete-line byte buffer so partial JSONL writes never lose events (P1-10!)
    lines: JsonLines,
    identity: Option<FileIdentity>,
    model: String,
    model_ts: f64,
    model_is_default: bool,
    deferred_sniff: bool,
    scanning_history: bool,
    last_ev_type: String,
    last_has_tools: bool,
    last_ev_ts: f64,
    last_terminal_ts: f64,
    prev_step_ts: f64,
    wal_activity_ts: f64,
    /// Stable across activity within a single turn.
    flight_started_at: f64,
}

pub(crate) const MAX_FUTURE_SKEW_SEC: f64 = 2.0;
const OPEN_TURN_SEC: f64 = 180.0;
const AGY_WAL_MAX_AGE_SEC: f64 = 900.0;
const MAX_LINE: usize = 2 * 1024 * 1024;
#[derive(Default)]
struct JsonLines {
    pending: Vec<u8>,
    skipping: bool,
    dropped: u64,
}

fn extract_complete_lines(chunk: &[u8], buf: &mut JsonLines) -> Vec<String> {
    extract_bounded_lines(chunk, buf, MAX_LINE)
}

fn extract_bounded_lines(chunk: &[u8], buf: &mut JsonLines, limit: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for part in chunk.split_inclusive(|&b| b == b'\n') {
        let complete = part.ends_with(b"\n");
        let bytes = part.strip_suffix(b"\n").unwrap_or(part);
        if !buf.skipping {
            if buf.pending.len() + bytes.len() > limit {
                buf.pending.clear();
                buf.skipping = true;
                buf.dropped += 1;
            } else {
                buf.pending.extend_from_slice(bytes);
                if complete {
                    if let Ok(line) = std::str::from_utf8(&buf.pending) {
                        if !line.trim().is_empty() {
                            lines.push(line.trim().to_owned());
                        }
                    }
                    buf.pending.clear();
                }
            }
        }
        if complete {
            buf.skipping = false;
        }
    }
    lines
}

#[cfg(windows)]
type FsFileId = (u32, u32, u32);
#[cfg(unix)]
type FsFileId = (u64, u64);

#[cfg(unix)]
fn file_id(file: &File) -> std::io::Result<(FsFileId, bool)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok(((meta.dev(), meta.ino()), meta.nlink() > 1))
}

#[cfg(windows)]
fn file_id(file: &File) -> std::io::Result<(FsFileId, bool)> {
    use std::{ffi::c_void, os::windows::io::AsRawHandle};
    // BY_HANDLE_FILE_INFORMATION uses DWORD fields and pairs of DWORDs for FILETIME.
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        attrs: u32,
        created: [u32; 2],
        accessed: [u32; 2],
        written: [u32; 2],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(handle: *mut c_void, info: *mut Info) -> i32;
    }
    let mut info = Info::default();
    // SAFETY: file owns a live handle for the call and Info has the Win32 ABI.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((
        (info.volume, info.index_high, info.index_low),
        info.links > 1,
    ))
}

struct FileIdentity {
    id: FsFileId,
    multi_linked: bool,
    prefix_len: usize,
    fingerprint: blake3::Hash,
}

impl TailCursor {
    fn live_event(&mut self, obj: &Value, codex: bool, since: f64, now: f64) -> Option<f64> {
        let ts = eligible_timestamp(obj, codex, since, now);
        // A rescan or rotation may start at byte zero. Read historical declarations
        // in order until the first live event, without ingesting old activity.
        if self.scanning_history {
            if ts.is_some() {
                self.scanning_history = false;
            } else if let Some(model) = declared_model(obj, codex) {
                if let Some(ts) = record_timestamp(obj, codex, now) {
                    self.set_model(model, ts);
                }
            }
        }
        ts
    }

    fn accepts_model(&self, ts: f64) -> bool {
        self.model_is_default || ts >= self.model_ts
    }

    fn set_model(&mut self, model: &str, ts: f64) {
        if self.accepts_model(ts) {
            self.model = model.to_owned();
            self.model_ts = ts;
            self.model_is_default = false;
        }
    }

    fn ends_cli_run(&self, last_send: f64) -> bool {
        self.last_terminal_ts.is_finite() && self.last_terminal_ts > last_send
    }

    fn agy_terminal(&self) -> bool {
        self.last_ev_type == "PLANNER_RESPONSE" && !self.last_has_tools
    }

    fn agy_limit(&self) -> f64 {
        if self.agy_terminal() {
            3.0
        } else {
            OPEN_TURN_SEC
        }
    }

    fn agy_flight(&mut self, now_u: f64, wal_touched: bool) -> Option<(f64, bool)> {
        let Some(started_at) = self.active_start(now_u, self.agy_limit()) else {
            // A clock rollback could make even the last transcript timestamp look fresh.
            self.reset_flight();
            return None;
        };
        let inferring = matches!(
            self.last_ev_type.as_str(),
            "USER_INPUT" | "GENERIC" | "SYSTEM_MESSAGE"
        );
        // A checkpoint can extend a live turn, never resurrect an expired one.
        if wal_touched
            && (inferring || (self.last_ev_type == "PLANNER_RESPONSE" && self.last_has_tools))
            && now_u - started_at <= AGY_WAL_MAX_AGE_SEC
        {
            self.wal_activity_ts = self.wal_activity_ts.max(now_u);
        }
        Some((started_at, inferring))
    }

    // Beyond the cap only real transcript activity can sustain the flight.
    fn effective_wal_ts(&self, at: f64) -> f64 {
        if self.flight_started_at > 0.0 && at - self.flight_started_at <= AGY_WAL_MAX_AGE_SEC {
            self.wal_activity_ts
        } else {
            0.0
        }
    }

    fn active_start(&self, now_after: f64, limit: f64) -> Option<f64> {
        let latest = self
            .last_ev_ts
            .max(self.prev_step_ts)
            .max(self.effective_wal_ts(now_after));
        if self.flight_started_at <= 0.0
            || latest <= 0.0
            || (now_after - latest).max(0.0) > limit
            || latest - now_after > MAX_FUTURE_SKEW_SEC
        {
            None
        } else {
            // Display expiry must not change how delayed events are grouped.
            Some(self.flight_started_at)
        }
    }

    fn reset_flight(&mut self) {
        self.flight_started_at = 0.0;
        self.wal_activity_ts = 0.0;
    }

    fn flight_start(&mut self, latest_activity: f64) -> f64 {
        if self.flight_started_at <= 0.0 {
            self.flight_started_at = latest_activity;
        }
        self.flight_started_at
    }

    // Inspect and tail the same open handle. Compare only bytes present at the
    // previous observation, so appending to a short file is not a rotation.
    fn position(
        &mut self,
        file: &mut File,
        baseline_since: Option<f64>,
        codex: bool,
    ) -> std::io::Result<u64> {
        let (id, multi_linked) = file_id(file)?;
        self.position_with_id(file, id, multi_linked, baseline_since, codex)
    }

    fn position_with_id(
        &mut self,
        file: &mut File,
        id: FsFileId,
        multi_linked: bool,
        baseline_since: Option<f64>,
        codex: bool,
    ) -> std::io::Result<u64> {
        let meta = file.metadata()?;
        let len = meta.len();
        let last_modified = meta.modified().ok();
        let mut header = [0; 256];
        let prefix_len = len.min(256) as usize;
        file.rewind()?;
        file.read_exact(&mut header[..prefix_len])?;
        let identity = FileIdentity {
            id,
            multi_linked,
            prefix_len,
            fingerprint: blake3::hash(&header[..prefix_len]),
        };
        let changed = self.identity.as_ref().is_some_and(|old| {
            old.id != id
                || len < self.offset
                || prefix_len < old.prefix_len
                || old.fingerprint != blake3::hash(&header[..old.prefix_len])
        });
        if self.identity.is_none() || changed {
            *self = TailCursor {
                model: if codex { "codex" } else { "gemini" }.to_owned(),
                model_is_default: true,
                scanning_history: baseline_since.is_none(),
                ..Default::default()
            };
            if let Some(since) = baseline_since.filter(|_| len > 0) {
                self.offset = len;
                // Allow an hour of clock skew before deferring the model windows.
                if last_modified.is_some_and(|t| unix_seconds(t) < since - 3600.0) {
                    self.deferred_sniff = true;
                } else if let Some((model, ts)) =
                    sniff_model_from_file(file, len, codex, now_unix())
                {
                    self.set_model(&model, ts);
                }
                file.seek(SeekFrom::Start(len - 1))?;
                let mut last = [0];
                file.read_exact(&mut last)?;
                self.lines.skipping = last[0] != b'\n';
            }
        }
        self.identity = Some(identity);
        self.last_modified = last_modified;
        let remaining = len - self.offset;
        if baseline_since.is_none() && remaining > 0 && std::mem::take(&mut self.deferred_sniff) {
            if let Some((model, ts)) = sniff_model_from_file(file, self.offset, codex, now_unix()) {
                self.set_model(&model, ts);
            }
        }
        file.seek(SeekFrom::Start(self.offset))?;
        Ok(remaining)
    }
}

fn now_unix() -> f64 {
    unix_seconds(SystemTime::now())
}

fn unix_seconds(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_else(|e| -e.duration().as_secs_f64())
}

// A model declaration can predate activation. Only live events use the lower bound.
fn record_timestamp(obj: &Value, codex: bool, now: f64) -> Option<f64> {
    let key = if codex { "timestamp" } else { "created_at" };
    parse_iso_ts(obj.get(key)?.as_str()?).filter(|&ts| ts <= now + MAX_FUTURE_SKEW_SEC)
}

fn eligible_timestamp(obj: &Value, codex: bool, since: f64, now: f64) -> Option<f64> {
    record_timestamp(obj, codex, now).filter(|&ts| ts >= since)
}

fn declared_model(obj: &Value, codex: bool) -> Option<&str> {
    let kind = obj.get("type")?.as_str()?;
    let valid = if codex {
        matches!(kind, "turn_context" | "session_meta" | "model")
            || (kind == "event_msg" && obj["payload"]["type"] == "token_count")
    } else {
        matches!(kind, "PLANNER_RESPONSE" | "USER_INPUT")
    };
    if !valid {
        return None;
    }
    let payload = obj.get("payload").and_then(|p| p.get("model"));
    let root = obj.get("model");
    let fields = if codex {
        [payload, root]
    } else {
        [root, payload]
    };
    fields
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|m| !m.is_empty())
}

/// Inspect only complete records in the bounded head and tail windows.
fn sniff_model_from_file(
    file: &mut File,
    len: u64,
    codex: bool,
    now: f64,
) -> Option<(String, f64)> {
    // Include the preceding byte so a record starting exactly at the
    // window boundary survives when the preceding byte is a newline.
    let start = len.saturating_sub(65536 + 1);
    let mut best = None;
    let head = if start == 0 { len } else { len.min(32768) };
    for (offset, size) in [(0, head), (start, len - start)] {
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0; size as usize];
        file.read_exact(&mut buf).ok()?;
        let mut lines = buf.split_inclusive(|&b| b == b'\n');
        if offset > 0 {
            lines.next(); // May start in the middle of a record.
        }
        for line in lines.filter(|line| line.ends_with(b"\n")) {
            let Ok(text) = std::str::from_utf8(line) else {
                continue;
            };
            if !text.contains("\"model\"") {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            let Some(ts) = record_timestamp(&obj, codex, now) else {
                continue;
            };
            let Some(model) = declared_model(&obj, codex) else {
                continue;
            };
            if best.as_ref().is_none_or(|&(_, best_ts)| ts >= best_ts) {
                best = Some((model.to_owned(), ts));
            }
        }
        if start == 0 {
            break;
        }
    }
    best
}

fn is_forbidden(name: &str) -> bool {
    let low = name.to_lowercase();
    FORBIDDEN_FILES.iter().any(|f| low == *f)
        || low.contains("credential")
        || low.contains("cookie")
}

fn home_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default(),
    )
}

fn parse_iso_ts(s: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) / 1e9)
}

// Work on UTF-16 units so non-ASCII names (even unpaired surrogates) survive.
#[cfg(any(windows, test))]
fn normalize_windows_key(mut name: Vec<u16>) -> Vec<u16> {
    for unit in &mut name {
        if *unit == b'/' as u16 {
            *unit = b'\\' as u16;
        } else if *unit <= 127 {
            *unit = (*unit as u8).to_ascii_lowercase() as u16;
        }
    }
    if name.iter().copied().take(8).eq(r"\\?\unc\".encode_utf16()) {
        name.drain(2..8);
    } else if name.iter().copied().take(4).eq(r"\\?\".encode_utf16()) {
        name.drain(..4);
    }
    name
}

// A CLI send can precede creation of the entire session directory. Resolve
// aliases up to the deepest existing ancestor and keep the key stable as
// the missing suffix is created, including on case-insensitive Windows.
fn canonical_path_key(path: &Path) -> PathBuf {
    let key = path
        .ancestors()
        .find_map(|ancestor| {
            let base = fs::canonicalize(ancestor).ok()?;
            if ancestor == path {
                return Some(base);
            }
            Some(base.join(path.strip_prefix(ancestor).ok()?))
        })
        .unwrap_or_else(|| path.to_owned());
    #[cfg(windows)]
    let key = {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let units = normalize_windows_key(key.as_os_str().encode_wide().collect());
        PathBuf::from(std::ffi::OsString::from_wide(&units))
    };
    key
}

fn discover_roots() -> Vec<PathBuf> {
    discover_roots_in(&home_dir())
}

fn name_eq(name: &str, expected: &str) -> bool {
    #[cfg(windows)]
    {
        name.eq_ignore_ascii_case(expected)
    }
    #[cfg(not(windows))]
    {
        name == expected
    }
}

fn name_starts_with(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len()).is_some_and(|s| name_eq(s, prefix))
}

fn strip_name_suffix<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    let (stem, end) = name.split_at_checked(name.len().checked_sub(suffix.len())?)?;
    name_eq(end, suffix).then_some(stem)
}

fn discover_roots_in(home: &Path) -> Vec<PathBuf> {
    let mut watch_roots = Vec::new();
    let gemini = home.join(".gemini");
    for (parent, prefix, children) in [
        (home, ".codex", &["sessions"][..]),
        (
            gemini.as_path(),
            "antigravity",
            &["conversations", "brain", "log"][..],
        ),
    ] {
        let Ok(entries) = fs::read_dir(parent) else {
            continue;
        };
        for entry in entries.flatten() {
            if !name_starts_with(&entry.file_name().to_string_lossy(), prefix) {
                continue;
            }
            for child in children {
                let root = entry.path().join(child);
                if root.is_dir() {
                    watch_roots.push(root);
                }
            }
        }
    }
    watch_roots.sort();
    let mut seen = HashSet::new();
    watch_roots.retain(|root| seen.insert(canonical_path_key(root)));
    watch_roots
}

fn agy_transcript_path(session: &Path) -> PathBuf {
    session
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl")
}

fn resolve_agy_transcript_from_db(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let cid = strip_name_suffix(name, ".db-wal").or_else(|| strip_name_suffix(name, ".db"))?;
    let conversations = path.parent()?;
    if matches!(cid, "" | "." | "..")
        || !name_eq(conversations.file_name()?.to_str()?, "conversations")
    {
        return None;
    }
    let tr = agy_transcript_path(&conversations.parent()?.join("brain").join(cid));
    tr.is_file().then_some(tr)
}

#[derive(Default)]
struct Rescan {
    rescan_needed: AtomicBool,
    wake: Notify,
}

fn is_ignored_dir_name(name: &str) -> bool {
    matches!(
        name,
        "steps"
            | "browser_evidence"
            | "scratch"
            | ".user_uploaded"
            | "node_modules"
            | "target"
            | ".git"
    )
}

fn is_noisy_event_path(path: &std::path::Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().to_str().is_some_and(is_ignored_dir_name))
}

impl Rescan {
    fn dispatch(&self, tx: &mpsc::Sender<PathBuf>, result: notify::Result<Event>) {
        let lost = match result {
            Ok(ev) if ev.need_rescan() => true,
            Ok(ev) if ev.kind.is_access() => false,
            Ok(ev) => ev
                .paths
                .into_iter()
                .filter(|p| !is_noisy_event_path(p))
                .any(|p| tx.try_send(p).is_err()),
            Err(_) => true,
        };
        if lost && !self.rescan_needed.swap(true, Ordering::AcqRel) {
            self.wake.notify_one();
        }
    }
}

fn make_watcher(tx: mpsc::Sender<PathBuf>, rescan: Arc<Rescan>) -> Option<RecommendedWatcher> {
    notify::recommended_watcher(move |event| rescan.dispatch(&tx, event)).ok()
}

pub async fn run_probe_loop(
    state: Arc<RwLock<NodeState>>,
    force_rx: mpsc::Receiver<()>,
    probe_rx: tokio::sync::watch::Receiver<u64>,
    ready: tokio::sync::watch::Sender<u64>,
) {
    probe_worker(
        state,
        force_rx,
        probe_rx,
        ready,
        discover_roots,
        make_watcher,
        Duration::from_secs(12),
        now_unix,
    )
    .await;
}

const TAIL_CHUNK: usize = 64 * 1024;
const FULL_RECONCILE_EVERY_SWEEPS: u64 = 100;

// Only successfully subscribed roots are known. Newly discovered or
// unwatched log directories still need a scan to catch preexisting sends.
fn should_scan_root(root: &Path, known: bool, sweep: bool, full: bool) -> bool {
    !known || (sweep && (full || !cli::is_log_root(root)))
}

#[expect(
    clippy::large_enum_variant,
    reason = "Keep the tail cursor inline to avoid an extra allocation per open"
)]
enum TailRead {
    Duplicate(PathBuf),
    Opened {
        key: PathBuf,
        raw_path: PathBuf,
        cursor: TailCursor,
        codex: bool,
    },
    Chunk(Vec<u8>),
}

#[derive(Default)]
struct TailIndex {
    cursors: HashMap<PathBuf, TailCursor>,
    // Ownership persists while a cursor is in transit to the parser: (key, raw_path, multi_linked).
    file_owners: HashMap<FsFileId, (PathBuf, PathBuf, bool)>,
    detached: HashMap<FsFileId, (u64, TailCursor)>,
    detached_seq: u64,
}

impl TailIndex {
    fn open(
        &mut self,
        key: &Path,
        path: &Path,
        baseline_since: Option<f64>,
        codex: bool,
    ) -> std::io::Result<Option<(File, TailCursor, u64)>> {
        let mut file = File::open(path)?;
        let (id, multi_linked) = file_id(&file)?;
        let had_other_id = self
            .cursors
            .get(key)
            .and_then(|c| c.identity.as_ref())
            .is_some_and(|old| old.id != id);
        let mut inherited = None;
        if let Some((owner_key, owner_raw, owner_multi)) = self.file_owners.get_mut(&id) {
            if owner_key != key {
                if File::open(&*owner_raw)
                    .and_then(|f| file_id(&f))
                    .is_ok_and(|(current, _)| current == id)
                {
                    *owner_multi = true;
                    return Ok(None);
                }
                if *owner_multi {
                    // Defer takeover if the previous owner's cursor is still in transit in this batch.
                    let Some(old_cur) = self.cursors.remove(owner_key) else {
                        return Ok(None);
                    };
                    if !had_other_id {
                        inherited = Some(old_cur);
                    }
                }
            }
        }
        let mut cur = self.cursors.remove(key).unwrap_or_default();
        if let Some(old_ident) = cur.identity.as_ref() {
            let old = old_ident.id;
            if old != id && self.file_owners.get(&old).is_some_and(|(k, _, _)| k == key) {
                let (_, _, owner_multi) = self.file_owners.remove(&old).unwrap();
                // Only stash genuinely multi-linked files so recycled single-link inodes never collide.
                if owner_multi || old_ident.multi_linked {
                    if self.detached.len() >= 64 {
                        if let Some(&oldest) = self
                            .detached
                            .iter()
                            .min_by_key(|(_, (seq, _))| *seq)
                            .map(|(k, _)| k)
                        {
                            self.detached.remove(&oldest);
                        }
                    }
                    self.detached_seq = self.detached_seq.wrapping_add(1);
                    self.detached
                        .insert(old, (self.detached_seq, std::mem::take(&mut cur)));
                }
            }
        }
        if let Some(old_cur) = inherited.or_else(|| {
            (!had_other_id)
                .then(|| self.detached.remove(&id).map(|(_, c)| c))
                .flatten()
        }) {
            cur = old_cur;
        }
        let known_multi = multi_linked
            || self
                .file_owners
                .get(&id)
                .is_some_and(|(k, _, m)| k == key && *m);
        self.file_owners
            .insert(id, (key.to_owned(), path.to_owned(), known_multi));
        let remaining =
            match cur.position_with_id(&mut file, id, known_multi, baseline_since, codex) {
                Ok(n) => n,
                Err(e) => {
                    self.cursors.insert(key.to_owned(), cur);
                    return Err(e);
                }
            };
        Ok(Some((file, cur, remaining)))
    }
}

// One producer walks the files in order. The bounded channel applies
// backpressure before reading beyond a handful of chunks.
fn stream_tails(
    paths: BTreeMap<PathBuf, PathBuf>,
    mut index: TailIndex,
    tx: mpsc::Sender<TailRead>,
) -> TailIndex {
    for (key, raw_path) in paths {
        let Some(name) = raw_path.file_name().map(|s| s.to_string_lossy()) else {
            continue;
        };
        if is_forbidden(&name) {
            continue;
        }
        let codex =
            name_starts_with(&name, "rollout-") && strip_name_suffix(&name, ".jsonl").is_some();
        let Ok(opened) = index.open(&key, &raw_path, None, codex) else {
            continue;
        };
        let Some((mut file, cur, mut remaining)) = opened else {
            if tx.blocking_send(TailRead::Duplicate(key)).is_err() {
                break;
            }
            continue;
        };
        if tx
            .blocking_send(TailRead::Opened {
                key,
                raw_path,
                cursor: cur,
                codex,
            })
            .is_err()
        {
            break;
        }
        while remaining > 0 {
            let mut bytes = vec![0; remaining.min(TAIL_CHUNK as u64) as usize];
            let Ok(n) = file.read(&mut bytes) else { break };
            if n == 0 {
                break;
            }
            remaining -= n as u64;
            bytes.truncate(n);
            if tx.blocking_send(TailRead::Chunk(bytes)).is_err() {
                return index;
            }
        }
    }
    index
}

// Keep every idle interval below even the previous 120s peer lease.
const MIN_IDLE_PROBE_SEC: f64 = 108.0;

fn idle_probe_interval_sec(node_id: &str) -> f64 {
    let offset = blake3::hash(node_id.as_bytes()).as_bytes()[0] % 11;
    MIN_IDLE_PROBE_SEC + offset as f64
}

const AGY_POOLS: &[PoolCode] = &[PoolCode::Gemini, PoolCode::Claude];
const CODEX_POOLS: &[PoolCode] = &[PoolCode::Codex];

fn local_codex_remaining(st: &NodeState, now: f64, idle_iv: f64) -> Option<f64> {
    let gauge = &st.pools[PoolCode::Codex as usize];
    let age = now - gauge.last_anchor_ts;
    (gauge.last_anchor_origin == st.config.node_id
        && (-MAX_FUTURE_SKEW_SEC..idle_iv).contains(&age))
    .then(|| (idle_iv - age).clamp(0.0, idle_iv))
}

// A command is covered only until the first of its pools loses its lease.
fn peer_lease_remaining(st: &NodeState, pools: &[PoolCode], now: f64) -> Option<f64> {
    let mut remaining = f64::INFINITY;
    for &pool in pools {
        let age = now - st.pools[pool as usize].last_anchor_ts;
        if age < -MAX_FUTURE_SKEW_SEC || !st.has_fresh_anchor_lease(pool, now) {
            return None;
        }
        remaining = remaining.min(st.config.anchor_lease_sec - age);
    }
    Some(remaining.max(0.5))
}

struct ProbeSchedule {
    idle_iv: f64,
    last_agy: Option<Instant>,
    next_agy: Instant,
    next_codex: Instant,
}

impl ProbeSchedule {
    fn new(node_id: &str, has_peers: bool, now_mono: Instant) -> Self {
        let idle_iv = idle_probe_interval_sec(node_id);
        let stagger = if has_peers {
            idle_iv - MIN_IDLE_PROBE_SEC
        } else {
            0.0
        };
        let first = now_mono + Duration::from_secs_f64(0.6 + stagger);
        Self {
            idle_iv,
            last_agy: None,
            next_agy: first,
            next_codex: first,
        }
    }

    fn take_due(
        &mut self,
        st: &NodeState,
        now_mono: Instant,
        now: f64,
        has_active_agy: bool,
        forced: bool,
    ) -> (bool, bool) {
        let agy_iv = Duration::from_secs_f64(if has_active_agy { 25.0 } else { self.idle_iv });
        if let Some(last) = self.last_agy {
            self.next_agy = last + agy_iv;
        }
        // Only translate wall-clock freshness into a bounded delay when due.
        if !forced && now_mono >= self.next_codex {
            if let Some(remaining) = local_codex_remaining(st, now, self.idle_iv) {
                self.next_codex = now_mono + Duration::from_secs_f64(remaining);
            }
        }
        let lease_retry = |pools: &[PoolCode]| {
            if forced {
                return None;
            }
            peer_lease_remaining(st, pools, now)
                .map(|sec| now_mono + Duration::from_secs_f64(sec.min(self.idle_iv) + 0.5))
        };
        let agy = forced || now_mono >= self.next_agy;
        let codex = forced || now_mono >= self.next_codex;
        if agy {
            let retry = lease_retry(AGY_POOLS);
            // Activity changes must not overwrite a pending lease check.
            self.last_agy = retry.is_none().then_some(now_mono);
            self.next_agy = retry.unwrap_or(now_mono + agy_iv);
        }
        if codex {
            self.next_codex = lease_retry(CODEX_POOLS)
                .unwrap_or_else(|| now_mono + Duration::from_secs_f64(self.idle_iv));
        }
        (agy, codex)
    }
}

#[expect(clippy::too_many_arguments)]
async fn probe_worker(
    state: Arc<RwLock<NodeState>>,
    mut force_rx: mpsc::Receiver<()>,
    mut probe_rx: tokio::sync::watch::Receiver<u64>,
    ready: tokio::sync::watch::Sender<u64>,
    discover_roots: impl Fn() -> Vec<PathBuf>,
    make_watcher: impl Fn(mpsc::Sender<PathBuf>, Arc<Rescan>) -> Option<RecommendedWatcher>,
    sweep_period: Duration,
    mut parse_clock: impl FnMut() -> f64,
) {
    let (fs_tx, mut fs_rx) = mpsc::channel(256);
    let loss = Arc::new(Rescan::default());
    let mut next_sweep = Instant::now();
    let mut sweep_count: u64 = 0;
    let mut official = tokio::task::JoinSet::new();
    let mut watcher = make_watcher(fs_tx.clone(), loss.clone());
    let mut roots = Vec::<PathBuf>::new();
    let mut tails = TailIndex::default();
    let mut active_files = BTreeMap::new();
    let mut cli = CliLogTracker::default();
    let mut enabled_since = state.read().await.boot_unix;
    let mut applied = None;
    let mut schedule = None;
    let mut reconcile = tokio::time::interval(Duration::from_secs(2));
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let generation = *probe_rx.borrow_and_update();
        let enabled = state.read().await.config.has_role(NodeRole::Probe);
        let initial_scan_done = applied == Some(generation);
        if !initial_scan_done {
            schedule = None;
            if applied.is_some() {
                enabled_since = now_unix();
            }
            // Wait for the old command (including kill-on-drop) before the
            // new generation starts probing or acknowledges readiness.
            official.shutdown().await;
            state.write().await.cancel_ping();
            sweep_count = 0;
            tails = TailIndex::default();
            cli = CliLogTracker::default();
            active_files.clear();
            roots.clear();
            if applied.is_some() {
                watcher = make_watcher(fs_tx.clone(), loss.clone());
            }
            state
                .write()
                .await
                .update_local_flights(now_unix(), Vec::new());
        }
        let mut discovered = Vec::new();
        if enabled {
            let lost = loss.rescan_needed.swap(false, Ordering::AcqRel);
            let sweep = lost || !initial_scan_done || Instant::now() >= next_sweep;
            if sweep {
                if initial_scan_done && !lost {
                    sweep_count += 1;
                }
                next_sweep = Instant::now() + sweep_period;
            }
            // A cold replacement can preserve both length and modification time.
            let force_full_reconcile = lost
                || (sweep
                    && sweep_count > 0
                    && sweep_count.is_multiple_of(FULL_RECONCILE_EVERY_SWEEPS));
            let current = discover_roots();
            roots.retain(|root| current.contains(root));
            let mut roots_to_scan = Vec::new();
            for root in current {
                let known = roots.contains(&root);
                if !should_scan_root(&root, known, sweep, force_full_reconcile) {
                    continue;
                }
                // Subscribe before taking the baseline. Events racing the scan remain queued.
                let mode = if cli::is_log_root(&root) {
                    RecursiveMode::NonRecursive
                } else {
                    RecursiveMode::Recursive
                };
                let watched = !known
                    && watcher
                        .as_mut()
                        .is_some_and(|w| w.watch(&root, mode).is_ok());
                roots_to_scan.push(root.clone());
                if watched {
                    roots.push(root);
                }
            }
            if !roots_to_scan.is_empty() {
                // Offload blocking directory scans & baseline file-handle inspections off Tokio async workers!
                let mut index = std::mem::take(&mut tails);
                let scan_res = tokio::task::spawn_blocking(move || {
                    let mut found = Vec::new();
                    let now = SystemTime::now();
                    for root in roots_to_scan {
                        if cli::is_log_root(&root) {
                            found.extend(cli::recent_logs(&root, now));
                            continue;
                        }
                        for session in session_files(&root) {
                            if initial_scan_done {
                                if session.needs_reconciliation(
                                    &index.cursors,
                                    force_full_reconcile,
                                    now,
                                ) {
                                    found.push(session.path);
                                }
                            } else {
                                let SessionFile {
                                    key, path, codex, ..
                                } = session;
                                if let Ok(Some((_, cur, _))) =
                                    index.open(&key, &path, Some(enabled_since), codex)
                                {
                                    index.cursors.insert(key, cur);
                                }
                            }
                        }
                    }
                    (index, found)
                })
                .await;
                if let Ok((updated, found)) = scan_res {
                    tails = updated;
                    discovered.extend(found);
                }
            }
        }
        let schedule = {
            let mut st = state.write().await;
            st.probe_metrics.watched_dirs = roots
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            schedule.get_or_insert_with(|| {
                let has_peers = st.config.links.iter().any(|l| l.enabled);
                ProbeSchedule::new(&st.config.node_id, has_peers, Instant::now())
            })
        };
        if !initial_scan_done {
            applied = Some(generation);
            ready.send_replace(generation);
        }
        loop {
            let mut rescan = false;
            let mut dirty_paths = std::mem::take(&mut discovered);
            let mut notification_count = 0;
            let mut forced_refresh = false;
            if dirty_paths.is_empty() {
                let next_probe = schedule.next_agy.min(schedule.next_codex);
                tokio::select! {
                    result = probe_rx.changed() => {
                        if result.is_err() { return; }
                        break;
                    }
                    _ = official.join_next(), if !official.is_empty() => continue,
                    _ = loss.wake.notified(), if enabled => break,
                    _ = tokio::time::sleep_until(next_sweep), if enabled => break,
                    _ = reconcile.tick(), if enabled => rescan = true,
                    _ = tokio::time::sleep_until(next_probe), if enabled => {}
                    Some(p) = fs_rx.recv() => {
                        dirty_paths.push(p);
                        while let Ok(p) = fs_rx.try_recv() { dirty_paths.push(p); }
                        notification_count = dirty_paths.len() as u64;
                    }
                    Some(()) = force_rx.recv() => forced_refresh = true,
                    _ = tokio::time::sleep(Duration::from_millis(800)), if !active_files.is_empty() || !cli.active.is_empty() => {}
                }
            }
            if !enabled {
                continue;
            }
            // Resolve AGY conversation db-wal events -> corresponding transcript.jsonl
            // Canonical keys deduplicate sources. Only the original spelling is safe for I/O.
            let mut candidate_files = std::mem::take(&mut active_files);
            let mut wal_touched = HashSet::new();
            let mut logs = Vec::new();
            for p in dirty_paths {
                let fname = p.file_name().unwrap_or_default().to_string_lossy();
                if is_forbidden(&fname) {
                    continue;
                }
                if name_eq(&fname, "transcript.jsonl")
                    || (name_starts_with(&fname, "rollout-")
                        && strip_name_suffix(&fname, ".jsonl").is_some())
                {
                    candidate_files.insert(canonical_path_key(&p), p);
                } else if cli::is_cli_log(&p) {
                    logs.push(p);
                } else if let Some(tr) = resolve_agy_transcript_from_db(&p) {
                    let key = canonical_path_key(&tr);
                    wal_touched.insert(key.clone());
                    candidate_files.entry(key).or_insert(tr);
                }
            }
            if !logs.is_empty() || cli.needs_refresh(now_unix()) {
                cli = tokio::task::spawn_blocking(move || {
                    cli.refresh(logs, enabled_since, now_unix());
                    cli
                })
                .await
                .unwrap_or_default();
                for (key, run) in &cli.active {
                    candidate_files
                        .entry(key.clone())
                        .or_insert_with(|| run.raw_path.clone());
                }
            }

            let mut new_flights = Vec::new();
            let mut agy_ids = HashSet::new();

            let (tx, mut rx) = mpsc::channel(4);
            let previous = std::mem::take(&mut tails);
            let reader =
                tokio::task::spawn_blocking(move || stream_tails(candidate_files, previous, tx));
            let mut opened = Vec::new();
            let mut bytes_read_batch = 0u64;
            while let Some(item) = rx.recv().await {
                if *probe_rx.borrow() != generation {
                    break;
                }
                let bytes = match item {
                    TailRead::Duplicate(key) => {
                        // A linked transcript must not emit a second CLI-only flight.
                        cli.active.remove(&key);
                        continue;
                    }
                    TailRead::Opened {
                        key,
                        raw_path,
                        cursor,
                        codex,
                    } => {
                        opened.push((key, raw_path, cursor, codex));
                        continue;
                    }
                    TailRead::Chunk(bytes) => bytes,
                };
                let (key, _, cur, is_codex) = opened.last_mut().expect("file opened before chunks");
                cur.offset += bytes.len() as u64;
                bytes_read_batch += bytes.len() as u64;
                let lines = extract_complete_lines(&bytes, &mut cur.lines);
                let dropped = std::mem::take(&mut cur.lines.dropped);
                if !lines.is_empty() || dropped > 0 {
                    let mut st = state.write().await;
                    if !st.config.has_role(NodeRole::Probe) || *probe_rx.borrow() != generation {
                        break;
                    }
                    st.probe_metrics.oversized_lines_dropped += dropped;
                    let now_u = parse_clock();
                    if *is_codex {
                        parse_codex_lines(&lines, cur, now_u, enabled_since, &mut st);
                    } else {
                        parse_agy_lines(&lines, cur, now_u, enabled_since, &mut st, cli.hint(key));
                    }
                }
            }
            drop(rx);
            tails = reader.await.unwrap_or_default();
            if *probe_rx.borrow() != generation {
                break;
            }
            let now_u = now_unix();
            let (origin_node, incarnation) = {
                let st = state.read().await;
                (st.config.node_id.clone(), st.incarnation)
            };
            let flight =
                |flight_id, channel: &str, model: &str, started_at, inferring| ActiveFlight {
                    flight_id,
                    origin_node: origin_node.clone(),
                    incarnation,
                    is_local: true,
                    pool: PoolCode::from_channel_and_model(channel, model),
                    channel: channel.to_owned(),
                    model: model.to_owned(),
                    started_at,
                    last_seen: now_u,
                    inferring,
                };
            for (path, raw_path, cursor, is_codex) in opened {
                let cur = tails.cursors.entry(path.clone()).or_insert(cursor);
                let fname = path.file_name().unwrap().to_string_lossy();

                if is_codex {
                    let open = cur.last_ev_type != "event_msg:task_complete"
                        && cur.last_ev_type != "event_msg:turn_aborted";
                    if let Some(started_at) =
                        cur.active_start(now_u, OPEN_TURN_SEC).filter(|_| open)
                    {
                        new_flights.push(flight(
                            format!("local:codex:{fname}"),
                            "codex",
                            &cur.model,
                            started_at,
                            true,
                        ));
                        active_files.insert(path, raw_path);
                    }
                } else {
                    cli.apply_stop(&path, cur);
                    if cur.agy_terminal() {
                        if cli
                            .active
                            .get(&path)
                            .is_some_and(|run| !cur.ends_cli_run(run.last_send))
                        {
                            // Even the old response's display grace period must yield to a resume.
                            continue;
                        }
                        cli.finish(&path);
                    }
                    if let Some((started_at, inferring)) =
                        cur.agy_flight(now_u, wal_touched.contains(&path))
                    {
                        let flight_id = agy_flight_id(&path);
                        if agy_ids.insert(flight_id.clone()) {
                            let model = cli.flight_model(&path, Some(cur));
                            new_flights
                                .push(flight(flight_id, "agy", model, started_at, inferring));
                            active_files.insert(path, raw_path);
                        }
                    }
                }
            }

            for (path, run) in &cli.active {
                let started_at = run.started_at;
                let flight_id = agy_flight_id(path);
                let cur = tails.cursors.get(path);
                if cur.is_some_and(|c| c.ends_cli_run(run.last_send))
                    || !agy_ids.insert(flight_id.clone())
                {
                    continue;
                }
                let model = cli.flight_model(path, cur);
                new_flights.push(flight(flight_id, "agy", model, started_at, true));
            }
            let has_active_agy = new_flights
                .iter()
                .any(|flight| flight.pool != PoolCode::Codex);
            let (agy_due, codex_due) = {
                let mut st = state.write().await;
                st.probe_metrics.kernel_fs_events += notification_count;
                st.probe_metrics.bytes_tailed += bytes_read_batch;
                let now = now_unix();
                if st.config.has_role(NodeRole::Probe) && *probe_rx.borrow() == generation {
                    st.update_local_flights(now, new_flights);
                }
                schedule.take_due(&st, Instant::now(), now, has_active_agy, forced_refresh)
            };
            if agy_due {
                // The usage task owns the optional ping, so it stays in the
                // generation's JoinSet even when individually cancelled.
                let (tx, rx) = tokio::sync::oneshot::channel();
                let shared = state.clone();
                let handle = official.spawn(async move {
                    if let Ok(handle) = rx.await {
                        run_agy_anchor_probe(shared, forced_refresh, generation, handle).await;
                    }
                });
                let _ = tx.send(handle);
            }
            if codex_due {
                official.spawn(run_codex_anchor_probe(
                    state.clone(),
                    forced_refresh,
                    generation,
                ));
            }
            if rescan {
                break;
            }
        }
    }
}

struct SessionFile {
    key: PathBuf,
    path: PathBuf,
    codex: bool,
    metadata: Option<fs::Metadata>,
}

impl SessionFile {
    fn needs_reconciliation(
        &self,
        cursors: &HashMap<PathBuf, TailCursor>,
        force_full_reconcile: bool,
        now: SystemTime,
    ) -> bool {
        if force_full_reconcile {
            return true;
        }
        let (Some(cur), Some(meta)) = (cursors.get(&self.key), &self.metadata) else {
            return true;
        };
        let Ok(modified) = meta.modified() else {
            return true;
        };
        // Recheck hot files by handle even if a replacement preserved size and mtime.
        meta.len() != cur.offset
            || Some(modified) != cur.last_modified
            || now.duration_since(modified).unwrap_or_default() <= Duration::from_secs(120)
    }
}

fn session_files(root: &Path) -> Vec<SessionFile> {
    let name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if name_eq(name, "conversations") || cli::is_log_root(root) {
        // Database notifications and CLI logs are handled separately.
        return Vec::new();
    }
    let mut files = Vec::new();
    // Fast path for Antigravity brain root: transcripts ONLY live at <brain>/<cid>/.system_generated/logs/transcript.jsonl.
    // Avoids walking hundreds of thousands of tool-output step directories!
    if name_eq(name, "brain") {
        let Ok(entries) = fs::read_dir(root) else {
            return files;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let path = agy_transcript_path(&entry.path());
            let metadata = match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => Some(meta),
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => None,
            };
            files.push(SessionFile {
                key: canonical_path_key(&path),
                path,
                codex: false,
                metadata,
            });
        }
        return files;
    }

    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if kind.is_dir() {
                if !is_ignored_dir_name(&name) {
                    dirs.push(entry.path());
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let codex =
                name_starts_with(&name, "rollout-") && strip_name_suffix(&name, ".jsonl").is_some();
            if !is_forbidden(&name) && (codex || name_eq(&name, "transcript.jsonl")) {
                files.push(SessionFile {
                    key: canonical_path_key(&entry.path()),
                    path: entry.path(),
                    codex,
                    metadata: entry.metadata().ok(),
                });
            }
        }
    }
    files
}

struct CodexBucket {
    remaining: f64,
    minutes: Option<u64>,
    reset: Option<i64>,
}

fn codex_buckets(rl: &Value) -> Option<(CodexBucket, Option<f64>)> {
    let bucket = |key: &str| {
        let obj = rl.get(key)?.as_object()?;
        let used = obj
            .get("used_percent")
            .or_else(|| obj.get("usedPercent"))?
            .as_f64()?;
        if !(0.0..=100.0).contains(&used) {
            return None;
        }
        let minutes = match obj
            .get("window_minutes")
            .or_else(|| obj.get("windowDurationMins"))
        {
            None => None,
            Some(value) => Some(value.as_u64().filter(|&m| m > 0)?),
        };
        Some(CodexBucket {
            remaining: crate::state::codex_wire_pct(100.0 - used),
            minutes,
            reset: obj
                .get("resets_at")
                .or_else(|| obj.get("resetsAt"))
                .and_then(Value::as_i64)
                .map(|t| t.max(0)),
        })
    };
    // Known long windows outrank legacy buckets, which outrank short ones.
    // A tie retains the legacy secondary role.
    let priority = |b: &CodexBucket| match b.minutes {
        Some(m) if m > 720 => (2, m),
        None => (1, 0),
        Some(m) => (0, m),
    };
    let (main, other, secondary_main) = match (bucket("primary"), bucket("secondary")) {
        (Some(p), Some(s)) if priority(&p) > priority(&s) => (p, Some(s), false),
        (p, Some(s)) => (s, p, true),
        (Some(p), None) => (p, None, false),
        (None, None) => return None,
    };
    if main.minutes.is_some_and(|m| m <= 720) {
        return None;
    }
    let short = other.filter(|b| b.minutes.map_or(secondary_main, |m| m <= 720));
    Some((main, short.map(|b| b.remaining)))
}

fn codex_anchor(rl: &Value, ts_sec: f64, origin: &str) -> Option<AnchorRecord> {
    let (main, window_5h_pct) = codex_buckets(rl)?;
    let reset_ts_sec = main.reset.unwrap_or(0);
    let reset_time = main
        .reset
        .filter(|&t| t > 0)
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|d| d.to_rfc3339());
    let credits = rl
        .pointer("/credits/balance")
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
        .filter(|v| v.is_finite() && *v >= 0.);
    Some(AnchorRecord {
        relay_ttl: None,
        floor_only: false,
        deferred: false,
        source_version: None,
        event_ordinal: 0,
        ts_sec,
        pool: PoolCode::Codex,
        rem_pct: main.remaining,
        server_rem_int: Some(main.remaining.round()),
        window_5h_pct,
        reset_time,
        reset_ts_sec,
        credits,
        origin_node: origin.to_owned(),
    })
}

fn parse_codex_lines(
    lines: &[String],
    cur: &mut TailCursor,
    now_u: f64,
    boot_unix: f64,
    st: &mut NodeState,
) {
    for line in lines {
        let s = line.trim();
        if !s.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(s) else {
            continue;
        };
        let Some(ev_t) = cur.live_event(&obj, true, boot_unix, now_u) else {
            continue;
        };
        let ot = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let pl = obj.get("payload");
        let pt = pl
            .and_then(|p| p.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        cur.last_ev_type = if pt.is_empty() {
            ot.to_owned()
        } else {
            format!("{ot}:{pt}")
        };
        if matches!(pt, "task_complete" | "turn_aborted") {
            cur.reset_flight();
        } else {
            if (ot == "event_msg" && pt == "task_started") || ev_t - cur.last_ev_ts > OPEN_TURN_SEC
            {
                cur.reset_flight();
            }
            cur.flight_start(ev_t);
        }
        cur.last_ev_ts = cur.last_ev_ts.max(ev_t);
        let declared = declared_model(&obj, true);
        if let Some(model) = declared {
            cur.set_model(model, ev_t);
        }
        if ot == "event_msg" && pt == "token_count" {
            if let Some(anchor) = pl
                .and_then(|p| p.get("rate_limits"))
                .and_then(|rl| codex_anchor(rl, ev_t, &st.config.node_id))
            {
                st.record_anchor(anchor, true, true);
            }
            if let Some(lu) = pl
                .and_then(|p| p.get("info"))
                .and_then(|i| i.get("last_token_usage"))
            {
                let in_t = lu.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let ca_t = lu
                    .get("cached_input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let ou_t = lu
                    .get("output_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if in_t.saturating_add(ou_t) > 0 {
                    let uncached = in_t.saturating_sub(ca_t);
                    let eout = ou_t as f64 + 0.16 * uncached as f64 + 0.02 * ca_t as f64;
                    let pre_eout = 0.16 * uncached as f64 + 0.02 * ca_t as f64;
                    let share_pm = ((pre_eout / eout.max(1.0)) * 1000.0).round() as i64;
                    let dt = if cur.prev_step_ts > 0.0 {
                        (ev_t - cur.prev_step_ts).clamp(1.5, 90.0)
                    } else {
                        12.0
                    };
                    cur.prev_step_ts = ev_t;
                    st.record_local_debit(
                        ev_t,
                        PoolCode::Codex,
                        declared.unwrap_or(&cur.model),
                        eout.round() as u64,
                        dt,
                        share_pm,
                    );
                }
            }
        }
    }
}

fn parse_agy_lines(
    lines: &[String],
    cur: &mut TailCursor,
    now_u: f64,
    boot_unix: f64,
    st: &mut NodeState,
    cli_hint: Option<(&str, f64)>,
) {
    let live_single_pr = lines
        .iter()
        .filter(|l| l.contains("\"PLANNER_RESPONSE\""))
        .count()
        == 1;
    for line in lines {
        let s = line.trim();
        if !s.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(s) else {
            continue;
        };
        let lt = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let Some(ev_t) = cur.live_event(&obj, false, boot_unix, now_u) else {
            continue;
        };
        let has_tools = obj["tool_calls"].as_array().is_some_and(|a| !a.is_empty());
        if lt == "PLANNER_RESPONSE" && !has_tools {
            cur.last_terminal_ts = cur.last_terminal_ts.max(ev_t);
        }
        if ev_t >= cur.last_ev_ts {
            let prev_ts = cur.last_ev_ts.max(cur.effective_wal_ts(ev_t));
            if lt == "USER_INPUT" || ev_t - prev_ts > cur.agy_limit() {
                cur.reset_flight();
            }
            cur.flight_start(ev_t);
            cur.last_ev_type = lt.to_owned();
            cur.last_has_tools = has_tools;
            cur.last_ev_ts = ev_t;
            if lt == "PLANNER_RESPONSE" {
                cur.wal_activity_ts = 0.0;
            }
        }
        let declared = declared_model(&obj, false);
        if let Some(m) = declared {
            cur.set_model(m, ev_t);
        }
        if lt == "PLANNER_RESPONSE" {
            let in_u = obj
                .get("input_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let ca = obj
                .get("cache_read_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let ou = obj
                .get("output_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if in_u.saturating_add(ca).saturating_add(ou) > 0 {
                let model = declared
                    .or_else(|| {
                        cli_hint
                            .filter(|&(_, ts)| {
                                ts <= ev_t + MAX_FUTURE_SKEW_SEC && cur.accepts_model(ts)
                            })
                            .map(|(model, _)| model)
                    })
                    .unwrap_or(&cur.model);
                let pool = PoolCode::from_channel_and_model("agy", model);
                let input_weight = if pool == PoolCode::Claude { 0.25 } else { 0.16 };
                let pre_eout = input_weight * in_u as f64 + 0.02 * ca as f64;
                let eout = ou as f64 + pre_eout;
                let share_pm = ((pre_eout / eout.max(1.0)) * 1000.0).round() as i64;
                // Antigravity stamps created_at at step start and flushes PLANNER_RESPONSE
                // on completion. Live tail lag approximates generation time. Cap stale replays.
                let dt = (now_u - ev_t).clamp(1.5, 120.0);
                cur.prev_step_ts = cur.prev_step_ts.max(ev_t);
                let checkout_ts = if live_single_pr && now_u >= ev_t && (now_u - ev_t) <= 1200.0 {
                    now_u
                } else {
                    ev_t
                };
                st.record_local_debit(checkout_ts, pool, model, eout.round() as u64, dt, share_pm);
            }
        }
    }
}

fn probe_enabled(st: &NodeState, generation: u64) -> bool {
    !st.shutting_down && st.probe_generation == generation && st.config.has_role(NodeRole::Probe)
}

/// Count one saved command when all pools served by that command have a lease.
async fn official_probe_binary(
    state: &RwLock<NodeState>,
    binary: Option<PathBuf>,
    pools: &[PoolCode],
    forced: bool,
    generation: u64,
) -> Option<PathBuf> {
    let exe = binary?;
    let mut st = state.write().await;
    if !probe_enabled(&st, generation) {
        return None;
    }
    let now = now_unix();
    if !forced && peer_lease_remaining(&st, pools, now).is_some() {
        st.probe_metrics.official_probes_skipped_by_lease += 1;
        st.codec_stats.anchor_leases_saved += 1;
        return None;
    }
    // Recheck under the lock in case a rollout arrived since scheduling.
    if !forced
        && pools == CODEX_POOLS
        && local_codex_remaining(&st, now, idle_probe_interval_sec(&st.config.node_id)).is_some()
    {
        return None;
    }
    Some(exe)
}

async fn run_codex_anchor_probe(state: Arc<RwLock<NodeState>>, forced: bool, generation: u64) {
    let Some(exe) =
        official_probe_binary(&state, find_codex_binary(), CODEX_POOLS, forced, generation).await
    else {
        return;
    };
    let started_at = now_unix();
    if let Some(reply) = read_codex_limits(&exe).await {
        apply_codex_official_result(&state, generation, started_at, &reply).await;
    }
}

#[cfg(windows)]
fn spawn_in_job(
    cmd: &mut tokio::process::Command,
) -> Option<(tokio::process::Child, std::os::windows::io::OwnedHandle)> {
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null;
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD,
                THREADENTRY32,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            Threading::{
                GetProcessIdOfThread, OpenThread, ResumeThread, CREATE_NO_WINDOW, CREATE_SUSPENDED,
                THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
            },
        },
    };

    // Each API below returns a new, non-inheritable handle. OwnedHandle calls CloseHandle
    // on all exits, including when the async probe holding the job is cancelled.
    unsafe fn owned(raw: HANDLE) -> Option<OwnedHandle> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return None;
        }
        // SAFETY: the caller transfers unique ownership of a CloseHandle-compatible handle.
        Some(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    // SAFETY: null attributes/name create a private job, and the typed limits
    // buffer remains live for the synchronous SetInformationJobObject call.
    let job = unsafe { owned(CreateJobObjectW(null(), null()))? };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return None;
    }

    // A running cmd wrapper could launch an untracked descendant before assignment.
    // Fail closed with kill_on_drop if the suspended child cannot join the job.
    let child = cmd
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .spawn()
        .ok()?;
    let pid = child.id()?;
    // SAFETY: both handles are owned and live through assignment.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.raw_handle()?) } == 0 {
        return None;
    }

    // Tokio retains the process handle only. Find the suspended startup thread
    // and check its owner again after opening it to guard against thread ID reuse.
    // SAFETY: the snapshot and thread handles are owned, and entry has the required size.
    unsafe {
        let snapshot = owned(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0))?;
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = owned(OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    entry.th32ThreadID,
                ))?;
                if GetProcessIdOfThread(thread.as_raw_handle()) == pid
                    && ResumeThread(thread.as_raw_handle()) == 1
                {
                    return Some((child, job));
                }
                return None;
            }
            found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
    }
    None
}

async fn read_codex_limits(exe: &Path) -> Option<Value> {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(["app-server", "--listen", "stdio://"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    let (mut child, _job) = spawn_in_job(&mut cmd)?;
    #[cfg(not(windows))]
    let mut child = cmd.kill_on_drop(true).spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let mut stdout = child.stdout.take()?;
    // Give shutdown its own budget so a reply just before the deadline is retained.
    let reply = tokio::time::timeout(
        Duration::from_secs(10),
        request_codex_limits(&mut stdin, &mut stdout),
    )
    .await
    .ok()?;
    drop(stdin);
    if !matches!(
        tokio::time::timeout(Duration::from_millis(300), child.wait()).await,
        Ok(Ok(_))
    ) {
        let _ = child.kill().await;
    }
    reply
}

async fn request_codex_limits(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut tokio::process::ChildStdout,
) -> Option<Value> {
    let requests = [
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "clientInfo":{"name":"quota-node","version":env!("CARGO_PKG_VERSION")}
        }}),
        serde_json::json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"account/rateLimits/read","params":{}}),
    ];
    for request in requests {
        stdin.write_all(request.to_string().as_bytes()).await.ok()?;
        stdin.write_all(b"\n").await.ok()?;
    }
    stdin.flush().await.ok()?;
    // EOF can shut down the server while a request is in flight.
    codex_limits_reply(stdout).await
}

async fn codex_limits_reply(stdout: impl tokio::io::AsyncRead + Unpin) -> Option<Value> {
    let mut lines = BufReader::new(stdout.take(MAX_LINE as u64)).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Ok(reply) = serde_json::from_str::<Value>(&line) {
            if reply.get("id").and_then(Value::as_u64) == Some(2) {
                return Some(reply);
            }
        }
    }
    None
}

async fn apply_codex_official_result(
    state: &RwLock<NodeState>,
    generation: u64,
    started_at: f64,
    reply: &Value,
) {
    let mut st = state.write().await;
    let now = now_unix();
    if !probe_enabled(&st, generation)
        || started_at < st.latest_non_future_anchor_ts(PoolCode::Codex, now)
    {
        return;
    }
    // An empty or short-only default can coexist with a valid named weekly limit.
    let anchor = ["/result/rateLimits", "/result/rateLimitsByLimitId/codex"]
        .into_iter()
        .find_map(|path| codex_anchor(reply.pointer(path)?, now, &st.config.node_id));
    if let Some(anchor) = anchor {
        st.probe_metrics.official_probes_run += 1;
        st.record_anchor(anchor, true, true);
    }
}

const FALLBACK_CLAUDE_MODEL: &str = "claude-sonnet-5-5-low";

pub(crate) fn valid_claude_model(id: &str) -> bool {
    (2..=64).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && id
            .split(['.', '_', '-'])
            .any(|part| part.eq_ignore_ascii_case("claude"))
}

fn pick_cheapest_claude_model(models: &[String]) -> String {
    models
        .iter()
        .filter_map(|model| {
            if !valid_claude_model(model) {
                return None;
            }
            let low = model.to_ascii_lowercase();
            let tier = if low.contains("haiku") {
                0
            } else if low.contains("sonnet") {
                1
            } else if low.contains("opus") {
                2
            } else {
                3
            };
            let effort = match low.rsplit_once('-').map(|(_, suffix)| suffix) {
                Some("none") => 0,
                Some("low") => 1,
                Some("medium") => 2,
                Some("high") => 4,
                Some("xhigh" | "max") => 5,
                _ => 3,
            };
            Some((tier, effort, model))
        })
        .min()
        .map(|(_, _, model)| model.clone())
        .unwrap_or_else(|| FALLBACK_CLAUDE_MODEL.into())
}

async fn ping_command(
    exe: &Path,
    sandbox: &Path,
    args: &[&str],
    capture: bool,
    seconds: u64,
    request: &ClaudePing,
    state: &RwLock<NodeState>,
) -> Result<Vec<u8>, &'static str> {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.current_dir(sandbox)
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    // Serialize the final idle check and spawn with activity/config writes.
    let lock = state.read().await;
    if lock.ping_phase != PingPhase::Running || !request.still_idle(&lock, now_unix()) {
        return Err("conditions changed");
    }
    #[cfg(windows)]
    let (mut child, _job) = spawn_in_job(&mut cmd).ok_or("spawn failed")?;
    #[cfg(not(windows))]
    let mut child = cmd.spawn().map_err(|_| "spawn failed")?;
    drop(lock);
    tokio::time::timeout(Duration::from_secs(seconds), async {
        let mut output = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout
                .take(MAX_LINE as u64 + 1)
                .read_to_end(&mut output)
                .await
                .map_err(|_| "read failed")?;
            if output.len() > MAX_LINE {
                return Err("output too large");
            }
        }
        if !child.wait().await.map_err(|_| "wait failed")?.success() {
            return Err("unsuccessful exit");
        }
        Ok(output)
    })
    .await
    .map_err(|_| "timeout")?
}

fn strip_csi(line: &str) -> Option<String> {
    let mut clean = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.next()? != '[' {
                return None;
            }
        } else if c != '\u{9b}' {
            clean.push(c);
            continue;
        }
        while chars.next_if(|c| ('0'..='?').contains(c)).is_some() {}
        while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
        if !('@'..='~').contains(&chars.next()?) {
            return None;
        }
    }
    Some(clean)
}

fn model_from_listing(output: &[u8]) -> String {
    let models: Vec<_> = String::from_utf8_lossy(output)
        .lines()
        .filter_map(strip_csi)
        .filter_map(|line| {
            line.trim_start_matches([' ', '\t'])
                .split([' ', '\t'])
                .next()
                .map(str::to_owned)
        })
        .collect();
    pick_cheapest_claude_model(&models)
}

/// A newer idle poll is harmless. Any intervening Claude work invalidates
/// this request even if its flight has expired and its debit has settled.
#[derive(Clone, Copy)]
struct ClaudePing {
    generation: u64,
    revision: u64,
    expected_rev: u64,
    request_id: u64,
    delay: u64,
}

impl ClaudePing {
    fn still_idle(&self, st: &NodeState, now: f64) -> bool {
        let gauge = &st.pools[PoolCode::Claude as usize];
        probe_enabled(st, self.generation)
            && st.config.claude_auto_start_cycle
            && st.config_revision == self.revision
            && st.store.writable()
            && st.ping_request_id == self.request_id
            && st.claude_activity_rev == self.expected_rev
            && !st.has_pending_claude_debit()
            && gauge.rem_pct.is_some_and(|p| p >= 99.99)
            && gauge.last_anchor_origin == st.config.node_id
            && gauge.last_anchor_rem_pct.is_some_and(|p| p >= 99.99)
            && gauge.reset_time.as_deref().is_none_or(str::is_empty)
            && gauge.reset_ts_sec == 0
            && gauge.window_5h_pct.is_none_or(|p| p >= 99.99)
            && st.claude_ping.last_seen_active_reset_ts as f64 <= now
            && !st.local_flights.iter().any(|f| f.pool == PoolCode::Claude)
            && !st
                .remote_flights
                .values()
                .flatten()
                .any(|f| f.pool == PoolCode::Claude && now - f.last_seen <= 90.)
    }

    fn eligible(&self, st: &NodeState, now: f64) -> bool {
        let latch = &st.claude_ping;
        self.still_idle(st, now)
            && latch.armed
            && (latch.attempted_at <= 0. || now - latch.attempted_at >= 12. * 3600.)
    }

    fn schedule(st: &mut NodeState, generation: u64, now: f64) -> Option<Self> {
        let delay = if st.config.links.iter().any(|l| l.enabled) {
            10 + u64::from(blake3::hash(st.config.node_id.as_bytes()).as_bytes()[1] % 16)
        } else {
            0
        };
        let request = Self {
            generation,
            revision: st.config_revision,
            expected_rev: st.claude_activity_rev,
            request_id: st.ping_request_id,
            delay,
        };
        if st.ping_phase != PingPhase::Idle || !request.eligible(st, now) {
            return None;
        }
        st.ping_request_id = st.ping_request_id.checked_add(1)?;
        st.ping_phase = PingPhase::Pending;
        Some(Self {
            request_id: st.ping_request_id,
            ..request
        })
    }

    fn claim(&self, st: &mut NodeState, now: f64) -> bool {
        if self.request_id != st.ping_request_id || st.ping_phase != PingPhase::Pending {
            return false;
        }
        if !self.eligible(st, now) {
            st.clear_ping(self.request_id);
            return false;
        }
        let next = ClaudePingState {
            armed: false,
            attempted_at: now,
            last_model: None,
            last_outcome: Some("starting".into()),
            last_seen_active_reset_ts: st.claude_ping.last_seen_active_reset_ts,
        };
        if st.save_ping(next).is_err() {
            st.clear_ping(self.request_id);
            eprintln!("Claude cycle start skipped: could not persist attempt");
            return false;
        }
        st.ping_phase = PingPhase::Running;
        true
    }

    async fn run(self, state: &RwLock<NodeState>, exe: &Path) -> bool {
        if self.delay > 0 {
            tokio::time::sleep(Duration::from_secs(self.delay)).await;
        }
        let sandbox = {
            let mut st = state.write().await;
            if !self.claim(&mut st, now_unix()) {
                return false;
            }
            st.store.archive_dir.with_file_name("ping_sandbox")
        };
        let mut model = FALLBACK_CLAUDE_MODEL.to_owned();
        let result = self.invoke(state, exe, &sandbox, &mut model).await;
        let mut st = state.write().await;
        self.complete(&mut st, model, result)
    }

    fn complete(
        &self,
        st: &mut NodeState,
        model: String,
        result: Result<(), &'static str>,
    ) -> bool {
        let outcome = match result {
            Ok(()) => "ok".to_owned(),
            Err(reason) => format!("err: {reason}"),
        };
        if st.ping_phase != PingPhase::Running || !st.clear_ping(self.request_id) {
            return false;
        }
        // Do not overwrite an explicit off/on re-arm during the command.
        if st.claude_ping.attempted_at > 0. {
            let next = ClaudePingState {
                // A reset observed during execution may already have rearmed it.
                last_model: valid_claude_model(&model).then_some(model),
                last_outcome: Some(outcome),
                ..st.claude_ping.clone()
            };
            if st.save_ping(next.clone()).is_err() {
                // Disk still holds the consumed write-ahead record.
                st.claude_ping = next;
                eprintln!("Could not persist Claude cycle outcome");
            }
        }
        result.is_ok()
    }

    async fn invoke(
        &self,
        state: &RwLock<NodeState>,
        exe: &Path,
        sandbox: &Path,
        model: &mut String,
    ) -> Result<(), &'static str> {
        fs::create_dir_all(sandbox).map_err(|_| "sandbox unavailable")?;
        if sandbox.is_symlink()
            || fs::read_dir(sandbox)
                .map_err(|_| "sandbox unavailable")?
                .next()
                .is_some()
        {
            return Err("sandbox not empty");
        }
        if let Ok(output) = ping_command(exe, sandbox, &["models"], true, 10, self, state).await {
            *model = model_from_listing(&output);
        }
        if !valid_claude_model(model) {
            return Err("invalid model");
        }
        ping_command(
            exe,
            sandbox,
            &[
                "-p",
                ".",
                "--model",
                model,
                "--effort",
                "low",
                "--disable-slash-commands",
                "--output-format",
                "json",
                "--print-timeout",
                "30s",
            ],
            false,
            45,
            self,
            state,
        )
        .await?;
        Ok(())
    }
}

async fn run_agy_anchor_probe(
    state: Arc<RwLock<NodeState>>,
    forced: bool,
    generation: u64,
    handle: tokio::task::AbortHandle,
) {
    let Some(exe) =
        official_probe_binary(&state, find_agy_binary(), AGY_POOLS, forced, generation).await
    else {
        return;
    };

    let mut cmd = tokio::process::Command::new(&exe);
    cmd.kill_on_drop(true)
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    let started_at = now_unix();
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output()).await;
    let Ok(Ok(output)) = out else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let Ok(root) = serde_json::from_slice::<Value>(&output.stdout) else {
        return;
    };
    if let Some(ping) = apply_official_result(&state, generation, started_at, &root).await {
        {
            let mut st = state.write().await;
            if st.ping_request_id != ping.request_id || st.ping_phase != PingPhase::Pending {
                return;
            }
            st.ping_task = Some((ping.request_id, handle.clone()));
        }
        if ping.run(&state, &exe).await {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Box::pin(run_agy_anchor_probe(state, true, generation, handle)).await;
        }
    }
}

async fn apply_official_result(
    state: &RwLock<NodeState>,
    generation: u64,
    started_at: f64,
    root: &Value,
) -> Option<ClaudePing> {
    let groups = root
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(|g| g.as_array())?;

    let mut gem_w: Option<(f64, Option<String>, i64)> = None;
    let mut gem_5h: Option<f64> = None;
    let mut cld_w: Option<(f64, Option<String>, i64)> = None;
    let mut cld_5h: Option<f64> = None;
    let mut idle_claude = true;

    for grp in groups {
        if let Some(buckets) = grp.get("buckets").and_then(|b| b.as_array()) {
            for b in buckets {
                let bid = b.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let rem = b
                    .get("remaining_fraction")
                    .and_then(|v| v.as_f64())
                    .map(|f| (f * 100.0).clamp(0.0, 100.0));
                let rt_str = b
                    .get("reset_time")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let parsed_reset = rt_str
                    .as_deref()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|d| d.timestamp());
                let rt_str = rt_str.filter(|_| parsed_reset.is_none_or(|t| t > 0));
                let rt_sec = parsed_reset
                    .or_else(|| b.get("reset_ts_sec").and_then(Value::as_i64))
                    .unwrap_or(0)
                    .max(0);
                if matches!(bid, "3p-5h" | "3p-weekly") {
                    idle_claude &= rem.is_some_and(|pct| pct >= 99.99)
                        && rt_sec == 0
                        && b.get("reset_ts_sec")
                            .is_none_or(|v| v.is_null() || v.as_i64() == Some(0))
                        && b.get("reset_time")
                            .is_none_or(|v| v.is_null() || v.as_str() == Some(""));
                }
                if let Some(pct) = rem {
                    match bid {
                        "gemini-weekly" => gem_w = Some((pct, rt_str, rt_sec)),
                        "gemini-5h" => gem_5h = Some(pct),
                        "3p-weekly" => cld_w = Some((pct, rt_str, rt_sec)),
                        "3p-5h" => cld_5h = Some(pct),
                        _ => {}
                    }
                }
            }
        }
    }

    let mut st = state.write().await;
    if !probe_enabled(&st, generation) {
        return None;
    }
    let now = now_unix();
    // Five-hour reset metadata is not represented by the weekly gauge.
    // Malformed metadata must also invalidate an already pending request.
    if !idle_claude {
        st.note_claude_activity();
    }
    let mut usable = false;
    let mut fresh_claude = false;
    for (pool, weekly, window_5h_pct) in [
        (PoolCode::Gemini, gem_w, gem_5h),
        (PoolCode::Claude, cld_w, cld_5h),
    ] {
        let Some((pct, rt_str, rt_sec)) = weekly else {
            continue;
        };
        if started_at < st.latest_non_future_anchor_ts(pool, now) {
            continue;
        }
        usable = true;
        let origin_node = st.config.node_id.clone();
        let accepted = st.record_anchor(
            AnchorRecord {
                relay_ttl: None,
                floor_only: false,
                deferred: false,
                source_version: None,
                event_ordinal: 0,
                ts_sec: now,
                pool,
                rem_pct: pct,
                server_rem_int: None,
                window_5h_pct,
                reset_time: rt_str,
                reset_ts_sec: rt_sec,
                credits: None,
                origin_node,
            },
            true,
            true,
        );
        fresh_claude |= accepted && pool == PoolCode::Claude;
    }
    // Count one usable weekly response per command, even when AGY serves both pools.
    st.probe_metrics.official_probes_run += u64::from(usable);
    if fresh_claude && idle_claude && st.config.claude_auto_start_cycle {
        ClaudePing::schedule(&mut st, generation, now)
    } else {
        None
    }
}

fn agy_flight_id(path: &std::path::Path) -> String {
    let hash = blake3::hash(path.as_os_str().as_encoded_bytes());
    format!("local:agy:{}", &hash.to_hex()[..16])
}

fn find_codex_binary() -> Option<PathBuf> {
    let mut dirs: Vec<_> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        add_npm_codex_dirs(&mut dirs, &PathBuf::from(appdata).join("npm"));
    }
    let home = home_dir();
    if !home.as_os_str().is_empty() {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".npm-global/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    #[cfg(unix)]
    dirs.extend(["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin"].map(PathBuf::from));
    codex_in_dirs(&dirs)
}

#[cfg(windows)]
fn add_npm_codex_dirs(dirs: &mut Vec<PathBuf>, npm: &Path) {
    dirs.push(npm.to_owned());
    let packages = npm.join("node_modules/@openai");
    for package in [
        "codex",
        "codex-win32-x64",
        "codex/node_modules/@openai/codex-win32-x64",
    ] {
        let vendor = packages.join(package).join("vendor/x86_64-pc-windows-msvc");
        dirs.extend([vendor.join("codex"), vendor.join("bin")]);
    }
}

fn codex_in_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    #[cfg(windows)]
    let names = ["codex.exe", "codex.cmd", "codex.bat"];
    #[cfg(not(windows))]
    let names = ["codex"];

    names.into_iter().find_map(|name| {
        dirs.iter()
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    })
}

fn find_agy_binary() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let p = home_dir()
            .join("AppData")
            .join("Local")
            .join("agy")
            .join("bin")
            .join("agy.EXE");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        for dir in path_env.split(sep) {
            for name in if cfg!(windows) {
                &["agy.EXE", "agy.exe"][..]
            } else {
                &["agy"][..]
            } {
                let c = PathBuf::from(dir).join(name);
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_usage() -> Value {
        serde_json::json!({"command":{"data":{"groups":[{"buckets":[
            {"id":"3p-weekly","remaining_fraction":1.0,"reset_time":null},
            {"id":"3p-5h","remaining_fraction":1.0,"reset_time":""}
        ]}]}}})
    }

    #[test]
    fn cheapest_claude_prefers_tier_then_effort_then_name() {
        assert_eq!(pick_cheapest_claude_model(&[]), FALLBACK_CLAUDE_MODEL);
        assert_eq!(
            model_from_listing(b"MODEL  NAME\nother  claude-haiku\n"),
            FALLBACK_CLAUDE_MODEL
        );
        assert_eq!(model_from_listing(b"ID\nclaude-opus-low\nclaude-sonnet-medium\nclaude-sonnet-low\tlow\n Claude-Haiku-max   haiku"), "Claude-Haiku-max");
        assert_eq!(
            model_from_listing(
                b"claude-sonnet-medium\nclaude-sonnet-b-low\nclaude-sonnet-a-low\nclaude-opus-none"
            ),
            "claude-sonnet-a-low"
        );
        for pair in ["none", "low", "medium", "", "high", "xhigh"].windows(2) {
            let name = |s: &str| {
                if s.is_empty() {
                    "claude-opus".to_owned()
                } else {
                    format!("claude-opus-{s}")
                }
            };
            assert_eq!(
                pick_cheapest_claude_model(&[name(pair[1]), name(pair[0])]),
                name(pair[0])
            );
        }
    }

    #[test]
    fn claude_listing_strips_colors_and_rejects_invalid_identifiers() {
        assert_eq!(
            model_from_listing(b"\x1b[1;32mclaude-haiku-low\x1b[0m  Haiku"),
            "claude-haiku-low"
        );
        for bad in [
            "-claude-haiku",
            "notclaude-haiku",
            "claude-haiku&",
            "claude-\x01haiku",
            "claude-haiku/low",
            "claude-haiku\x1b[",
            "claude-中文",
            &format!("claude-{}", "a".repeat(58)),
        ] {
            assert_eq!(
                model_from_listing(bad.as_bytes()),
                FALLBACK_CLAUDE_MODEL,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn corrupt_claude_ping_state_boots_disarmed() {
        let dir = crate::regression::TestDir::new();
        for enabled in [true, false] {
            fs::write(dir.0.join("claude_ping_state.json"), b"{").unwrap();
            let mut st = NodeState::new(
                crate::config::NodeConfig {
                    claude_auto_start_cycle: enabled,
                    ..Default::default()
                },
                crate::storage::AppendOnlyStore::open(&dir.0, 1000., true).unwrap(),
                1000.,
            );
            st.recover().unwrap();
            assert!(!st.claude_ping.armed);
            assert_eq!(
                st.claude_ping.last_outcome.as_deref(),
                enabled.then_some("err: corrupt ping state")
            );
        }
    }

    #[tokio::test]
    async fn r11_06_negative_probe_deadlines_are_undated() {
        let limits = serde_json::json!({"secondary":{"used_percent":100,"resets_at":-1}});
        let a = codex_anchor(&limits, 1000., "local").unwrap();
        assert_eq!(a.reset_ts_sec, 0);
        assert!(a.reset_time.is_none());
        let dir = crate::regression::TestDir::new();
        let state = RwLock::new(dir.boot());
        let usage = serde_json::json!({"command":{"data":{"groups":[{"buckets":[
            {"id":"gemini-weekly","remaining_fraction":0.3,"reset_ts_sec":-1},
            {"id":"3p-weekly","remaining_fraction":0.5,"reset_time":"1969-12-31T23:59:59Z"}
        ]}]}}});
        apply_official_result(&state, 1, now_unix(), &usage).await;
        let node = state.read().await;
        assert_eq!(node.persisted_anchors.len(), 2);
        assert!(node
            .persisted_anchors
            .iter()
            .all(|a| a.reset_ts_sec == 0 && a.reset_time.is_none()));
    }

    #[tokio::test]
    async fn claude_ping_needs_fresh_idle_weekly_and_short_windows() {
        use serde_json::json;
        let dir = crate::regression::TestDir::new();
        for (index, field, invalid) in [
            (0, "remaining_fraction", json!(0.999)),
            (0, "reset_time", json!("invalid")),
            (0, "reset_ts_sec", json!(123)),
            (0, "reset_ts_sec", json!(0.0)),
            (1, "reset_ts_sec", json!("0")),
            (0, "reset_time", json!(false)),
            (1, "reset_time", json!({})),
            (1, "remaining_fraction", Value::Null),
            (1, "remaining_fraction", json!(0.9)),
            (1, "reset_time", json!("2099-01-01T00:00:00Z")),
        ] {
            let state = RwLock::new(dir.boot());
            state.write().await.config.claude_auto_start_cycle = true;
            let mut root = idle_usage();
            root["command"]["data"]["groups"][0]["buckets"][index][field] = invalid;
            assert!(apply_official_result(&state, 1, now_unix(), &root)
                .await
                .is_none());
            assert_eq!(state.read().await.ping_phase, PingPhase::Idle);
        }
        let state = RwLock::new(dir.boot());
        assert!(apply_official_result(&state, 1, now_unix(), &idle_usage())
            .await
            .is_none());
        state.write().await.config.claude_auto_start_cycle = true;
        assert!(apply_official_result(&state, 1, 0., &idle_usage())
            .await
            .is_none());
        assert!(apply_official_result(&state, 2, now_unix(), &idle_usage())
            .await
            .is_none());
    }

    #[tokio::test]
    async fn claude_ping_rechecks_peer_flights_config_and_reset_after_jitter() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        st.config.links.push(Default::default());
        let state = RwLock::new(st);
        let request = apply_official_result(&state, 1, now_unix(), &idle_usage())
            .await
            .unwrap();
        let mut st = state.write().await;
        let now = st.pools[PoolCode::Claude as usize].last_anchor_ts;
        assert!((10..=25).contains(&request.delay));
        assert!(ClaudePing::schedule(&mut st, 1, now).is_none());
        let flight = ActiveFlight {
            pool: PoolCode::Claude,
            model: "claude".into(),
            channel: "agy".into(),
            last_seen: now - 90.,
            started_at: now - 90.,
            inferring: true,
            incarnation: 1,
            flight_id: "1".into(),
            origin_node: "peer".into(),
            is_local: false,
        };
        st.remote_flights
            .insert("peer".into(), vec![flight.clone()]);
        assert!(!request.claim(&mut st, now));
        assert!(request.eligible(&st, now + 0.1));
        st.remote_flights.clear();
        st.local_flights.push(flight);
        assert!(ClaudePing::schedule(&mut st, 1, now).is_none());
        st.local_flights.clear();
        let next = ClaudePing::schedule(&mut st, 1, now).unwrap();
        assert_eq!(request.delay, next.delay);
        let config = st.config.clone();
        st.replace_config(config);
        assert!(!next.claim(&mut st, now));
        let next = ClaudePing::schedule(&mut st, 1, now).unwrap();
        let mut peer = st.persisted_anchors.last().unwrap().clone();
        peer.origin_node = "peer".into();
        peer.source_version = Some((1, 1));
        peer.ts_sec += 1.;
        peer.event_ordinal = 0;
        peer.reset_ts_sec = now as i64 + 3600;
        assert!(st.record_anchor(peer, false, true));
        assert!(!next.claim(&mut st, now + 15.));
        assert_eq!(st.claude_ping.attempted_at, 0.);
        assert_eq!(st.ping_phase, PingPhase::Idle);
    }

    #[tokio::test]
    async fn transient_legacy_and_heartbeat_claude_flights_cancel_pending_pings() {
        use crate::codec::WirePayload;
        use crate::mesh::ingest_legacy_json_frame;
        use crate::regression::envelope;

        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        let state = Arc::new(RwLock::new(st));
        let now = now_unix();
        let request = apply_official_result(&state, 1, now, &idle_usage())
            .await
            .unwrap();
        ingest_legacy_json_frame(&state, r#"{"id":"peer","fl":[["l","claude"]]}"#, "test").await;
        assert_eq!(
            state.read().await.remote_flights["peer"][0].pool,
            PoolCode::Claude
        );
        ingest_legacy_json_frame(&state, r#"{"id":"peer","fl":[]}"#, "test").await;
        let mut st = state.write().await;
        assert!(st.remote_flights["peer"].is_empty());
        assert!(!request.claim(&mut st, now + 1.));

        let flights = WirePayload::FlightDelta {
            flights: vec![(PoolCode::Claude, 1, "claude".into(), 10000, true)],
        };
        assert!(st.ingest_remote_envelope(&envelope(1, flights), now));
        let request = ClaudePing::schedule(&mut st, 1, now + 91.).unwrap();
        let heartbeat = |seq, active_flights| {
            envelope(
                seq,
                WirePayload::Heartbeat {
                    active_flights,
                    mode_code: 0,
                    echo_seq: 0,
                },
            )
        };
        assert!(st.ingest_remote_envelope(&heartbeat(2, 1), now + 92.));
        assert_eq!(st.remote_flights["remote"][0].last_seen, now + 92.);
        assert!(st.ingest_remote_envelope(&heartbeat(3, 0), now + 93.));
        assert!(!st.remote_flights.contains_key("remote"));
        assert!(!request.claim(&mut st, now + 94.));
        assert_eq!(st.claude_ping.attempted_at, 0.);
        assert_eq!(st.ping_phase, PingPhase::Idle);
    }

    #[tokio::test]
    async fn claude_ping_cancels_after_real_debit_and_expired_flight_during_jitter() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        st.config.links.push(Default::default());
        let state = RwLock::new(st);
        let mut request = apply_official_result(&state, 1, now_unix(), &idle_usage())
            .await
            .unwrap();
        assert!(request.delay >= 10);
        {
            let mut st = state.write().await;
            let mut idle = st.persisted_anchors.last().unwrap().clone();
            let t = idle.ts_sec + 1.;
            st.update_local_flights(
                t,
                vec![ActiveFlight {
                    pool: PoolCode::Claude,
                    model: "claude-opus".into(),
                    channel: "agy".into(),
                    last_seen: t,
                    started_at: t,
                    inferring: true,
                    incarnation: 1,
                    flight_id: "local:1".into(),
                    origin_node: "local".into(),
                    is_local: true,
                }],
            );
            let rev = st.claude_activity_rev;
            st.record_local_debit(t, PoolCode::Claude, "claude-opus", 1000, 1., 500);
            assert!(st.claude_activity_rev > rev && st.has_pending_claude_debit());
            st.update_local_flights(t + 3., vec![]);
            // A newer poll settles the debit too. Only the activity revision
            // still distinguishes this case from a continuously idle account.
            idle.ts_sec = t + 4.;
            idle.event_ordinal = 0;
            assert!(st.record_anchor(idle, true, true));
            assert!(!st.has_pending_claude_debit());
            assert_eq!(st.pools[PoolCode::Claude as usize].rem_pct, Some(100.));
        }
        request.delay = 0; // Resume at the end of jitter without sleeping.
        assert!(!request.run(&state, &dir.0.join("unused-agy")).await);
        assert!(!dir.0.join("ping_sandbox").exists());
        let st = state.read().await;
        assert_eq!(st.claude_ping.attempted_at, 0.);
        assert_eq!(st.ping_phase, PingPhase::Idle);
    }

    #[tokio::test]
    async fn claude_ping_survives_idle_repoll_but_cancellation_is_request_scoped() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        let state = RwLock::new(st);
        let request = apply_official_result(&state, 1, now_unix(), &idle_usage())
            .await
            .unwrap();
        let mut st = state.write().await;
        let mut idle = st.persisted_anchors.last().unwrap().clone();
        idle.ts_sec += 1.;
        idle.event_ordinal = 0;
        assert!(st.record_anchor(idle, true, true));
        assert!(request.eligible(&st, now_unix()));
        for running in [false, true] {
            let active = if running {
                ClaudePing::schedule(&mut st, 1, now_unix()).unwrap()
            } else {
                request
            };
            let task = tokio::spawn(std::future::pending::<()>());
            st.ping_task = Some((active.request_id, task.abort_handle()));
            if running {
                assert!(!request.claim(&mut st, now_unix()));
                assert_eq!(st.ping_phase, PingPhase::Pending);
                assert!(active.claim(&mut st, now_unix()));
            }
            let mut config = st.config.clone();
            config.claude_auto_start_cycle = false;
            st.replace_config(config);
            assert!(task.await.unwrap_err().is_cancelled());
            assert_eq!(st.ping_phase, PingPhase::Idle);
            st.config.claude_auto_start_cycle = true;
        }
        assert_eq!(st.claude_ping.last_outcome.as_deref(), Some("interrupted"));
    }

    #[tokio::test]
    async fn claude_ping_completion_preserves_an_intervening_cycle() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        let state = RwLock::new(st);
        let request = apply_official_result(&state, 1, now_unix(), &idle_usage())
            .await
            .unwrap();
        let mut st = state.into_inner();
        assert!(request.claim(&mut st, now_unix()));
        let mut active = st.persisted_anchors.last().unwrap().clone();
        active.ts_sec += 1.;
        active.event_ordinal = 0;
        active.reset_ts_sec = active.ts_sec as i64 + 3600;
        assert!(st.record_anchor(active, true, true));
        assert!(st.claude_ping.armed);
        assert!(request.complete(&mut st, FALLBACK_CLAUDE_MODEL.into(), Ok(())));
        assert!(st.claude_ping.armed);
        drop(st);
        let restored = dir.boot();
        assert!(restored.claude_ping.armed);
        assert_eq!(restored.claude_ping.last_outcome.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn claude_ping_requires_durable_claim_and_replay_cannot_run_or_retry_it() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        let state = RwLock::new(st);
        let mut root = idle_usage();
        root["command"]["data"]["groups"][0]["buckets"]
            .as_array_mut()
            .unwrap()
            .pop();
        let request = apply_official_result(&state, 1, now_unix(), &root)
            .await
            .unwrap();
        assert_eq!(request.delay, 0);
        let mut st = state.into_inner();
        let now = st.pools[PoolCode::Claude as usize].last_anchor_ts;
        let tmp = dir.0.join("claude_ping_state.json.tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(!request.claim(&mut st, now));
        assert!(st.claude_ping.armed);
        fs::remove_dir(tmp).unwrap();
        let request = ClaudePing::schedule(&mut st, 1, now).unwrap();
        assert!(request.claim(&mut st, now));
        assert!(!request.claim(&mut st, now));
        st.store.flush_wal().unwrap();
        let config = st.config.clone();
        drop(st);
        // Simulate a crash after the write-ahead claim, before completion.
        let mut st = NodeState::new(
            config,
            crate::storage::AppendOnlyStore::open(&dir.0, now, true).unwrap(),
            now,
        );
        st.recover().unwrap();
        assert_eq!(st.claude_ping.last_outcome.as_deref(), Some("interrupted"));
        assert_eq!(st.ping_phase, PingPhase::Idle);
        assert!(!st.claude_ping.armed);
        assert_eq!(st.persisted_anchors.len(), 1);
        assert!(!request.eligible(&st, now + 86400.));
        assert!(!dir.0.join("ping_sandbox").exists());
    }

    #[tokio::test]
    async fn claude_ping_failure_stays_consumed_until_next_cycle_and_cooldown() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        let state = RwLock::new(st);
        let request = apply_official_result(&state, 1, now_unix(), &idle_usage())
            .await
            .unwrap();
        assert!(!request.run(&state, &dir.0.join("absent-agy")).await);
        let consumed = state.read().await.claude_ping.clone();
        assert!(consumed
            .last_outcome
            .as_deref()
            .unwrap()
            .starts_with("err:"));
        assert_eq!(consumed.last_model.as_deref(), Some(FALLBACK_CLAUDE_MODEL));
        assert!(!consumed.armed);
        state.write().await.store.flush_wal().unwrap();
        drop(state);

        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        assert_eq!(st.claude_ping, consumed);
        let now = consumed.attempted_at;
        assert!(!request.eligible(&st, now + 86400.));
        let mut a = st.persisted_anchors.last().unwrap().clone();
        a.ts_sec = now + 1.;
        a.event_ordinal = 0;
        a.source_version = None;
        a.reset_ts_sec = now as i64 + 3600;
        assert!(st.record_anchor(a.clone(), false, true));
        assert!(st.claude_ping.armed);
        assert_eq!(st.claude_ping.last_seen_active_reset_ts, a.reset_ts_sec);
        a.ts_sec = now + 3601.;
        a.reset_ts_sec = 0;
        assert!(st.record_anchor(a.clone(), true, true));
        assert!(ClaudePing::schedule(&mut st, 1, a.ts_sec).is_none());
        a.ts_sec = now + 43200.;
        assert!(st.record_anchor(a.clone(), true, true));
        let next = ClaudePing::schedule(&mut st, 1, a.ts_sec).unwrap();
        assert!(next.claim(&mut st, a.ts_sec));
        assert!(!st.claude_ping.armed);
        assert!(!next.claim(&mut st, a.ts_sec));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn claude_ping_runs_only_the_selected_minimal_prompt_in_sandbox() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.claude_auto_start_cycle = true;
        let state = RwLock::new(st);
        let wrapper = dir.0.join("fake-agy.cmd");
        fs::write(
            &wrapper,
            concat!(
            "@echo off\r\n",
            "if not exist ..\\claude_ping_state.json exit /b 2\r\n",
            "if \"%1\"==\"models\" (echo claude-sonnet-low& echo claude-haiku-high& exit /b 0)\r\n",
            "echo %*>>..\\calls.txt\r\n",
        ),
        )
        .unwrap();
        let request = apply_official_result(&state, 1, now_unix(), &idle_usage())
            .await
            .unwrap();
        assert!(request.run(&state, &wrapper).await);
        let st = state.read().await;
        assert_eq!(st.claude_ping.last_outcome.as_deref(), Some("ok"));
        assert_eq!(
            st.claude_ping.last_model.as_deref(),
            Some("claude-haiku-high")
        );
        assert_eq!(fs::read_to_string(dir.0.join("calls.txt")).unwrap().trim().replace('"', ""),
            "-p . --model claude-haiku-high --effort low --disable-slash-commands --output-format json --print-timeout 30s");
        assert!(!st.claude_ping.armed);
    }

    #[test]
    fn discovers_all_codex_and_antigravity_roots_in_order() {
        let dir = crate::regression::TestDir::new();
        let expected = [
            ".codex/sessions",
            ".codex-alt/sessions",
            ".gemini/antigravity/brain",
            ".gemini/antigravity/conversations",
            ".gemini/antigravity-cli/brain",
            ".gemini/antigravity-cli/conversations",
            ".gemini/antigravity-cli/log",
            ".gemini/antigravity-extra/brain",
        ]
        .map(|root| dir.0.join(root));
        for root in expected.iter().rev() {
            fs::create_dir_all(root).unwrap();
        }
        for other in [
            ".codex-empty",
            ".gemini/antigravity-ide",
            ".gemini/tmp/brain",
        ] {
            fs::create_dir_all(dir.0.join(other)).unwrap();
        }
        assert_eq!(discover_roots_in(&dir.0), expected);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn aliased_profiles_keep_only_the_first_sorted_root() {
        let dir = crate::regression::TestDir::new();
        let sessions = dir.0.join(".codex/sessions");
        fs::create_dir_all(&sessions).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(".codex", dir.0.join(".codex-alt")).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .current_dir(&dir.0)
            .args(["/d", "/c", "mklink", "/J", ".codex-alt", ".codex"])
            .output()
            .unwrap()
            .status
            .success());
        assert!(dir.0.join(".codex-alt/sessions").is_dir());
        assert_eq!(discover_roots_in(&dir.0), [sessions]);
    }

    fn create_transcript(profile: &Path, cid: &str) -> PathBuf {
        let path = profile
            .join("brain")
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        path
    }

    #[test]
    fn profile_and_database_names_follow_platform_case_rules() {
        let dir = crate::regression::TestDir::new();
        let cli = dir.0.join(".gemini/AntiGravity-cli");
        let conversations = cli.join("Conversations");
        fs::create_dir_all(dir.0.join(".CoDeX/sessions")).unwrap();
        fs::create_dir_all(&conversations).unwrap();
        let tr = create_transcript(&cli, "MixedId");
        fs::write(conversations.join("transcript.jsonl"), "").unwrap();
        fs::write(cli.join("brain/transcript.jsonl"), "").unwrap();
        assert_eq!(
            discover_roots_in(&dir.0).len(),
            if cfg!(windows) { 3 } else { 0 }
        );
        assert_eq!(session_files(&conversations).is_empty(), cfg!(windows));
        #[cfg(windows)]
        assert_eq!(session_files(&cli.join("BrAiN")).len(), 1);
        for name in ["MixedId.DB", "MixedId.Db-WaL"] {
            assert_eq!(
                resolve_agy_transcript_from_db(&conversations.join(name)),
                cfg!(windows).then(|| tr.clone())
            );
        }
    }

    #[test]
    fn conversation_events_resolve_only_within_their_profile() {
        let dir = crate::regression::TestDir::new();
        let cli = dir.0.join(".gemini/antigravity-cli");
        let conversations = cli.join("conversations");
        fs::create_dir_all(&conversations).unwrap();
        create_transcript(&dir.0.join(".gemini/antigravity"), "shared");
        let wal = conversations.join("shared.db-wal");
        assert_eq!(resolve_agy_transcript_from_db(&wal), None);
        let tr = create_transcript(&cli, "shared");
        assert_eq!(resolve_agy_transcript_from_db(&wal), Some(tr.clone()));
        assert_eq!(
            resolve_agy_transcript_from_db(&conversations.join("shared.db")),
            Some(tr)
        );
        assert_eq!(
            resolve_agy_transcript_from_db(&cli.join("tmp/shared.db")),
            None
        );
        assert_eq!(
            resolve_agy_transcript_from_db(&conversations.join(".db")),
            None
        );
        fs::write(conversations.join("transcript.jsonl"), "").unwrap();
        fs::write(conversations.join("rollout-unused.jsonl"), "").unwrap();
        assert!(session_files(&conversations).is_empty());
    }

    #[test]
    fn windows_key_normalization_handles_drive_and_unc_without_filesystem_access() {
        let normalize = |s: &str| {
            String::from_utf16(&normalize_windows_key(s.encode_utf16().collect())).unwrap()
        };
        for path in [r"C:\Foo\Bar", r"\\?\C:\foo\bar", "c:/FOO/bar"] {
            assert_eq!(normalize(path), r"c:\foo\bar");
        }
        for path in [
            r"\\Srv\Share\A",
            r"\\?\UNC\srv\share\a",
            "//?/unc/SRV/SHARE/A",
        ] {
            assert_eq!(normalize(path), r"\\srv\share\a");
        }
    }

    #[test]
    fn tail_reader_opens_original_path_and_indexes_by_key() {
        let dir = crate::regression::TestDir::new();
        let raw = dir.0.join("MixedCase").join("transcript.jsonl");
        fs::create_dir_all(raw.parent().unwrap()).unwrap();
        fs::write(&raw, "record\n").unwrap();
        // A distinct, non-existent key makes accidental I/O through the key fail
        // even when the test filesystem is case-insensitive.
        let key = dir.0.join("key").join("transcript.jsonl");
        let (tx, mut rx) = mpsc::channel(2);
        stream_tails(
            BTreeMap::from([(key.clone(), raw.clone())]),
            TailIndex::default(),
            tx,
        );
        let TailRead::Opened {
            key: opened,
            raw_path,
            ..
        } = rx.blocking_recv().unwrap()
        else {
            panic!("expected a transcript")
        };
        assert_eq!((opened, raw_path), (key, raw));
        assert!(matches!(rx.blocking_recv(), Some(TailRead::Chunk(bytes)) if bytes == b"record\n"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_transcript_key_and_flight_id_survive_case_aliases_and_creation() {
        let plain = canonical_path_key(Path::new(r"C:\Foo\Bar"));
        for alias in [r"\\?\C:\foo\bar", "c:/FOO/bar"] {
            assert_eq!(canonical_path_key(Path::new(alias)), plain);
        }
        let dir = crate::regression::TestDir::new();
        let profile = dir.0.join("AntiGravity-Cli");
        fs::create_dir_all(&profile).unwrap();
        let alias = dir
            .0
            .join("antigravity-cli/BRAIN/ABC/.SYSTEM_GENERATED/LOGS/TRANSCRIPT.JSONL");
        let before = canonical_path_key(&alias);
        let tr = create_transcript(&profile, "abc");
        let key = canonical_path_key(&tr);
        assert_eq!(before, key);
        assert_eq!(canonical_path_key(&alias), key);
        assert_eq!(agy_flight_id(&before), agy_flight_id(&key));
        let sessions = session_files(&profile.join("brain"));
        assert_eq!(sessions[0].key, key);
        assert_eq!(sessions[0].path, tr);
    }

    struct TestProbe {
        state: Arc<RwLock<NodeState>>,
        events: mpsc::Sender<PathBuf>,
        task: tokio::task::JoinHandle<()>,
        _config: tokio::sync::watch::Sender<u64>,
    }

    impl TestProbe {
        async fn start(dir: &crate::regression::TestDir) -> Self {
            let home = dir.0.clone();
            let state = Arc::new(RwLock::new(dir.boot()));
            let (_force, rx) = mpsc::channel(1);
            let (_config, probe_rx) = tokio::sync::watch::channel(1);
            let (ready, mut wait) = tokio::sync::watch::channel(0);
            let (send, mut receive) = mpsc::channel(1);
            let task = tokio::spawn(probe_worker(
                state.clone(),
                rx,
                probe_rx,
                ready,
                move || discover_roots_in(&home),
                move |tx, _| {
                    send.try_send(tx).unwrap();
                    Some(notify::recommended_watcher(|_: notify::Result<Event>| {}).unwrap())
                },
                Duration::from_secs(60),
                now_unix,
            ));
            wait.changed().await.unwrap();
            let events = receive.recv().await.unwrap();
            Self {
                state,
                events,
                task,
                _config,
            }
        }

        // Inject a notification independently of OS event ordering and wait
        // until the corresponding flight and debit updates are visible.
        async fn notify(&self, path: &Path) {
            let before = self.state.read().await.probe_metrics.kernel_fs_events;
            self.events.send(path.to_owned()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while self.state.read().await.probe_metrics.kernel_fs_events == before {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn cli_resumes_cold_and_cached_gemini_terminals_as_one_claude_flight() {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let home = dir.0.clone();
        let profile = home.join(".gemini/antigravity-cli");
        let cid = "abcdef01-0000-4000-8000-000000000003";
        let logs = profile.join("log");
        fs::create_dir_all(&logs).unwrap();
        let tr = create_transcript(&profile, cid);
        let now = SystemTime::now();
        let terminal = |age| {
            serde_json::json!({
                "created_at": chrono::DateTime::<chrono::Utc>::from(now - Duration::from_secs(age)).to_rfc3339(),
                "type": "PLANNER_RESPONSE", "model": "gemini-4-pro", "output_tokens": 42
            })
        };
        fs::write(&tr, format!("{}\n", terminal(60))).unwrap();
        let model = "claude-opus-5-5-medium";
        let log_cid = if cfg!(windows) {
            cid.to_ascii_uppercase()
        } else {
            cid.to_owned()
        };
        let send_text =
            format!("Resolving model {model}\nSending user message to conversation {log_cid}\n");
        let probe = TestProbe::start(&dir).await;
        for (index, age) in [(0, 10), (1, 0)] {
            let log = logs.join(format!("cli-resume-{index}.log"));
            fs::write(&log, &send_text).unwrap();
            set_modified(&log, now - Duration::from_secs(age));
            let rev = probe.state.read().await.claude_activity_rev;
            probe.notify(&log).await;
            {
                let st = probe.state.read().await;
                assert_eq!(st.local_flights.len(), 1);
                let f = &st.local_flights[0];
                assert_eq!(f.flight_id, agy_flight_id(&canonical_path_key(&tr)));
                assert_eq!(
                    (f.pool, f.model.as_str(), f.inferring),
                    (PoolCode::Claude, model, true)
                );
                assert!(st.claude_activity_rev > rev);
                assert_eq!(st.debits.len(), index as usize);
            }
            if index == 0 {
                // A newer transcript declaration wins until the next CLI model hint.
                writeln!(
                    File::options().append(true).open(&tr).unwrap(),
                    "{}",
                    terminal(2)
                )
                .unwrap();
                #[cfg(windows)]
                let event = tr.with_file_name("TRANSCRIPT.JSONL");
                #[cfg(not(windows))]
                let event = tr.clone();
                probe.notify(&event).await;
                let st = probe.state.read().await;
                assert_eq!(st.debits.len(), 1);
                assert_eq!(st.debits[0].pool, PoolCode::Gemini);
            }
        }
        probe.task.abort();
        let _ = probe.task.await;
    }

    #[tokio::test]
    async fn cli_resume_preserves_billing_for_unread_transcript_records() {
        let dir = crate::regression::TestDir::new();
        let profile = dir.0.join(".gemini/antigravity-cli");
        let cid = "00000000-0000-4000-8000-000000000004";
        let log = profile.join("log/cli-resume.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let tr = create_transcript(&profile, cid);
        let now = SystemTime::now();
        let stamp = |age| {
            chrono::DateTime::<chrono::Utc>::from(now - Duration::from_secs(age)).to_rfc3339()
        };
        let gemini = "gemini-4-neon-high";
        let claude = "claude-opus-5-5-medium";
        let baseline =
            serde_json::json!({"created_at":stamp(10),"type":"USER_INPUT","model":gemini});
        fs::write(&tr, format!("{baseline}\n")).unwrap();
        let probe = TestProbe::start(&dir).await;
        let implicit =
            serde_json::json!({"created_at":stamp(6),"type":"PLANNER_RESPONSE","output_tokens":20});
        let explicit = serde_json::json!({"created_at":stamp(5),"type":"PLANNER_RESPONSE","model":gemini,"output_tokens":42});
        fs::write(&tr, format!("{baseline}\n{implicit}\n{explicit}\n")).unwrap();
        fs::write(
            &log,
            format!("Resolving model {claude}\nSending user message to conversation {cid}\n"),
        )
        .unwrap();
        set_modified(&log, now);
        // The log notification alone discovers both unread records.
        probe.notify(&log).await;
        let st = probe.state.read().await;
        assert_eq!(st.debits.len(), 2);
        for d in &st.debits {
            assert_eq!((d.pool, d.model.as_str()), (PoolCode::Gemini, gemini));
        }
        assert_eq!(st.local_flights.len(), 1);
        let f = &st.local_flights[0];
        assert_eq!(
            (f.pool, f.model.as_str(), f.inferring),
            (PoolCode::Claude, claude, true)
        );
        drop(st);
        probe.task.abort();
        let _ = probe.task.await;
    }

    #[test]
    fn model_less_responses_use_the_cli_switch_only_when_timely() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor::default();
        let gemini = "gemini-4-neon-high";
        let claude = "claude-opus-5-5-medium";
        cur.set_model(gemini, 100.);
        let lines = [
            r#"{"created_at":"1970-01-01T00:01:45Z","type":"PLANNER_RESPONSE","output_tokens":20}"#
                .into(),
            r#"{"created_at":"1970-01-01T00:01:52Z","type":"PLANNER_RESPONSE","output_tokens":42}"#
                .into(),
        ];
        parse_agy_lines(&lines, &mut cur, 112., 90., &mut st, Some((claude, 110.)));
        assert_eq!((cur.model.as_str(), cur.model_ts), (gemini, 100.));
        assert_eq!(st.debits.len(), 2);
        let older = &st.debits[0];
        let newer = &st.debits[1];
        assert_eq!(
            (older.pool, older.model.as_str()),
            (PoolCode::Gemini, gemini)
        );
        assert_eq!(
            (newer.pool, newer.model.as_str()),
            (PoolCode::Claude, claude)
        );
    }

    #[tokio::test]
    async fn intervening_terminal_preserves_the_latest_cli_send() {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let profile = dir.0.join(".gemini/antigravity-cli");
        let cid = "00000000-0000-4000-8000-000000000006";
        let tr = create_transcript(&profile, cid);
        let log = profile.join("log/cli-main.log");
        let other = profile.join("log/cli-other.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let probe = TestProbe::start(&dir).await;
        let send = format!("Sending user message to conversation {cid}\n");
        let base = UNIX_EPOCH + Duration::from_secs(now_unix() as u64 - 102);
        let at = |t| base + Duration::from_secs(t);
        fs::write(&log, &send).unwrap();
        set_modified(&log, at(100));
        probe.notify(&log).await;
        // This log starts later, but the first log will have the newest send.
        fs::write(&other, &send).unwrap();
        set_modified(&other, at(100) + Duration::from_millis(500));
        probe.notify(&other).await;
        let terminal = serde_json::json!({"type":"PLANNER_RESPONSE","output_tokens":42,
            "created_at":chrono::DateTime::<chrono::Utc>::from(at(101)).to_rfc3339()});
        fs::write(&tr, format!("{terminal}\n")).unwrap();
        File::options()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(send.as_bytes())
            .unwrap();
        set_modified(&log, at(102));
        probe.notify(&log).await;
        probe.task.abort();
        let _ = probe.task.await;
        let st = probe.state.read().await;
        assert_eq!(st.debits.len(), 1);
        assert_eq!(st.local_flights.len(), 1);
        assert!(st.local_flights[0].inferring);
        assert_eq!(st.local_flights[0].started_at, unix_seconds(at(100)));
    }

    #[test]
    fn delayed_terminal_does_not_end_a_newer_cli_run() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor::default();
        let lines = [
            r#"{"created_at":"1970-01-01T00:01:42Z","type":"USER_INPUT"}"#.into(),
            r#"{"created_at":"1970-01-01T00:01:39Z","type":"PLANNER_RESPONSE"}"#.into(),
        ];
        parse_agy_lines(&lines, &mut cur, 102., 90., &mut st, None);
        assert!(!cur.ends_cli_run(101.));
        assert!(cur.ends_cli_run(98.));
        assert_eq!(cur.last_ev_type, "USER_INPUT");
        assert_eq!(cur.agy_flight(106., false), Some((102., true)));
    }

    #[tokio::test]
    async fn first_model_less_response_uses_the_cli_hint() {
        let dir = crate::regression::TestDir::new();
        let profile = dir.0.join(".gemini/antigravity-cli");
        let cid = "00000000-0000-4000-8000-000000000005";
        let log = profile.join("log/cli-first.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::create_dir_all(profile.join("brain")).unwrap();
        let probe = TestProbe::start(&dir).await;
        fs::write(
            &log,
            format!("Resolving model claude-opus\nSending user message to conversation {cid}\n"),
        )
        .unwrap();
        let tr = create_transcript(&profile, cid);
        let row = serde_json::json!({"created_at":chrono::Utc::now().to_rfc3339(),
            "type":"PLANNER_RESPONSE","output_tokens":42,"tool_calls":[{}]});
        fs::write(&tr, format!("{row}\n")).unwrap();
        probe.notify(&log).await;
        probe.task.abort();
        let _ = probe.task.await;
        let st = probe.state.read().await;
        assert_eq!(st.debits.len(), 1);
        assert_eq!(st.debits[0].pool, PoolCode::Claude);
        assert_eq!(st.debits[0].model, "claude-opus");
    }

    #[tokio::test]
    async fn hard_linked_transcripts_emit_one_debit_and_one_flight() {
        let dir = crate::regression::TestDir::new();
        let tr = create_transcript(&dir.0, "first");
        let alias = agy_transcript_path(&dir.0.join("brain/second"));
        fs::create_dir_all(alias.parent().unwrap()).unwrap();
        fs::hard_link(&tr, &alias).unwrap();
        let mut index = TailIndex::default();
        for path in [&tr, &alias] {
            let key = canonical_path_key(path);
            if let Some((_, cur, _)) = index.open(&key, path, Some(1000.), false).unwrap() {
                index.cursors.insert(key, cur);
            }
        }
        assert_eq!(index.cursors.len(), 1);
        assert_eq!(index.file_owners.len(), 1);

        let probe = TestProbe::start(&dir).await;
        let row = serde_json::json!({"created_at":chrono::Utc::now().to_rfc3339(),
            "type":"PLANNER_RESPONSE","output_tokens":42,"tool_calls":[{}]});
        fs::write(&tr, format!("{row}\n")).unwrap();
        probe.notify(&tr).await;
        probe.notify(&alias).await;
        probe.task.abort();
        let _ = probe.task.await;
        let st = probe.state.read().await;
        assert_eq!(st.debits.len(), 1);
        assert_eq!(st.local_flights.len(), 1);
        assert_eq!(
            st.probe_metrics.bytes_tailed,
            (row.to_string().len() + 1) as u64
        );
    }

    #[tokio::test]
    async fn surviving_hard_link_resumes_at_the_removed_owners_offset() {
        check_surviving_hard_link(false).await;
    }

    #[tokio::test]
    async fn surviving_hard_link_resumes_at_the_replaced_owners_offset() {
        check_surviving_hard_link(true).await;
    }

    async fn check_surviving_hard_link(replace_owner: bool) {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let tr = create_transcript(&dir.0, "first");
        let alias = agy_transcript_path(&dir.0.join("brain/second"));
        fs::create_dir_all(alias.parent().unwrap()).unwrap();
        let probe = TestProbe::start(&dir).await;
        fs::hard_link(&tr, &alias).unwrap();
        let row = |tokens| {
            serde_json::json!({"created_at":chrono::Utc::now().to_rfc3339(),
            "type":"PLANNER_RESPONSE","output_tokens":tokens})
        };
        fs::write(&tr, format!("{}\n", row(20))).unwrap();
        probe.notify(&tr).await;
        assert_eq!(probe.state.read().await.debits.len(), 1);
        fs::remove_file(&tr).unwrap();
        if replace_owner {
            File::create(&tr).unwrap();
            probe.notify(&tr).await;
        }
        writeln!(
            File::options().append(true).open(&alias).unwrap(),
            "{}",
            row(42)
        )
        .unwrap();
        probe.notify(&alias).await;
        probe.task.abort();
        let _ = probe.task.await;
        let st = probe.state.read().await;
        assert_eq!(st.debits.len(), 2);
        assert_eq!(st.debits[1].equiv_out_tokens, 42);
        assert_eq!(
            st.probe_metrics.bytes_tailed,
            fs::metadata(&alias).unwrap().len()
        );
    }

    #[test]
    fn older_explicit_debit_uses_its_own_model_without_rewinding_live_model() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor::default();
        cur.set_model("claude-opus", 110.);
        let agy = r#"{"created_at":"1970-01-01T00:01:45Z","type":"PLANNER_RESPONSE","model":"gemini-4-neon-high","output_tokens":42}"#;
        parse_agy_lines(
            &[agy.into()],
            &mut cur,
            105.,
            100.,
            &mut st,
            Some(("claude-opus", 110.)),
        );
        let d = st.debits.back().unwrap();
        assert_eq!(
            (d.pool, d.model.as_str()),
            (PoolCode::Gemini, "gemini-4-neon-high")
        );
        assert_eq!((cur.model.as_str(), cur.model_ts), ("claude-opus", 110.));

        let mut cur = TailCursor::default();
        cur.set_model("gpt-new", 110.);
        let codex = r#"{"timestamp":"1970-01-01T00:01:45Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-old","info":{"last_token_usage":{"output_tokens":42}}}}"#;
        parse_codex_lines(&[codex.into()], &mut cur, 105., 100., &mut st);
        let d = st.debits.back().unwrap();
        assert_eq!((d.pool, d.model.as_str()), (PoolCode::Codex, "gpt-old"));
        assert_eq!((cur.model.as_str(), cur.model_ts), ("gpt-new", 110.));
    }

    #[tokio::test]
    async fn cli_flight_precedes_transcript_and_merges_without_duplicate_debits() {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let home = dir.0.clone();
        let profile = home.join(".gemini/antigravity-cli");
        let cid = "00000000-0000-4000-8000-000000000002";
        let log = profile.join("log/cli-test.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let probe = TestProbe::start(&dir).await;
        let tr = agy_transcript_path(&profile.join("brain").join(cid));
        let model = "claude-opus-5-5-medium";
        for index in 0..4 {
            let event = match index {
                0 => {
                    fs::write(&log,format!("Print mode: starting (model=\"{model}\")\nCreated conversation {cid}\nSending user message to conversation {cid}\n")).unwrap();
                    &log
                }
                1 | 2 => {
                    fs::create_dir_all(tr.parent().unwrap()).unwrap();
                    let kind = if index == 1 {
                        "USER_INPUT"
                    } else {
                        "PLANNER_RESPONSE"
                    };
                    let row = serde_json::json!({"created_at":chrono::Utc::now().to_rfc3339(),"type":kind,"output_tokens":42,"tool_calls":[{}]});
                    writeln!(
                        File::options().create(true).append(true).open(&tr).unwrap(),
                        "{row}"
                    )
                    .unwrap();
                    &tr
                }
                _ => {
                    writeln!(
                        File::options().append(true).open(&log).unwrap(),
                        "Stopping conversation stream"
                    )
                    .unwrap();
                    &log
                }
            };
            probe.notify(event).await;
            let st = probe.state.read().await;
            if index == 3 {
                assert!(st.local_flights.is_empty());
            } else {
                assert_eq!(st.local_flights.len(), 1);
                let f = &st.local_flights[0];
                assert_eq!(f.flight_id, agy_flight_id(&canonical_path_key(&tr)));
                assert_eq!(
                    (f.pool, f.model.as_str(), f.inferring),
                    (PoolCode::Claude, model, index != 2)
                );
            }
            assert_eq!(st.debits.len(), usize::from(index >= 2));
            if let Some(d) = st.debits.back() {
                assert_eq!((d.pool, d.model.as_str()), (PoolCode::Claude, model));
            }
        }
        probe.task.abort();
        let _ = probe.task.await;
    }

    #[tokio::test]
    async fn cli_wal_and_transcript_events_capture_live_debits() {
        let dir = crate::regression::TestDir::new();
        let home = dir.0.clone();
        let cli = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(cli.join("conversations")).unwrap();
        let wal = cli.join("conversations/first.db-wal");
        let first = create_transcript(&cli, "first");
        let second = create_transcript(&cli, "second");
        let probe = TestProbe::start(&dir).await;
        assert_eq!(probe.state.read().await.probe_metrics.watched_dirs.len(), 2);
        for (index, path, event, model, pool) in [
            (0, &first, &wal, "claude-opus-5-5-medium", PoolCode::Claude),
            (1, &second, &second, "gemini-4-neon-high", PoolCode::Gemini),
        ] {
            let row = serde_json::json!({
                "created_at": chrono::Utc::now().to_rfc3339(), "type": "PLANNER_RESPONSE",
                "model": model, "output_tokens": 42
            });
            fs::write(path, format!("{row}\n")).unwrap();
            probe.notify(event).await;
            let st = probe.state.read().await;
            assert_eq!(st.debits.len(), index as usize + 1);
            let debit = st.debits.back().unwrap();
            assert_eq!(
                (debit.model.as_str(), debit.pool, debit.equiv_out_tokens),
                (model, pool, 42)
            );
        }
        probe.task.abort();
        assert!(probe.task.await.unwrap_err().is_cancelled());
    }

    fn set_modified(path: &Path, modified: SystemTime) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn old_baseline_skips_model_but_keeps_identity_and_partial_line() {
        let dir = crate::regression::TestDir::new();
        let path = dir.0.join("transcript.jsonl");
        let input = "{\"created_at\":\"2020-01-01T00:00:00Z\",\"type\":\"USER_INPUT\",\"model\":\"claude\"}\npartial";
        fs::write(&path, input).unwrap();
        let since = 1_577_836_800;
        for (age, model) in [(3602, "gemini"), (3600, "claude")] {
            let modified = UNIX_EPOCH + Duration::from_secs(since - age);
            set_modified(&path, modified);
            let mut cur = TailCursor::default();
            let mut file = File::open(&path).unwrap();
            assert_eq!(
                cur.position(&mut file, Some(since as f64), false).unwrap(),
                0
            );
            assert_eq!(cur.model, model);
            assert_eq!(cur.last_modified, Some(modified));
            assert_eq!(cur.offset, input.len() as u64);
            assert!(cur.identity.is_some() && cur.lines.skipping);
        }
    }

    #[test]
    fn cold_baseline_sniffs_claude_only_when_a_model_less_response_arrives() {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let path = dir.0.join("transcript.jsonl");
        let since = 1_577_836_800.0;
        let input = serde_json::json!({
            "created_at":"2020-01-01T00:00:00Z", "type":"USER_INPUT", "model":"claude"
        });
        fs::write(&path, format!("{input}\n")).unwrap();
        set_modified(&path, UNIX_EPOCH + Duration::from_secs(since as u64 - 3601));
        let mut cur = TailCursor::default();
        let mut file = File::open(&path).unwrap();
        for baseline in [Some(since), None] {
            assert_eq!(cur.position(&mut file, baseline, false).unwrap(), 0);
            assert_eq!(cur.model, "gemini");
            assert!(cur.deferred_sniff);
        }

        let response = serde_json::json!({
            "created_at":"2020-01-01T00:00:01Z", "type":"PLANNER_RESPONSE", "output_tokens":42
        });
        writeln!(
            File::options().append(true).open(&path).unwrap(),
            "{response}"
        )
        .unwrap();
        let remaining = cur.position(&mut file, None, false).unwrap();
        assert!(!cur.deferred_sniff);
        assert_eq!(cur.model, "claude");
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(remaining, bytes.len() as u64);
        let lines = extract_complete_lines(&bytes, &mut cur.lines);
        assert_eq!(lines, [response.to_string()]);
        parse_agy_lines(&lines, &mut cur, since + 1.0, since, &mut st, None);
        assert_eq!(st.debits.len(), 1);
        assert_eq!(st.debits[0].pool, PoolCode::Claude);
    }

    #[test]
    fn watched_logs_skip_regular_sweeps_but_scan_at_discovery_and_recovery() {
        let logs = Path::new("profile/log");
        assert!(should_scan_root(logs, false, true, false));
        assert!(should_scan_root(logs, false, false, false));
        assert!(!should_scan_root(logs, true, true, false));
        assert!(should_scan_root(logs, true, true, true));
        assert!(should_scan_root(
            Path::new("profile/brain"),
            true,
            true,
            false
        ));
    }

    #[test]
    fn sweeps_skip_only_cold_unchanged_sessions_without_loss() {
        let dir = crate::regression::TestDir::new();
        let path = create_transcript(&dir.0, "session");
        let brain = dir.0.join("brain");
        let scan = || session_files(&brain).pop().unwrap();
        let mut cur = TailCursor::default();
        cur.position(&mut File::open(&path).unwrap(), Some(now_unix()), false)
            .unwrap();
        let modified = cur.last_modified.unwrap();
        let cold = modified + Duration::from_secs(121);
        let cursors = HashMap::from([(canonical_path_key(&path), cur)]);
        let mut session = scan();
        assert!(!session.needs_reconciliation(&cursors, false, cold));
        assert!(session.needs_reconciliation(&cursors, true, cold));
        assert!(session.needs_reconciliation(&HashMap::new(), false, cold));
        assert!(session.needs_reconciliation(&cursors, false, modified + Duration::from_secs(120)));
        session.metadata = None;
        assert!(session.needs_reconciliation(&cursors, false, cold));

        set_modified(&path, modified - Duration::from_secs(10));
        assert!(scan().needs_reconciliation(&cursors, false, cold));
        fs::write(&path, "longer").unwrap();
        set_modified(&path, modified);
        assert!(scan().needs_reconciliation(&cursors, false, cold));
    }

    #[test]
    fn agy_flight_ids_are_stable_distinct_and_path_free() {
        let transcript = |session: &str| PathBuf::from(session).join("transcript.jsonl");
        let id = agy_flight_id(&transcript("first"));
        assert_eq!(id, agy_flight_id(&transcript("first")));
        assert_ne!(id, agy_flight_id(&transcript("second")));
        let suffix = id.strip_prefix("local:agy:").unwrap();
        assert_eq!(suffix.len(), 16);
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn missed_file_and_nested_file_are_reconciled_exactly_once() {
        let dir = crate::regression::TestDir::new();
        let state = Arc::new(RwLock::new(dir.boot()));
        let root = dir.0.join("sessions");
        fs::create_dir(&root).unwrap();
        let row = |stamp| {
            format!(
                "{}\n",
                serde_json::json!({"timestamp":stamp,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"output_tokens":42}}}})
            )
        };
        let fresh = row("1970-01-01T00:16:41Z");
        let existing = root.join("rollout-existing.jsonl");
        let prefix = " ".repeat(256) + "\n";
        let baseline = prefix.clone() + &row("1970-01-01T00:16:39Z");
        let hot_replacement = prefix.clone() + &row("1970-01-01T00:16:42Z");
        let cold_replacement = prefix + &row("1970-01-01T00:16:43Z");
        for replacement in [&hot_replacement, &cold_replacement] {
            assert_eq!(baseline.len(), replacement.len());
            assert_eq!(baseline[..256], replacement[..256]);
        }
        fs::write(&existing, &baseline).unwrap();
        // Only a full sweep can detect this replacement without a notification.
        let cold = root.join("rollout-cold.jsonl");
        fs::write(&cold, baseline).unwrap();
        set_modified(&cold, SystemTime::now() - Duration::from_secs(3601));
        // A separate baseline must remain unread even though its row is fresh.
        fs::write(root.join("rollout-unchanged.jsonl"), &fresh).unwrap();
        let (_force, rx) = mpsc::channel(1);
        let (_config, probe_rx) = tokio::sync::watch::channel(1);
        let (ready, mut wait) = tokio::sync::watch::channel(0);
        let watched = root.clone();
        let task = tokio::spawn(probe_worker(
            state.clone(),
            rx,
            probe_rx,
            ready,
            move || vec![watched.clone()],
            |_, _| Some(notify::recommended_watcher(|_: notify::Result<Event>| {}).unwrap()),
            Duration::from_millis(1),
            now_unix,
        ));
        wait.changed().await.unwrap();
        assert_eq!(state.read().await.probe_metrics.watched_dirs.len(), 1);
        let temp = root.join("replacement");
        for (path, replacement) in [(existing, hot_replacement), (cold, cold_replacement)] {
            fs::write(&temp, replacement).unwrap();
            set_modified(&temp, fs::metadata(&path).unwrap().modified().unwrap());
            fs::rename(&temp, path).unwrap();
        }
        let nested = root.join("new");
        fs::create_dir(&nested).unwrap();
        let context = serde_json::json!({
            "timestamp":"1970-01-01T00:16:38Z","type":"turn_context","payload":{"model":"gpt-5"}
        });
        for parent in [&root, &nested] {
            fs::write(
                parent.join("rollout-new.jsonl"),
                format!("{context}\n{}{fresh}", row("1970-01-01T00:16:39Z")),
            )
            .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.read().await.debits.len() < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let st = state.read().await;
        assert_eq!(st.probe_metrics.kernel_fs_events, 0);
        assert_eq!(st.debits.len(), 4);
        assert_eq!(st.debits.iter().filter(|d| d.t == 1002.0).count(), 1);
        assert_eq!(st.debits.iter().filter(|d| d.t == 1003.0).count(), 1);
        assert_eq!(st.debits.iter().filter(|d| d.model == "gpt-5").count(), 2);
    }

    #[tokio::test]
    async fn runtime_updates_preserve_probe_tail_and_each_debit() {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let mut ctx = crate::regression::test_api(dir.boot());
        ctx.config_path = dir.0.join("node.toml");
        let root = dir.0.join("sessions");
        fs::create_dir(&root).unwrap();
        let mut file = fs::File::create(root.join("rollout-live.jsonl")).unwrap();
        writeln!(file, "{}", " ".repeat(300)).unwrap();
        let (_force, rx) = mpsc::channel(1);
        let (ready, mut wait) = tokio::sync::watch::channel(0);
        ctx.probe_ready = wait.clone();
        let task = tokio::spawn(probe_worker(
            ctx.state.clone(),
            rx,
            ctx.probe_generation.subscribe(),
            ready,
            move || vec![root.clone()],
            |_, _| None,
            Duration::from_millis(10),
            now_unix,
        ));
        wait.changed().await.unwrap();
        let patches = [
            serde_json::json!({"eco_qos":true}),
            serde_json::json!({"pace_window_sec":600}),
            serde_json::json!({"anchor_lease_sec":90}),
            serde_json::json!({"claude_auto_start_cycle":true}),
            serde_json::json!({"default_proxy":"http://localhost:8080"}),
            serde_json::json!({"cluster_psk":"test-cluster-key"}),
            serde_json::json!({"roles":["probe","backup","relay"]}),
            serde_json::json!({"roles":["probe","relay"]}),
            serde_json::json!({"roles":["probe"]}),
            serde_json::json!({"reset_radar":{"auto_expire_hours":12}}),
            serde_json::json!({"reset_radar":{"auto_expire_hours":13}}),
            serde_json::json!({"reset_radar":{"auto_expire_hours":13}}),
            serde_json::json!({"reset_radar":{"auto_expire_hours":14}}),
        ];
        let count = patches.len();
        for (i, patch) in patches.into_iter().enumerate() {
            let stamp = format!("1970-01-01T00:16:{}Z", 40 + i);
            let row = serde_json::json!({"timestamp":stamp,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"output_tokens":42}}}});
            writeln!(file, "{row}").unwrap();
            let result = crate::api::test_put_config(&ctx, patch).await;
            assert!(result["node"].is_object(), "{result}");
            assert_eq!(*ctx.probe_generation.borrow(), 1);
            tokio::time::timeout(Duration::from_secs(3), async {
                while ctx.state.read().await.debits.len() <= i {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(*ctx.radar_config_generation.borrow(), 5);
        assert_eq!(*ctx.mesh_generation.borrow(), 6);
        for (roles, generation) in [(vec!["ui"], 2), (vec!["ui", "probe"], 3)] {
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                crate::api::test_put_config(&ctx, serde_json::json!({"roles":roles})),
            )
            .await
            .unwrap();
            assert!(result["node"].is_object(), "{result}");
            assert_eq!(*ctx.probe_generation.borrow(), generation);
            assert_eq!(*ctx.probe_ready.borrow(), generation);
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let st = ctx.state.read().await;
        assert_eq!(st.probe_generation, 3);
        assert_eq!(
            st.debits.iter().map(|d| d.t).collect::<Vec<_>>(),
            (0..count).map(|i| 1000. + i as f64).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn later_file_uses_clock_at_parse_time() {
        let dir = crate::regression::TestDir::new();
        let state = Arc::new(RwLock::new(dir.boot()));
        let root = dir.0.join("sessions");
        fs::create_dir(&root).unwrap();
        let (_force, rx) = mpsc::channel(1);
        let (_config, probe_rx) = tokio::sync::watch::channel(1);
        let (ready, mut wait) = tokio::sync::watch::channel(0);
        let watched = root.clone();
        let mut times = [1000.0, 1003.0].into_iter();
        let task = tokio::spawn(probe_worker(
            state.clone(),
            rx,
            probe_rx,
            ready,
            move || vec![watched.clone()],
            |_, _| None,
            Duration::from_millis(20),
            move || times.next().unwrap(),
        ));
        wait.changed().await.unwrap();
        for (i, stamp) in ["1970-01-01T00:16:40Z", "1970-01-01T00:16:43Z"]
            .iter()
            .enumerate()
        {
            let row = serde_json::json!({"timestamp":stamp,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"output_tokens":42}}}});
            fs::write(root.join(format!("rollout-{i}.jsonl")), format!("{row}\n")).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.read().await.debits.len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            state
                .read()
                .await
                .debits
                .iter()
                .map(|d| d.t)
                .collect::<Vec<_>>(),
            [1000.0, 1003.0]
        );
    }

    #[tokio::test]
    async fn large_tail_is_backpressured_and_parsed_in_bounded_chunks() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let path = dir.0.join("transcript.jsonl");
        let row = serde_json::json!({
            "created_at": "1970-01-01T00:16:40Z", "type": "PLANNER_RESPONSE",
            "output_tokens": 10, "padding": "x".repeat(TAIL_CHUNK + 7)
        });
        let input = format!("{row}\n").repeat(24);
        fs::write(&path, &input).unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let reader = tokio::task::spawn_blocking(move || {
            stream_tails(
                BTreeMap::from([(canonical_path_key(&path), path)]),
                TailIndex::default(),
                tx,
            )
        });
        let Some(TailRead::Opened {
            cursor: mut cur,
            codex: false,
            ..
        }) = rx.recv().await
        else {
            panic!()
        };
        let mut total = 0;
        let mut chunks = 0;
        while let Some(TailRead::Chunk(bytes)) = rx.recv().await {
            assert!(bytes.len() <= TAIL_CHUNK);
            if chunks == 0 {
                assert!(!reader.is_finished());
            }
            total += bytes.len();
            chunks += 1;
            let lines = extract_complete_lines(&bytes, &mut cur.lines);
            parse_agy_lines(&lines, &mut cur, 1000.0, 1000.0, &mut st, None);
        }
        reader.await.unwrap();
        assert!(chunks > 24);
        assert_eq!(total, input.len());
        assert_eq!(st.debits.len(), 24);
        assert!(cur.lines.pending.is_empty());
    }

    #[test]
    fn startup_uses_preboot_models_without_rebilling_history() {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let path = dir.0.join("session.jsonl");
        let boot = 1000.0;
        for (kind, model, pool) in [
            ("session_meta", "gpt-5", PoolCode::Codex),
            ("turn_context", "gpt-5", PoolCode::Codex),
            (
                "PLANNER_RESPONSE",
                "claude-opus-5-5-medium",
                PoolCode::Claude,
            ),
        ] {
            let codex = pool == PoolCode::Codex;
            let before = "1970-01-01T00:16:39Z";
            let after = "1970-01-01T00:16:41Z";
            let declaration = if codex {
                serde_json::json!({"timestamp":before,"type":kind,"payload":{"model":model}})
            } else {
                serde_json::json!({"created_at":before,"type":kind,"model":model,"output_tokens":15})
            };
            let debit = |ts| {
                if codex {
                    serde_json::json!({"timestamp":ts,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"output_tokens":42}}}})
                } else {
                    serde_json::json!({"created_at":ts,"type":"PLANNER_RESPONSE","output_tokens":42})
                }
            };
            fs::write(&path, format!("{declaration}\n{}\n", debit(before))).unwrap();
            let mut file = File::open(&path).unwrap();
            let mut cur = TailCursor::default();
            assert_eq!(cur.position(&mut file, Some(boot), codex).unwrap(), 0);
            assert_eq!(cur.model, model);
            assert_eq!(cur.flight_started_at, 0.);
            writeln!(
                File::options().append(true).open(&path).unwrap(),
                "{}\n{}",
                debit(before),
                debit(after)
            )
            .unwrap();
            cur.position(&mut file, None, codex).unwrap();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            let lines = extract_complete_lines(&bytes, &mut cur.lines);
            let count = st.debits.len();
            if codex {
                parse_codex_lines(&lines, &mut cur, 1001., boot, &mut st);
            } else {
                parse_agy_lines(&lines, &mut cur, 1001., boot, &mut st, None);
            }
            assert_eq!(st.debits.len(), count + 1);
            let d = st.debits.back().unwrap();
            assert_eq!(
                (d.pool, d.model.as_str(), d.equiv_out_tokens),
                (pool, model, 42)
            );
        }
    }

    #[test]
    fn sniff_only_uses_eligible_model_declarations() {
        let dir = crate::regression::TestDir::new();
        let path = dir.0.join("log.jsonl");
        for (codex, kind, stamp) in [
            (true, "turn_context", "timestamp"),
            (true, "session_meta", "timestamp"),
            (false, "PLANNER_RESPONSE", "created_at"),
            (false, "USER_INPUT", "created_at"),
        ] {
            let valid = "1970-01-01T00:16:40Z";
            let mut bad = String::new();
            for ts in [None, Some("invalid"), Some("1970-01-01T00:16:42.001Z")] {
                let mut row = serde_json::json!({"type":kind,"model":"claude"});
                if let Some(ts) = ts {
                    row[stamp] = ts.into();
                }
                bad.push_str(&format!("{row}\n"));
            }
            let wrong =
                serde_json::json!({(stamp):valid,"type":"unrelated","payload":{"model":"claude"}});
            bad.push_str(&format!("{wrong}\n"));
            let sniff = |text: &str| {
                fs::write(&path, text).unwrap();
                sniff_model_from_file(
                    &mut File::open(&path).unwrap(),
                    text.len() as u64,
                    codex,
                    1000.0,
                )
            };
            assert_eq!(sniff(&bad), None);
            let good = if codex {
                serde_json::json!({(stamp):valid,"type":kind,"payload":{"model":"current"}})
            } else {
                serde_json::json!({(stamp):valid,"type":kind,"model":"current"})
            };
            assert_eq!(
                sniff(&format!("{good}\n{bad}")),
                Some(("current".into(), 1000.))
            );
            let mut tail = format!("{good}\n{bad}");
            tail.push_str(&" ".repeat(65536 - tail.len()));
            let log = format!("{}\n{tail}", " ".repeat(40000));
            assert_eq!(sniff(&log), Some(("current".into(), 1000.)));
            let older =
                serde_json::json!({(stamp):"1970-01-01T00:16:39Z","type":kind,"model":"old"});
            let tied = serde_json::json!({(stamp):valid,"type":kind,"model":"last"});
            for padding in ["".to_string(), " ".repeat(100_000)] {
                assert_eq!(
                    sniff(&format!("{good}\n{padding}\n{older}\n")),
                    Some(("current".into(), 1000.))
                );
                assert_eq!(
                    sniff(&format!("{good}\n{padding}\n{tied}\n")),
                    Some(("last".into(), 1000.))
                );
            }
        }
    }

    #[test]
    fn watcher_overflow_error_and_rescan_request_a_sweep() {
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(PathBuf::new()).unwrap();
        let loss = Rescan::default();
        for result in [
            Ok(Event::default().add_path("new".into())),
            Err(notify::Error::generic("lost")),
            Ok(Event::default().set_flag(notify::event::Flag::Rescan)),
        ] {
            loss.dispatch(&tx, result);
            assert!(loss.rescan_needed.swap(false, Ordering::AcqRel));
        }
    }

    #[cfg(windows)]
    #[test]
    fn native_codex_outranks_earlier_path_wrappers() {
        let dir = crate::regression::TestDir::new();
        let npm = dir.0.join("npm");
        let mut dirs = vec![dir.0.clone()];
        add_npm_codex_dirs(&mut dirs, &npm);
        let wrapper = dir.0.join("codex.cmd");
        fs::write(&wrapper, "").unwrap();
        assert_eq!(codex_in_dirs(&dirs).as_ref(), Some(&wrapper));
        for (pkg, bin) in [
            ("codex", "codex"),
            ("codex-win32-x64", "codex"),
            ("codex/node_modules/@openai/codex-win32-x64", "bin"),
        ] {
            let native = npm
                .join("node_modules/@openai")
                .join(pkg)
                .join("vendor/x86_64-pc-windows-msvc")
                .join(bin)
                .join("codex.exe");
            fs::create_dir_all(native.parent().unwrap()).unwrap();
            fs::write(&native, "").unwrap();
            assert_eq!(codex_in_dirs(&dirs).as_ref(), Some(&native));
            fs::remove_file(native).unwrap();
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn closing_codex_job_terminates_descendants_holding_stdio() {
        let dir = crate::regression::TestDir::new();
        let wrapper = dir.0.join("codex.cmd");
        // The nested shell holds stdout and waits for stdin even if its parent dies.
        fs::write(
            &wrapper,
            "@echo off\r\ncmd /d /c \"echo ready& set /p line=\"\r\n",
        )
        .unwrap();
        let mut cmd = tokio::process::Command::new(wrapper);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let (mut child, job) = spawn_in_job(&mut cmd).unwrap();
        let _stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready"));
            child.kill().await.unwrap();
            // Killing only the wrapper leaves the descendant's pipe open.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), lines.next_line())
                    .await
                    .is_err()
            );
            drop(job);
            assert_eq!(lines.next_line().await.unwrap(), None);
        })
        .await
        .unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_wrapper_gets_eof_and_can_exit_after_reply() {
        let dir = crate::regression::TestDir::new();
        let wrapper = dir.0.join("codex.cmd");
        fs::write(
            &wrapper,
            concat!(
                "@echo off\r\n",
                "echo {\"id\":1}\r\n",
                "echo {\"id\":2,\"result\":{}}\r\n",
                "more >nul\r\n",
                "echo done>\"%~dp0done\"\r\n",
            ),
        )
        .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), read_codex_limits(&wrapper))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply["id"], 2);
        assert!(dir.0.join("done").is_file());
    }

    #[tokio::test]
    async fn invalidated_codex_poll_cannot_block_an_official_probe() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let base = now_unix().floor() - 1070.;
        for (ts, reset) in [(1040., 10_000), (1500000., 2_000_000), (1030., 20_000)] {
            let mut a = crate::regression::reading(PoolCode::Codex, base + ts, 100.);
            a.reset_ts_sec = base as i64 + reset;
            assert!(st.record_anchor(a, false, true));
        }
        assert_eq!(
            st.latest_non_future_anchor_ts(PoolCode::Codex, base + 1070.),
            base + 1030.
        );
        let state = RwLock::new(st);
        let reply = serde_json::json!({"result":{"rateLimits":{"primary":{"usedPercent":1}}}});
        apply_codex_official_result(&state, 1, base + 1035., &reply).await;
        let st = state.read().await;
        assert_eq!(st.probe_metrics.official_probes_run, 1);
        assert_eq!(st.build_live_json(now_unix())["codex"]["rem_pct"], 99.);
    }

    #[tokio::test]
    async fn future_codex_anchor_does_not_block_a_current_official_probe() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let now = now_unix();
        for (ts, remaining) in [(now - 10., 0.), (now + 990., 100.)] {
            let anchor = crate::regression::reading(PoolCode::Codex, ts, remaining);
            assert!(st.record_anchor(anchor, false, true));
        }
        let state = RwLock::new(st);
        let reply = serde_json::json!({"result":{"rateLimits":{
            "primary":{"usedPercent":100}, "credits":{"balance":0.10}
        }}});
        apply_codex_official_result(&state, 1, now, &reply).await;
        apply_codex_official_result(&state, 1, now - 1., &reply).await;
        let st = state.read().await;
        assert_eq!(st.probe_metrics.official_probes_run, 1);
        assert_eq!(st.persisted_anchors.len(), 3);
        assert_eq!(st.build_live_json(now_unix())["codex"]["credits"], 0.10);
    }

    #[tokio::test]
    async fn future_agy_peer_does_not_suppress_a_current_official_reply() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let now = now_unix();
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            let mut future = crate::regression::reading(pool, now + 900., 20.);
            future.origin_node = "peer".into();
            assert!(st.record_anchor(future, false, true));
        }
        let state = RwLock::new(st);
        let reply = serde_json::json!({"command":{"data":{"groups":[{"buckets":[
            {"id":"gemini-weekly","remaining_fraction":0.75},
            {"id":"3p-weekly","remaining_fraction":0.5}
        ]}]}}});
        apply_official_result(&state, 1, now, &reply).await;
        let live = state.read().await.build_live_json(now_unix());
        assert_eq!(live["gemini"]["rem_pct"], 75.);
        assert_eq!(live["claude_agy"]["rem_pct"], 50.);
    }

    #[tokio::test]
    async fn delayed_official_replies_skip_only_pools_with_newer_anchors() {
        use serde_json::json;
        let dir = crate::regression::TestDir::new();
        let state = RwLock::new(dir.boot());
        let codex = |used| json!({"result":{"rateLimits":{"primary":{"usedPercent":used}}}});
        let agy = |gem, claude: Option<f64>| {
            json!({"command":{"data":{"groups":[{"buckets":[
                {"id":"gemini-weekly","remaining_fraction":gem},
                {"id":"3p-weekly","remaining_fraction":claude}
            ]}]}}})
        };
        let early = now_unix() - 1.0;
        apply_codex_official_result(&state, 1, now_unix(), &codex(20)).await;
        apply_official_result(&state, 1, now_unix(), &agy(0.75, None)).await;
        apply_codex_official_result(&state, 1, early, &codex(90)).await;
        apply_official_result(&state, 1, early, &agy(0.1, Some(0.5))).await;

        let st = state.read().await;
        assert_eq!(st.persisted_anchors.len(), 3);
        assert_eq!(st.pools[PoolCode::Codex as usize].rem_pct, Some(80.0));
        assert_eq!(st.pools[PoolCode::Gemini as usize].rem_pct, Some(75.0));
        assert_eq!(st.pools[PoolCode::Claude as usize].rem_pct, Some(50.0));
        let started_at = st.pools[PoolCode::Codex as usize].last_anchor_ts;
        drop(st);

        apply_codex_official_result(&state, 1, started_at, &codex(35)).await;
        apply_official_result(&state, 1, now_unix(), &agy(0.5, Some(0.25))).await;
        let st = state.read().await;
        assert_eq!(st.pools[PoolCode::Codex as usize].rem_pct, Some(65.0));
        assert_eq!(st.pools[PoolCode::Gemini as usize].rem_pct, Some(50.0));
        assert_eq!(st.pools[PoolCode::Claude as usize].rem_pct, Some(25.0));
        assert_eq!(st.probe_metrics.official_probes_run, 5);
    }

    #[tokio::test]
    async fn only_usable_weekly_replies_count_and_named_limits_can_supply_them() {
        use serde_json::json;
        for default in [
            json!({}),
            json!({"primary":{"usedPercent":10,"windowDurationMins":300}}),
        ] {
            let dir = crate::regression::TestDir::new();
            let state = RwLock::new(dir.boot());
            let mut reply = json!({"result":{"rateLimits":default}});
            apply_codex_official_result(&state, 1, now_unix(), &reply).await;
            let empty = json!({"command":{"data":{"groups":[]}}});
            apply_official_result(&state, 1, now_unix(), &empty).await;
            assert_eq!(state.read().await.probe_metrics.official_probes_run, 0);

            reply["result"]["rateLimitsByLimitId"] = json!({"codex":{
                "secondary":{"usedPercent":35,"windowDurationMins":10080}
            }});
            apply_codex_official_result(&state, 1, now_unix(), &reply).await;
            let st = state.read().await;
            assert_eq!(st.pools[PoolCode::Codex as usize].rem_pct, Some(65.0));
            assert_eq!(st.probe_metrics.official_probes_run, 1);
        }
    }

    #[test]
    fn invalid_optional_credits_do_not_poison_a_weekly_rollover() {
        use serde_json::json;
        for balance in [json!(-1.), json!("-0.001"), json!("NaN"), json!("inf")] {
            let limits = json!({"primary":{"usedPercent":1, "windowDurationMins":10080,"resetsAt":604900}, "credits":{"balance":balance}});
            let anchor = codex_anchor(&limits, 1110., "local").unwrap();
            assert_eq!(anchor.credits, None);
            let dir = crate::regression::TestDir::new();
            let mut st = dir.boot();
            assert!(st.record_anchor(anchor, true, true));
            assert_eq!(st.pools[0].rem_pct, Some(99.));
            assert_eq!(st.reconnect_anchors(1110.).len(), 1);
        }
    }

    #[tokio::test]
    async fn codex_app_server_reads_weekly_limits_and_optional_short_window() {
        use serde_json::json;
        for fallback in [false, true] {
            let dir = crate::regression::TestDir::new();
            let state = RwLock::new(dir.boot());
            let mut limits = json!({
                "primary": {"usedPercent": 32.25, "windowDurationMins": 10080, "resetsAt": 1798322341},
                "credits": {"balance": "2.5"}
            });
            let result = if fallback {
                limits["credits"]["balance"] = json!(2.5);
                json!({"rateLimitsByLimitId":{"codex":limits}})
            } else {
                limits["secondary"] = json!({"usedPercent":17.5, "windowDurationMins":300});
                json!({"rateLimits":limits})
            };
            let response = json!({"id":2,"result":result});
            let stream = format!(
                "{{\"id\":1,\"result\":{{}}}}\n{{\"method\":\"remoteControl/status/changed\"}}\n{response}\n"
            );
            let reply = codex_limits_reply(stream.as_bytes()).await.unwrap();
            apply_codex_official_result(&state, 1, now_unix(), &reply).await;
            let st = state.read().await;
            assert_eq!(st.probe_metrics.official_probes_run, 1);
            assert_eq!(st.persisted_anchors.len(), 1);
            let g = &st.pools[PoolCode::Codex as usize];
            assert_eq!(g.rem_pct, Some(67.75));
            assert_eq!(g.server_rem_int, Some(68.0));
            assert_eq!(g.window_5h_pct, (!fallback).then_some(82.5));
            assert_eq!(g.credits, Some(2.5));
            assert_eq!(g.reset_ts_sec, 1798322341);
            assert!(g.reset_time.is_some());
        }
    }

    #[tokio::test]
    async fn stale_codex_reply_cannot_update_a_new_probe_generation() {
        let dir = crate::regression::TestDir::new();
        let state = RwLock::new(dir.boot());
        let reply = serde_json::json!({"id":2,"result":{"rateLimits":{
            "primary":{"usedPercent":20,"windowDurationMins":10080}
        }}});
        let mut st = state.write().await;
        let pending = apply_codex_official_result(&state, st.probe_generation, now_unix(), &reply);
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        st.probe_generation += 1;
        drop(st);
        pending.await;
        let st = state.read().await;
        assert!(st.persisted_anchors.is_empty());
        assert_eq!(st.probe_metrics.official_probes_run, 0);
    }

    #[test]
    fn idle_probe_intervals_are_stable_staggered_and_below_legacy_leases() {
        let mut intervals = HashSet::new();
        for n in 0..64 {
            let id = format!("node-{n}");
            let iv = idle_probe_interval_sec(&id);
            assert_eq!(iv, idle_probe_interval_sec(&id));
            assert!((108.0..=118.0).contains(&iv) && iv < 120.0);
            intervals.insert(iv as u64);
        }
        assert!(intervals.len() > 1);
    }

    #[test]
    fn only_nodes_with_peers_stagger_the_first_probe() {
        let now = Instant::now();
        let first = now + Duration::from_millis(600);
        for n in 0..16 {
            let id = format!("node-{n}");
            let solo = ProbeSchedule::new(&id, false, now);
            assert_eq!((solo.next_agy, solo.next_codex), (first, first));
            let mesh = ProbeSchedule::new(&id, true, now);
            let staggered = first + Duration::from_secs_f64(mesh.idle_iv - MIN_IDLE_PROBE_SEC);
            assert_eq!((mesh.next_agy, mesh.next_codex), (staggered, staggered));
        }
    }

    #[test]
    fn agy_activity_only_accelerates_agy() {
        let dir = crate::regression::TestDir::new();
        let st = dir.boot();
        let mut schedule = ProbeSchedule::new("node", true, Instant::now());
        let idle = schedule.idle_iv;
        let start = schedule.next_agy;
        let early = start - Duration::from_millis(100);
        assert_eq!(
            schedule.take_due(&st, early, 999.9, false, false),
            (false, false)
        );
        let at = |dt| start + Duration::from_secs_f64(dt);
        let mut due = |dt, active| schedule.take_due(&st, at(dt), 1000.0 + dt, active, false);
        assert_eq!(due(0.0, false), (true, true));
        assert_eq!(due(25.0, false), (false, false));
        for dt in [25.0, 50.0, 75.0, 100.0] {
            assert_eq!(due(dt, true), (true, false));
        }
        assert_eq!(due(idle, true), (false, true));
        assert_eq!(due(125.0, false), (false, false));
        assert_eq!(due(100.0 + idle, false), (true, false));
    }

    #[test]
    fn codex_fallback_resumes_at_local_anchor_expiry() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let start = Instant::now();
        let mut schedule = ProbeSchedule::new("node", false, start);
        let idle = schedule.idle_iv;
        schedule.take_due(&st, start + Duration::from_secs(20), 1020.0, false, false);
        let anchor = 1021.0;
        let gauge = &mut st.pools[PoolCode::Codex as usize];
        gauge.last_anchor_origin = st.config.node_id.clone();
        gauge.last_anchor_ts = anchor;
        let at = |now| start + Duration::from_secs_f64(now - 1000.0);
        let mut due = |now, forced| schedule.take_due(&st, at(now), now, false, forced);
        assert_eq!(due(1020.0 + idle, false), (true, false));
        assert_eq!(due(anchor + idle, false), (false, true));
        assert_eq!(due(anchor + idle + 1.0, true), (true, true));
    }

    #[test]
    fn wall_clock_rollback_cannot_stall_probes() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut schedule = ProbeSchedule::new("node", false, Instant::now());
        let first = schedule.next_codex;
        assert_eq!(
            schedule.take_due(&st, first, 1000.0, false, false),
            (true, true)
        );
        let gauge = &mut st.pools[PoolCode::Codex as usize];
        gauge.last_anchor_origin = st.config.node_id.clone();
        gauge.last_anchor_ts = 1000.0 + MAX_FUTURE_SKEW_SEC;
        let idle = schedule.idle_iv;
        assert_eq!(local_codex_remaining(&st, 1000.0, idle), Some(idle));
        assert_eq!(local_codex_remaining(&st, 999.9, idle), None);
        let next = first + Duration::from_secs_f64(idle);
        assert_eq!(
            schedule.take_due(&st, next, 900.0, false, false),
            (true, true)
        );
    }

    #[test]
    fn peer_lease_checks_resume_at_the_first_expiry_per_command() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut schedule = ProbeSchedule::new("node", true, Instant::now());
        let first = schedule.next_agy;
        for (pool, remaining) in [
            (PoolCode::Gemini, 30.0),
            (PoolCode::Claude, 5.0),
            (PoolCode::Codex, 10.0),
        ] {
            let gauge = &mut st.pools[pool as usize];
            gauge.last_anchor_origin = "peer".into();
            gauge.last_anchor_ts = 1000.0 - st.config.anchor_lease_sec + remaining;
        }
        let at = |dt| first + Duration::from_secs_f64(dt);
        let mut due = |dt, active| schedule.take_due(&st, at(dt), 1000.0 + dt, active, false);
        assert_eq!(due(0.0, false), (true, true));
        assert_eq!(due(5.0, true), (false, false));
        assert_eq!(due(5.5, true), (true, false));
        assert_eq!(due(10.0, false), (false, false));
        assert_eq!(due(10.5, false), (false, true));

        let next = schedule.next_codex;
        st.config.anchor_lease_sec = 900.0;
        schedule.take_due(&st, next, 1010.5 + schedule.idle_iv, false, false);
        assert_eq!(
            schedule.next_codex,
            next + Duration::from_secs_f64(schedule.idle_iv + 0.5)
        );
    }

    #[tokio::test]
    async fn future_local_and_peer_anchors_do_not_suppress_codex_fallback() {
        let dir = crate::regression::TestDir::new();
        let state = RwLock::new(dir.boot());
        let present = Some(std::env::current_exe().unwrap());
        for origin in ["local", "peer"] {
            {
                let mut st = state.write().await;
                let gauge = &mut st.pools[PoolCode::Codex as usize];
                gauge.last_anchor_origin = origin.into();
                gauge.last_anchor_ts = now_unix() + 3600.0;
            }
            assert!(
                official_probe_binary(&state, present.clone(), CODEX_POOLS, false, 1)
                    .await
                    .is_some()
            );
        }
    }

    #[tokio::test]
    async fn local_rollout_suppresses_only_fresh_unforced_codex_probes() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let now = now_unix();
        let line = serde_json::json!({
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "type": "event_msg",
            "payload": {"type": "token_count", "rate_limits": {"secondary": {"used_percent": 20}}}
        });
        parse_codex_lines(
            &[line.to_string()],
            &mut TailCursor::default(),
            now,
            now - 1.0,
            &mut st,
        );
        let idle = idle_probe_interval_sec(&st.config.node_id);
        let state = RwLock::new(st);
        let present = Some(std::env::current_exe().unwrap());
        let codex = [PoolCode::Codex];
        assert!(
            official_probe_binary(&state, present.clone(), &codex, false, 1)
                .await
                .is_none()
        );
        assert!(
            official_probe_binary(&state, present.clone(), &codex, true, 1)
                .await
                .is_some()
        );
        state.write().await.pools[PoolCode::Codex as usize].last_anchor_ts = now - idle;
        assert!(official_probe_binary(&state, present, &codex, false, 1)
            .await
            .is_some());
        let st = state.read().await;
        assert_eq!(st.probe_metrics.official_probes_skipped_by_lease, 0);
        assert_eq!(st.codec_stats.anchor_leases_saved, 0);
    }

    #[tokio::test]
    async fn leases_cover_commands_independently_unless_forced() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let agy = [PoolCode::Gemini, PoolCode::Claude];
        let codex = [PoolCode::Codex];
        for pool in [PoolCode::Gemini, PoolCode::Codex] {
            let gauge = &mut st.pools[pool as usize];
            gauge.last_anchor_ts = now_unix();
            gauge.last_anchor_origin = "peer".into();
        }
        let state = RwLock::new(st);
        let present = Some(std::env::current_exe().unwrap());
        assert!(official_probe_binary(&state, None, &codex, false, 1)
            .await
            .is_none());
        assert!(
            official_probe_binary(&state, present.clone(), &agy, false, 1)
                .await
                .is_some()
        );
        assert!(
            official_probe_binary(&state, present.clone(), &codex, false, 1)
                .await
                .is_none()
        );
        assert!(official_probe_binary(&state, present, &codex, true, 1)
            .await
            .is_some());
        let st = state.read().await;
        assert_eq!(st.probe_metrics.official_probes_skipped_by_lease, 1);
        assert_eq!(st.codec_stats.anchor_leases_saved, 1);
    }

    #[tokio::test]
    async fn obsolete_official_result_is_discarded_after_reactivation() {
        let dir = crate::regression::TestDir::new();
        let state = RwLock::new(dir.boot());
        let output = serde_json::json!({"command":{"data":{"groups":[{"buckets":[{"id":"gemini-weekly","remaining_fraction":0.5}]}]}}});
        let mut st = state.write().await;
        let pending = apply_official_result(&state, st.probe_generation, now_unix(), &output);
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        st.config.roles.clear();
        st.probe_generation += 1;
        st.config.roles.push(NodeRole::Probe);
        st.probe_generation += 1;
        drop(st);
        pending.await;
        assert!(state.read().await.persisted_anchors.is_empty());
        apply_official_result(&state, 3, now_unix(), &output).await;
        assert_eq!(state.read().await.persisted_anchors.len(), 1);
    }

    #[test]
    fn future_timestamp_does_not_poison_next_activity() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for codex in [true, false] {
            let mut cur = TailCursor::default();
            let batch = ["2099-01-01T00:00:00Z", "1970-01-01T00:16:40Z"].map(|ts| {
                serde_json::json!({"timestamp":ts,"created_at":ts,"type":"USER_INPUT"}).to_string()
            });
            if codex {
                parse_codex_lines(&batch, &mut cur, 1000.0, 1000.0, &mut st);
            } else {
                parse_agy_lines(&batch, &mut cur, 1000.0, 1000.0, &mut st, None);
            }
            assert_eq!(cur.last_ev_ts, 1000.0);
            assert_eq!(cur.active_start(1000.0, OPEN_TURN_SEC), Some(1000.0));
        }
    }

    #[test]
    fn agy_wal_extends_open_turns_for_at_most_fifteen_minutes() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor::default();
        let input = r#"{"created_at":"1970-01-01T00:16:40Z","type":"USER_INPUT"}"#;
        parse_agy_lines(&[input.into()], &mut cur, 1000.0, 1000.0, &mut st, None);
        let active = Some((1000.0, true));
        for now in (1030..=1900).step_by(30) {
            assert_eq!(cur.agy_flight(now as f64, true), active);
        }
        assert_eq!(cur.agy_flight(1900.1, true), None);
        assert_eq!(cur.last_ev_ts, 1000.0);

        let mut cur = TailCursor::default();
        parse_agy_lines(&[input.into()], &mut cur, 1000.0, 1000.0, &mut st, None);
        assert_eq!(cur.agy_flight(1030.0, true), active);
        assert_eq!(cur.agy_flight(1060.0, true), active);
        assert_eq!(cur.agy_flight(1240.0, false), active);
        assert_eq!(cur.agy_flight(1240.1, false), None);
        assert_eq!(cur.agy_flight(1241.0, true), None);
    }

    #[test]
    fn wal_only_extends_still_live_inference_and_tool_steps() {
        for kind in [
            "USER_INPUT",
            "GENERIC",
            "SYSTEM_MESSAGE",
            "PLANNER_RESPONSE",
        ] {
            let tools = kind == "PLANNER_RESPONSE";
            let turn = || TailCursor {
                last_ev_type: kind.into(),
                last_has_tools: tools,
                flight_started_at: 1000.,
                last_ev_ts: 1000.,
                ..Default::default()
            };
            let mut cur = turn();
            for t in (1180..=1900).step_by(180) {
                assert_eq!(cur.agy_flight(t as f64, true), Some((1000., !tools)));
            }
            assert_eq!(cur.agy_flight(1900.1, true), None);
            for t in [1180.1, 1500.] {
                let mut expired = turn();
                assert_eq!(expired.agy_flight(t, true), None);
                assert_eq!(expired.wal_activity_ts, 0.);
            }
        }
    }

    #[test]
    fn explicit_turn_starts_clear_wal_and_restart_the_clock() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor::default();
        let input = |t| {
            serde_json::json!({
                "created_at": chrono::DateTime::from_timestamp(t,0).unwrap().to_rfc3339(),
                "type": "USER_INPUT"
            })
            .to_string()
        };
        parse_agy_lines(&[input(1000)], &mut cur, 1000., 1000., &mut st, None);
        cur.agy_flight(1001., true);
        parse_agy_lines(&[input(1002)], &mut cur, 1002., 1000., &mut st, None);
        assert_eq!((cur.flight_started_at, cur.wal_activity_ts), (1002., 0.));
        parse_agy_lines(&[input(1005)], &mut cur, 1005., 1000., &mut st, None);
        assert_eq!((cur.flight_started_at, cur.wal_activity_ts), (1005., 0.));
        cur.last_ev_type = "GENERIC".into();
        cur.agy_flight(1006., true);
        parse_agy_lines(&[input(1007)], &mut cur, 1007., 1000., &mut st, None);
        assert_eq!((cur.flight_started_at, cur.wal_activity_ts), (1007., 0.));

        let mut codex = TailCursor {
            flight_started_at: 1000.,
            last_ev_ts: 1005.,
            wal_activity_ts: 1006.,
            ..Default::default()
        };
        let start = r#"{"timestamp":"1970-01-01T00:16:47Z","type":"event_msg","payload":{"type":"task_started"}}"#;
        parse_codex_lines(&[start.into()], &mut codex, 1007., 1000., &mut st);
        assert_eq!(
            (codex.flight_started_at, codex.wal_activity_ts),
            (1007., 0.)
        );
    }

    #[test]
    fn long_codex_turn_keeps_start_until_completion_or_abort() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for end in ["task_complete", "turn_aborted"] {
            let mut cur = TailCursor::default();
            for (ts, kind) in [(1000, "task_started"), (1180, "progress"), (1181, end)] {
                let stamp = chrono::DateTime::from_timestamp(ts, 0)
                    .unwrap()
                    .to_rfc3339();
                let row = serde_json::json!({"timestamp":stamp,"type":"event_msg","payload":{"type":kind}});
                parse_codex_lines(&[row.to_string()], &mut cur, ts as f64, 1000., &mut st);
                assert_eq!(
                    cur.active_start(ts as f64, OPEN_TURN_SEC),
                    (kind != end).then_some(1000.)
                );
            }
        }
    }

    #[test]
    fn agy_expired_wal_cannot_revive_after_clock_rollback() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let input = r#"{"created_at":"1970-01-01T00:16:40Z","type":"USER_INPUT"}"#;
        // A rollback can put the last WAL or even the transcript back within the open-turn timeout.
        for wal in [1030.0, 1000.0] {
            let mut cur = TailCursor::default();
            parse_agy_lines(&[input.into()], &mut cur, 1000.0, 1000.0, &mut st, None);
            assert_eq!(cur.agy_flight(wal, true), Some((1000.0, true)));
            assert_eq!(cur.agy_flight(wal + 180.1, false), None);
            assert_eq!(cur.wal_activity_ts, 0.0);
            assert_eq!(cur.agy_flight(wal + 179.9, true), None);
        }
    }

    #[test]
    fn agy_transcript_during_wal_activity_preserves_original_cap() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor::default();
        let input = r#"{"created_at":"1970-01-01T00:16:40Z","type":"USER_INPUT"}"#;
        parse_agy_lines(&[input.into()], &mut cur, 1000.0, 1000.0, &mut st, None);
        let active = Some((1000.0, true));
        assert_eq!(cur.agy_flight(1030.0, true), active);
        let event = r#"{"created_at":"1970-01-01T00:17:20Z","type":"GENERIC"}"#;
        parse_agy_lines(&[event.into()], &mut cur, 1040.0, 1000.0, &mut st, None);
        assert_eq!(cur.flight_started_at, 1000.0);
        for now in (1060..=1900).step_by(30) {
            assert_eq!(cur.agy_flight(now as f64, true), active);
        }
        assert_eq!(cur.agy_flight(1900.1, true), None);
    }

    #[test]
    fn agy_finished_response_ignores_trailing_wal_flushes() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor::default();
        let input = r#"{"created_at":"1970-01-01T00:16:40Z","type":"USER_INPUT"}"#;
        parse_agy_lines(&[input.into()], &mut cur, 1000.0, 1000.0, &mut st, None);
        assert_eq!(cur.agy_flight(1030.0, true), Some((1000.0, true)));
        // The response was timestamped before the last WAL notification.
        let response = r#"{"created_at":"1970-01-01T00:17:09Z","type":"PLANNER_RESPONSE"}"#;
        parse_agy_lines(&[response.into()], &mut cur, 1031.0, 1000.0, &mut st, None);
        assert_eq!(cur.agy_flight(1032.0, true), Some((1000.0, false)));
        assert_eq!(cur.wal_activity_ts, 0.0);
        assert_eq!(cur.agy_flight(1032.1, true), None);
    }

    #[test]
    fn claude_cold_input_uses_quarter_price_and_preserves_gemini_weight() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for (model, pool, expected) in [
            ("claude-opus-5-5", PoolCode::Claude, 3940),
            ("gemini-pro", PoolCode::Gemini, 2611),
        ] {
            let response = serde_json::json!({
                "created_at":"1970-01-01T00:16:40Z", "type":"PLANNER_RESPONSE",
                "model":model, "input_tokens":14764, "cache_read_tokens":10654, "output_tokens":36
            });
            st.fitter.get_or_create(model, pool).kappa_ubp_per_ktok = 4000;
            parse_agy_lines(
                &[response.to_string()],
                &mut TailCursor::default(),
                1002.,
                1000.,
                &mut st,
                None,
            );
            let debit = st.debits.back().unwrap();
            assert_eq!(debit.equiv_out_tokens, expected);
            if pool == PoolCode::Claude {
                assert!((debit.delta_bp / 100. - 0.1576).abs() < 1e-6);
                assert!((debit.delta_bp / 100. - 0.153).abs() < 0.005);
            }
        }
    }

    #[test]
    fn agy_long_response_checks_out_at_flush_but_keeps_the_step_start() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor::default();
        let response = serde_json::json!({
            "created_at": "1970-01-01T00:16:40Z",
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "output_tokens": 12000
        });
        parse_agy_lines(
            &[response.to_string()],
            &mut cur,
            1480.0,
            1000.0,
            &mut st,
            None,
        );
        assert_eq!((cur.last_ev_ts, cur.prev_step_ts), (1000.0, 1000.0));
        assert_eq!(st.debits.len(), 1);
        assert_eq!((st.debits[0].t, st.debits[0].elapsed_sec), (1480.0, 120.0));
    }

    #[test]
    fn agy_turn_expiry_is_independent_of_batch_boundaries() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for (tools, limit_ms) in [(false, 3000), (true, 180_000)] {
            for offset in [-1000, -1, 0, 1, 1000] {
                let now = 1001.0 + limit_ms as f64 / 1000.0;
                let event_ms = 1_000_000 + limit_ms + offset;
                let batch = [
                    serde_json::json!({
                        "created_at":"1970-01-01T00:16:40Z",
                        "type":"PLANNER_RESPONSE",
                        "tool_calls": if tools {vec![1]} else {vec![]}
                    }).to_string(),
                    serde_json::json!({
                        "created_at":chrono::DateTime::from_timestamp_millis(event_ms).unwrap().to_rfc3339(),
                        "type":"GENERIC"
                    }).to_string()
                ];
                for size in [1, 2] {
                    let mut cur = TailCursor::default();
                    for lines in batch.chunks(size) {
                        parse_agy_lines(lines, &mut cur, now, 1000.0, &mut st, None);
                        if cur.last_ev_type == "PLANNER_RESPONSE" {
                            assert_eq!(cur.active_start(now, cur.agy_limit()), None);
                        }
                    }
                    let expected = if offset > 0 {
                        event_ms as f64 / 1000.0
                    } else {
                        1000.0
                    };
                    assert_eq!(cur.active_start(now, cur.agy_limit()), Some(expected));
                }
            }
        }
    }

    #[test]
    fn continuous_activity_keeps_original_start_until_idle() {
        let mut cursor = TailCursor::default();
        for time in 1000..2000 {
            assert_eq!(cursor.flight_start(time as f64), 1000.0);
        }
        cursor.reset_flight();
        assert_eq!(cursor.flight_start(2100.0), 2100.0);
    }

    #[test]
    fn oversized_line_drops_once_and_never_parses_its_suffix() {
        let mut buf = JsonLines::default();
        assert!(extract_complete_lines(&vec![b'x'; MAX_LINE + 1], &mut buf).is_empty());
        assert!(buf.pending.is_empty());
        assert_eq!(extract_complete_lines(b"{}\nnext\n", &mut buf), ["next"]);
        assert_eq!(buf.dropped, 1);
        let mut input = vec![b'y'; MAX_LINE + 1];
        input.extend_from_slice(b"\nvalid\n");
        assert_eq!(extract_complete_lines(&input, &mut buf), ["valid"]);
        assert_eq!(buf.dropped, 2);
    }

    #[test]
    fn preexisting_eof_append_strict_timestamp_and_larger_rotation() {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let path = dir.0.join("transcript.jsonl");
        let clock = now_unix();
        let row = |ts: f64| {
            format!(
                "{}\n",
                serde_json::json!({"created_at":chrono::DateTime::from_timestamp(ts as i64,0).unwrap().to_rfc3339(),"type":"PLANNER_RESPONSE","output_tokens":10})
            )
        };
        let old = row(clock - 1.0);
        let fresh = row(clock + 2.0);
        fs::write(&path, &fresh).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let boot = now_unix();
        std::thread::sleep(Duration::from_millis(20));
        let mut cur = TailCursor::default();
        let mut poll = |st: &mut NodeState| {
            let mut f = File::open(&path).unwrap();
            let baseline = cur.identity.is_none().then_some(boot);
            let n = cur.position(&mut f, baseline, false).unwrap();
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).unwrap();
            assert_eq!(n, bytes.len() as u64);
            cur.offset += n;
            let lines = extract_complete_lines(&bytes, &mut cur.lines);
            parse_agy_lines(&lines, &mut cur, boot + 3.0, boot, st, None);
        };
        poll(&mut st);
        assert!(st.debits.is_empty());
        let missing = "{\"type\":\"PLANNER_RESPONSE\",\"output_tokens\":10}\n";
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(format!("{old}{missing}{fresh}").as_bytes())
            .unwrap();
        poll(&mut st);
        assert_eq!(st.debits.len(), 1);
        let replacement = dir.0.join("replacement");
        fs::write(
            &replacement,
            format!("{old}{missing}{old}{old}{fresh}{fresh}"),
        )
        .unwrap();
        fs::rename(replacement, &path).unwrap();
        poll(&mut st);
        poll(&mut st);
        assert_eq!(st.debits.len(), 3);
        fs::write(&path, format!("{fresh}{missing}{old}{old}{old}{old}")).unwrap();
        poll(&mut st);
        assert_eq!(st.debits.len(), 4);
    }

    #[tokio::test]
    async fn r7_11_probe_and_direct_admission_match_wire_rollover_thresholds() {
        use crate::codec::WireDeltaState;
        use crate::regression::{compact, reading, TestDir};
        for (initial, used, canonical, effective) in [
            (0., 95.000052, 4.99995, 4.99995),
            (0., 95.000056, 4.99994, 0.),
            (97., 0.500004, 99.5, 99.5),
            (97., 0.500006, 99.49999, 97.),
        ] {
            let limits = serde_json::json!({
                "primary": {"usedPercent": used, "windowDurationMins": 300},
                "secondary": {"usedPercent": used, "windowDurationMins": 10080}
            });
            let mut a = codex_anchor(&limits, 1060., "local").unwrap();
            assert_eq!(a.rem_pct, canonical);
            assert_eq!(a.window_5h_pct, Some(canonical));
            // The admission boundary must also handle callers bypassing the probe.
            a.rem_pct = 100. - used;
            a.window_5h_pct = Some(a.rem_pct);
            let local = TestDir::new();
            let remote = TestDir::new();
            let mut sender = local.boot();
            let mut peer = remote.boot_as("peer");
            assert!(sender.record_anchor(reading(PoolCode::Codex, 1000., initial), true, true));
            assert!(sender.record_anchor(a, true, true));
            let mut rx = WireDeltaState::default();
            for frame in
                WireDeltaState::default().encode_link(sender.outbound_queue.make_contiguous())
            {
                peer.ingest_remote_envelope(&rx.decode_envelope(&frame).unwrap(), 1060.);
            }
            let check = |s: &NodeState| {
                assert_eq!(s.pools[0].rem_pct, Some(effective));
                let stored = s.persisted_anchors.last().unwrap();
                assert_eq!(stored.rem_pct, canonical);
                assert_eq!(stored.window_5h_pct, Some(canonical));
            };
            check(&sender);
            check(&peer);
            compact(sender).await;
            check(&local.boot());
        }
    }

    #[tokio::test]
    async fn codex_token_count_matches_qwire_balance_after_compaction() {
        use crate::codec::WireDeltaState;
        use crate::regression::{compact, TestDir};
        for ms in [39, 61] {
            let local = TestDir::new();
            let remote = TestDir::new();
            let mut sender = local.boot();
            let mut receiver = remote.boot_as("peer");
            let mut cur = TailCursor {
                model: "gpt-5".into(),
                ..Default::default()
            };
            let line = serde_json::json!({
                "timestamp": format!("1970-01-01T00:16:40.{ms:03}Z"),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "rate_limits": {"secondary": {"used_percent": 20}},
                    "info": {"last_token_usage": {"output_tokens": 100_000}}
                }
            })
            .to_string();
            parse_codex_lines(&[line], &mut cur, 1001.0, 1000.0, &mut sender);
            let frames =
                WireDeltaState::default().encode_link(sender.outbound_queue.make_contiguous());
            let mut rx = WireDeltaState::default();
            for frame in frames {
                let env = rx.decode_envelope(&frame).unwrap();
                receiver.ingest_remote_envelope(&env, 1001.0);
            }
            let balance = |st: &NodeState| st.build_live_json(1001.0)["codex"]["rem_pct"].clone();
            assert_eq!(balance(&sender), 79.905);
            assert_eq!(balance(&sender), balance(&receiver));
            compact(sender).await;
            compact(receiver).await;
            assert_eq!(balance(&local.boot()), 79.905);
            assert_eq!(balance(&remote.boot_as("peer")), 79.905);
        }
    }

    #[test]
    fn codex_weekly_and_short_windows_follow_duration_and_legacy_roles() {
        use serde_json::json;
        let weekly = json!({"used_percent":32.0, "window_minutes":10080, "resets_at":1798322341});
        let short = json!({"used_percent":17.5, "window_minutes":300});
        let legacy = json!({"used_percent":32.0, "resets_at":1798322341});
        for (primary, secondary, expected_short) in [
            (weekly.clone(), Value::Null, None),
            (short.clone(), weekly.clone(), Some(82.5)),
            (Value::Null, legacy.clone(), None),
            (weekly.clone(), short.clone(), Some(82.5)),
            (short, legacy.clone(), Some(82.5)),
            (json!({"used_percent":120}), legacy, None),
            (
                json!({"used_percent":1, "window_minutes":10080}),
                weekly,
                None,
            ),
        ] {
            let dir = crate::regression::TestDir::new();
            let mut st = dir.boot();
            let line = json!({"timestamp":"1970-01-01T00:16:40Z", "type":"event_msg",
            "payload":{"type":"token_count", "rate_limits":{
                "primary":primary, "secondary":secondary, "credits":{"balance":"2.5"}
            }}})
            .to_string();
            parse_codex_lines(&[line], &mut TailCursor::default(), 1001.0, 1000.0, &mut st);
            let g = &st.pools[0];
            assert_eq!(g.rem_pct, Some(68.0));
            assert_eq!(g.server_rem_int, Some(68.0));
            assert_eq!(g.reset_ts_sec, 1798322341);
            assert!(g.reset_time.is_some());
            assert_eq!(g.credits, Some(2.5));
            assert_eq!(g.window_5h_pct, expected_short);
        }
    }

    #[test]
    fn malformed_or_short_codex_buckets_cannot_supply_weekly_quota() {
        use serde_json::json;
        for used in [json!(-50), json!(200), json!("NaN"), Value::Null] {
            assert!(codex_buckets(&json!({"secondary":{"used_percent":used}})).is_none());
        }
        for minutes in [json!(0), json!(-1), json!(1.5), json!("10080"), Value::Null] {
            let invalid = json!({"used_percent":10, "window_minutes":minutes});
            assert!(codex_buckets(&json!({"primary":invalid})).is_none());
            let (main, short) = codex_buckets(&json!({
                "primary":invalid, "secondary":{"used_percent":100}
            }))
            .unwrap();
            assert_eq!((main.remaining, short), (0.0, None));
        }
        let short = json!({"used_percent":10, "window_minutes":720});
        for limits in [
            json!({"primary":short}),
            json!({"secondary":short}),
            json!({"primary":short, "secondary":short}),
        ] {
            assert!(codex_buckets(&limits).is_none());
        }
        let (main, other) = codex_buckets(&json!({
            "primary":{"used_percent":0}, "secondary":short
        }))
        .unwrap();
        assert_eq!((main.remaining, other), (100.0, Some(90.0)));
    }

    #[test]
    fn codex_rejects_preboot_and_undated_token_counts() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor {
            model: "gpt-5".into(),
            ..Default::default()
        };
        for (stamp, count) in [
            ("1970-01-01T00:16:39.999Z", 0),
            ("", 0),
            ("1970-01-01T00:16:40Z", 1),
        ] {
            let line=serde_json::json!({"timestamp":stamp,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"output_tokens":42}}}}).to_string();
            parse_codex_lines(&[line], &mut cur, 1000.0, 1000.0, &mut st);
            assert_eq!(st.debits.len(), count);
        }
    }

    #[test]
    fn new_file_needs_no_creation_time_and_identical_prefix_replacement_rewinds() {
        use std::io::Write;
        let dir = crate::regression::TestDir::new();
        let path = dir.0.join("rollout-test.jsonl");
        let mut cur = TailCursor::default();
        let prefix = vec![b'a'; 300];
        fs::write(&path, &prefix).unwrap();
        let mut old = File::open(&path).unwrap();
        assert_eq!(cur.position(&mut old, None, true).unwrap(), 300);
        cur.offset = 300;
        let new_path = dir.0.join("new");
        let mut new = File::create(&new_path).unwrap();
        new.write_all(&prefix).unwrap();
        new.write_all(b"more").unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTimesExt;
            new.set_times(
                std::fs::FileTimes::new().set_created(old.metadata().unwrap().created().unwrap()),
            )
            .unwrap();
        }
        drop(new);
        fs::rename(new_path, &path).unwrap();
        assert_eq!(
            cur.position(&mut File::open(path).unwrap(), None, true)
                .unwrap(),
            304
        );
        assert_eq!(cur.offset, 0);
    }

    #[test]
    fn undated_and_preboot_context_and_activity_cannot_start_flights() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor {
            model: "current".into(),
            ..Default::default()
        };
        for ts in [Value::Null, Value::String("1970-01-01T00:16:39Z".into())] {
            let context = serde_json::json!({"timestamp":ts,"type":"turn_context","payload":{"model":"historical"}});
            let event = serde_json::json!({"timestamp":ts,"type":"event_msg","payload":{"type":"task_started"}});
            parse_codex_lines(
                &[context.to_string(), event.to_string()],
                &mut cur,
                1002.0,
                1000.0,
                &mut st,
            );
            let activity =
                serde_json::json!({"created_at":ts,"type":"USER_INPUT","model":"historical"});
            parse_agy_lines(
                &[activity.to_string()],
                &mut cur,
                1002.0,
                1000.0,
                &mut st,
                None,
            );
            assert_eq!(cur.model, "current");
            assert_eq!((cur.flight_started_at, cur.last_ev_ts), (0.0, 0.0));
            assert!(cur.last_ev_type.is_empty());
        }
    }

    #[test]
    fn first_batch_keeps_initial_activity_through_small_forward_skew() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for codex in [true, false] {
            let mut cur = TailCursor::default();
            let batch = ["1970-01-01T00:16:40Z", "1970-01-01T00:16:42.100Z"].map(|ts| {
                serde_json::json!({"timestamp":ts,"created_at":ts,"type":"GENERIC"}).to_string()
            });
            if codex {
                parse_codex_lines(&batch, &mut cur, 1002.0, 1000.0, &mut st);
            } else {
                parse_agy_lines(&batch, &mut cur, 1002.0, 1000.0, &mut st, None);
            }
            assert_eq!(cur.last_ev_ts, 1002.1);
            assert_eq!(cur.active_start(1002.0, OPEN_TURN_SEC), Some(1000.0));
            assert_eq!(cur.flight_started_at, 1000.0);
            assert_eq!(cur.active_start(1183.0, OPEN_TURN_SEC), None);
        }
    }

    #[test]
    fn test_partial_jsonl_line_buffering() {
        let mut pending = JsonLines::default();
        // First write is split mid-JSON without newline
        let l1 = extract_complete_lines(br#"{"type":"event_msg","val":1"#, &mut pending);
        assert!(l1.is_empty());
        // Second write completes the first line and starts a second partial line
        let l2 = extract_complete_lines(b"}\n{\"type\":\"second\"", &mut pending);
        assert_eq!(l2, vec![r#"{"type":"event_msg","val":1}"#]);
        // Third write finishes the second line
        let l3 = extract_complete_lines(b",\"ok\":true}\n", &mut pending);
        assert_eq!(l3, vec![r#"{"type":"second","ok":true}"#]);
        assert!(pending.pending.is_empty());
    }
}
