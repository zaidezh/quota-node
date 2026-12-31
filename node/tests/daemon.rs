//! Black-box checks with isolated configuration, credentials-free fixtures and no TCP listener.
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::{sleep, timeout},
};

struct Fixture {
    dir: PathBuf,
    endpoint: String,
}
impl Fixture {
    fn new() -> Self {
        let id = rand::random::<u64>();
        let dir = std::env::temp_dir().join(format!("qnode-{id}"));
        fs::create_dir(&dir).unwrap();
        #[cfg(windows)]
        let endpoint = format!(r"\\.\pipe\qnode-test-{id}");
        #[cfg(unix)]
        let endpoint = dir.join("test.sock").to_string_lossy().into_owned();
        let settings = json!({"node_id":"test","display_name":"test","data_dir":dir,"ipc_endpoint":endpoint,"roles":[]});
        fs::write(dir.join("node.toml"), toml::to_string(&settings).unwrap()).unwrap();
        Self { dir, endpoint }
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quota-node"));
        cmd.arg("--config")
            .arg(self.dir.join("node.toml"))
            .env("USERPROFILE", &self.dir)
            .env("HOME", &self.dir)
            .env("QUOTA_OBSERVE_DIR", self.dir.join("diagnostics"))
            .env("PATH", &self.dir)
            .kill_on_drop(true);
        cmd
    }
    async fn ipc(&self, req: Value) -> Value {
        timeout(Duration::from_secs(8), async {
            loop {
                #[cfg(windows)]
                let stream =
                    tokio::net::windows::named_pipe::ClientOptions::new().open(&self.endpoint);
                #[cfg(unix)]
                let stream = tokio::net::UnixStream::connect(&self.endpoint).await;
                if let Ok(mut conn) = stream {
                    conn.write_all(format!("{req}\n").as_bytes()).await.unwrap();
                    let mut line = String::new();
                    BufReader::new(conn).read_line(&mut line).await.unwrap();
                    return serde_json::from_str(&line).unwrap();
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("daemon IPC timed out")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn corrupt_wal_fails_before_worker_startup() {
    let fx = Fixture::new();
    let wal = fx.dir.join("wal.qlog");
    fs::write(&wal, b"bad").unwrap();
    let out = timeout(Duration::from_secs(8), fx.command().output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&out.stderr).contains("wal.qlog magic"));
    assert_eq!(fs::read(&wal).unwrap(), b"bad");
}

#[tokio::test]
async fn live_ipc_probe_toggle_and_stdio_bridge() {
    let fx = Fixture::new();
    let sessions = fx.dir.join(".codex").join("sessions");
    let mut daemon = fx.command().stderr(Stdio::null()).spawn().unwrap();
    let telemetry = json!({"method":"GET","path":"/api/node/telemetry"});
    assert_eq!(fx.ipc(telemetry.clone()).await["ok"], true);
    let rejected = fx
        .ipc(json!({"method":"PUT","path":"/api/node/config","body":{"roles":["invalid"]}}))
        .await;
    assert_eq!(rejected["ok"], false);
    assert!(rejected["error"].is_string());
    let mut bridge = fx
        .command()
        .arg("--stdio-peer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(bridge.stdout.take().unwrap()).lines();
    let handshake = timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(handshake.starts_with("QW1:"));
    drop(bridge.stdin.take());
    assert!(timeout(Duration::from_secs(5), bridge.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert!(daemon.try_wait().unwrap().is_none());
    let roles = |r: Vec<&str>| json!({"method":"PUT","path":"/api/node/config","body":{"roles":r}});
    fs::create_dir_all(&sessions).unwrap();
    assert_eq!(fx.ipc(roles(vec!["probe"])).await["ok"], true);
    let path = sessions.join("rollout-test.jsonl");
    let write = || {
        use std::io::Write;
        let line = json!({"timestamp":chrono::Utc::now().to_rfc3339(),"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"output_tokens":100}}}});
        writeln!(
            fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&path)
                .unwrap(),
            "{line}"
        )
        .unwrap();
    };
    write();
    let live = json!({"method":"GET","path":"/live"});
    timeout(Duration::from_secs(6), async {
        loop {
            if fx.ipc(live.clone()).await["data"]["codex"]["calls_1h"] == 1 {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("probe did not start");
    assert_eq!(fx.ipc(roles(vec![])).await["ok"], true);
    write();
    sleep(Duration::from_millis(350)).await;
    assert_eq!(fx.ipc(live).await["data"]["codex"]["calls_1h"], 1);
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn daemon_disconnect_exits_bridge_with_open_stdin() {
    let fx = Fixture::new();
    let mut daemon = fx.command().stderr(Stdio::null()).spawn().unwrap();
    assert_eq!(
        fx.ipc(json!({"method":"GET","path":"/live"})).await["ok"],
        true
    );
    let mut bridge = fx
        .command()
        .arg("--stdio-peer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Child::wait closes stdin if it still owns the handle.
    let keep_open = bridge.stdin.take().unwrap();
    let mut lines = BufReader::new(bridge.stdout.take().unwrap()).lines();
    assert!(timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .starts_with("QW1:"));
    daemon.kill().await.unwrap();
    assert!(timeout(Duration::from_secs(2), bridge.wait())
        .await
        .expect("bridge hung on stdin")
        .unwrap()
        .success());
    drop(keep_open);
}

#[tokio::test]
async fn enabled_probe_discovers_new_root_and_reactivation_skips_disabled_history() {
    use std::io::Write;
    let fx = Fixture::new();
    let mut daemon = fx.command().stderr(Stdio::null()).spawn().unwrap();
    let roles =
        |roles: Vec<&str>| json!({"method":"PUT","path":"/api/node/config","body":{"roles":roles}});
    assert_eq!(fx.ipc(roles(vec!["probe"])).await["ok"], true);
    let root = fx.dir.join(".codex").join("sessions");
    fs::create_dir_all(&root).unwrap();
    let path = root.join("rollout-new.jsonl");
    let append = || {
        let row = json!({"timestamp":chrono::Utc::now().to_rfc3339(),"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":u64::MAX,"output_tokens":u64::MAX}}}});
        writeln!(
            fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&path)
                .unwrap(),
            "{row}"
        )
        .unwrap();
    };
    let wait_for_calls = async |n: u64| {
        timeout(Duration::from_secs(6), async {
            loop {
                let result = fx.ipc(json!({"method":"GET","path":"/live"})).await;
                if result["data"]["codex"]["calls_1h"] == n {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
    };
    append();
    wait_for_calls(1).await;
    assert_eq!(fx.ipc(roles(vec![])).await["ok"], true);
    append();
    assert_eq!(fx.ipc(roles(vec!["probe"])).await["ok"], true);
    append();
    wait_for_calls(2).await;
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn r14_07_stdio_peer_delivers_full_replay_to_a_slow_reader() {
    use tokio::io::AsyncReadExt;
    let fx = Fixture::new();
    #[cfg(windows)]
    let server = tokio::net::windows::named_pipe::ServerOptions::new()
        .create(&fx.endpoint)
        .unwrap();
    #[cfg(unix)]
    let server = tokio::net::UnixListener::bind(&fx.endpoint).unwrap();
    let mut bridge = fx
        .command()
        .arg("--stdio-peer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let _keep_open = bridge.stdin.take().unwrap();
    let mut stdout = bridge.stdout.take().unwrap();
    let replay: Vec<u8> = (0..88)
        .flat_map(|i| format!("QW1:{i:01019}\n").into_bytes())
        .collect();
    assert_eq!(replay.len(), 88 * 1024);
    timeout(Duration::from_secs(40), async {
        let daemon = async {
            #[cfg(windows)]
            let mut conn = {
                server.connect().await.unwrap();
                server
            };
            #[cfg(unix)]
            let (mut conn, _) = server.accept().await.unwrap();
            let mut hello = [0; 12];
            conn.read_exact(&mut hello).await.unwrap();
            assert_eq!(&hello, b"QWIRE-STDIO\n");
            conn.write_all(&replay).await.unwrap();
            conn.flush().await.unwrap();
        };
        let reader = async {
            let mut buf = [0; 1024];
            for expected in replay.chunks_exact(1024) {
                sleep(Duration::from_millis(250)).await;
                stdout.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, expected);
            }
            assert_eq!(stdout.read(&mut buf).await.unwrap(), 0);
        };
        tokio::join!(daemon, reader);
        assert!(bridge.wait().await.unwrap().success());
    })
    .await
    .expect("slow replay stalled");
}

#[tokio::test]
async fn unread_saturated_stdout_does_not_hold_bridge_open() {
    use tokio::io::AsyncReadExt;
    let fx = Fixture::new();
    // The daemon sends its identity before receiving anything. Make this
    // larger than both the OS pipe and the bridge's bounded output queue.
    let config = fx.dir.join("node.toml");
    let mut settings = fs::read_to_string(&config)
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    settings.insert(
        "node_id".into(),
        toml::Value::String("n".repeat(768 * 1024)),
    );
    fs::write(&config, toml::to_string(&settings).unwrap()).unwrap();
    let mut daemon = fx.command().stderr(Stdio::null()).spawn().unwrap();
    assert_eq!(
        fx.ipc(json!({"method":"GET","path":"/live"})).await["ok"],
        true
    );
    let mut bridge = fx
        .command()
        .arg("--stdio-peer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let _keep_open = bridge.stdin.take().unwrap();
    let mut unread = bridge.stdout.take().unwrap();
    let mut prefix = [0; 4];
    timeout(Duration::from_secs(5), unread.read_exact(&mut prefix))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&prefix, b"QW1:");
    sleep(Duration::from_millis(100)).await;
    assert!(bridge.try_wait().unwrap().is_none());
    daemon.kill().await.unwrap();
    assert!(timeout(Duration::from_secs(2), bridge.wait())
        .await
        .expect("bridge blocked on full stdout")
        .unwrap()
        .success());
}

#[tokio::test]
async fn ephemeral_session_ids_are_reserved() {
    let fx = Fixture::new();
    let mut daemon = fx.command().stderr(Stdio::null()).spawn().unwrap();
    for id in ["ws-in-1", "stdio-in-1"] {
        let result = fx
            .ipc(json!({"method":"POST","path":"/api/node/links","body":{"id":id}}))
            .await;
        assert_eq!(
            result,
            json!({"ok":false,"error":"reserved link id prefix"})
        );
    }
    daemon.kill().await.unwrap();
}
#[tokio::test]
async fn radar_cli_native_ipc() {
    let fx = Fixture::new();
    let _fixture_daemon = fx.command().stderr(Stdio::null()).spawn().unwrap();
    assert_eq!(
        fx.ipc(json!({"method":"GET","path":"/live"})).await["ok"],
        true
    );
    let command = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quota-node"));
        cmd.args(["radar", "--config"])
            .arg(fx.dir.join("node.toml"))
            .args(args);
        cmd
    };
    let run = |args: &[&str]| {
        let mut cmd = command(args);
        async move {
            let out = cmd.output().await.unwrap();
            assert!(out.status.success(), "{:?}", out.stderr);
            assert!(out.stderr.is_empty());
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        }
    };
    let file = fx.dir.join("notice.json");
    fs::write(
        &file,
        json!({"pool":"claude","key":"test","title":"重置预告","confidence":"high"}).to_string(),
    )
    .unwrap();
    assert_eq!(
        run(&["set", "--json", file.to_str().unwrap()]).await["notice"]["title"],
        "重置预告"
    );
    assert_eq!(run(&["list"]).await["unread_claude"], 1);
    assert_eq!(run(&["ack", "--key", "test"]).await["unread_count"], 0);
    assert_eq!(run(&["clear", "--all"]).await["removed"], 1);
    let out = command(&["set", "--pool", "bad"]).output().await.unwrap();
    assert!(!out.status.success() && out.stdout.is_empty() && !out.stderr.is_empty());
}

#[tokio::test]
async fn diagnostics_control_and_export() {
    let fx = Fixture::new();
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let _daemon = fx
        .command()
        .arg("--http-bind")
        .arg(addr.to_string())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for ipc in [true, false] {
        let call = |name: &str, body: Option<Value>| {
            let path = format!("/api/node/diagnostics/{name}");
            let client = &client;
            let fx = &fx;
            async move {
                if ipc {
                    let mut resp=fx.ipc(json!({"method":if body.is_some(){"POST"}else{"GET"},"path":path,"body":body})).await;
                    assert_eq!(resp["ok"], true, "{resp}");
                    resp["data"].take()
                } else {
                    let url = format!("http://{addr}{path}");
                    let request = if let Some(b) = body {
                        client.post(url).json(&b)
                    } else {
                        client.get(url)
                    };
                    request.send().await.unwrap().json::<Value>().await.unwrap()
                }
            }
        };
        let status = call("status", None).await;
        assert_eq!(status["ok"], true);
        assert_eq!(status["diag_dir"], json!(fx.dir.join("diagnostics")));
        for k in [
            "incidents_24h",
            "crashes_24h",
            "errors_24h",
            "recording_remaining_sec",
        ] {
            assert_eq!(status[k], 0)
        }
        assert!(
            status["flight"].is_object()
                && status["health_summary"].is_object()
                && status["node_session"].is_string()
        );
        assert_eq!(
            call("record", Some(json!({"duration_sec":500}))).await["recording_remaining_sec"],
            300
        );
        assert_eq!(
            call("record", Some(json!({"stop":true}))).await["recording_remaining_sec"],
            0
        );
        let dest = fx.dir.join(format!("support-{ipc}.zip"));
        let reply=call("export",Some(json!({"output_path":dest,"gpui_snapshot":{"nested":[{"psk":"mock-private","email":"Alice@mock.test","fps":60}]}}))).await;
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["path"], json!(dest));
        assert!(reply["health_summary"].is_object() && reply["redaction_report"].is_object());
        let bytes = fs::read(dest).unwrap();
        assert_eq!(reply["size_bytes"], bytes.len());
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("\"node_online\":true")
                && text.contains("\"fps\":60")
                && !text.contains("mock-private")
                && !text.contains("Alice")
        );
    }
}
#[tokio::test]
async fn offline_diagnostics() {
    let fx = Fixture::new();
    let root = fx.dir.join("diag");
    let log = root.join("logs");
    fs::create_dir_all(&log).unwrap();
    fs::write(
        log.join("node.jsonl"),
        json!({"event":"ipc.error","fields":{"secret":"unsafe-value"}}).to_string(),
    )
    .unwrap();
    let dest = fx.dir.join("offline.zip");
    let out = Command::new(env!("CARGO_BIN_EXE_quota-node"))
        .args([
            "diagnostics",
            "export",
            "--endpoint",
            &fx.endpoint,
            "--output",
        ])
        .arg(&dest)
        .env("QUOTA_OBSERVE_DIR", &root)
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{:?}", out.stderr);
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["ok"], true);
    let bytes = fs::read(dest).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("\"node_online\":false")
            && text.contains("ipc.error")
            && !text.contains("unsafe-value")
    )
}
