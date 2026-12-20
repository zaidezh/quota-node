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
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, RwLock};

const FORBIDDEN_FILES: &[&str] = &["auth.json", ".credentials.json", "cookies", "cookies.sqlite"];

#[derive(Default)]
struct TailCursor {
    offset: u64,
    /// Incomplete-line byte buffer so partial JSONL writes never lose events (P1-10!)
    pending_bytes: Vec<u8>,
    model: String,
    last_ev_type: String,
    last_has_tools: bool,
    last_ev_ts: f64,
    prev_step_ts: f64,
    /// Stable flight start timestamp (never reset on subsequent activity! P1-28)
    flight_started_at: f64,
}

/// Extract only complete `\n`-terminated UTF-8 lines, buffering any trailing partial line in `cur.pending_bytes`!
fn extract_complete_lines(chunk: &[u8], pending: &mut Vec<u8>) -> Vec<String> {
    pending.extend_from_slice(chunk);
    let mut lines = Vec::new();
    while let Some(nl) = pending.iter().position(|&b| b == b'\n') {
        let line_bytes: Vec<u8> = pending.drain(..=nl).collect();
        let s = String::from_utf8_lossy(&line_bytes).trim().to_string();
        if !s.is_empty() {
            lines.push(s);
        }
    }
    // Safety cap against pathological non-newline binary files
    if pending.len() > 2 * 1024 * 1024 {
        pending.clear();
    }
    lines
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn is_forbidden(name: &str) -> bool {
    let low = name.to_lowercase();
    FORBIDDEN_FILES.iter().any(|f| low == *f) || low.contains("credential") || low.contains("cookie")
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
    let agy_conv = home.join(".gemini").join("antigravity").join("conversations");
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
    // Seed existing recent files at EOF so boot never replays old logs!
    seed_recent_files_at_eof(&home, &mut cursors);

    let mut active_files: Vec<PathBuf> = Vec::new();
    let mut last_official_probe = 0.0f64;

    // Kick an initial official anchor probe shortly after startup if Probe role is enabled
    {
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
            continue;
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
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let size = meta.len();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);

            let is_codex = fname.starts_with("rollout-") && fname.ends_with(".jsonl");
            let boot_unix = state.read().await.boot_unix;
            let cur = cursors.entry(path.clone()).or_insert_with(|| {
                // P0-04: If an old conversation file (>48h/24h old) is reopened after boot, do NOT replay
                // its pre-boot history from byte 0 as present-day usage!
                let created_before_boot = meta
                    .created()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64() < boot_unix - 10.0)
                    .unwrap_or(size > 4096);
                let init_offset = if created_before_boot && size > 65536 {
                    // Start near tail (skip old pre-boot history; parse_codex_lines also enforces ev_ts >= boot_unix - 120)
                    size.saturating_sub(32768)
                } else {
                    0
                };
                TailCursor {
                    offset: init_offset,
                    model: if is_codex {
                        "gpt-5".to_string()
                    } else {
                        "gemini-2.5-pro".to_string()
                    },
                    last_ev_ts: now_u,
                    flight_started_at: now_u,
                    ..Default::default()
                }
            });

            if size < cur.offset {
                cur.offset = 0;
                cur.pending_bytes.clear();
            }
            if size > cur.offset {
                if let Ok(mut fh) = File::open(&path) {
                    if fh.seek(SeekFrom::Start(cur.offset)).is_ok() {
                        let mut buf = Vec::new();
                        if fh.read_to_end(&mut buf).is_ok() {
                            bytes_read_batch += buf.len() as u64;
                            cur.offset += buf.len() as u64;
                            let lines = extract_complete_lines(&buf, &mut cur.pending_bytes);
                            if !lines.is_empty() {
                                let mut st = state.write().await;
                                if is_codex {
                                    parse_codex_lines(&lines, cur, now_u, boot_unix, &mut st);
                                } else {
                                    parse_agy_lines(&lines, cur, now_u, boot_unix, &mut st);
                                }
                            }
                        }
                    }
                }
            }

            let latest_act = mtime.max(cur.last_ev_ts).max(cur.prev_step_ts);
            let age = now_u - latest_act;

            if is_codex {
                let open = cur.last_ev_type != "event_msg:task_complete"
                    && cur.last_ev_type != "event_msg:turn_aborted";
                if open && (0.0..=35.0).contains(&age) {
                    if cur.flight_started_at <= 0.0 || now_u - cur.flight_started_at > 600.0 {
                        cur.flight_started_at = latest_act;
                    }
                    let self_node = state.read().await.config.node_id.clone();
                    new_flights.push(ActiveFlight {
                        flight_id: format!("local:codex:{}", fname),
                        origin_node: self_node,
                        is_local: true,
                        pool: PoolCode::Codex,
                        channel: "codex".to_string(),
                        model: cur.model.clone(),
                        started_at: cur.flight_started_at,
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
                    if cur.flight_started_at <= 0.0 || now_u - cur.flight_started_at > 600.0 {
                        cur.flight_started_at = latest_act;
                    }
                    let pool = PoolCode::from_channel_and_model("agy", &cur.model);
                    let self_node = state.read().await.config.node_id.clone();
                    new_flights.push(ActiveFlight {
                        flight_id: format!("local:agy:{}", path.to_string_lossy()),
                        origin_node: self_node,
                        is_local: true,
                        pool,
                        channel: "agy".to_string(),
                        model: cur.model.clone(),
                        started_at: cur.flight_started_at,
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
            st.update_local_flights(now_u, new_flights);
        }

        // Trigger official anchor probe on forced refresh or adaptive interval (subject to Anchor Lease dedup!)
        let probe_iv = if !active_files.is_empty() { 25.0 } else { 120.0 };
        if forced_refresh || (now_u - last_official_probe >= probe_iv) {
            last_official_probe = now_u;
            let st_clone = state.clone();
            tokio::spawn(async move {
                run_official_anchor_probe(st_clone, forced_refresh).await;
            });
        }
    }
}

fn seed_recent_files_at_eof(home: &Path, cursors: &mut HashMap<PathBuf, TailCursor>) {
    let now_u = now_unix();
    if let Ok(rd) = fs::read_dir(home) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with(".codex") {
                seed_dir_eof(&ent.path().join("sessions"), 0, now_u, true, cursors);
            }
        }
    }
    let brain = home.join(".gemini").join("antigravity").join("brain");
    if let Ok(rd) = fs::read_dir(&brain) {
        for ent in rd.flatten() {
            let tr = ent
                .path()
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if let Ok(meta) = fs::metadata(&tr) {
                let mt = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                if now_u - mt < 86400.0 {
                    cursors.insert(
                        tr,
                        TailCursor {
                            offset: meta.len(),
                            model: "gemini-2.5-pro".to_string(),
                            last_ev_ts: mt,
                            ..Default::default()
                        },
                    );
                }
            }
        }
    }
}

fn seed_dir_eof(
    dir: &Path,
    depth: usize,
    now_u: f64,
    is_codex: bool,
    cursors: &mut HashMap<PathBuf, TailCursor>,
) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            seed_dir_eof(&p, depth + 1, now_u, is_codex, cursors);
            continue;
        }
        let name = ent.file_name().to_string_lossy().to_string();
        if is_codex && name.starts_with("rollout-") && name.ends_with(".jsonl") {
            if let Ok(meta) = ent.metadata() {
                let mt = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                if now_u - mt < 48.0 * 3600.0 {
                    cursors.insert(
                        p,
                        TailCursor {
                            offset: meta.len(),
                            model: "gpt-5".to_string(),
                            last_ev_ts: mt,
                            ..Default::default()
                        },
                    );
                }
            }
        }
    }
}

