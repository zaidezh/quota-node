use crate::local_cli::{send, Request, Result};
use serde_json::json;
use std::{io, path::PathBuf, time::Duration};

const HELP: &str =
    "quota-node diagnostics [--config PATH] [--endpoint PIPE_OR_UDS | --http http://127.0.0.1:PORT]
  status
  record [--duration 300 | --stop]
  export [--output PATH.zip]";

fn offline_error(e: &(dyn std::error::Error + 'static)) -> bool {
    e.downcast_ref::<io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        )
    }) || e
        .downcast_ref::<reqwest::Error>()
        .is_some_and(reqwest::Error::is_connect)
        || e.to_string() == "IPC disabled or invalid endpoint"
}
pub async fn run(args: &[String]) -> Result<()> {
    if args.is_empty() || args.iter().any(|s| s == "--help" || s == "help") {
        println!("{HELP}");
        return Ok(());
    }
    let mut req = Request::default();
    let mut cmd = None;
    let mut duration = None;
    let mut stop = false;
    let mut output: Option<PathBuf> = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .filter(|s| !s.starts_with("--"))
                .ok_or("missing option value")
        };
        match arg {
            "--config" => req.config = Some(value()?.into()),
            "--endpoint" => req.endpoint = Some(value()?.into()),
            "--http" => req.http = Some(value()?.into()),
            "--duration" => duration = Some(value()?.parse::<u64>()?),
            "--stop" => stop = true,
            "--output" => output = Some(std::path::absolute(value()?)?),
            "status" | "record" | "export" if cmd.is_none() => cmd = Some(arg),
            _ => return Err("invalid diagnostics arguments".into()),
        }
    }
    #[cfg(windows)]
    if req
        .endpoint
        .as_ref()
        .is_some_and(|s| !s.to_ascii_lowercase().starts_with(r"\\.\pipe\"))
    {
        return Err("expected local named pipe".into());
    }
    if req.http.is_some() && req.endpoint.is_some() {
        return Err("choose --http or --endpoint".into());
    }
    (req.method, req.path, req.body) = match cmd {
        Some("status") if output.is_none() && !stop && duration.is_none() => {
            ("GET", "/api/node/diagnostics/status", json!({}))
        }
        Some("record")
            if output.is_none() && !(stop && duration.is_some()) && duration != Some(0) =>
        {
            (
                "POST",
                "/api/node/diagnostics/record",
                if stop {
                    json!({"stop":true})
                } else {
                    json!({"duration_sec":duration.unwrap_or(300)})
                },
            )
        }
        Some("export") if !stop && duration.is_none() => (
            "POST",
            "/api/node/diagnostics/export",
            json!({"output_path":output}),
        ),
        _ => return Err("invalid diagnostics command or flags".into()),
    };
    let v = match tokio::time::timeout(Duration::from_secs(30), send(&req)).await? {
        Ok(v) => v,
        Err(e) if cmd == Some("export") && offline_error(e.as_ref()) => {
            crate::observe::offline(output)?
        }
        Err(e) => return Err(e),
    };
    if v["ok"] != true {
        return Err(v.to_string().into());
    }
    println!("{v}");
    Ok(())
}
