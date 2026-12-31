use super::*;

type Result<T> = std::result::Result<T, &'static str>;

fn pool(s: &str) -> Result<PoolHint> {
    match s.trim().to_ascii_lowercase().as_str() {
        "codex" => Ok(PoolHint::Codex),
        "gemini" => Ok(PoolHint::Gemini),
        "claude" => Ok(PoolHint::Claude),
        "both" => Ok(PoolHint::Both),
        "all" => Ok(PoolHint::All),
        _ => Err("pool must be codex, gemini, claude, both or all"),
    }
}

pub(super) fn window(v: &Value) -> Result<(Option<i64>, Option<i64>)> {
    let parse = |names: &[&str]| {
        let Some(x) = names.iter().find_map(|k| v.get(k).filter(|x| !x.is_null())) else {
            return Ok(None);
        };
        let t = match x {
            Value::String(s) => timestamp(s.trim()),
            Value::Number(n) => timestamp(&n.to_string()),
            _ => None,
        };
        t.map(Some).ok_or("invalid window timestamp")
    };
    let start = parse(&["window_start", "start", "start_at", "from"])?;
    let end = parse(&["window_end", "end", "end_at", "to"])?;
    match (start, end) {
        (None, None) => Ok((None, None)),
        (Some(a), Some(b)) if a > b => Err("window_start exceeds window_end"),
        (Some(a), Some(b)) if b.saturating_sub(a) > 30 * DAY => Err("window exceeds 30 days"),
        (Some(_), Some(_)) => Ok((start, end)),
        _ => Err("window_start and window_end must be supplied together"),
    }
}

pub(super) fn confidence(x: &Value) -> Result<Option<f32>> {
    let invalid = "confidence must be 0..1, 0..100%, low, medium, high or confirmed";
    let (v, pct) = match x {
        Value::Null => return Ok(None),
        Value::Number(n) => (n.as_f64().ok_or(invalid)?, false),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "low" => (0.35, false),
            "medium" | "med" => (0.65, false),
            "high" => (0.9, false),
            "confirmed" | "certain" => (1., false),
            s => {
                let raw = s.strip_suffix('%');
                (
                    raw.unwrap_or(s)
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| invalid)?,
                    raw.is_some(),
                )
            }
        },
        _ => return Err(invalid),
    };
    if !(0.0..=100.).contains(&v) {
        return Err(invalid);
    }
    Ok(Some(if pct || v > 1. { v / 100. } else { v } as f32))
}

#[derive(Deserialize)]
struct Input {
    pool: String,
    kind: Option<NoticeKind>,
    key: Option<String>,
    title: Option<String>,
    summary: Option<String>,
    source: Option<String>,
    url: Option<String>,
}
fn parse_notice(v: Value) -> Result<ResetNotice> {
    let (window_start, window_end) = window(&v)?;
    let confidence = confidence(&v["confidence"])?;
    let data: Input = serde_json::from_value(v)
        .map_err(|_| "missing pool, invalid kind or invalid text field")?;
    let pool = pool(&data.pool)?;
    let slug = data.pool.trim().to_ascii_lowercase();
    let name = match pool {
        PoolHint::Both => "Codex 和 Gemini",
        PoolHint::All => "全部配额池",
        PoolHint::Claude => "Claude",
        PoolHint::Gemini => "Gemini",
        _ => "Codex",
    };
    let title = data
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{name} 范围性重置预告"));
    let summary = data.summary.unwrap_or_default();
    let source = data
        .source
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "manual".into());
    let url = data.url.unwrap_or_default();
    if !url.is_empty() && !valid_web_url(&url) {
        return Err("url must be a valid HTTP(S) URL");
    }
    let kind = data.kind.unwrap_or(NoticeKind::Forecast);
    let key = match data.key {
        Some(k) if k.trim().is_empty() || k.trim().chars().count() > 128 => {
            return Err("key must contain 1..128 characters")
        }
        Some(k) => k.trim().to_owned(),
        None => match (window_start, window_end) {
            (Some(a), Some(b)) => format!("manual:{slug}:{a}:{b}"),
            _ => format!(
                "manual:{slug}:{}",
                hash(&json!([kind, title, summary, source, url]).to_string())
            ),
        },
    };
    Ok(ResetNotice {
        origin: NoticeOrigin::Manual,
        key,
        pool,
        kind,
        window_start,
        window_end,
        confidence,
        title: title.trim().chars().take(160).collect(),
        summary: summary.chars().take(280).collect(),
        source: source.trim().chars().take(80).collect(),
        url,
        published_at: None,
        detected_at: now(),
        acknowledged: false,
        verified_claude_at: None,
        verified_codex_at: None,
        verified_gemini_at: None,
        verified_landed_at: None,
    })
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Clear {
    keys: Vec<String>,
    pool: Option<String>,
    all: bool,
}

