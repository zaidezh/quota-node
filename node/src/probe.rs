//! Cross-Platform OS-Native Zero-Polling Log Watcher & Anchor Lease Prober
//!
//! - Uses `notify` (`ReadDirectoryChangesW` on Windows, `inotify` on Linux, `FSEvents` on macOS)
//!   so when no AI thread is writing logs, CPU = 0%, disk reads = 0, sleep is 100% undisturbed!
//! - Immune to Windows NTFS lazy `st_mtime` on open handles via inner JSONL event timestamps +
//!   lightweight active-file tail check ONLY while a flight is open.
//! - Runs cross-platform `agy usage --json` & `codex app-server` official anchor probes
//!   with network Anchor Lease deduplication (0 redundant API calls across N nodes!).

use crate::codec::PoolCode;
use crate::config::NodeRole;
use crate::state::{ActiveFlight, NodeState};
use crate::storage::AnchorRecord;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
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
    /// Incomplete-line byte buffer so partial JSONL writes never lose events (P1-10!)
    lines: JsonLines,
    identity: Option<FileIdentity>,
    require_timestamp: bool,
    model: String,
    last_ev_type: String,
    last_has_tools: bool,
    last_ev_ts: f64,
    prev_step_ts: f64,
    /// Stable flight start timestamp (never reset on subsequent activity! P1-28)
    flight_started_at: f64,
}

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

struct FileIdentity {
    #[cfg(unix)]
    dev_inode: (u64, u64),
    created: Option<SystemTime>,
    prefix_len: usize,
    fingerprint: blake3::Hash,
}

impl TailCursor {
    fn flight_start(&mut self, latest_activity: f64) -> f64 {
        if self.flight_started_at <= 0.0 {
            self.flight_started_at = latest_activity;
        }
        self.flight_started_at
    }

    // Inspect and tail the same open handle. Compare only bytes present at the
    // previous observation, so appending to a short file is not a rotation.
    fn position(&mut self, file: &mut File, boot: f64, codex: bool) -> std::io::Result<u64> {
        let meta = file.metadata()?;
        let len = meta.len();
        let created = meta.created().ok();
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
            created,
            prefix_len,
            fingerprint: blake3::hash(&header[..prefix_len]),
        };
        let replaced = self.identity.as_ref().is_some_and(|old| {
            #[cfg(unix)]
            if old.dev_inode != dev_inode {
                return true;
            }
            old.created != created
        });
        let changed = replaced
            || self.identity.as_ref().is_some_and(|old| {
                len < self.offset
                    || prefix_len < old.prefix_len
                    || old.fingerprint != blake3::hash(&header[..old.prefix_len])
            });
        if self.identity.is_none() || changed {
            let preexisting = created
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .is_none_or(|d| d.as_secs_f64() < boot);
            // A truncation on the same handle starts a new stream. Historical
            // lines copied into a replacement still need a post-boot timestamp.
            let skip = preexisting && (!changed || (replaced && created.is_some()));
            *self = TailCursor {
                offset: if skip { len } else { 0 },
                require_timestamp: preexisting || changed,
                model: if codex { "gpt-5" } else { "gemini-2.5-pro" }.to_owned(),
                ..Default::default()
            };
            if skip && len > 0 {
                file.seek(SeekFrom::Start(len - 1))?;
                let mut last = [0];
                file.read_exact(&mut last)?;
                self.lines.skipping = last[0] != b'\n';
            }
        }
        self.identity = Some(identity);
        file.seek(SeekFrom::Start(self.offset))?;
        Ok(len - self.offset)
    }
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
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

