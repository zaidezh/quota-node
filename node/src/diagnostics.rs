//! Live, in-memory observations. Only static source labels and numeric/boolean
//! details are emitted by ingestion. Never serialize an entire config or link.
use crate::state::NodeState;
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::VecDeque, sync::Mutex};

const CAP: usize = 512;
#[derive(Serialize)]
struct LiveEvent {
    seq: u64,
    ts: f64,
    kind: &'static str,
    pool: Option<&'static str>,
    origin: String,
    summary: String,
    detail: Value,
}

#[derive(Default)]
struct Log {
    latest: u64,
    events: VecDeque<LiveEvent>,
}

#[derive(Default)]
pub struct EventRing(Mutex<Log>);

impl EventRing {
    pub fn push(
        &self,
        kind: &'static str,
        pool: Option<&'static str>,
        origin: &str,
        summary: &str,
        detail: Value,
    ) {
        let mut detail = detail;
        quota_observe::redact::Redactor::default().sanitize(&mut detail);
        let mut log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(seq) = log.latest.checked_add(1) else {
            return;
        };
        log.latest = seq;
        if log.events.len() == CAP {
            log.events.pop_front();
        }
        log.events.push_back(LiveEvent {
            seq,
            ts: crate::now_unix(),
            kind,
            pool,
            origin: origin.chars().take(64).collect(),
            summary: summary.chars().take(160).collect(),
            detail,
        });
    }

    pub fn query(
        &self,
        since_seq: Option<u64>,
        limit: usize,
        kind: Option<&str>,
        pool: Option<&str>,
    ) -> Value {
        let log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let matches = |e: &&LiveEvent| {
            kind.is_none_or(|k| k == e.kind) && pool.is_none_or(|p| Some(p) == e.pool)
        };
        let limit = limit.clamp(1, CAP);
        // Without a cursor show the newest page. A cursor always walks forward.
        let events: Vec<_> = if let Some(seq) = since_seq {
            log.events
                .iter()
                .filter(matches)
                .filter(|e| e.seq > seq)
                .take(limit)
                .collect()
        } else {
            let mut tail: Vec<_> = log
                .events
                .iter()
                .rev()
                .filter(matches)
                .take(limit)
                .collect();
            tail.reverse();
            tail
        };
        json!({"latest_seq":log.latest,"dropped_before_seq":log.events.front().map_or_else(||log.latest.saturating_add(1),|e|e.seq),"count":events.len(),"events":events})
    }
}

fn clean(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{200e}'|'\u{200f}')).collect()
}

fn profiles(raw: &str) -> String {
    let mut s = clean(raw);
    for name in ["USERPROFILE", "HOME"] {
        if let Ok(home) = std::env::var(name) {
            let home = home.trim_end_matches(['/', '\\']);
            if !home.is_empty() {
                let mut out = String::new();
                let mut offset = 0;
                for (idx, _) in s.match_indices(home) {
                    let end = idx + home.len();
                    if end == s.len() || s[end..].starts_with(['/', '\\']) {
                        out.push_str(&s[offset..idx]);
                        out.push_str("<user>");
                        offset = end;
                    }
                }
                out.push_str(&s[offset..]);
                s = out;
            }
        }
    }
    let normalized = s.replace('\\', "/").to_ascii_lowercase();
    let mut out = String::new();
    let mut offset = 0;
    for (index, _) in normalized.match_indices('/') {
        if index < offset {
            continue;
        }
        let tail = &normalized[index..];
        let len = if tail.starts_with("/users/") {
            7
        } else if tail.starts_with("/home/") {
            6
        } else {
            continue;
        };
        let start = index
            + len
            + normalized[index + len..]
                .bytes()
                .take_while(|&b| b == b'/')
                .count();
        let end = start
            + normalized[start..]
                .find(['/', '"', '\'', ':', ','])
                .unwrap_or(normalized.len() - start);
        if !matches!(
            &normalized[start..end],
            "" | "public" | "default" | "all users"
        ) {
            out.push_str(&s[offset..start]);
            out.push_str("<user>");
            offset = end;
        }
    }
    out.push_str(&s[offset..]);
    out
}

pub fn sanitize_path(raw: &str) -> String {
    profiles(raw).chars().take(256).collect()
}

