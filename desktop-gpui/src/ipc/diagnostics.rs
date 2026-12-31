use super::*;
use crate::{motion::Mode, observe};
use quota_observe::{
    bundle::{self, BundleOptions},
    paths,
};
use serde_json::json;
use std::path::{Component, PathBuf, Prefix};

pub enum Action {
    Status,
    Record(bool),
    Export(Mode, bool),
    Open(Option<PathBuf>),
}
pub enum Reply {
    Status(Status),
    Recorded(Result<(), &'static str>),
    Exported(Result<Export, &'static str>),
    Opened(bool),
}
pub struct Status {
    pub error: Option<&'static str>,
    pub stalls: u64,
    pub errors: u64,
    pub crashes: u64,
    pub incidents: u64,
}
impl Status {
    fn from_health(v: &Value, error: Option<&'static str>) -> Self {
        let count = |k: &str| {
            v["health_summary"][k]
                .as_u64()
                .or_else(|| v[k].as_u64())
                .unwrap_or_default()
        };
        Self {
            error,
            stalls: count("stalls_24h"),
            errors: count("errors_24h"),
            crashes: count("crashes_24h"),
            incidents: count("incidents_24h"),
        }
    }
}
#[derive(Deserialize, Debug)]
pub struct Export {
    pub path: PathBuf,
    pub size_bytes: u64,
    #[serde(skip)]
    pub offline: bool,
}
pub fn reason(e: io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::TimedOut => "节点响应超时",
        io::ErrorKind::InvalidData => "节点拒绝请求或响应格式不兼容",
        io::ErrorKind::PermissionDenied => "没有访问权限",
        _ if e.raw_os_error() == Some(231) => "节点管道繁忙",
        _ => "节点离线或管道连接中断",
    }
}
fn checked(v: Value) -> io::Result<Value> {
    if v["ok"] == true {
        Ok(v)
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}
fn remaining(v: &Value) -> io::Result<u64> {
    v["recording_remaining_sec"]
        .as_u64()
        .map(|n| n.min(300))
        .ok_or(io::ErrorKind::InvalidData.into())
}
fn get_diagnostics_status() -> io::Result<Status> {
    let v = checked(get("/api/node/diagnostics/status")?)?;
    let seconds = remaining(&v)?;
    let local = observe::remaining();
    if seconds.abs_diff(local) > 1 || (seconds == 0) != (local == 0) {
        observe::record(seconds);
    }
    Ok(Status::from_health(&v, None))
}
fn post(endpoint: &str, path: &str, body: Value, timeout: u64) -> io::Result<Value> {
    let message = json!({"method":"POST","path":path,"body":body}).to_string() + "\n";
    checked(send_timeout(
        endpoint,
        &message,
        Duration::from_secs(timeout),
    )?)
}
fn set_diagnostics_record(duration_sec: Option<u64>, stop: bool) -> io::Result<()> {
    let body = if stop {
        json!({"stop":true})
    } else {
        json!({"duration_sec":duration_sec.unwrap_or(300).clamp(1,300)})
    };
    let seconds = remaining(&post(PIPE, "/api/node/diagnostics/record", body, 5)?)?;
    observe::record(seconds);
    Ok(())
}
fn export_diagnostics_bundle(gpui_snapshot: Value) -> io::Result<Export> {
    export_at(PIPE, gpui_snapshot)
}
fn export_at(endpoint: &str, gpui_snapshot: Value) -> io::Result<Export> {
    let result = post(
        endpoint,
        "/api/node/diagnostics/export",
        json!({"gpui_snapshot":gpui_snapshot}),
        30,
    );
    finish_export(result, &paths::diag_dir(None), gpui_snapshot)
}
fn finish_export(
    result: io::Result<Value>,
    root: &Path,
    mut snapshot: Value,
) -> io::Result<Export> {
    let (value, offline) = match result {
        Ok(v) => (v, false),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
            ) || matches!(e.raw_os_error(), Some(231 | 232 | 233)) =>
        {
            snapshot["node"]["active"] = false.into();
            (
                bundle::export_support_bundle(BundleOptions {
                    root,
                    output: None,
                    version: env!("CARGO_PKG_VERSION"),
                    flight: None,
                    config: Value::Null,
                    gpui_snapshot: Some(snapshot),
                })
                .map_err(|_| io::Error::other("local export failed"))?,
                true,
            )
        }
        Err(e) => return Err(e),
    };
    let mut file: Export =
        serde_json::from_value(checked(value)?).map_err(|_| io::ErrorKind::InvalidData)?;
    if file
        .path
        .extension()
        .is_none_or(|s| !s.eq_ignore_ascii_case("zip"))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    file.offline = offline;
    Ok(file)
}

fn local(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
        && !path
            .to_string_lossy()
            .chars()
            .skip(2)
            .any(|c| matches!(c, ':' | '\0' | '"'))
        && !path.components().any(|c| matches!(c, Component::ParentDir))
}
fn local_drive(letter: u8) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: root contains a drive letter and the NUL-terminated root separator.
    // Removable, fixed, optical and RAM drives only.
    matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 5 | 6)
}
fn open_directory(zip: Option<PathBuf>) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::{
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        core::w,
    };
    let dir = if let Some(file) = zip {
        if !local(&file)
            || file
                .extension()
                .is_none_or(|s| !s.eq_ignore_ascii_case("zip"))
            || !file.is_file()
        {
            return false;
        }
        let Some(parent) = file.parent() else {
            return false;
        };
        parent.to_owned()
    } else {
        let Ok(root) = std::path::absolute(paths::diag_dir(None)) else {
            return false;
        };
        root.join("logs")
    };
    if !local(&dir) || !dir.is_dir() {
        return false;
    }
    let Ok(resolved) = dir.canonicalize() else {
        return false;
    };
    let Some(Component::Prefix(prefix)) = resolved.components().next() else {
        return false;
    };
    if !matches!(prefix.kind(), Prefix::VerbatimDisk(d) | Prefix::Disk(d) if local_drive(d)) {
        return false;
    }
    let wide: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: only pass a NUL-terminated directory as lpFile, never arguments.
    unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            w!("open"),
            wide.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        ) as isize
            > 32
    }
}
pub fn run(action: Action) -> Reply {
    match action {
        Action::Status => Reply::Status(get_diagnostics_status().unwrap_or_else(|e| {
            Status::from_health(
                &bundle::health_summary(&paths::diag_dir(None)),
                Some(reason(e)),
            )
        })),
        Action::Record(stop) => {
            Reply::Recorded(set_diagnostics_record((!stop).then_some(300), stop).map_err(reason))
        }
        Action::Export(mode, online) => Reply::Exported(
            export_diagnostics_bundle(observe::gpui_snapshot(mode, online)).map_err(|e| {
                if e.kind() == io::ErrorKind::Other {
                    "诊断包写入失败"
                } else {
                    reason(e)
                }
            }),
        ),
        Action::Open(path) => Reply::Opened(open_directory(path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(data: Value) -> Value {
        let line = json!({"ok":true,"data":data}).to_string() + "\n";
        checked(parse(line.as_bytes()).unwrap()).unwrap()
    }

    #[test]
    fn status_reads_nested_and_flat_counters() {
        let v = response(
            json!({"ok":true,"diag_dir":"ignored","node_session":"ignored",
            "recording_remaining_sec":21,"errors_24h":7,"incidents_24h":3,
            "health_summary":{"stalls_24h":5,"crashes_24h":2},"flight":{}}),
        );
        let s = Status::from_health(&v, None);
        assert_eq!((s.stalls, s.crashes, s.errors, s.incidents), (5, 2, 7, 3));
        assert_eq!(remaining(&v).unwrap(), 21);
    }

    #[test]
    fn record_start_stop_and_invalid_replies() {
        for n in [0, 15, 300] {
            let v = response(json!({"ok":true,"recording_remaining_sec":n,"extra":true}));
            assert_eq!(remaining(&v).unwrap(), n);
        }
        assert!(remaining(&json!({"ok":true})).is_err());
        assert!(checked(json!({"ok":false,"error":"rejected"})).is_err());
    }

    #[test]
    fn export_reply_and_timeout_do_not_trigger_offline_write() {
        let v = response(
            json!({"ok":true,"path":"C:\\quota-support\\sample.zip","size_bytes":123,
            "health_summary":{},"redaction_report":{"counts":{}}}),
        );
        let file = finish_export(Ok(v), Path::new(""), Value::Null).unwrap();
        assert!(!file.offline);
        assert_eq!(file.size_bytes, 123);
        assert_eq!(file.path.file_name().unwrap(), "sample.zip");
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::InvalidData,
            io::ErrorKind::PermissionDenied,
        ] {
            assert_eq!(
                finish_export(Err(kind.into()), Path::new(""), Value::Null)
                    .unwrap_err()
                    .kind(),
                kind
            );
        }
    }

    #[test]
    fn directory_policy_rejects_remote_device_and_relative_paths() {
        assert!(local(Path::new(r"D:\diagnostics\logs")));
        for p in [
            r"\\server\logs",
            r"\\?\C:\logs",
            r"C:logs",
            r"C:\logs:foo",
            r"..\logs",
            "file:///logs",
            "https://example.org",
        ] {
            assert!(!local(Path::new(p)));
        }
    }

    #[test]
    fn offline_bundle_in_isolated_environment() {
        use std::process::Command;
        // A separate test process avoids mutating the parallel test runner's environment,
        // panic hook or global logger. Never contact the installed daemon.
        const CHILD: &str = "QUOTA_GPUI_TEST_EXPORT_ROOT";
        if let Some(dir) = std::env::var_os(CHILD) {
            let root = paths::diag_dir(None);
            assert_eq!(root, PathBuf::from(dir).join("Diagnostics"));
            paths::prepare(&root).unwrap();
            let entry = json!({
                "ts": quota_observe::timestamp(), "event": "ipc.error",
                "level": "ERROR", "fields": {"token": "fixture-secret"}
            });
            fs::write(root.join("logs/node.jsonl"), entry.to_string()).unwrap();
            observe::init();
            observe::running();
            observe::record(300);
            assert!(observe::remaining() > 0);
            observe::record(0);
            assert_eq!(observe::remaining(), 0);
            for _ in 0..200 {
                observe::frame(Duration::from_micros(5000), Mode::Fluid);
            }
            let mut worker = observe::FrameWorker::default();
            worker.drain();
            let snapshot = observe::gpui_snapshot(Mode::Fluid, true);
            assert_eq!(snapshot["frame_us"]["p50"], 5000);
            assert_eq!(snapshot["frame_us"]["p95"], 5000);
            assert_eq!(snapshot["fps"], 200);
            for _ in 0..3 {
                observe::frame(Duration::from_millis(10), Mode::Fluid);
            }
            worker.drain();
            observe::stall(2, 101, true);
            observe::stall(2, 501, false);
            let measured = observe::gpui_snapshot(Mode::Fluid, true);
            assert_eq!(measured["gpui"]["total"], 1);
            assert_eq!(measured["gpui"]["over_budget"], 1);
            // Frame drops and long UI stages have independent incident cooldowns.
            let start = Instant::now();
            while fs::read_dir(root.join("incidents"))
                .unwrap()
                .flatten()
                .filter(|e| e.path().join("snapshot.json").is_file())
                .count()
                < 2
            {
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(10));
            }
            quota_observe::panic::record_fatal_exit(
                "gpui",
                "0.9.0",
                &quota_observe::id(),
                &root,
                1,
                "startup",
            );
            let pipe = format!(r"\\.\pipe\quota-gpui-missing-{}", quota_observe::id());
            let file = export_at(&pipe, snapshot).unwrap();
            assert!(file.offline);
            assert_eq!(fs::metadata(&file.path).unwrap().len(), file.size_bytes);
            observe::shutdown();
            return;
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(quota_observe::id());
        fs::create_dir_all(&dir).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ipc::diagnostics::tests::offline_bundle_in_isolated_environment",
            ])
            .env(CHILD, &dir)
            .env("QUOTA_OBSERVE_DIR", dir.join("Diagnostics"))
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
        let verify = Command::new("python")
            .args([
                "-I",
                "-B",
                "-c",
                r#"
import sys, json, pathlib, zipfile
archive, = pathlib.Path(sys.argv[1]).glob('quota-support/*.zip')
with zipfile.ZipFile(archive) as z:
    assert z.testzip() is None
    read = lambda name: json.loads(z.read(name))
    manifest = read('manifest.json')
    assert manifest['node_online'] is False and manifest['gpui_snapshot_present']
    assert read('health-summary.json')['errors_24h'] >= 1
    assert read('redaction-report.json')['counts']
    assert z.read('logs/node.jsonl') and z.read('logs/gpui.jsonl')
    assert read('crashes/panic-summary.json')
    assert len(read('incidents/recent-incidents.json')) == 2
    snap = read('performance/gpui.json')
    assert snap['node']['active'] is False and snap['fps'] == 200
    assert len(snap['session']) == 20 and snap['flight']['sample_count'] >= 200
    assert all(b'fixture-secret' not in z.read(n) for n in z.namelist())
"#,
            ])
            .arg(&dir)
            .output()
            .unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(
            verify.status.success(),
            "{}",
            String::from_utf8_lossy(&verify.stderr)
        );
    }
}