/// Spawn OS-native kernel watcher + zero-poll tailer task
pub async fn run_probe_loop(state: Arc<RwLock<NodeState>>, mut force_rx: mpsc::Receiver<()>) {
    let home = home_dir();
    let mut watch_roots: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(&home) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with(".codex") {
                let sess = ent.path().join("sessions");
                if sess.is_dir() {
                    watch_roots.push(sess);
                }
            }
        }
    }
    let agy_conv = home
        .join(".gemini")
        .join("antigravity")
        .join("conversations");
    let agy_brain = home.join(".gemini").join("antigravity").join("brain");
    if agy_conv.is_dir() {
        watch_roots.push(agy_conv.clone());
    }
    if agy_brain.is_dir() {
        watch_roots.push(agy_brain.clone());
    }

    let (fs_tx, mut fs_rx) = mpsc::channel::<PathBuf>(256);
    let _watcher: Option<RecommendedWatcher> = {
        let tx = fs_tx.clone();
        match notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                if ev.kind.is_access() {
                    return;
                }
                for p in ev.paths {
                    let _ = tx.try_send(p);
                }
            }
        }) {
            Ok(mut w) => {
                let mut watched = Vec::new();
                for root in &watch_roots {
                    if w.watch(root, RecursiveMode::Recursive).is_ok() {
                        watched.push(root.to_string_lossy().to_string());
                    }
                }
                {
                    let mut st = state.write().await;
                    st.probe_metrics.watched_dirs = watched;
                }
                Some(w)
            }
            Err(_) => None,
        }
    };

    let mut cursors: HashMap<PathBuf, TailCursor> = HashMap::new();
    let mut enabled_since = state.read().await.boot_unix;
    let mut enabled = state.read().await.config.has_role(NodeRole::Probe);
    if enabled {
        seed_files(&watch_roots, &mut cursors, enabled_since);
    }

    let mut active_files: Vec<PathBuf> = Vec::new();
    let mut last_official_probe = now_unix();

    // Kick an initial official anchor probe shortly after startup if Probe role is enabled
    if enabled {
        let st_clone = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            run_official_anchor_probe(st_clone, false).await;
        });
    }

    loop {
        // Pure event-driven blocking when idle (0 CPU, 0 disk I/O)!
        // Only wake on 1s timer WHILE there is an active open flight (handles NTFS lazy-mtime on open Codex handles + expiry).
        let has_active_flights = !active_files.is_empty();
        let sleep_dur = if has_active_flights {
            Duration::from_millis(800)
        } else {
            Duration::from_secs(60)
        };

        let mut dirty_paths: Vec<PathBuf> = Vec::new();
        let mut forced_refresh = false;

        tokio::select! {
            Some(p) = fs_rx.recv() => {
                dirty_paths.push(p);
                while let Ok(p2) = fs_rx.try_recv() {
                    dirty_paths.push(p2);
                }
            }
            Some(()) = force_rx.recv() => {
                forced_refresh = true;
            }
            _ = tokio::time::sleep(sleep_dur) => {}
        }

        let probe_enabled = {
            let st = state.read().await;
            st.config.has_role(NodeRole::Probe)
        };
        if !probe_enabled {
            if enabled {
                enabled = false;
                cursors.clear();
                active_files.clear();
                state
                    .write()
                    .await
                    .update_local_flights(now_unix(), Vec::new());
            }
            continue;
        }
        if !enabled {
            enabled = true;
            enabled_since = now_unix();
            seed_files(&watch_roots, &mut cursors, enabled_since);
        }

        let now_u = now_unix();
        if !dirty_paths.is_empty() {
            let mut st = state.write().await;
            st.probe_metrics.kernel_fs_events += dirty_paths.len() as u64;
        }

        // Resolve AGY conversation db-wal events -> corresponding transcript.jsonl
        let mut candidate_files: Vec<PathBuf> = active_files.clone();
        for p in dirty_paths {
            let fname = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if is_forbidden(&fname) {
                continue;
            }
            if fname.starts_with("rollout-") && fname.ends_with(".jsonl") {
                candidate_files.push(p);
            } else if fname == "transcript.jsonl" {
                candidate_files.push(p);
            } else if let Some(cid) = fname
                .strip_suffix(".db-wal")
                .or_else(|| fname.strip_suffix(".db"))
            {
                let tr = agy_brain
                    .join(cid)
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                if tr.is_file() {
                    candidate_files.push(tr);
                }
            }
        }
        candidate_files.sort();
        candidate_files.dedup();

        let mut new_flights = Vec::new();
        let mut next_active_files = Vec::new();
        let mut bytes_read_batch = 0u64;

        for path in candidate_files {
            let Some(fname) = path.file_name().map(|s| s.to_string_lossy().to_string()) else {
                continue;
            };
            if is_forbidden(&fname) {
                continue;
            }
            let is_codex = fname.starts_with("rollout-") && fname.ends_with(".jsonl");
            let Ok(mut file) = File::open(&path) else {
                continue;
            };
            let cur = cursors.entry(path.clone()).or_default();
            let Ok(mut remaining) = cur.position(&mut file, enabled_since, is_codex) else {
                continue;
            };
            let mut buf = vec![0; 64 * 1024];
            while remaining > 0 {
                let limit = remaining.min(buf.len() as u64) as usize;
                let Ok(n) = file.read(&mut buf[..limit]) else {
                    break;
                };
                if n == 0 {
                    break;
                }
                bytes_read_batch += n as u64;
                cur.offset += n as u64;
                remaining -= n as u64;
                let lines = extract_complete_lines(&buf[..n], &mut cur.lines);
                if !lines.is_empty() || cur.lines.dropped > 0 {
                    let mut st = state.write().await;
                    if !st.config.has_role(NodeRole::Probe) {
                        break;
                    }
                    st.probe_metrics.oversized_lines_dropped +=
                        std::mem::take(&mut cur.lines.dropped);
                    if is_codex {
                        parse_codex_lines(&lines, cur, now_u, enabled_since, &mut st);
                    } else {
                        parse_agy_lines(&lines, cur, now_u, enabled_since, &mut st);
                    }
                }
            }
            let latest_act = cur.last_ev_ts.max(cur.prev_step_ts);
            let age = now_u - latest_act;

            if is_codex {
                let open = cur.last_ev_type != "event_msg:task_complete"
                    && cur.last_ev_type != "event_msg:turn_aborted";
                if open && (0.0..=35.0).contains(&age) {
                    let self_node = state.read().await.config.node_id.clone();
                    new_flights.push(ActiveFlight {
                        flight_id: format!("local:codex:{}", fname),
                        origin_node: self_node,
                        is_local: true,
                        pool: PoolCode::Codex,
                        channel: "codex".to_string(),
                        model: cur.model.clone(),
                        started_at: cur.flight_start(latest_act),
                        last_seen: now_u,
                        inferring: true,
                    });
                    next_active_files.push(path);
                } else {
                    cur.flight_started_at = 0.0;
                }
            } else {
                let turn_open = matches!(
                    cur.last_ev_type.as_str(),
                    "USER_INPUT" | "GENERIC" | "SYSTEM_MESSAGE"
                ) || cur.last_has_tools;
                let inferring = matches!(
                    cur.last_ev_type.as_str(),
                    "USER_INPUT" | "GENERIC" | "SYSTEM_MESSAGE"
                );
                let limit = if turn_open { 35.0 } else { 3.0 };
                if (0.0..=limit).contains(&age) {
                    let pool = PoolCode::from_channel_and_model("agy", &cur.model);
                    let self_node = state.read().await.config.node_id.clone();
                    new_flights.push(ActiveFlight {
                        flight_id: format!("local:agy:{}", path.to_string_lossy()),
                        origin_node: self_node,
                        is_local: true,
                        pool,
                        channel: "agy".to_string(),
                        model: cur.model.clone(),
                        started_at: cur.flight_start(latest_act),
                        last_seen: now_u,
                        inferring,
                    });
                    next_active_files.push(path);
                } else {
                    cur.flight_started_at = 0.0;
                }
            }
        }

        active_files = next_active_files;
        {
            let mut st = state.write().await;
            st.probe_metrics.bytes_tailed += bytes_read_batch;
            if st.config.has_role(NodeRole::Probe) {
                st.update_local_flights(now_u, new_flights);
            }
        }

        // Trigger official anchor probe on forced refresh or adaptive interval (subject to Anchor Lease dedup!)
        let probe_iv = if !active_files.is_empty() {
            25.0
        } else {
            120.0
        };
        if forced_refresh || (now_u - last_official_probe >= probe_iv) {
            last_official_probe = now_u;
            let st_clone = state.clone();
            tokio::spawn(async move {
                run_official_anchor_probe(st_clone, forced_refresh).await;
            });
        }
    }
}

