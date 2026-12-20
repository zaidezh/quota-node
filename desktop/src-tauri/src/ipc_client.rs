//! OS-Native Zero-Port IPC Client (Windows Named Pipe / Unix Domain Socket)
//! Connects directly to `quota-node` with zero TCP ports, zero CORS surface, and OS user-level isolation.

use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[cfg(windows)]
pub fn default_ipc_endpoint() -> String {
    r"\\.\pipe\quota-node-v1".to_string()
}

#[cfg(not(windows))]
pub fn default_ipc_endpoint() -> String {
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        return format!("{rt}/quota-node-v1.sock");
    }
    if let Ok(home) = std::env::var("HOME") {
        return format!("{home}/.config/quota-node/quota-node-v1.sock");
    }
    ".quota-node/quota-node-v1.sock".to_string()
}

async fn roundtrip_stream<S>(
    stream: S,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (rd, mut wr) = tokio::io::split(stream);
    let req = json!({
        "method": method,
        "path": path,
        "body": body,
    });
    let mut line = serde_json::to_string(&req).map_err(|e| e.to_string())?;
    line.push('\n');
    wr.write_all(line.as_bytes())
        .await
        .map_err(|e| format!("ipc write: {e}"))?;
    wr.flush().await.map_err(|e| format!("ipc flush: {e}"))?;

    let mut reader = BufReader::new(rd);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .await
        .map_err(|e| format!("ipc read: {e}"))?;
    let val: Value =
        serde_json::from_str(resp_line.trim()).map_err(|e| format!("ipc json: {e}"))?;
    if val.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(val.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("ipc error")
            .to_string())
    }
}

#[cfg(windows)]
async fn connect_and_call(method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let ep = default_ipc_endpoint();
    // Retry briefly on ERROR_PIPE_BUSY (231) when multiple concurrent ticks connect simultaneously
    let mut last_err = String::new();
    for attempt in 0..6 {
        match ClientOptions::new().open(&ep) {
            Ok(client) => return roundtrip_stream(client, method, path, body).await,
            Err(e) => {
                last_err = e.to_string();
                if e.raw_os_error() == Some(231) && attempt < 5 {
                    tokio::time::sleep(Duration::from_millis(12 * (attempt + 1) as u64)).await;
                    continue;
                }
                break;
            }
        }
    }
    Err(format!("named pipe {ep}: {last_err}"))
}

#[cfg(unix)]
async fn connect_and_call(method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
    let ep = default_ipc_endpoint();
    let stream = tokio::net::UnixStream::connect(&ep)
        .await
        .map_err(|e| format!("unix socket {ep}: {e}"))?;
    roundtrip_stream(stream, method, path, body).await
}

pub async fn ipc_call(
    method: &str,
    path: &str,
    body: Option<Value>,
    timeout_ms: u64,
) -> Result<Value, String> {
    tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        connect_and_call(method, path, body),
    )
    .await
    .map_err(|_| "ipc timeout".to_string())?
}
