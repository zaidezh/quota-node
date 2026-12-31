use crate::config::{default_config_path, default_ipc_endpoint};
use serde_json::{json, Value};
use std::{
    io::{self, Read},
    path::PathBuf,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const HELP: &str = r#"quota-node radar [--config PATH] [--endpoint PIPE_OR_UDS | --http http://127.0.0.1:PORT] COMMAND
  set --pool codex|gemini|claude|both|all [--start TIME --end TIME]
      [--confidence 0..1|0..100%|low|medium|high|confirmed]
      [--kind forecast|reset_confirmed|banked_credit|notice]
      [--title TEXT] [--summary TEXT] [--source NAME] [--url URL] [--key ID]
      [--json FILE|-]   JSON object from file or stdin, flags override JSON
  list
  clear (--key ID ... | --all) [--pool POOL]
  ack (--key ID ... | --all)

TIME accepts Unix seconds/ms, RFC3339, RFC2822, YYYY-MM-DD HH:MM:SS +08:00 or YYYY-MM-DD (UTC).
Use the same key to update. Ack hides the banner and keeps the window.
  quota-node radar set --pool claude --start 2027-01-05T08:00:00+08:00 --end 2027-01-05T12:00:00+08:00 --confidence 95% --key jan
  quota-node radar set --json -
  quota-node radar ack --key jan
  quota-node radar clear --all --pool claude"#;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Default)]
struct Request {
    http: Option<String>,
    endpoint: Option<String>,
    config: Option<PathBuf>,
    method: &'static str,
    path: &'static str,
    body: Value,
}

fn parse(args: &[String], stdin: impl Read) -> Result<Request> {
    let mut req = Request::default();
    let mut cmd = None;
    let mut flags = Vec::new();
    let mut args = args.iter().map(String::as_str);
    let mut input = None;
    while let Some(arg) = args.next() {
        if !arg.starts_with("--") {
            if cmd.replace(arg).is_some() {
                return Err("unexpected argument".into());
            }
            continue;
        }
        if arg == "--all" {
            flags.push((arg, ""));
            continue;
        }
        let value = args
            .next()
            .filter(|s| !s.starts_with("--"))
            .ok_or_else(|| format!("missing value for {arg}"))?;
        match arg {
            "--http" => req.http = Some(value.into()),
            "--endpoint" => req.endpoint = Some(value.into()),
            "--config" => req.config = Some(value.into()),
            "--json" => input = Some(value),
            _ => flags.push((arg, value)),
        }
    }
    if req.http.is_some() && req.endpoint.is_some() {
        return Err("choose --http or --endpoint".into());
    }
    let cmd = cmd.ok_or("missing radar command")?;
    (req.method, req.path) = match cmd {
        "list" => ("GET", "/api/node/reset-radar"),
        "set" => ("POST", "/api/node/reset-radar/notices"),
        "clear" => ("POST", "/api/node/reset-radar/notices/clear"),
        "ack" => ("POST", "/api/node/reset-radar/ack"),
        _ => return Err("unknown radar command".into()),
    };
    req.body = match input {
        Some(_) if cmd != "set" => return Err("--json requires set".into()),
        Some("-") => serde_json::from_reader(stdin)?,
        Some(path) => serde_json::from_reader(std::fs::File::open(path)?)?,
        None => json!({}),
    };
    if !req.body.is_object() {
        return Err("expected a JSON object".into());
    }
    let mut keys = vec![];
    for (arg, value) in flags {
        let field = &arg[2..];
        match (cmd, field) {
            ("clear" | "ack", "key") => keys.push(value),
            ("clear" | "ack", "all") => req.body["all"] = json!(true),
            ("set", "start" | "end") => req.body[format!("window_{field}")] = json!(value),
            (
                "set",
                "pool" | "confidence" | "title" | "summary" | "source" | "kind" | "key" | "url",
            )
            | ("clear", "pool") => req.body[field] = json!(value),
            _ => return Err(format!("invalid flag {arg} for {cmd}").into()),
        }
    }
    if cmd == "set" && !req.body["pool"].is_string() {
        return Err("set requires pool".into());
    }
    if matches!(cmd, "clear" | "ack") {
        if keys.is_empty() && req.body["all"] != true {
            return Err("provide --key or --all".into());
        }
        req.body["keys"] = json!(keys);
    }
    Ok(req)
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
                    tokio::time::sleep(Duration::from_millis(50)).await;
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

async fn send(req: &Request) -> Result<Value> {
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

pub async fn run(args: &[String]) -> Result<()> {
    if args.is_empty() || args[0] == "help" || args.iter().any(|s| s == "--help") {
        println!("{HELP}");
        return Ok(());
    }
    let req = parse(args, io::stdin().lock())?;
    let value = tokio::time::timeout(Duration::from_secs(15), send(&req)).await??;
    if value["ok"] == false {
        return Err(value.to_string().into());
    }
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn request(s: &str) -> Result<Request> {
        parse(
            &s.split_whitespace().map(str::to_string).collect::<Vec<_>>(),
            br#"{"pool":"both","title":"json"}"#.as_slice(),
        )
    }
    #[test]
    fn radar_commands() {
        let set = request(
            "--endpoint socket set --json - --pool gemini --start 1 --end 2 --confidence 95%",
        )
        .unwrap();
        assert_eq!(set.endpoint.as_deref(), Some("socket"));
        assert_eq!(
            set.body,
            json!({"title":"json","pool":"gemini","window_start":"1","window_end":"2","confidence":"95%"})
        );
        assert_eq!(
            request("list --http http://127.0.0.1:8080").unwrap().method,
            "GET"
        );
        assert_eq!(
            request("clear --pool claude --all").unwrap().body,
            json!({"keys":[],"pool":"claude","all":true})
        );
        assert_eq!(
            request("ack --key a --key b").unwrap().body["keys"],
            json!(["a", "b"])
        );
        for bad in [
            "clear",
            "ack",
            "set --start 2",
            "clear --pool all",
            "list --all",
            "set --pool",
            "set --json - --bad a",
        ] {
            assert!(request(bad).is_err());
        }
    }
}