fn parse_codex_lines(lines: &[String], cur: &mut TailCursor, now_u: f64, boot_unix: f64, st: &mut NodeState) {
    for line in lines {
        let s = line.trim();
        if !s.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(s) else {
            continue;
        };
        let ot = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let pl = obj.get("payload");
        let pt = pl
            .and_then(|p| p.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        cur.last_ev_type = if pt.is_empty() {
            ot.to_string()
        } else {
            format!("{ot}:{pt}")
        };
        let ev_ts_opt = obj
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(parse_iso_ts);
        if let Some(ts) = ev_ts_opt {
            if ts > cur.last_ev_ts {
                cur.last_ev_ts = ts;
            }
        }
        if ot == "turn_context" {
            if let Some(m) = pl.and_then(|p| p.get("model")).and_then(|v| v.as_str()) {
                cur.model = m.to_string();
            }
        } else if ot == "event_msg" && pt == "token_count" {
            // P0-04: Skip historical pre-boot records when reopening an older conversation file!
            let ev_t = ev_ts_opt.unwrap_or(now_u);
            if ev_ts_opt.is_some() && ev_t < boot_unix - 120.0 {
                continue;
            }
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
                        let credits = rl
                            .get("credits")
                            .and_then(|c| c.get("balance"))
                            .and_then(|v| v.as_str().and_then(|x| x.parse::<f64>().ok()).or_else(|| v.as_f64()));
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
                let ou_t = lu.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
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

fn parse_agy_lines(lines: &[String], cur: &mut TailCursor, now_u: f64, boot_unix: f64, st: &mut NodeState) {
    for line in lines {
        let s = line.trim();
        if !s.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(s) else {
            continue;
        };
        let lt = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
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
            let ev_t_opt = obj
                .get("created_at")
                .and_then(|v| v.as_str())
                .and_then(parse_iso_ts);
            // P0-04: Skip pre-boot historical responses when reopening an old transcript!
            if let Some(ev_t) = ev_t_opt {
                if ev_t < boot_unix - 120.0 {
                    continue;
                }
            }
            let in_u = obj.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
            let ca = obj
                .get("cache_read_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let ou = obj.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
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
    fn test_partial_jsonl_line_buffering() {
        let mut pending = Vec::new();
        // First write is split mid-JSON without newline
        let l1 = extract_complete_lines(br#"{"type":"event_msg","val":1"#, &mut pending);
        assert!(l1.is_empty());
        // Second write completes the first line and starts a second partial line
        let l2 = extract_complete_lines(b"}\n{\"type\":\"second\"", &mut pending);
        assert_eq!(l2, vec![r#"{"type":"event_msg","val":1}"#]);
        // Third write finishes the second line
        let l3 = extract_complete_lines(b",\"ok\":true}\n", &mut pending);
        assert_eq!(l3, vec![r#"{"type":"second","ok":true}"#]);
        assert!(pending.is_empty());
    }
}

fn find_agy_binary() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let p = home_dir().join("AppData").join("Local").join("agy").join("bin").join("agy.EXE");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        for dir in path_env.split(sep) {
            for name in if cfg!(windows) { &["agy.EXE", "agy.exe"][..] } else { &["agy"][..] } {
                let c = PathBuf::from(dir).join(name);
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    None
}
