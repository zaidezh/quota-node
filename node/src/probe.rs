//! OS file notifications with periodic root discovery and active-flight expiry.
//! Session records must carry a timestamp at or after the current activation.
//! The optional AGY usage command respects the remote anchor lease.

use crate::codec::PoolCode;
use crate::config::NodeRole;
use crate::state::{ActiveFlight, NodeState};
use crate::storage::AnchorRecord;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio::sync::{mpsc, RwLock};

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
    deferred_sniff_since: Option<f64>,
    last_ev_type: String,
    last_has_tools: bool,
    last_ev_ts: f64,
    prev_step_ts: f64,
    /// Stable flight start timestamp (never reset on subsequent activity! P1-28)
    flight_started_at: f64,
}

const MAX_FUTURE_SKEW_SEC: f64 = 2.0;
const MAX_LINE: usize = 2 * 1024 * 1024;
#[derive(Default)]
struct JsonLines {
    pending: Vec<u8>,
    skipping: bool,
    dropped: u64,
}

fn extract_complete_lines(chunk: &[u8], buf: &mut JsonLines) -> Vec<String> {
    let mut lines = Vec::new();
    for part in chunk.split_inclusive(|&b| b == b'\n') {
        let complete = part.ends_with(b"\n");
        let bytes = part.strip_suffix(b"\n").unwrap_or(part);
        if !buf.skipping {
            if buf.pending.len() + bytes.len() > MAX_LINE {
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
fn windows_file_id(file: &File) -> std::io::Result<(u32, u32, u32)> {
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
    Ok((info.volume, info.index_high, info.index_low))
}

struct FileIdentity {
    #[cfg(windows)]
    win_id: (u32, u32, u32),
    #[cfg(unix)]
    dev_inode: (u64, u64),
    prefix_len: usize,
    fingerprint: blake3::Hash,
}

impl TailCursor {
    fn agy_limit(&self) -> f64 {
        if self.last_ev_type == "PLANNER_RESPONSE" && !self.last_has_tools {
            3.0
        } else {
            35.0
        }
    }

    fn active_start(&self, now_after: f64, limit: f64) -> Option<f64> {
        let latest = self.last_ev_ts.max(self.prev_step_ts);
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
        let meta = file.metadata()?;
        let len = meta.len();
        let last_modified = meta.modified().ok();
        #[cfg(windows)]
        let win_id = windows_file_id(file)?;
        #[cfg(unix)]
        let dev_inode = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        let mut header = [0; 256];
        let prefix_len = len.min(256) as usize;
        file.rewind()?;
        file.read_exact(&mut header[..prefix_len])?;
        let identity = FileIdentity {
            #[cfg(unix)]
            dev_inode,
            #[cfg(windows)]
            win_id,
            prefix_len,
            fingerprint: blake3::hash(&header[..prefix_len]),
        };
        let replaced = self.identity.as_ref().is_some_and(|old| {
            #[cfg(unix)]
            if old.dev_inode != dev_inode {
                return true;
            }
            #[cfg(windows)]
            if old.win_id != win_id {
                return true;
            }
            false
        });
        let changed = replaced
            || self.identity.as_ref().is_some_and(|old| {
                len < self.offset
                    || prefix_len < old.prefix_len
                    || old.fingerprint != blake3::hash(&header[..old.prefix_len])
            });
        if self.identity.is_none() || changed {
            *self = TailCursor {
                model: if codex { "codex" } else { "gemini" }.to_owned(),
                ..Default::default()
            };
            if let Some(since) = baseline_since.filter(|_| len > 0) {
                self.offset = len;
                // Allow an hour of clock skew before deferring the model windows.
                if last_modified.is_some_and(|t| unix_seconds(t) < since - 3600.0) {
                    self.deferred_sniff_since = Some(since);
                } else if let Some(model) =
                    sniff_model_from_file(file, len, codex, since, now_unix())
                {
                    self.model = model;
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
        if baseline_since.is_none() && remaining > 0 {
            if let Some(since) = self.deferred_sniff_since.take() {
                if let Some(model) =
                    sniff_model_from_file(file, self.offset, codex, since, now_unix())
                {
                    self.model = model;
                }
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

fn eligible_timestamp(obj: &Value, codex: bool, since: f64, now: f64) -> Option<f64> {
    let key = if codex { "timestamp" } else { "created_at" };
    parse_iso_ts(obj.get(key)?.as_str()?)
        .filter(|&ts| ts >= since && ts <= now + MAX_FUTURE_SKEW_SEC)
}

fn declared_model(obj: &Value, codex: bool) -> Option<&str> {
    let kind = obj.get("type")?.as_str()?;
    let valid = if codex {
        matches!(kind, "turn_context" | "session_meta" | "model")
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
    since: f64,
    now: f64,
) -> Option<String> {
    // Include the preceding byte so a record starting exactly at the
    // window boundary survives when the preceding byte is a newline.
    let start = len.saturating_sub(65536 + 1);
    for (offset, size) in [(start, len - start), (0, len.min(32768))] {
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0; size as usize];
        file.read_exact(&mut buf).ok()?;
        let mut lines = buf.split_inclusive(|&b| b == b'\n');
        if offset > 0 {
            lines.next(); // May start in the middle of a record.
        }
        let mut found = None;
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
            if eligible_timestamp(&obj, codex, since, now).is_some() {
                if let Some(model) = declared_model(&obj, codex) {
                    found = Some(model.to_owned());
                }
            }
        }
        if found.is_some() || start == 0 {
            return found;
        }
    }
    None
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
            &["conversations", "brain"][..],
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
    watch_roots.retain(|root| seen.insert(fs::canonicalize(root).unwrap_or_else(|_| root.clone())));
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
    config_rx: tokio::sync::watch::Receiver<u64>,
    ready: tokio::sync::watch::Sender<u64>,
) {
    probe_worker(
        state,
        force_rx,
        config_rx,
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

enum TailRead {
    Opened(PathBuf, TailCursor, bool),
    Chunk(Vec<u8>),
}

// One producer walks the files in order. The bounded channel applies
// backpressure before reading beyond a handful of chunks.
fn stream_tails(
    paths: Vec<PathBuf>,
    mut cursors: HashMap<PathBuf, TailCursor>,
    tx: mpsc::Sender<TailRead>,
) -> HashMap<PathBuf, TailCursor> {
    for path in paths {
        let Some(name) = path.file_name().map(|s| s.to_string_lossy()) else {
            continue;
        };
        if is_forbidden(&name) {
            continue;
        }
        let codex = name.starts_with("rollout-") && name.ends_with(".jsonl");
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        let mut cur = cursors.remove(&path).unwrap_or_default();
        let Ok(mut remaining) = cur.position(&mut file, None, codex) else {
            cursors.insert(path, cur);
            continue;
        };
        if tx
            .blocking_send(TailRead::Opened(path, cur, codex))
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
                return cursors;
            }
        }
    }
    cursors
}

async fn probe_worker(
    state: Arc<RwLock<NodeState>>,
    mut force_rx: mpsc::Receiver<()>,
    mut config_rx: tokio::sync::watch::Receiver<u64>,
    ready: tokio::sync::watch::Sender<u64>,
    discover_roots: impl Fn() -> Vec<PathBuf>,
    make_watcher: impl Fn(mpsc::Sender<PathBuf>, Arc<Rescan>) -> Option<RecommendedWatcher>,
    sweep_period: Duration,
    mut parse_clock: impl FnMut() -> f64,
) {
    let (fs_tx, mut fs_rx) = mpsc::channel(256);
    let loss = Arc::new(Rescan::default());
    let mut next_sweep = tokio::time::Instant::now();
    let mut sweep_count: u64 = 0;
    let mut official = tokio::task::JoinSet::new();
    let mut watcher = make_watcher(fs_tx.clone(), loss.clone());
    let mut roots = Vec::<PathBuf>::new();
    let mut cursors = HashMap::<PathBuf, TailCursor>::new();
    let mut active_files = Vec::new();
    let mut enabled_since = state.read().await.boot_unix;
    let mut applied = None;
    let mut last_official_probe = now_unix();
    let mut reconcile = tokio::time::interval(Duration::from_secs(2));
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let generation = *config_rx.borrow_and_update();
        let enabled = state.read().await.config.has_role(NodeRole::Probe);
        let initial_scan_done = applied == Some(generation);
        if !initial_scan_done {
            if applied.is_some() {
                enabled_since = now_unix();
            }
            official.abort_all();
            sweep_count = 0;
            cursors.clear();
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
            let sweep = lost || !initial_scan_done || tokio::time::Instant::now() >= next_sweep;
            if sweep {
                if initial_scan_done && !lost {
                    sweep_count += 1;
                }
                next_sweep = tokio::time::Instant::now() + sweep_period;
            }
            // A cold replacement can preserve both length and modification time.
            let force_full_reconcile = lost
                || (sweep && sweep_count > 0 && sweep_count % FULL_RECONCILE_EVERY_SWEEPS == 0);
            let current = discover_roots();
            roots.retain(|root| current.contains(root));
            let mut roots_to_scan = Vec::new();
            for root in current {
                let known = roots.contains(&root);
                if known && !sweep {
                    continue;
                }
                // Subscribe before taking the baseline. Events racing the scan remain queued.
                let watched = !known
                    && watcher
                        .as_mut()
                        .is_some_and(|w| w.watch(&root, RecursiveMode::Recursive).is_ok());
                roots_to_scan.push(root.clone());
                if watched {
                    roots.push(root);
                }
            }
            if !roots_to_scan.is_empty() {
                // Offload blocking directory scans & baseline file-handle inspections off Tokio async workers!
                let mut moved_cursors = std::mem::take(&mut cursors);
                let scan_res = tokio::task::spawn_blocking(move || {
                    let mut found = Vec::new();
                    let now = SystemTime::now();
                    for root in roots_to_scan {
                        for session in session_files(&root) {
                            if initial_scan_done {
                                if session.needs_reconciliation(
                                    &moved_cursors,
                                    force_full_reconcile,
                                    now,
                                ) {
                                    found.push(session.path);
                                }
                            } else {
                                let SessionFile { path, codex, .. } = session;
                                let mut cur = TailCursor::default();
                                if File::open(&path)
                                    .and_then(|mut f| {
                                        cur.position(&mut f, Some(enabled_since), codex)
                                    })
                                    .is_ok()
                                {
                                    moved_cursors.insert(path, cur);
                                }
                            }
                        }
                    }
                    (moved_cursors, found)
                })
                .await;
                if let Ok((updated_cursors, found)) = scan_res {
                    cursors = updated_cursors;
                    discovered.extend(found);
                }
            }
        }
        state.write().await.probe_metrics.watched_dirs = roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if !initial_scan_done {
            applied = Some(generation);
            ready.send_replace(generation);
            if enabled {
                let st = state.clone();
                official.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    run_official_anchor_probe(st, false, generation).await;
                });
            }
        }
        loop {
            let mut rescan = false;
            let mut dirty_paths = std::mem::take(&mut discovered);
            let mut notification_count = 0;
            let mut forced_refresh = false;
            if dirty_paths.is_empty() {
                tokio::select! {
                    result = config_rx.changed() => {
                        if result.is_err() { return; }
                        break;
                    }
                    _ = official.join_next(), if !official.is_empty() => continue,
                    _ = loss.wake.notified(), if enabled => break,
                    _ = tokio::time::sleep_until(next_sweep), if enabled => break,
                    _ = reconcile.tick(), if enabled => rescan = true,
                    Some(p) = fs_rx.recv() => {
                        dirty_paths.push(p);
                        while let Ok(p) = fs_rx.try_recv() { dirty_paths.push(p); }
                        notification_count = dirty_paths.len() as u64;
                    }
                    Some(()) = force_rx.recv() => forced_refresh = true,
                    _ = tokio::time::sleep(Duration::from_millis(800)), if !active_files.is_empty() => {}
                }
            }
            if !enabled {
                continue;
            }
            // Resolve AGY conversation db-wal events -> corresponding transcript.jsonl
            let mut candidate_files: Vec<PathBuf> = active_files.clone();
            for p in dirty_paths {
                let fname = p.file_name().unwrap_or_default().to_string_lossy();
                if is_forbidden(&fname) {
                    continue;
                }
                if fname == "transcript.jsonl"
                    || (fname.starts_with("rollout-") && fname.ends_with(".jsonl"))
                {
                    candidate_files.push(p);
                } else if let Some(tr) = resolve_agy_transcript_from_db(&p) {
                    candidate_files.push(tr);
                }
            }
            candidate_files.sort();
            candidate_files.dedup();

            let mut new_flights = Vec::new();
            let mut next_active_files = Vec::new();

            let (tx, mut rx) = mpsc::channel(4);
            let previous = std::mem::take(&mut cursors);
            let reader =
                tokio::task::spawn_blocking(move || stream_tails(candidate_files, previous, tx));
            let mut opened = Vec::new();
            let mut bytes_read_batch = 0u64;
            while let Some(item) = rx.recv().await {
                if *config_rx.borrow() != generation {
                    break;
                }
                let bytes = match item {
                    TailRead::Opened(path, cur, codex) => {
                        opened.push((path, cur, codex));
                        continue;
                    }
                    TailRead::Chunk(bytes) => bytes,
                };
                let (_, cur, is_codex) = opened.last_mut().expect("file opened before chunks");
                cur.offset += bytes.len() as u64;
                bytes_read_batch += bytes.len() as u64;
                let lines = extract_complete_lines(&bytes, &mut cur.lines);
                let dropped = std::mem::take(&mut cur.lines.dropped);
                if !lines.is_empty() || dropped > 0 {
                    let mut st = state.write().await;
                    if !st.config.has_role(NodeRole::Probe) || *config_rx.borrow() != generation {
                        break;
                    }
                    st.probe_metrics.oversized_lines_dropped += dropped;
                    let now_u = parse_clock();
                    if *is_codex {
                        parse_codex_lines(&lines, cur, now_u, enabled_since, &mut st);
                    } else {
                        parse_agy_lines(&lines, cur, now_u, enabled_since, &mut st);
                    }
                }
            }
            drop(rx);
            cursors = reader.await.unwrap_or_default();
            if *config_rx.borrow() != generation {
                break;
            }
            for (path, cursor, is_codex) in opened {
                let cur = cursors.entry(path.clone()).or_insert(cursor);
                let fname = path.file_name().unwrap().to_string_lossy();
                let now_u = now_unix();

                if is_codex {
                    let open = cur.last_ev_type != "event_msg:task_complete"
                        && cur.last_ev_type != "event_msg:turn_aborted";
                    if let Some(started_at) = cur.active_start(now_u, 35.0).filter(|_| open) {
                        let g = state.read().await;
                        new_flights.push(ActiveFlight {
                            flight_id: format!("local:codex:{}", fname),
                            origin_node: g.config.node_id.clone(),
                            incarnation: g.incarnation,
                            is_local: true,
                            pool: PoolCode::Codex,
                            channel: "codex".to_string(),
                            model: cur.model.clone(),
                            started_at,
                            last_seen: now_u,
                            inferring: true,
                        });
                        next_active_files.push(path);
                    }
                } else {
                    let inferring = matches!(
                        cur.last_ev_type.as_str(),
                        "USER_INPUT" | "GENERIC" | "SYSTEM_MESSAGE"
                    );
                    let limit = cur.agy_limit();
                    if let Some(started_at) = cur.active_start(now_u, limit) {
                        let pool = PoolCode::from_channel_and_model("agy", &cur.model);
                        let g = state.read().await;
                        new_flights.push(ActiveFlight {
                            flight_id: agy_flight_id(&path),
                            origin_node: g.config.node_id.clone(),
                            incarnation: g.incarnation,
                            is_local: true,
                            pool,
                            channel: "agy".to_string(),
                            model: cur.model.clone(),
                            started_at,
                            last_seen: now_u,
                            inferring,
                        });
                        next_active_files.push(path);
                    }
                }
            }

            active_files = next_active_files;
            {
                let mut st = state.write().await;
                st.probe_metrics.kernel_fs_events += notification_count;
                st.probe_metrics.bytes_tailed += bytes_read_batch;
                if st.config.has_role(NodeRole::Probe) && *config_rx.borrow() == generation {
                    st.update_local_flights(now_unix(), new_flights);
                }
            }

            // Trigger official anchor probe on forced refresh or adaptive interval (subject to Anchor Lease dedup!)
            let probe_iv = if !active_files.is_empty() {
                25.0
            } else {
                120.0
            };
            let now_u = now_unix();
            if forced_refresh || (now_u - last_official_probe >= probe_iv) {
                last_official_probe = now_u;
                let st_clone = state.clone();
                official.spawn(async move {
                    run_official_anchor_probe(st_clone, forced_refresh, generation).await;
                });
            }
            if rescan {
                break;
            }
        }
    }
}

struct SessionFile {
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
        let (Some(cur), Some(meta)) = (cursors.get(&self.path), &self.metadata) else {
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
    if name_eq(name, "conversations") {
        // Database notifications trigger reads from the sibling brain directory.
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
            let codex = name.starts_with("rollout-") && name.ends_with(".jsonl");
            if !is_forbidden(&name) && (codex || name == "transcript.jsonl") {
                files.push(SessionFile {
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
        let used = obj.get("used_percent")?.as_f64()?;
        if !(0.0..=100.0).contains(&used) {
            return None;
        }
        let minutes = match obj.get("window_minutes") {
            None => None,
            Some(value) => Some(value.as_u64().filter(|&m| m > 0)?),
        };
        Some(CodexBucket {
            remaining: 100.0 - used,
            minutes,
            reset: obj.get("resets_at").and_then(Value::as_i64),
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
        let Some(ev_t) = eligible_timestamp(&obj, true, boot_unix, now_u) else {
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
            cur.flight_started_at = 0.0;
        } else {
            if ev_t - cur.last_ev_ts > 35.0 {
                cur.flight_started_at = 0.0;
            }
            cur.flight_start(ev_t);
        }
        cur.last_ev_ts = cur.last_ev_ts.max(ev_t);
        if let Some(model) = declared_model(&obj, true) {
            cur.model = model.to_owned();
        } else if ot == "event_msg" && pt == "token_count" {
            // P0-04: Skip historical pre-boot records when reopening an older conversation file!
            // Check embedded official Codex rate_limits (0-network passive anchor!)
            if let Some(rl) = pl.and_then(|p| p.get("rate_limits")) {
                if let Some((main, window_5h_pct)) = codex_buckets(rl) {
                    let rem_pct = main.remaining;
                    let resets_at = main.reset.unwrap_or(0);
                    let reset_time = if resets_at > 0 {
                        chrono::DateTime::from_timestamp(resets_at, 0).map(|d| d.to_rfc3339())
                    } else {
                        None
                    };
                    let credits = rl
                        .get("credits")
                        .and_then(|c| c.get("balance"))
                        .and_then(|v| {
                            v.as_str()
                                .and_then(|x| x.parse::<f64>().ok())
                                .or_else(|| v.as_f64())
                        })
                        .filter(|v| v.is_finite());
                    let self_node = st.config.node_id.clone();
                    st.record_anchor(
                        AnchorRecord {
                            relay_ttl: None,
                            floor_only: false,
                            source_version: None,
                            event_ordinal: 0,
                            ts_sec: ev_t,
                            pool: PoolCode::Codex,
                            rem_pct,
                            server_rem_int: Some(rem_pct.round()),
                            window_5h_pct,
                            reset_time,
                            reset_ts_sec: resets_at,
                            credits,
                            origin_node: self_node,
                        },
                        true,
                        true,
                    );
                }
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
                        &cur.model,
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
        let Some(ev_t) = eligible_timestamp(&obj, false, boot_unix, now_u) else {
            continue;
        };
        if ev_t - cur.last_ev_ts > cur.agy_limit() {
            cur.flight_started_at = 0.0;
        }
        cur.flight_start(ev_t);
        cur.last_ev_type = lt.to_string();
        cur.last_has_tools = obj
            .get("tool_calls")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        if let Some(m) = declared_model(&obj, false) {
            cur.model = m.to_string();
        }
        cur.last_ev_ts = cur.last_ev_ts.max(ev_t);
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
                let eout = ou as f64 + 0.16 * in_u as f64 + 0.02 * ca as f64;
                let pre_eout = 0.16 * in_u as f64 + 0.02 * ca as f64;
                let share_pm = ((pre_eout / eout.max(1.0)) * 1000.0).round() as i64;
                // Antigravity stamps created_at at step start and flushes PLANNER_RESPONSE
                // on completion. Live tail lag approximates generation time. Cap stale replays.
                let dt = (now_u - ev_t).clamp(1.5, 120.0);
                cur.prev_step_ts = ev_t;
                let pool = PoolCode::from_channel_and_model("agy", &cur.model);
                let checkout_ts = if live_single_pr && now_u >= ev_t && (now_u - ev_t) <= 1200.0 {
                    now_u
                } else {
                    ev_t
                };
                st.record_local_debit(
                    checkout_ts,
                    pool,
                    &cur.model,
                    eout.round() as u64,
                    dt,
                    share_pm,
                );
            }
        }
    }
}

/// Cross-platform official anchor probe (`agy usage --json`) with Anchor Lease deduplication!
async fn run_official_anchor_probe(state: Arc<RwLock<NodeState>>, forced: bool, generation: u64) {
    let now_u = now_unix();
    {
        let mut st = state.write().await;
        if st.shutting_down
            || st.config_generation != generation
            || !st.config.has_role(NodeRole::Probe)
        {
            return;
        }
        if !forced
            && st.has_fresh_anchor_lease(PoolCode::Gemini, now_u)
            && st.has_fresh_anchor_lease(PoolCode::Claude, now_u)
        {
            st.probe_metrics.official_probes_skipped_by_lease += 1;
            st.codec_stats.anchor_leases_saved += 1;
            return;
        }
    }

    let agy_bin = find_agy_binary();
    let Some(exe) = agy_bin else {
        return;
    };

    let mut cmd = tokio::process::Command::new(exe);
    cmd.kill_on_drop(true)
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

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
    apply_official_result(&state, generation, &root).await;
}

async fn apply_official_result(state: &RwLock<NodeState>, generation: u64, root: &Value) {
    let groups = root
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(|g| g.as_array());
    let Some(groups) = groups else {
        return;
    };

    let mut gem_w: Option<(f64, Option<String>, i64)> = None;
    let mut gem_5h: Option<f64> = None;
    let mut cld_w: Option<(f64, Option<String>, i64)> = None;
    let mut cld_5h: Option<f64> = None;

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
                let rt_sec = rt_str
                    .as_deref()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|d| d.timestamp())
                    .unwrap_or(0);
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

    let now_u2 = now_unix();
    let mut st = state.write().await;
    if st.shutting_down
        || st.config_generation != generation
        || !st.config.has_role(NodeRole::Probe)
    {
        return;
    }
    let self_node = st.config.node_id.clone();
    st.probe_metrics.official_probes_run += 1;
    if let Some((pct, rt_str, rt_sec)) = gem_w {
        st.record_anchor(
            AnchorRecord {
                relay_ttl: None,
                floor_only: false,
                source_version: None,
                event_ordinal: 0,
                ts_sec: now_u2,
                pool: PoolCode::Gemini,
                rem_pct: pct,
                server_rem_int: None,
                window_5h_pct: gem_5h,
                reset_time: rt_str,
                reset_ts_sec: rt_sec,
                credits: None,
                origin_node: self_node.clone(),
            },
            true,
            true,
        );
    }
    if let Some((pct, rt_str, rt_sec)) = cld_w {
        st.record_anchor(
            AnchorRecord {
                relay_ttl: None,
                floor_only: false,
                source_version: None,
                event_ordinal: 0,
                ts_sec: now_u2,
                pool: PoolCode::Claude,
                rem_pct: pct,
                server_rem_int: None,
                window_5h_pct: cld_5h,
                reset_time: rt_str,
                reset_ts_sec: rt_sec,
                credits: None,
                origin_node: self_node,
            },
            true,
            true,
        );
    }
}

fn agy_flight_id(path: &std::path::Path) -> String {
    let hash = blake3::hash(path.as_os_str().as_encoded_bytes());
    format!("local:agy:{}", &hash.to_hex()[..16])
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[tokio::test]
    async fn cli_wal_and_transcript_events_capture_live_debits() {
        let dir = crate::regression::TestDir::new();
        let home = dir.0.clone();
        let cli = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(cli.join("conversations")).unwrap();
        let wal = cli.join("conversations/first.db-wal");
        let first = create_transcript(&cli, "first");
        let second = create_transcript(&cli, "second");
        let state = Arc::new(RwLock::new(dir.boot()));
        let (_force, rx) = mpsc::channel(1);
        let (_config, config_rx) = tokio::sync::watch::channel(1);
        let (ready, mut wait) = tokio::sync::watch::channel(0);
        let (send, mut receive) = mpsc::channel(1);
        let task = tokio::spawn(probe_worker(
            state.clone(),
            rx,
            config_rx,
            ready,
            move || discover_roots_in(&home),
            move |tx, _| {
                // Inject just one notification per write, independent of OS event ordering.
                send.try_send(tx).unwrap();
                Some(notify::recommended_watcher(|_: notify::Result<Event>| {}).unwrap())
            },
            Duration::from_secs(60),
            now_unix,
        ));
        wait.changed().await.unwrap();
        let events = receive.recv().await.unwrap();
        assert_eq!(state.read().await.probe_metrics.watched_dirs.len(), 2);
        for (index, path, event, model, pool) in [
            (0, &first, &wal, "claude-opus-5-5-medium", PoolCode::Claude),
            (1, &second, &second, "gemini-4-neon-high", PoolCode::Gemini),
        ] {
            let row = serde_json::json!({
                "created_at": chrono::Utc::now().to_rfc3339(), "type": "PLANNER_RESPONSE",
                "model": model, "output_tokens": 42
            });
            fs::write(path, format!("{row}\n")).unwrap();
            events.send(event.clone()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while state.read().await.probe_metrics.kernel_fs_events <= index {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let st = state.read().await;
            assert_eq!(st.debits.len(), index as usize + 1);
            let debit = st.debits.back().unwrap();
            assert_eq!(
                (debit.model.as_str(), debit.pool, debit.equiv_out_tokens),
                (model, pool, 42)
            );
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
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
            assert_eq!(cur.deferred_sniff_since, Some(since));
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
        assert_eq!(cur.deferred_sniff_since, None);
        assert_eq!(cur.model, "claude");
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(remaining, bytes.len() as u64);
        let lines = extract_complete_lines(&bytes, &mut cur.lines);
        assert_eq!(lines, [response.to_string()]);
        parse_agy_lines(&lines, &mut cur, since + 1.0, since, &mut st);
        assert_eq!(st.debits.len(), 1);
        assert_eq!(st.debits[0].pool, PoolCode::Claude);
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
        let cursors = HashMap::from([(path.clone(), cur)]);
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
        let (_config, config_rx) = tokio::sync::watch::channel(1);
        let (ready, mut wait) = tokio::sync::watch::channel(0);
        let watched = root.clone();
        let task = tokio::spawn(probe_worker(
            state.clone(),
            rx,
            config_rx,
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
        for parent in [&root, &nested] {
            fs::write(
                parent.join("rollout-new.jsonl"),
                row("1970-01-01T00:16:39Z") + &fresh,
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
    }

    #[tokio::test]
    async fn later_file_uses_clock_at_parse_time() {
        let dir = crate::regression::TestDir::new();
        let state = Arc::new(RwLock::new(dir.boot()));
        let root = dir.0.join("sessions");
        fs::create_dir(&root).unwrap();
        let (_force, rx) = mpsc::channel(1);
        let (_config, config_rx) = tokio::sync::watch::channel(1);
        let (ready, mut wait) = tokio::sync::watch::channel(0);
        let watched = root.clone();
        let mut times = [1000.0, 1003.0].into_iter();
        let task = tokio::spawn(probe_worker(
            state.clone(),
            rx,
            config_rx,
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
        let reader =
            tokio::task::spawn_blocking(move || stream_tails(vec![path], HashMap::new(), tx));
        let Some(TailRead::Opened(_, mut cur, false)) = rx.recv().await else {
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
            parse_agy_lines(&lines, &mut cur, 1000.0, 1000.0, &mut st);
        }
        reader.await.unwrap();
        assert!(chunks > 24);
        assert_eq!(total, input.len());
        assert_eq!(st.debits.len(), 24);
        assert!(cur.lines.pending.is_empty());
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
            for ts in [
                None,
                Some("invalid"),
                Some("1970-01-01T00:16:39Z"),
                Some("1970-01-01T00:16:42.001Z"),
            ] {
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
                    1000.0,
                )
            };
            assert_eq!(sniff(&bad), None);
            let good = if codex {
                serde_json::json!({(stamp):valid,"type":kind,"payload":{"model":"current"}})
            } else {
                serde_json::json!({(stamp):valid,"type":kind,"model":"current"})
            };
            assert_eq!(sniff(&format!("{good}\n{bad}")).as_deref(), Some("current"));
            let mut tail = format!("{good}\n{bad}");
            tail.push_str(&" ".repeat(65536 - tail.len()));
            let log = format!("{}\n{tail}", " ".repeat(40000));
            assert_eq!(sniff(&log).as_deref(), Some("current"));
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

    #[tokio::test]
    async fn obsolete_official_result_is_discarded_after_reactivation() {
        let dir = crate::regression::TestDir::new();
        let state = RwLock::new(dir.boot());
        let output = serde_json::json!({"command":{"data":{"groups":[{"buckets":[{"id":"gemini-weekly","remaining_fraction":0.5}]}]}}});
        let mut st = state.write().await;
        let pending = apply_official_result(&state, st.config_generation, &output);
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        st.config.roles.clear();
        st.config_generation += 1;
        st.config.roles.push(NodeRole::Probe);
        st.config_generation += 1;
        drop(st);
        pending.await;
        assert!(state.read().await.persisted_anchors.is_empty());
        apply_official_result(&state, 3, &output).await;
        assert_eq!(state.read().await.persisted_anchors.len(), 1);
    }

    #[test]
    fn future_timestamp_does_not_poison_next_activity() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for parse in [parse_codex_lines, parse_agy_lines] {
            let mut cur = TailCursor::default();
            let batch = ["2099-01-01T00:00:00Z", "1970-01-01T00:16:40Z"].map(|ts| {
                serde_json::json!({"timestamp":ts,"created_at":ts,"type":"USER_INPUT"}).to_string()
            });
            parse(&batch, &mut cur, 1000.0, 1000.0, &mut st);
            assert_eq!(cur.last_ev_ts, 1000.0);
            assert_eq!(cur.active_start(1000.0, 35.0), Some(1000.0));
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
        parse_agy_lines(&[response.to_string()], &mut cur, 1480.0, 1000.0, &mut st);
        assert_eq!((cur.last_ev_ts, cur.prev_step_ts), (1000.0, 1000.0));
        assert_eq!(st.debits.len(), 1);
        assert_eq!((st.debits[0].t, st.debits[0].elapsed_sec), (1480.0, 120.0));
    }

    #[test]
    fn agy_turn_expiry_is_independent_of_batch_boundaries() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for (tools, limit_ms) in [(false, 3000), (true, 35000)] {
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
                        "type":"USER_INPUT"
                    }).to_string()
                ];
                for size in [1, 2] {
                    let mut cur = TailCursor::default();
                    for lines in batch.chunks(size) {
                        parse_agy_lines(lines, &mut cur, now, 1000.0, &mut st);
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
        cursor.flight_started_at = 0.0;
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
            parse_agy_lines(&lines, &mut cur, boot + 3.0, boot, st);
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
            parse_agy_lines(&[activity.to_string()], &mut cur, 1002.0, 1000.0, &mut st);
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
                serde_json::json!({"timestamp":ts,"created_at":ts,"type":"USER_INPUT"}).to_string()
            });
            if codex {
                parse_codex_lines(&batch, &mut cur, 1002.0, 1000.0, &mut st);
            } else {
                parse_agy_lines(&batch, &mut cur, 1002.0, 1000.0, &mut st);
            }
            assert_eq!(cur.last_ev_ts, 1002.1);
            assert_eq!(cur.active_start(1002.0, 35.0), Some(1000.0));
            assert_eq!(cur.flight_started_at, 1000.0);
            assert_eq!(cur.active_start(1040.0, 35.0), None);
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