// Ports are separated by the caller. Numeric dotted tokens are only
// addresses when they form a complete IPv4 literal.
fn is_host(token: &str) -> bool {
    let token = token.trim_end_matches('.');
    if token.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    let Some((prefix, suffix)) = token.rsplit_once('.') else {
        return false;
    };
    token.len() <= 253
        && (2..=63).contains(&suffix.len())
        && suffix.bytes().all(|b| b.is_ascii_alphabetic())
        && !matches!(
            suffix.to_ascii_lowercase().as_str(),
            "ms" | "kb" | "mb" | "gb" | "cr" | "pct" | "hz"
        )
        && prefix.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

pub fn sanitize_text(raw: &str) -> String {
    let input = profiles(&raw.replace(['\r', '\n', '\t'], " "));
    let mut out = String::new();
    let mut bearer = false;
    for part in input.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let word = part.trim_matches(|c: char| !c.is_alphanumeric());
        let hostname = word.split(['/', ':', '=', '(', ')']).any(is_host);
        if bearer
            || part.contains("://")
            || part.contains("sk-")
            || part
                .split_once("eyJ")
                .is_some_and(|(_, s)| s.matches('.').count() >= 2)
        {
            out.push_str("<redacted>");
        } else if part.contains('@') {
            out.push_str("<redacted-email>");
        } else if hostname {
            out.push_str("<redacted-host>");
        } else {
            out.push_str(part);
        }
        bearer = word
            .rsplit([':', '='])
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("bearer"));
    }
    out.chars().take(512).collect()
}

