use crate::local_cli::{send, Request, Result};
use serde_json::json;
use std::{
    io::{self, Read},
    time::Duration,
};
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