fn error(message: &str) -> Value {
    json!({"ok":false,"error":message})
}

enum Edit {
    Upsert(Value),
    Clear(usize),
    Ack,
}

impl ResetRadarService {
    // Serialize disk writes with feed snapshots. Replay only this edit if
    // observations or feed ingestion advanced the revision during fsync.
    async fn edit(
        self: &Arc<Self>,
        apply: impl Fn(&mut Saved, Mode) -> Result<Edit> + Send + 'static,
    ) -> Value {
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            service.load().map_err(|_| "cannot read radar state")?;
            let _disk = service.disk.lock().unwrap();
            let (mut candidate, rev, mode) = {
                let g = service.inner.read().unwrap();
                (g.saved.clone(), g.dirty_rev, g.config.mode)
            };
            let mut result = apply(&mut candidate, mode)?;
            service
                .write_snapshot(&candidate)
                .map_err(|_| "cannot save radar state")?;
            let mut g = service.inner.write().unwrap();
            if g.dirty_rev == rev {
                g.saved = candidate;
            } else {
                result = apply(&mut g.saved, mode)?;
                service.dirty.notify_one();
            }
            g.dirty_rev += 1;
            g.saved_rev = rev + 1;
            let t = now();
            let unread=g.active(t).count();
            Ok(match result {
                Edit::Ack=>json!({"ok":true,"unread_count":unread}),
                Edit::Upsert(notice)=>json!({"ok":true,"notice":notice,"unread_count":unread,"manual_count":g.manual_count(t)}),
                Edit::Clear(removed)=>json!({"ok":true,"removed":removed,"unread_count":unread,"manual_count":g.manual_count(t)}),
            })
        })
        .await
        .unwrap_or(Err("radar worker stopped"))
        .unwrap_or_else(error)
    }

    pub async fn upsert(self: &Arc<Self>, v: Value) -> Value {
        let input = match parse_notice(v) {
            Ok(n) => n,
            Err(e) => return error(e),
        };
        self.edit(move |saved, _| {
            let mut n = input.clone();
            if let Some(i) = saved.notices.iter().position(|old| old.key == n.key) {
                let old = &saved.notices[i];
                if old.origin != NoticeOrigin::Manual {
                    return Err("key belongs to a feed notice");
                }
                if (old.pool, old.window_start, old.window_end)
                    == (n.pool, n.window_start, n.window_end)
                {
                    n.verified_codex_at = old.verified_codex_at;
                    n.verified_gemini_at = old.verified_gemini_at;
                    n.verified_claude_at = old.verified_claude_at;
                    n.verified_landed_at = n.landed();
                }
                saved.notices.remove(i);
            }
            saved.acked_keys.retain(|key| key != &n.key);
            saved.notices.insert(0, n);
            Ok(Edit::Upsert(json!(saved.notices[0])))
        })
        .await
    }

    pub async fn clear(self: &Arc<Self>, v: Value) -> Value {
        let Ok(req) = serde_json::from_value::<Clear>(v) else {
            return error("invalid clear request");
        };
        if !req.all && req.keys.is_empty() {
            return error("provide keys or all=true");
        }
        let filter = match req.pool.as_deref().map(pool).transpose() {
            Ok(p) => p,
            Err(e) => return error(e),
        };
        self.edit(move |saved, _| {
            let before = saved.notices.len();
            saved.notices.retain(|n| {
                let remove = n.origin == NoticeOrigin::Manual
                    && (req.all || req.keys.contains(&n.key))
                    && filter.is_none_or(|p| p == n.pool);
                if remove {
                    saved.acked_keys.retain(|k| k != &n.key);
                }
                !remove
            });
            Ok(Edit::Clear(before - saved.notices.len()))
        })
        .await
    }

    pub async fn ack(self: &Arc<Self>, keys: Vec<String>, all: bool) -> Value {
        self.edit(move |saved, mode| {
            for n in &mut saved.notices {
                if n.visible(mode) && (all || keys.contains(&n.key)) {
                    n.acknowledged = true;
                    if !saved.acked_keys.contains(&n.key) {
                        remember(&mut saved.acked_keys, n.key.clone());
                    }
                }
            }
            Ok(Edit::Ack)
        })
        .await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn times_ranges_and_confidence() {
        let t = 1_704_067_200;
        for raw in [
            json!(t),
            json!(1704067200000_i64),
            json!("2024-01-01"),
            json!("2024-01-01T00:00:00Z"),
            json!("Mon, 1 Jan 2024 00:00:00 +0000"),
            json!("2024-01-01 08:00:00 +08:00"),
        ] {
            assert_eq!(
                window(&json!({"from":raw,"end_at":t})),
                Ok((Some(t), Some(t)))
            );
        }
        for v in [
            json!({"start":10}),
            json!({"to":20}),
            json!({"start_at":30,"end":20}),
            json!({"start":1,"end":30*DAY+2}),
            json!({"start":"bad","end":20}),
            json!({"start":1.2,"end":5}),
        ] {
            assert!(window(&v).is_err())
        }
        assert!(window(&json!({"start":0,"end":30*DAY})).is_ok());
        for (v, f) in [
            (json!(0.95), 0.95),
            (json!(95), 0.95),
            (json!("0.95"), 0.95),
            (json!("95%"), 0.95),
            (json!("1%"), 0.01),
            (json!("low"), 0.35),
            (json!("medium"), 0.65),
            (json!("med"), 0.65),
            (json!("high"), 0.9),
            (json!("confirmed"), 1.),
            (json!("certain"), 1.),
        ] {
            assert_eq!(confidence(&v), Ok(Some(f)));
        }
        for v in [
            json!(-1),
            json!(101),
            json!("101%"),
            json!("NaN"),
            json!("Inf"),
            json!("unknown"),
            json!(true),
        ] {
            assert!(confidence(&v).is_err())
        }
    }

    #[test]
    fn defaults_and_boundaries() {
        for alias in ["Claude", "opus", "SONNET", "haiku"] {
            assert_eq!(PoolHint::infer(alias), PoolHint::Claude)
        }
        assert_eq!(PoolHint::infer("all"), PoolHint::All);
        assert!(!PoolHint::Both.matches(PoolHint::Claude));
        let n = parse_notice(json!({"pool":"ClAuDe","start":5*DAY,"end":6*DAY})).unwrap();
        assert_eq!(n.key, format!("manual:claude:{}:{}", 5 * DAY, 6 * DAY));
        assert_eq!(n.title, "Claude 范围性重置预告");
        assert_eq!(n.source, "manual");
        let mut n = ResetNotice {
            detected_at: 0,
            ..n
        };
        assert!(!is_expired(&n, 5 * DAY, 24));
        assert!(!is_expired(&n, 6 * DAY + 21599, 24));
        assert!(is_expired(&n, 6 * DAY + 21600, 24));
        n.acknowledged = true;
        assert!(!n.can_verify(-301));
        assert!(n.can_verify(-300));
        assert!(n.can_verify(6 * DAY + 3600));
        assert!(!n.can_verify(6 * DAY + 3601));
        let v = json!({"pool":"all","title":"文".repeat(170),"summary":"文".repeat(300),"source":"文".repeat(90)});
        let a = parse_notice(v.clone()).unwrap();
        assert_eq!(a.key, parse_notice(v).unwrap().key);
        assert_eq!(
            (
                a.title.chars().count(),
                a.summary.chars().count(),
                a.source.chars().count()
            ),
            (160, 280, 80)
        );
        for v in [
            json!({}),
            json!({"pool":"unknown"}),
            json!({"pool":"codex","kind":"other"}),
            json!({"pool":"both","url":"file:///bad"}),
            json!({"pool":"all","key":" "}),
            json!({"pool":"all","key":"x".repeat(129)}),
        ] {
            assert!(parse_notice(v).is_err());
        }
    }
}
