//! Free text is never trusted. Keep known diagnostic vocabulary and typed measurements.
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, net::IpAddr};

#[derive(Default, Serialize, Clone)]
pub struct RedactionReport {
    pub counts: BTreeMap<&'static str, u64>,
}
#[derive(Default)]
pub struct Redactor {
    pub report: RedactionReport,
    aliases: BTreeMap<(String, String), String>,
    peer: usize,
    host: usize,
}
pub(crate) const EVENTS: &[&str] = &[
    "storage.wal_sync_slow",
    "storage.lock_wait",
    "storage.lock_hold",
    "api.live",
    "api.history",
    "api.telemetry",
    "render.present_backpressure",
    "resource.cpu",
    "resource.memory",
    "resource.handles",
    "ipc.error",
    "node.start",
    "node.eco_unavailable",
    "storage.ledger_error",
    "mesh.bind_error",
    "api.server_error",
    "node.worker_error",
    "node.credits_error",
    "renderer.warn",
    "platform.warn",
    "renderer.info",
    "platform.info",
    "node.fatal",
    "node.shutdown",
    "log.error",
    "log.warn",
    "log.info",
    "log.debug",
    "renderer.error",
    "platform.error",
    "panic",
    "fatal_exit",
    "startup",
    "running",
    "shutdown",
    "storage",
    "probe",
    "ipc",
    "main",
    "tokio-runtime-worker",
    "node",
    "gpui",
    "ERROR",
    "WARN",
    "INFO",
    "DEBUG",
    "TRACE",
    "manual",
    "unknown",
];
fn sensitive(k: &str) -> bool {
    [
        "psk",
        "secret",
        "token",
        "password",
        "auth",
        "cookie",
        "credential",
        "proxy",
        "email",
        "user",
        "home",
        "path",
        "ssh",
        "command",
        "cmd",
        "host",
        "addr",
        "ip",
        "peer_id",
        "node_id",
        "account",
        "uid",
        "client_id",
        "device_id",
        "key_id",
        "access_key",
        "private_key",
        "login",
        "mail",
        "phone",
        "conversation",
        "api_key",
        "apikey",
        "args",
        "payload",
        "prompt",
        "message",
        "content",
    ]
    .iter()
    .any(|v| k.contains(v))
}
fn safe_value(k: &str, s: &str) -> bool {
    EVENTS.contains(&s)
        || (k == "file"
            && matches!(
                s,
                "main.rs"
                    | "lib.rs"
                    | "api.rs"
                    | "storage.rs"
                    | "mesh.rs"
                    | "state.rs"
                    | "probe.rs"
                    | "config.rs"
                    | "diagnostics.rs"
                    | "mod.rs"
            ))
        || matches!(s, "<redacted>" | "<redacted-proxy>")
        || (matches!(k, "id" | "session" | "incident" | "incident_id")
            && s.len() == 20
            && s.bytes().all(|c| c.is_ascii_hexdigit()))
        || (matches!(k, "ts" | "peak_ts")
            && chrono::DateTime::parse_from_rfc3339(s).is_ok()
            && s.len() <= 35)
        || (k == "version"
            && s.len() < 24
            && s.split('.').count() == 3
            && s.split('.').all(|p| p.parse::<u16>().is_ok()))
}
impl Redactor {
    fn hit(&mut self, k: &'static str) {
        *self.report.counts.entry(k).or_default() += 1
    }
    fn alias(&mut self, kind: &'static str, id: &str) -> String {
        self.hit(kind);
        let key = (kind.to_owned(), id.to_owned());
        if let Some(v) = self.aliases.get(&key) {
            return v.clone();
        }
        if self.aliases.len() >= 4096 || id.len() > 512 {
            return "<redacted>".into();
        }
        let n = if kind == "peer" {
            &mut self.peer
        } else {
            &mut self.host
        };
        *n += 1;
        let name = format!("{kind}-{n}");
        self.aliases.insert(key, name.clone());
        name
    }
    pub fn text(&mut self, s: &str) -> String {
        if safe_value("", s) {
            return s.into();
        }
        let lower = s.to_ascii_lowercase();
        if lower.contains("://") && s.contains('@') {
            self.hit("proxy");
            return if lower.starts_with("http://") {
                "http://<redacted-proxy>"
            } else {
                "<redacted-proxy>"
            }
            .into();
        }
        if let Ok(ip) = s.trim_matches(['[', ']']).parse::<IpAddr>() {
            return self.alias("host", &ip.to_string());
        }
        if let Ok(addr) = s.parse::<std::net::SocketAddr>() {
            return self.alias("host", &addr.ip().to_string());
        }
        if s.starts_with('/') || s.contains(":\\") || s.contains(":/") || s.starts_with("\\\\") {
            self.hit("path");
            return match lower.rsplit('.').next() {
                Some(ext @ ("json" | "toml" | "log" | "rs" | "jsonl" | "exe" | "dll" | "txt")) => {
                    format!("<path:{ext}>")
                }
                _ => "<path>".into(),
            };
        }
        self.hit(if lower.contains("bearer") || sensitive(&lower) {
            "credential"
        } else if s.contains('@') {
            "email"
        } else {
            "free_text"
        });
        "<redacted>".into()
    }
    pub fn sanitize(&mut self, v: &mut Value) {
        self.visit("", v, 0)
    }
    fn visit(&mut self, key: &str, v: &mut Value, depth: u8) {
        let k = key.to_ascii_lowercase();
        if depth >= 32 {
            *v = Value::Null;
            self.hit("depth");
            return;
        }
        if (k == "peer_id"
            || k == "node_id"
            || matches!(k.as_str(), "ip" | "addr" | "host" | "hostname"))
            && (v.is_string() || v.is_number())
        {
            let raw = v
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string());
            *v = self
                .alias(if k.ends_with("_id") { "peer" } else { "host" }, &raw)
                .into();
            return;
        }
        if sensitive(&k) {
            self.hit("sensitive_field");
            *v = "<redacted>".into();
            return;
        }
        match v {
            Value::Object(obj) => {
                let mut i = 0;
                for (key, mut item) in std::mem::take(obj) {
                    self.visit(&key, &mut item, depth + 1);
                    let name = if allowed_key(&key) {
                        key
                    } else {
                        self.hit("unknown_key");
                        i += 1;
                        format!("field_{i}")
                    };
                    obj.insert(name, item);
                }
            }
            Value::Array(a) => {
                for item in a {
                    self.visit("", item, depth + 1)
                }
            }
            Value::String(s) if !safe_value(key, s) => *s = self.text(s),
            _ => (),
        }
    }
}
// Dynamic map keys may themselves be user identifiers.
pub(crate) fn allowed_key(s: &str) -> bool {
    EVENTS.contains(&s)
        || matches!(
            s,
            "actual_ubp"
                | "remaining_pct"
                | "delta_pct"
                | "drop_x100"
                | "blocks"
                | "wire_bytes"
                | "eco_qos"
                | "ts"
                | "ts_sec"
                | "level"
                | "process"
                | "event"
                | "session"
                | "incident"
                | "incident_id"
                | "os_err"
                | "suppressed"
                | "suppressed_count"
                | "fields"
                | "count"
                | "peak"
                | "peak_us"
                | "peak_ts"
                | "value_us"
                | "reason"
                | "summary"
                | "kind"
                | "id"
                | "thread"
                | "stage"
                | "version"
                | "line"
                | "column"
                | "file"
                | "code"
                | "flight"
                | "rel_ms"
                | "aux"
                | "flags"
                | "trace"
                | "seconds"
                | "resources"
                | "metrics"
                | "max"
                | "p50"
                | "p95"
                | "p99"
                | "over_budget"
                | "errors"
                | "backoffs"
                | "cpu_x100"
                | "rss_kib"
                | "private_kib"
                | "handles"
                | "peak_latency_us"
                | "frames"
                | "duration_ms"
                | "latency_us"
                | "dropped_count"
                | "nested"
                | "detail"
                | "peer_id"
                | "node_id"
                | "ip"
                | "host"
                | "addr"
                | "path"
                | "email"
                | "user"
                | "token"
                | "secret"
                | "password"
                | "psk"
                | "proxy"
                | "cookie"
                | "auth"
                | "command"
                | "message"
                | "error"
                | "ok"
                | "enabled"
                | "total"
                | "sample_count"
                | "fps"
                | "frame_us"
                | "recording_remaining_sec"
                | "component"
                | "last"
                | "timestamp"
                | "value"
                | "budget_us"
                | "samples"
                | "cpu"
                | "memory"
                | "active"
                | "visible"
                | "width"
                | "height"
                | "size_bytes"
                | "calls"
                | "updated"
                | "pool"
                | "origin"
                | "mode"
                | "status"
                | "limit"
                | "delta"
                | "source"
                | "rate"
                | "window_sec"
                | "elapsed_ms"
                | "attempts"
                | "retries"
                | "bytes"
                | "rows"
                | "archive"
                | "l0"
                | "l1"
                | "l2"
        )
}
pub fn sanitize_log_message(_target: &str, msg: &str) -> String {
    Redactor::default().text(msg)
}
#[test]
fn recursive() {
    let mut v = serde_json::json!({"nested":[{"peer_id":"alice","node_id":"alice","ip":"::1","addr":"::1","cookie":"bad","innocent":"ssh alice@office","alice":"bad","mesh_psk":"bad","api_token":"bad"}]});
    let mut r = Redactor::default();
    r.sanitize(&mut v);
    assert_eq!(v["nested"][0]["node_id"], "peer-1");
    assert_eq!(v["nested"][0]["addr"], "host-1");
    for raw in ["alice", "bad", "::1"] {
        assert!(!v.to_string().contains(raw))
    }
    assert_eq!(r.text(r"C:\Users\alice\a.json"), "<path:json>");
    assert_eq!(r.text("http://alice:bad@box:80"), "http://<redacted-proxy>");
    for s in [
        "Bearer bad",
        "alice@box.org",
        "10.0.0.2",
        "/home/alice",
        "--psk bad",
    ] {
        assert!(!r.text(s).contains(s))
    }
}
