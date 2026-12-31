use crate::{paths, redact::Redactor, zip_store};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

pub struct BundleOptions<'a> {
    pub root: &'a Path,
    pub output: Option<&'a Path>,
    pub version: &'a str,
    pub flight: Option<Value>,
    pub config: Value,
    pub gpui_snapshot: Option<Value>,
}
fn read(p: &Path, max: u64) -> Option<Vec<u8>> {
    if p.is_symlink() || !p.is_file() || p.metadata().ok()?.len() > max {
        return None;
    }
    let mut b = Vec::new();
    fs::File::open(p).ok()?.take(max).read_to_end(&mut b).ok()?;
    Some(b)
}
fn recent(v: &Value) -> bool {
    v["ts"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|ts| (0..86400).contains(&(chrono::Utc::now().timestamp() - ts.timestamp())))
}
type Files = Vec<(String, Vec<u8>)>;
fn put(files: &mut Files, name: &str, v: &Value) {
    files.push((name.into(), v.to_string().into_bytes()))
}
fn collect(root: &Path, r: &mut Redactor, files: &mut Files, include_files: bool) -> Value {
    let mut counts = [0u64; 4];
    for process in ["node", "gpui"] {
        let mut out = Vec::new();
        for suffix in [".2", ".1", ""] {
            let dir = root.join("logs");
            if dir.is_symlink() {
                continue;
            }
            let Some(data) = read(&dir.join(format!("{process}{suffix}.jsonl")), 1024 * 1024)
            else {
                continue;
            };
            for line in data.split(|b| *b == b'\n') {
                let Ok(mut v) = serde_json::from_slice::<Value>(line) else {
                    continue;
                };
                if !v.is_object() {
                    continue;
                }
                if recent(&v) {
                    let n = 1u64.saturating_add(v["suppressed"].as_u64().unwrap_or_default());
                    let mut add = |i: usize| counts[i] = counts[i].saturating_add(n);
                    if v["level"] == "ERROR" {
                        add(0)
                    }
                    match v["event"].as_str() {
                        Some("storage.wal_sync_slow") => add(1),
                        Some("ipc.error") => add(2),
                        Some(
                            "render.present_backpressure"
                            | "api.live"
                            | "api.history"
                            | "api.telemetry"
                            | "storage.lock_wait"
                            | "storage.lock_hold",
                        ) => add(3),
                        _ => (),
                    }
                }
                if !include_files {
                    continue;
                }
                r.sanitize(&mut v);
                out.extend(v.to_string().as_bytes());
                out.push(b'\n')
            }
        }
        if process == "node" || !out.is_empty() {
            files.push((format!("logs/{process}.jsonl"), out))
        }
    }
    let mut reports = [0u64; 2];
    for (index, dir, name) in [
        (0, "incidents", "incidents/recent-incidents.json"),
        (1, "crashes", "crashes/panic-summary.json"),
    ] {
        let mut items = vec![];
        let mut sources = paths::entries(&root.join(dir));
        // Last reports are mirrors, but may be the only surviving copy.
        sources.sort_by_key(|p| !(p.ends_with("node-last.json") || p.ends_with("gpui-last.json")));
        let mut seen = std::collections::HashSet::new();
        for mut p in sources.into_iter().rev() {
            if index == 0 && p.is_dir() {
                p.push("snapshot.json")
            }
            if p.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Some(bytes) = read(&p, if index == 0 { 512 * 1024 } else { 65536 }) else {
                continue;
            };
            if index == 1 && !seen.insert(zip_store::crc32(&bytes)) {
                continue;
            }
            if let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) {
                if !v.is_object() {
                    continue;
                }
                if recent(&v) {
                    reports[index] += 1
                }
                if include_files {
                    r.sanitize(&mut v);
                    items.push(v);
                } else {
                    items.push(Value::Null)
                }
                if items.len() == if index == 0 { 5 } else { 8 } {
                    break;
                }
            }
        }
        put(files, name, &Value::Array(items))
    }
    reports[0] = reports[0].max(crate::counts::total(root, "incidents"));
    reports[1] = reports[1].max(crate::counts::total(root, "crashes"));
    counts[0] = counts[0].max(crate::counts::total(root, "errors"));
    json!({"incidents_24h":reports[0],"crashes_24h":reports[1],"errors_24h":counts[0],"slow_wal_24h":counts[1],"ipc_errors_24h":counts[2],"stalls_24h":counts[3]})
}
pub fn health_summary(root: &Path) -> Value {
    collect(root, &mut Redactor::default(), &mut vec![], false)
}
fn destination(root: &Path, output: Option<&Path>) -> io::Result<PathBuf> {
    let path = match output {
        Some(p) => std::path::absolute(p)?,
        None => {
            let dir = root.with_file_name("quota-support");
            fs::create_dir_all(&dir)?;
            dir.join(format!(
                "quota-support-{}-{}.zip",
                chrono::Utc::now().format("%Y%m%d-%H%M%S"),
                crate::id()
            ))
        }
    };
    if !path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("zip"))
    {
        return Err(io::Error::other("expected .zip output"));
    }
    #[cfg(windows)]
    if path.to_string_lossy().starts_with(['\\', '/'])
        || path.to_string_lossy().chars().skip(2).any(|c| c == ':')
    {
        return Err(io::Error::other("expected local file"));
    }
    Ok(path)
}
pub fn export_support_bundle(options: BundleOptions) -> io::Result<Value> {
    let BundleOptions {
        root,
        output,
        version,
        flight,
        config,
        gpui_snapshot,
    } = options;
    let path = destination(root, output)?;
    let mut r = Redactor::default();
    let mut files=vec![("README.txt".into(),"本包已自动脱敏，可直接附到 GitHub Issue。分享前请检查内容。\r\nAutomatically redacted local diagnostics. Review and attach this ZIP to your GitHub Issue.\r\n".as_bytes().to_vec())];
    let health = collect(root, &mut r, &mut files, true);
    put(&mut files, "health-summary.json", &health);
    let mut env = json!({"version":version});
    r.sanitize(&mut env);
    env["os"] = std::env::consts::OS.into();
    env["arch"] = std::env::consts::ARCH.into();
    env["logical_cpus"] = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .into();
    put(&mut files, "environment.json", &env);
    let mut cfg = json!({});
    for key in [
        "eco_qos",
        "pace_window_sec",
        "anchor_lease_sec",
        "links_count",
        "http_enabled",
        "ipc_enabled",
    ] {
        if config[key].is_boolean() || config[key].is_number() {
            cfg[key] = config[key].clone()
        }
    }
    put(&mut files, "config-summary.json", &cfg);
    let online = flight.is_some();
    let mut perf = flight.unwrap_or_else(|| json!({"seconds":[],"resources":[],"trace":[]}));
    r.sanitize(&mut perf);
    let mut csv = String::from("ts_sec,cpu_x100,rss_kib,private_kib,handles,peak_latency_us\r\n");
    for row in perf["resources"].as_array().into_iter().flatten() {
        let values = [
            "ts_sec",
            "cpu_x100",
            "rss_kib",
            "private_kib",
            "handles",
            "peak_latency_us",
        ]
        .map(|k| row[k].as_u64().unwrap_or_default().to_string());
        csv.push_str(&values.join(","));
        csv.push_str("\r\n")
    }
    files.push(("performance/resources.csv".into(), csv.into_bytes()));
    put(&mut files, "performance/flight.json", &perf);
    let gpui = gpui_snapshot.is_some();
    if let Some(mut v) = gpui_snapshot {
        r.sanitize(&mut v);
        put(&mut files, "performance/gpui.json", &v)
    }
    let report = json!(r.report);
    put(&mut files, "redaction-report.json", &report);
    let mut names: Vec<_> = files.iter().map(|(n, _)| n.clone()).collect();
    names.push("manifest.json".into());
    put(
        &mut files,
        "manifest.json",
        &json!({"format_version":1,"exported_at":crate::timestamp(),"node_online":online,"gpui_snapshot_present":gpui,"files":names}),
    );
    let mut f = fs::File::create_new(&path)?;
    if let Err(e) = zip_store::write_zip(&mut f, &files) {
        drop(f);
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    let size = f.metadata()?.len();
    Ok(
        json!({"ok":true,"path":path,"size_bytes":size,"health_summary":health,"redaction_report":report}),
    )
}

#[test]
fn offline_export_rechecks_untrusted_files() {
    let root = std::env::temp_dir().join(crate::id());
    paths::prepare(&root).unwrap();
    let raw = json!({"ts":crate::timestamp(),"level":"ERROR","event":"ipc.error","fields":{"peer_id":"mock-peer","token":"mock-psk","home":"/home/mock-user","message":"Bearer mock-key","nested":[{"email":"mock@example.org","ip":"2001:db8::19","host":"fake-host","cmd":"ssh mock-user","proxy":"http://name:pass@fake-host:1080","local":r"C:\Users\mock-user\file.json","mock-user":"private-text"}]}});
    std::fs::write(
        root.join("logs/node.jsonl"),
        format!("{raw}\nmalformed mock-key\n"),
    )
    .unwrap();
    std::fs::write(root.join("logs/gpui.jsonl"), raw.to_string()).unwrap();
    std::fs::write(root.join("crashes/node-last.json"), raw.to_string()).unwrap();
    std::fs::write(root.join("incidents/old.json"), raw.to_string()).unwrap();
    let output = root.join("support.zip");
    let reply = export_support_bundle(BundleOptions {
        root: &root,
        output: Some(&output),
        version: "0.9.0",
        config: json!({"cluster_psk":"mock-psk","eco_qos":true}),
        flight: None,
        gpui_snapshot: Some(raw),
    })
    .unwrap();
    assert_eq!(reply["health_summary"]["errors_24h"], 2);
    assert_eq!(reply["health_summary"]["crashes_24h"], 1);
    let interpreter = if cfg!(windows) { "python" } else { "python3" };
    let result=std::process::Command::new(interpreter).args(["-X","utf8","-c",r#"
import json, sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as z:
    assert z.testzip() is None
    manifest=json.loads(z.read('manifest.json'))
    assert manifest['node_online'] is False and manifest['gpui_snapshot_present']
    assert sorted(manifest['files']) == sorted(z.namelist())
    assert json.loads(z.read('config-summary.json')) == {'eco_qos': True}
    assert json.loads(z.read('logs/node.jsonl'))['fields']['peer_id']=='peer-1'
    assert json.loads(z.read('performance/gpui.json'))['fields']['peer_id']=='peer-1'
    for name in z.namelist():
        text=z.read(name).decode()
        for private in ['mock-', 'mock@', 'fake-host', '2001:db8', 'private-text', '/home/', 'Users', 'name:pass', chr(0xfffd)]:
            assert private not in text,(name,private)
"#]).arg(&output).status().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(result.success())
}
