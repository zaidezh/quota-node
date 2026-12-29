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
    let response = check_response(val)?;
    if response.get("ok") != Some(&Value::Bool(true)) {
        return Err("invalid IPC response".into());
    }
    let data = match response {
        Value::Object(mut map) => map.remove("data").unwrap_or(Value::Null),
        _ => Value::Null,
    };
    check_response(data)
}

fn check_response(value: Value) -> Result<Value, String> {
    let error = value.get("error").filter(|e| !e.is_null());
    if value.get("ok") == Some(&Value::Bool(false)) || error.is_some() {
        return Err(match error {
            Some(Value::String(message)) => message.clone(),
            Some(other) => other.to_string(),
            None => "node request failed".into(),
        });
    }
    Ok(value)
}

#[cfg(windows)]
async fn connect() -> Result<tokio::net::windows::named_pipe::NamedPipeClient, String> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let ep = default_ipc_endpoint();
    // Retry briefly on ERROR_PIPE_BUSY (231) when multiple concurrent ticks connect simultaneously
    let mut last_err = String::new();
    for attempt in 0..12 {
        match ClientOptions::new().open(&ep) {
            Ok(client) => return Ok(client),
            Err(e) => {
                last_err = e.to_string();
                if e.raw_os_error() == Some(231) && attempt < 11 {
                    tokio::time::sleep(Duration::from_millis(10 * (attempt + 1) as u64)).await;
                    continue;
                }
                break;
            }
        }
    }
    Err(format!("named pipe {ep}: {last_err}"))
}

#[cfg(unix)]
async fn connect() -> Result<tokio::net::UnixStream, String> {
    tokio::net::UnixStream::connect(default_ipc_endpoint())
        .await
        .map_err(|e| e.to_string())
}

/// Only connection failures are safe to retry. Once connected a write may
/// already have taken effect, even if reading the reply fails or times out.
pub async fn request(
    client: &reqwest::Client,
    method: &str,
    path: &str,
    body: Option<Value>,
    timeout_ms: u64,
) -> Result<(Value, &'static str), String> {
    let timeout = Duration::from_millis(timeout_ms);
    if let Ok(Ok(stream)) = tokio::time::timeout(timeout, connect()).await {
        let data = tokio::time::timeout(timeout, roundtrip_stream(stream, method, path, body))
            .await
            .map_err(|_| "ipc timeout".to_owned())??;
        return Ok((data, "IPC"));
    }
    let url = format!("http://{}:3174{path}", std::net::Ipv4Addr::LOCALHOST);
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut req = client.request(method, url).timeout(timeout);
    if let Some(v) = body {
        req = req.json(&v);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let value = check_response(
        resp.json::<Value>()
            .await
            .map_err(|e| format!("HTTP {status}: {e}"))?,
    )?;
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    Ok((value, "HTTP"))
}

pub async fn post_radar(
    client: &reqwest::Client,
    path: &str,
    body: Value,
) -> Result<Value, String> {
    request(client, "POST", path, Some(body), 15000)
        .await
        .map(|(data, _)| data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_both_application_error_forms() {
        assert_eq!(
            check_response(json!({"ok":false,"error":"save failed"})).unwrap_err(),
            "save failed"
        );
        assert_eq!(
            check_response(json!({"error":"rejected"})).unwrap_err(),
            "rejected"
        );
        assert!(check_response(json!({"ok":false})).is_err());
        assert!(check_response(json!({"ok":true})).is_ok());
    }

    #[test]
    fn connected_ipc_propagates_server_error_verbatim() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let (client, mut server) = tokio::io::duplex(1024);
                server
                    .write_all(b"{\"ok\":false,\"error\":\"save failed\"}\n")
                    .await
                    .unwrap();
                let result = roundtrip_stream(client, "PUT", "/api/node/config", None).await;
                assert_eq!(result.unwrap_err(), "save failed");
            });
    }
}