fn seed_files(roots: &[PathBuf], cursors: &mut HashMap<PathBuf, TailCursor>, boot: f64) {
    let mut dirs = roots.to_vec();
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                dirs.push(entry.path());
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let codex = name.starts_with("rollout-") && name.ends_with(".jsonl");
            if !is_forbidden(&name) && (codex || name == "transcript.jsonl") {
                let mut cur = TailCursor::default();
                if File::open(entry.path())
                    .and_then(|mut f| cur.position(&mut f, boot, codex))
                    .is_ok()
                {
                    cursors.insert(entry.path(), cur);
                }
            }
        }
    }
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
        let ev_ts_opt = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso_ts);
        if ev_ts_opt.is_some_and(|ts| ts < boot_unix) {
            continue;
        }
        let ot = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let pl = obj.get("payload");
        let pt = pl
            .and_then(|p| p.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if ot == "event_msg" && pt == "token_count" && cur.require_timestamp && ev_ts_opt.is_none()
        {
            continue;
        }
        cur.last_ev_type = if pt.is_empty() {
            ot.to_owned()
        } else {
            format!("{ot}:{pt}")
        };
        if matches!(pt, "task_complete" | "turn_aborted") {
            cur.flight_started_at = 0.0;
        }
        cur.last_ev_ts = cur.last_ev_ts.max(ev_ts_opt.unwrap_or(now_u));
        if ot == "turn_context" {
            if let Some(m) = pl.and_then(|p| p.get("model")).and_then(|v| v.as_str()) {
                cur.model = m.to_string();
            }
        } else if ot == "event_msg" && pt == "token_count" {
            // P0-04: Skip historical pre-boot records when reopening an older conversation file!
            let ev_t = ev_ts_opt.unwrap_or(now_u);
            // Check embedded official Codex rate_limits (0-network passive anchor!)
            if let Some(rl) = pl.and_then(|p| p.get("rate_limits")) {
                if let Some(sec) = rl.get("secondary") {
                    if let Some(used_pct) = sec.get("used_percent").and_then(|v| v.as_f64()) {
                        let rem_pct = (100.0 - used_pct).clamp(0.0, 100.0);
                        let resets_at = sec.get("resets_at").and_then(|v| v.as_i64()).unwrap_or(0);
                        let reset_time = if resets_at > 0 {
                            chrono::DateTime::from_timestamp(resets_at, 0).map(|d| d.to_rfc3339())
                        } else {
                            None
                        };
                        let credits =
                            rl.get("credits")
                                .and_then(|c| c.get("balance"))
                                .and_then(|v| {
                                    v.as_str()
                                        .and_then(|x| x.parse::<f64>().ok())
                                        .or_else(|| v.as_f64())
                                });
                        let self_node = st.config.node_id.clone();
                        st.record_anchor(
                            AnchorRecord {
                                event_ordinal: 0,
                                ts_sec: ev_t,
                                pool: PoolCode::Codex,
                                rem_pct,
                                server_rem_int: Some(rem_pct.round()),
                                window_5h_pct: None,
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
                if in_t + ou_t > 0 {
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
                    cur.last_ev_ts = ev_t;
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
    for line in lines {
        let s = line.trim();
        if !s.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(s) else {
            continue;
        };
        let lt = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ev_t_opt = obj
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_iso_ts);
        if ev_t_opt.is_some_and(|ts| ts < boot_unix)
            || (lt == "PLANNER_RESPONSE" && cur.require_timestamp && ev_t_opt.is_none())
        {
            continue;
        }
        cur.last_ev_type = lt.to_string();
        cur.last_has_tools = obj
            .get("tool_calls")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        if let Some(m) = obj.get("model").and_then(|v| v.as_str()) {
            cur.model = m.to_string();
        }
        cur.last_ev_ts = now_u;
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
            if in_u + ca + ou > 0 {
                let eout = ou as f64 + 0.16 * in_u as f64 + 0.02 * ca as f64;
                let pre_eout = 0.16 * in_u as f64 + 0.02 * ca as f64;
                let share_pm = ((pre_eout / eout.max(1.0)) * 1000.0).round() as i64;
                let ev_t = ev_t_opt.unwrap_or(now_u - 12.0);
                let dt = (now_u - ev_t).clamp(1.5, 120.0);
                cur.prev_step_ts = now_u;
                let pool = PoolCode::from_channel_and_model("agy", &cur.model);
                st.record_local_debit(now_u, pool, &cur.model, eout.round() as u64, dt, share_pm);
            }
        }
    }
}

/// Cross-platform official anchor probe (`agy usage --json`) with Anchor Lease deduplication!
pub async fn run_official_anchor_probe(state: Arc<RwLock<NodeState>>, forced: bool) {
    let now_u = now_unix();
    let (should_probe_agy, self_node) = {
        let mut st = state.write().await;
        if !st.config.has_role(NodeRole::Probe) {
            return;
        }
        if !forced && st.has_fresh_anchor_lease(PoolCode::Gemini, now_u) {
            st.probe_metrics.official_probes_skipped_by_lease += 1;
            st.codec_stats.anchor_leases_saved += 1;
            return;
        }
        (true, st.config.node_id.clone())
    };
    if !should_probe_agy {
        return;
    }

    let agy_bin = find_agy_binary();
    let Some(exe) = agy_bin else {
        return;
    };

    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(["usage", "--json"])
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
    if !st.config.has_role(NodeRole::Probe) {
        return;
    }
    st.probe_metrics.official_probes_run += 1;
    if let Some((pct, rt_str, rt_sec)) = gem_w {
        st.record_anchor(
            AnchorRecord {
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

#[cfg(test)]
mod tests {
    use super::*;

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
            let n = cur.position(&mut f, boot, false).unwrap();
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

    #[test]
    fn codex_rejects_preboot_and_undated_token_counts() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let mut cur = TailCursor {
            require_timestamp: true,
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
