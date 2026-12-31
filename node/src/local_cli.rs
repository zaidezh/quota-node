use crate::config::{default_config_path, default_ipc_endpoint};
use serde_json::{json, Value};
use std::{io, path::PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Default)]
pub struct Request {
    pub http: Option<String>,
    pub endpoint: Option<String>,
    pub config: Option<PathBuf>,
    pub method: &'static str,
    pub path: &'static str,
    pub body: Value,
}

fn endpoint(req: &Request) -> Result<String> {
    if let Some(s) = &req.endpoint {
        return Ok(s.clone());
    }
    let path = req.config.clone().unwrap_or_else(default_config_path);
    let cfg = match std::fs::read_to_string(path) {
        Ok(raw) => toml::from_str::<toml::Table>(&raw).map_err(|_| "invalid node config")?,
        Err(e) if req.config.is_none() && e.kind() == io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e.into()),
    };
    if let Some(value) = cfg.get("ipc_endpoint") {
        return Ok(value
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("IPC disabled or invalid endpoint")?
            .into());
    }
    #[cfg(unix)]
    {
        let dir = cfg
            .get("data_dir")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
            .unwrap_or_else(crate::config::default_data_dir);
        let path = dir.join("quota-node.ipc");
        if path.exists() || !std::path::Path::new(&default_ipc_endpoint()).exists() {
            return Ok(path
                .into_os_string()
                .into_string()
                .map_err(|_| "invalid IPC path")?);
        }
    }
    Ok(default_ipc_endpoint())
}

async fn ipc(req: &Request) -> Result<Value> {
    let endpoint = endpoint(req)?;
    #[cfg(windows)]
    let mut stream = {
        let mut retries = 0;
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(&endpoint) {
                Ok(s) => break s,
                Err(e) if e.raw_os_error() == Some(231) && retries < 20 => {
                    retries += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(endpoint).await?;
    let frame = json!({"method":req.method,"path":req.path,"body":req.body});
    stream.write_all(format!("{frame}\n").as_bytes()).await?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await?;
    let mut reply: Value = serde_json::from_str(&line)?;
    if reply["ok"] == true {
        Ok(reply["data"].take())
    } else {
        Ok(reply)
    }
}

pub async fn send(req: &Request) -> Result<Value> {
    let Some(root) = &req.http else {
        return ipc(req).await;
    };
    let url = reqwest::Url::parse(root)?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        return Err("--http requires a loopback HTTP URL".into());
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut request = client.request(req.method.parse()?, url.join(req.path)?);
    if req.method == "POST" {
        request = request.json(&req.body)
    }
    let resp = request.send().await?;
    let status = resp.status();
    let data = resp.json::<Value>().await?;
    if !status.is_success() && data["ok"] != false {
        return Err(format!("HTTP {status}").into());
    }
    Ok(data)
}