pub fn bundle(st: &NodeState, now: f64) -> Value {
    let cfg = &st.config;
    let m = &st.store.metrics;
    let fit = &st.fitter;
    let mut counts = json!({"verified":0,"calibrating":0,"drifted":0,"mixed":0,"prior":0});
    for profile in fit.profiles.values() {
        if let Some(n) = counts.get_mut(&profile.status) {
            *n = json!(n.as_u64().unwrap_or_default() + 1);
        }
    }
    let mut private = vec![
        cfg.cluster_psk.as_str(),
        &cfg.default_proxy,
        &cfg.node_id,
        &cfg.display_name,
        &cfg.ipc_endpoint,
        &cfg.reset_radar.local_state_path,
        &cfg.reset_radar.custom_feed_url,
        &cfg.api_bind,
        &cfg.mesh_ws_bind,
    ];
    for link in &cfg.links {
        private.extend([link.endpoint.as_str(), &link.peer_name, &link.proxy]);
        if let Some(cmd) = &link.remote_cmd {
            private.push(cmd);
        }
    }
    private.retain(|s| !s.is_empty());
    private.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
    private.dedup();
    let redact = |raw: &str| {
        let mut text = raw.replace(['\r', '\n', '\t'], " ");
        text = profiles(&text);
        for value in &private {
            if text.contains(value) {
                text = text.replace(value, "*");
            }
        }
        text
    };
    let scrub = |raw: &str| sanitize_text(&redact(raw));
    let mut online = 0usize;
    let links: Vec<_> = cfg
        .links
        .iter()
        .map(|link| {
            let stats = st.link_stats.get(&link.id);
            let up = stats.is_some_and(|s| {
                s.online && s.last_seen_unix > 0. && now - s.last_seen_unix < 150.
            });
            online += usize::from(up);
            json!({
                "transport": link.transport,
                "profile": link.profile,
                "enabled": link.enabled,
                "online": up,
                "rtt_ms": stats.and_then(|s| s.rtt_ms),
                "budget_tier": stats.map(|s| s.budget_tier).unwrap_or_default(),
                "monthly_actual_mb": stats.map_or(0., |s| s.monthly_actual_mb),
                "monthly_cap_mb": link.monthly_cap_mb,
                "tx_packets": stats.map_or(0, |s| s.tx_packets),
                "rx_packets": stats.map_or(0, |s| s.rx_packets),
                "last_error_sanitized": stats.and_then(|s| s.last_error.as_deref()).map(scrub)
            })
        })
        .collect();
    let mut recent = st.events.query(None, 64, None, None)["events"].take();
    if let Some(events) = recent.as_array_mut() {
        for event in events {
            for field in ["origin", "summary"] {
                event[field] = json!(scrub(event[field].as_str().unwrap_or_default()));
            }
        }
    }
    json!({
        "reset_radar": st.reset_radar.diagnostics(),
        "schema_version": 1,
        "generated_at": now,
        "node": {
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "roles": cfg.roles,
            "pace_window_sec": cfg.effective_pace_window_sec(),
            "anchor_lease_sec": cfg.anchor_lease_sec,
            "claude_auto_start_cycle": cfg.claude_auto_start_cycle,
            "eco_qos": cfg.eco_qos,
            "uptime_sec": (now - st.boot_unix).max(0.)
        },
        "storage": {
            "wal_size_bytes": m.wal_size_bytes,
            "wal_bytes_written_session": m.wal_bytes_written_session,
            "wal_records_buffered": m.wal_records_buffered,
            "wal_repaired_tail_bytes": m.wal_repaired_tail_bytes,
            "archive_block_count": m.archive_blocks.len(),
            "archive_total_compressed_bytes": m.archive_total_compressed_bytes,
            "archive_total_raw_est_bytes": m.archive_total_raw_est_bytes,
            "corrupt_archive_files": m.corrupt_archive_files.len(),
            "last_io_error": m.last_io_error.as_deref().map(scrub),
            "storage_fatal_error": m.storage_fatal_error.as_deref().map(scrub),
            "wal_path_redacted": sanitize_path(&redact(&m.wal_path))
        },
        "fitting": {
            "anchor_validation": NodeState::validation_summary(fit),
            "models": counts,
            "dirty_windows_rejected": fit.dirty_windows_rejected,
            "consensus_updates": fit.consensus_updates,
            "credits_ratio": st.cached_credit_summary()
        },
        "links": {
            "total": links.len(),
            "enabled": cfg.links.iter().filter(|l| l.enabled).count(),
            "online": online,
            "items": links
        },
        "recent_events": recent
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        codec::PoolCode,
        regression::{codex_debit, reading, TestDir},
    };

    #[test]
    fn bounded_events_and_forward_paging() {
        let log = EventRing::default();
        assert_eq!(log.query(None, 1, None, None)["dropped_before_seq"], 1);
        for n in 1..=520 {
            log.push(
                if n % 2 == 0 { "anchor" } else { "debit" },
                Some(if n % 3 == 0 { "claude" } else { "codex" }),
                "local",
                "accepted",
                json!({}),
            );
        }
        let all = log.query(None, 999, None, None);
        assert_eq!(all["count"], 512);
        assert_eq!(all["latest_seq"], 520);
        assert_eq!(all["dropped_before_seq"], 9);
        assert_eq!(log.query(None, 0, None, None)["events"][0]["seq"], 520);
        let page = log.query(Some(500), 2, Some("anchor"), Some("claude"));
        assert_eq!(page["count"], 2);
        assert_eq!(page["events"][0]["seq"], 504);
        assert_eq!(page["events"][1]["seq"], 510);
        assert_eq!(log.query(Some(520), 100, None, None)["count"], 0);
    }

    #[test]
    fn replay_is_silent() {
        let dir = TestDir::new();
        {
            let mut st = dir.boot();
            for (t, balance) in [(990., 500.), (999., 480.)] {
                let mut a = reading(PoolCode::Codex, t, 0.);
                a.credits = Some(balance);
                assert!(st.record_anchor(a, true, true));
            }
            codex_debit(&mut st, 1000., 1000);
            st.store.flush_wal().unwrap();
            for (kind, n) in [("anchor", 2), ("credits_drop", 1), ("debit", 1)] {
                assert_eq!(
                    st.events.query(None, 100, Some(kind), None)["count"],
                    n,
                    "{kind}"
                );
            }
        }
        let mut st = dir.boot();
        assert!(!st.uncompacted_debits.is_empty());
        assert_eq!(st.events.query(None, 100, None, None)["latest_seq"], 0);
        codex_debit(&mut st, 1001., 1000);
        assert_eq!(st.events.query(None, 100, None, None)["latest_seq"], 1);
    }

    #[test]
    fn redact_hosts_without_losing_measurements_or_versions() {
        let metrics = "57.50% 39.35 12.4ms 1.25ms 0.8.1 v0.8.1 20.MB 10.hz 256.1.2.3";
        assert_eq!(sanitize_text(metrics), metrics);
        for host in [
            "192.0.2.1",
            "10.0.0.1:8080",
            "api-2.example.org:443",
            "NODE.local",
        ] {
            assert_eq!(sanitize_text(host), "<redacted-host>", "{host}");
        }
    }

    #[test]
    fn profiles_tokens_controls_and_limits() {
        for path in [
            r"C:\Users\Alice\stuff",
            "/home/Alice/stuff",
            "/Users/Alice/stuff",
        ] {
            assert!(!sanitize_path(path).contains("Alice"));
            assert!(sanitize_text(path).contains("<user>"));
        }
        for user in ["Public", "Default", "All Users"] {
            let path = format!(r"C:\Users\{user}\docs");
            assert_eq!(sanitize_path(&path), path);
        }
        let clean=sanitize_text("Bearer secret eyJxyz.payload.signature sk-liveKey x@abc.com /home/bob/file\r\n\u{202e}");
        assert!(clean.contains("<redacted-email>"));
        for forbidden in [
            "secret", "eyJ", "payload", "liveKey", "x@", "bob", "\r", "\n", "\u{202e}",
        ] {
            assert!(!clean.contains(forbidden), "{clean}");
        }
        assert_eq!(sanitize_path(&"文".repeat(600)).chars().count(), 256);
        assert_eq!(sanitize_text(&"文".repeat(600)).chars().count(), 512);
    }
}

#[test]
fn nested_event_details_are_safe() {
    let ring = EventRing::default();
    ring.push(
        "anchor",
        None,
        "local",
        "accepted",
        json!({"nested":[{"psk":"private-value","note":"Bearer private-value","count":4}]}),
    );
    let events = ring.query(None, 10, None, None);
    assert!(!events.to_string().contains("private-value"));
    assert_eq!(events["events"][0]["detail"]["nested"][0]["count"], 4);
}
