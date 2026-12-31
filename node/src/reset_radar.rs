//! Opt-in reset forecasts. Parsing and I/O never need the node lock.
use crate::config::{valid_web_url, NodeConfig, ResetRadarConfig, ResetRadarMode as Mode};
use chrono::DateTime;
mod manual;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{mpsc, watch, Notify};

const LIMIT: u64 = 4 * 1024 * 1024;
const DAY: i64 = 86400;
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolHint {
    Codex,
    Gemini,
    Claude,
    Both,
    All,
    Unknown,
}
impl PoolHint {
    fn infer(s: &str) -> Self {
        let s = s.trim().to_lowercase();
        if s == "all" {
            return Self::All;
        }
        if contains(&s, &["claude", "opus", "sonnet", "haiku"]) {
            return Self::Claude;
        }
        match (
            s.contains("codex"),
            s.contains("gemini") || s.contains("antigravity"),
        ) {
            (true, true) => Self::Both,
            (true, false) => Self::Codex,
            (false, true) => Self::Gemini,
            _ if s == "both" => Self::Both,
            _ => Self::Unknown,
        }
    }
    fn matches(self, pool: Self) -> bool {
        match pool {
            Self::Codex | Self::Gemini => self == pool || matches!(self, Self::Both | Self::All),
            Self::Claude => matches!(self, Self::Claude | Self::All),
            _ => false,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Forecast,
    ResetConfirmed,
    BankedCredit,
    Notice,
}
fn contains(s: &str, terms: &[&str]) -> bool {
    terms.iter().any(|term| s.contains(term))
}
fn classify(s: &str) -> NoticeKind {
    let s = s.to_lowercase();
    if contains(&s, &["reset card", "banked", "重置券", "重置卡", "补偿"]) {
        NoticeKind::BankedCredit
    } else if contains(&s, &["upcoming", "preview", "预告", "planned", "forecast"]) {
        NoticeKind::Forecast
    } else if contains(
        &s,
        &[
            "confirmed",
            "resetting",
            "重置完成",
            "已重置",
            "reset complete",
        ],
    ) {
        NoticeKind::ResetConfirmed
    } else {
        NoticeKind::Notice
    }
}
fn reset_text(s: &str) -> bool {
    contains(&s.to_lowercase(), &["reset", "重置", "补偿", "banked"])
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeOrigin {
    #[default]
    Feed,
    Manual,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResetNotice {
    #[serde(default)]
    origin: NoticeOrigin,
    #[serde(default)]
    window_start: Option<i64>,
    #[serde(default)]
    window_end: Option<i64>,
    #[serde(default)]
    confidence: Option<f32>,
    #[serde(default)]
    verified_claude_at: Option<i64>,
    key: String,
    pool: PoolHint,
    kind: NoticeKind,
    title: String,
    summary: String,
    source: String,
    url: String,
    published_at: Option<i64>,
    detected_at: i64,
    acknowledged: bool,
    #[serde(default)]
    pub verified_codex_at: Option<i64>,
    #[serde(default)]
    pub verified_gemini_at: Option<i64>,
    verified_landed_at: Option<i64>,
}
#[derive(Clone, Default, Serialize)]
struct SourceHealth {
    name: String,
    enabled: bool,
    ok: bool,
    last_ok_at: Option<i64>,
    last_checked_at: Option<i64>,
    last_ms: Option<u64>,
    last_count: usize,
    consecutive_failures: u32,
    last_error: Option<String>,
}
fn hash(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex()[..32].to_owned()
}
fn status(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https")
        || !matches!(
            u.host_str()?,
            "x.com" | "www.x.com" | "twitter.com" | "www.twitter.com" | "mobile.twitter.com"
        )
    {
        return None;
    }
    let id = u
        .path()
        .split_once("/status/")?
        .1
        .split('/')
        .next()?
        .trim_end_matches(['.', ',', ')', ']']);
    ((15..=22).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_digit()))
        .then(|| format!("x:{id}"))
}
fn links(s: &str) -> impl Iterator<Item = &str> {
    s.split(['"', '\'', '<', '>', ' ', '\n', '\r', '\t'])
        .filter(|x| x.starts_with("https://") || x.starts_with("http://"))
}
fn notice(
    source: &str,
    raw: &str,
    pool: PoolHint,
    title: &str,
    summary: &str,
    url: &str,
    published_at: Option<i64>,
) -> ResetNotice {
    let text = format!("{title} {summary}");
    let raw = if raw.is_empty() || raw.len() > 512 {
        hash(&format!("{raw}{text}"))
    } else {
        raw.into()
    };
    let key = status(url)
        .or_else(|| status(&raw))
        .or_else(|| links(&text).find_map(status))
        .unwrap_or_else(|| format!("{source}:{raw}"));
    ResetNotice {
        origin: NoticeOrigin::Feed,
        window_start: None,
        window_end: None,
        confidence: None,
        verified_claude_at: None,
        key,
        pool: if pool == PoolHint::Unknown {
            PoolHint::infer(&text)
        } else {
            pool
        },
        kind: classify(&text),
        title: title.chars().take(160).collect(),
        summary: summary.chars().take(280).collect(),
        source: source.into(),
        url: if url.len() <= 4096 && valid_web_url(url) {
            url.into()
        } else {
            String::new()
        },
        published_at,
        detected_at: 0,
        acknowledged: false,
        verified_codex_at: None,
        verified_gemini_at: None,
        verified_landed_at: None,
    }
}
fn timestamp(s: &str) -> Option<i64> {
    s.parse::<i64>()
        .ok()
        .map(|n| {
            if n.unsigned_abs() > 10_000_000_000 {
                n.div_euclid(1000)
            } else {
                n
            }
        })
        .or_else(|| {
            DateTime::parse_from_rfc3339(s)
                .or_else(|_| DateTime::parse_from_rfc2822(s))
                .or_else(|_| DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S %:z"))
                .ok()
                .map(|t| t.timestamp())
                .or_else(|| {
                    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                        .ok()?
                        .and_hms_opt(0, 0, 0)
                        .map(|dt| dt.and_utc().timestamp())
                })
        })
}
fn field<'a>(v: &'a Value, names: &[&str]) -> &'a str {
    names
        .iter()
        .find_map(|n| v[*n].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("")
}
fn date(v: &Value, names: &[&str]) -> Option<i64> {
    names.iter().find_map(|n| {
        let x = &v[*n];
        match x {
            Value::String(s) => timestamp(s),
            Value::Number(n) => timestamp(&n.to_string()),
            _ => None,
        }
    })
}
fn json_notice(v: &Value, seen: &Value, source: &str) -> Option<ResetNotice> {
    let title = field(v, &["title", "headline", "text", "message", "name"]);
    if title.is_empty() {
        return None;
    }
    let key = field(v, &["key", "id", "guid", "slug"]);
    let old = &seen[key];
    let summary = field(v, &["summary", "description", "body", "content", "excerpt"]);
    let mut pool = PoolHint::infer(field(v, &["pool", "platform"]));
    if pool == PoolHint::Unknown {
        pool = PoolHint::infer(field(old, &["platform", "pool"]))
    }
    let raw = if key == "overflow" {
        format!("overflow:{}", hash(&v.to_string()))
    } else if v["id"].is_number() {
        v["id"].to_string()
    } else {
        key.to_owned()
    };
    let url = field(
        v,
        &[
            "url",
            "link",
            "source_url",
            "sourceUrl",
            "xUrl",
            "href",
            "originalUrl",
        ],
    );
    let mut n = notice(
        source,
        &raw,
        pool,
        title,
        if summary.is_empty() {
            field(old, &["summary", "description"])
        } else {
            summary
        },
        if url.is_empty() {
            field(old, &["url", "link"])
        } else {
            url
        },
        date(
            v,
            &[
                "published_at",
                "publishedAt",
                "createdAt",
                "published",
                "time",
                "date",
                "timestamp",
                "ts",
                "at",
            ],
        ),
    );
    if let Some(key) = field(v, &["xUrl", "sourceUrl", "source_url", "originalUrl"])
        .split_whitespace()
        .find_map(status)
    {
        n.key = key;
    }
    if let Ok(kind) = serde_json::from_value(v["kind"].clone()) {
        n.kind = kind
    }
    if let Ok((start, end)) = manual::window(v) {
        n.window_start = start;
        n.window_end = end;
    }
    n.confidence = manual::confidence(&v["confidence"]).ok().flatten();
    if source == "local_file" {
        if raw.starts_with("overflow:") {
            n.key = raw
        }
        n.detected_at = date(v, &["at", "detected_at", "timestamp", "ts"]).unwrap_or(0);
        let name = field(v, &["source"]);
        if !name.is_empty() {
            n.source = name.chars().take(80).collect()
        }
    }
    Some(n)
}

fn unescape(s: &str) -> String {
    let mut result = String::new();
    let mut parts = s.split('&');
    result.push_str(parts.next().unwrap_or(""));
    for part in parts {
        if let Some((entity, tail)) = part.split_once(';') {
            let c = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => entity
                    .strip_prefix("#x")
                    .and_then(|x| u32::from_str_radix(x, 16).ok())
                    .or_else(|| entity.strip_prefix('#')?.parse().ok())
                    .and_then(char::from_u32),
            };
            if let Some(c) = c {
                result.push(c);
                result.push_str(tail);
                continue;
            }
        }
        result.push('&');
        result.push_str(part)
    }
    result
}
fn plain(s: &str) -> String {
    let s = s.trim();
    let s = s
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(s);
    let mut out = String::new();
    let mut tag = false;
    for c in s.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => {
                tag = false;
                out.push(' ')
            }
            _ if !tag => out.push(c),
            _ => {}
        }
    }
    unescape(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    for (i, _) in tag.match_indices(name) {
        if !tag[..i].ends_with(char::is_whitespace) {
            continue;
        }
        let Some(v) = tag[i + name.len()..].trim_start().strip_prefix('=') else {
            continue;
        };
        let v = v.trim_start();
        return match v.chars().next()? {
            q @ ('"' | '\'') => v[1..].split(q).next(),
            _ => v.split_whitespace().next(),
        };
    }
    None
}
// Walk sibling blocks and balance nested elements of the same type.
fn blocks(mut s: &str, accept: impl Fn(&str, &str) -> bool) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    while let Some((_, tail)) = s.split_once('<') {
        let Some((tag, rest)) = tail.split_once('>') else {
            break;
        };
        s = rest;
        let name = tag.split_whitespace().next().unwrap_or("");
        if name.is_empty() || name.starts_with('/') || !accept(name, tag) {
            continue;
        }
        let mut depth = 1;
        while let Some((_, next)) = s.split_once('<') {
            let Some((other, end)) = next.split_once('>') else {
                break;
            };
            s = end;
            if other.strip_prefix('/') == Some(name) {
                depth -= 1
            } else if other.split_whitespace().next() == Some(name) && !other.ends_with('/') {
                depth += 1
            }
            if depth == 0 {
                out.push((tag, &rest[..rest.len() - next.len() - 1]));
                break;
            }
        }
    }
    out
}
fn element<'a>(s: &'a str, name: &str) -> &'a str {
    blocks(s, |n, _| n == name).first().map_or("", |b| b.1)
}
fn syndication(xml: &str, source: &str, pool: PoolHint) -> Vec<ResetNotice> {
    blocks(xml, |n, _| matches!(n, "item" | "entry"))
        .into_iter()
        .filter_map(|(_, item)| {
            let get = |names: &[&str]| {
                names
                    .iter()
                    .map(|n| plain(element(item, n)))
                    .find(|x| !x.is_empty())
                    .unwrap_or_default()
            };
            let title = get(&["title"]);
            if title.is_empty() {
                return None;
            }
            let summary = get(&["description", "summary", "content"]);
            let link = item
                .split_once("<link")
                .and_then(|(_, s)| attr(s.split('>').next()?, "href"))
                .map(unescape)
                .unwrap_or_else(|| get(&["link"]));
            let guid = get(&["guid", "id"]);
            let mut n = notice(
                source,
                if guid.is_empty() { &link } else { &guid },
                pool,
                &title,
                &summary,
                &link,
                timestamp(&get(&["pubDate", "published", "updated"])),
            );
            if let Some(key) = links(item).find_map(status) {
                n.key = key
            }
            Some(n)
        })
        .collect()
}
fn parse_nextreset_codex_rss(xml: &str) -> Vec<ResetNotice> {
    syndication(xml, "nextreset_codex_rss", PoolHint::Codex)
}
fn parse_custom_feed(body: &str, _url: &str) -> Result<Vec<ResetNotice>, String> {
    if body.trim_start().starts_with('<') {
        let items = syndication(body, "custom", PoolHint::Unknown);
        if items.is_empty() && !contains(body, &["</feed>", "</rss>"]) {
            return Err("invalid feed".into());
        }
        return Ok(items);
    }
    let v: Value = serde_json::from_str(body).map_err(|_| "invalid feed JSON")?;
    let rows = v
        .as_array()
        .or_else(|| v["notices"].as_array())
        .or_else(|| v["recent_alerts"].as_array())
        .ok_or("missing notices")?;
    Ok(rows
        .iter()
        .filter_map(|x| json_notice(x, &v["seen"], "custom"))
        .collect())
}

fn html_notice(source: &str, id: &str, pool: PoolHint, body: &str) -> ResetNotice {
    let text = plain(body);
    let title = ["h2", "h3", "h4", "strong"]
        .into_iter()
        .map(|tag| plain(element(body, tag)))
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| text.clone());
    let url = links(body)
        .find(|u| status(u).is_some())
        .or_else(|| links(body).next())
        .unwrap_or("");
    let published = body
        .split_once("<time")
        .and_then(|(_, s)| timestamp(attr(s.split('>').next()?, "datetime")?));
    notice(source, id, pool, &title, &text, &unescape(url), published)
}
fn parse_nextreset_gemini(html: &str) -> Result<Vec<ResetNotice>, String> {
    let elements = blocks(html, |_, tag| {
        attr(tag, "id")
            .is_some_and(|id| id == "gemini-next-preview" || id.starts_with("gemini-event-"))
    });
    if elements.is_empty() {
        return Err("missing Gemini sections".into());
    }
    let mut out = Vec::new();
    for (tag, body) in elements {
        let id = attr(tag, "id").unwrap_or("");
        let mut n = html_notice("nextreset_gemini", id, PoolHint::Gemini, body);
        if n.summary.is_empty() {
            continue;
        }
        if id == "gemini-next-preview" {
            if contains(
                &n.summary.to_lowercase(),
                &["no next reset time announced yet", "暂未公布"],
            ) {
                continue;
            }
            n.kind = NoticeKind::Forecast;
            if !n.key.starts_with("x:") {
                let stable: String = plain(body).chars().filter(|c| c.is_alphabetic()).collect();
                n.key = format!("nextreset_gemini:preview:{}", hash(&stable));
            }
        }
        out.push(n);
    }
    Ok(out)
}
fn parse_geminiradar(html: &str) -> Result<Vec<ResetNotice>, String> {
    for (_, body) in blocks(html, |name, t| {
        name == "script" && attr(t, "type") == Some("application/json")
    }) {
        let Ok(v) = serde_json::from_str::<Value>(body) else {
            continue;
        };
        let Some(cards) = v["cards"]
            .as_array()
            .filter(|_| v.get("categories").is_some())
        else {
            continue;
        };
        let mut out = Vec::new();
        for card in cards {
            if let Some(mut n) = json_notice(card, &Value::Null, "geminiradar") {
                if card["reset"].is_object()
                    || (card["category"] == "quota"
                        && reset_text(&format!("{} {}", n.title, n.summary)))
                {
                    n.pool = PoolHint::Gemini;
                    out.push(n);
                }
            }
        }
        out.sort_by_key(|n| std::cmp::Reverse(n.published_at));
        return Ok(out);
    }
    Err("missing Gemini cards".into())
}
fn parse_codexradar(html: &str) -> Result<Vec<ResetNotice>, String> {
    let elements = blocks(html, |name, t| {
        attr(t, "id").is_some_and(|id| {
            id == "quota-reset-status" || name == "li" && id.starts_with("news/item-")
        })
    });
    if elements.is_empty() {
        return Err("missing Codex sections".into());
    }
    let mut out = Vec::new();
    for (tag, body) in elements {
        let id = attr(tag, "id").unwrap_or("");
        let n = html_notice("codexradar", id, PoolHint::Codex, body);
        if id == "quota-reset-status" {
            for url in links(body) {
                if let Some(key) = status(url) {
                    out.push(ResetNotice {
                        key,
                        url: unescape(url),
                        ..n.clone()
                    })
                }
            }
        } else if reset_text(&plain(body)) {
            out.push(n)
        }
    }
    Ok(out)
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    initialized: bool,
    baselines: BTreeMap<String, String>,
    seen: VecDeque<String>,
    acked_keys: VecDeque<String>,
    notices: Vec<ResetNotice>,
}
fn remember(queue: &mut VecDeque<String>, key: String) {
    if queue.len() >= 2000 {
        queue.pop_front();
    }
    queue.push_back(key);
}
impl Saved {
    fn limit_feeds(&mut self) {
        let mut feeds = 0;
        self.notices.retain(|n| {
            if n.origin == NoticeOrigin::Manual {
                return true;
            }
            feeds += 1;
            feeds <= 50
        });
    }
    fn ingest(&mut self, mut rows: Vec<ResetNotice>, baseline: bool, t: i64) {
        rows.sort_by_key(|n| std::cmp::Reverse(n.published_at));
        rows.truncate(2000);
        let mut known: std::collections::HashSet<_> = self
            .seen
            .iter()
            .cloned()
            .chain(self.notices.iter().map(|n| n.key.clone()))
            .collect();
        let mut incoming = Vec::new();
        for mut n in rows.into_iter().rev() {
            if !known.insert(n.key.clone()) {
                continue;
            }
            remember(&mut self.seen, n.key.clone());
            if baseline || n.published_at.is_some_and(|ts| ts < t - 14 * DAY) {
                continue;
            }
            if n.detected_at == 0 {
                n.detected_at = t
            }
            n.acknowledged = self.acked_keys.contains(&n.key);
            incoming.push(n);
        }
        incoming.reverse();
        incoming.append(&mut self.notices);
        self.notices = incoming;
        self.notices
            .sort_by_key(|n| std::cmp::Reverse(n.detected_at));
        self.limit_feeds();
        self.initialized = true;
    }
}
#[derive(Clone, Default)]
struct Cache {
    etag: Option<String>,
    modified: Option<String>,
}
#[derive(Default)]
struct Inner {
    config: ResetRadarConfig,
    proxy: String,
    loaded: bool,
    dirty_rev: u64,
    saved_rev: u64,
    saved: Saved,
    sources: BTreeMap<String, SourceHealth>,
    cache: BTreeMap<String, Cache>,
    checked: Option<i64>,
    stamp: Option<(SystemTime, u64)>,
    watcher_at: Option<i64>,
    revision: u64,
}
fn is_expired(n: &ResetNotice, t: i64, hours: u32) -> bool {
    match n.window_end {
        Some(end) => t >= end.saturating_add(6 * 3600),
        None => t.saturating_sub(n.detected_at) >= i64::from(hours) * 3600,
    }
}
impl ResetNotice {
    fn visible(&self, mode: Mode) -> bool {
        self.origin == NoticeOrigin::Manual || mode != Mode::Off
    }
    fn landed(&self) -> Option<i64> {
        match self.pool {
            PoolHint::Codex => self.verified_codex_at,
            PoolHint::Gemini => self.verified_gemini_at,
            PoolHint::Claude => self.verified_claude_at,
            PoolHint::Both => Some(self.verified_codex_at?.max(self.verified_gemini_at?)),
            PoolHint::All => Some(
                self.verified_codex_at?
                    .max(self.verified_gemini_at?)
                    .max(self.verified_claude_at?),
            ),
            PoolHint::Unknown => None,
        }
    }
    fn can_verify(&self, t: i64) -> bool {
        match (self.window_start, self.window_end) {
            (Some(start), Some(end)) => {
                t >= self.detected_at.saturating_sub(300)
                    && t >= start.min(self.detected_at).saturating_sub(3600)
                    && t <= end.saturating_add(3600)
            }
            _ => !self.acknowledged && (0..=DAY).contains(&t.saturating_sub(self.detected_at)),
        }
    }
}
impl Inner {
    fn current(&self, t: i64) -> impl Iterator<Item = &ResetNotice> {
        self.saved.notices.iter().filter(move |n| {
            n.visible(self.config.mode) && !is_expired(n, t, self.config.auto_expire_hours)
        })
    }
    fn active(&self, t: i64) -> impl Iterator<Item = &ResetNotice> {
        self.current(t).filter(|n| !n.acknowledged)
    }
    fn manual_count(&self, t: i64) -> usize {
        self.current(t)
            .filter(|n| n.origin == NoticeOrigin::Manual)
            .count()
    }
    fn live(&self, t: i64) -> Value {
        let mut value = self.summary(t);
        let mut active: Vec<_> = self.active(t).collect();
        active.sort_by_key(|n| {
            (
                n.origin == NoticeOrigin::Feed,
                std::cmp::Reverse(n.detected_at),
            )
        });
        active.truncate(10);
        let mut windows: Vec<_> = self
            .current(t)
            .filter(|n| n.window_start.is_some() && n.window_end.is_some())
            .collect();
        windows.sort_by_key(|n| (n.window_start, n.detected_at));
        windows.truncate(16);
        value["active_notices"] = json!(active);
        value["active_windows"] = json!(windows);
        value
    }
    fn summary(&self, t: i64) -> Value {
        let off = self.config.mode == Mode::Off;
        let interval = if self.config.mode == Mode::LocalFile {
            5
        } else {
            self.config.poll_interval_sec as i64
        };
        let stale = !off
            && (self.checked.is_none_or(|last| t - last > 2 * interval)
                || self.config.mode == Mode::LocalFile
                    && self.watcher_at.is_none_or(|last| {
                        last > t.saturating_add(300)
                            || t.saturating_sub(last) > 2 * self.config.poll_interval_sec as i64
                    }));
        let healthy = off
            || (!stale
                && self.sources.values().any(|s| s.enabled)
                && self.sources.values().all(|s| !s.enabled || s.ok));
        json!({
            "mode": self.config.mode,
            "healthy": healthy,
            "stale": stale,
            "last_checked_at": self.checked,
            "unread_count": self.active(t).count(),
            "unread_codex": self.active(t).filter(|n| n.pool.matches(PoolHint::Codex)).count(),
            "manual_count":self.manual_count(t),
            "unread_claude":self.active(t).filter(|n|n.pool.matches(PoolHint::Claude)).count(),
            "unread_gemini": self.active(t).filter(|n| n.pool.matches(PoolHint::Gemini)).count()
        })
    }
}
pub struct ResetRadarService {
    inner: Arc<RwLock<Inner>>,
    path: PathBuf,
    disk: Mutex<()>,
    dirty: Notify,
}
impl ResetRadarService {
    pub fn new(cfg: &NodeConfig) -> Self {
        let service = Self {
            inner: Default::default(),
            path: cfg.data_path().join("reset_radar_state.json"),
            disk: Mutex::new(()),
            dirty: Notify::new(),
        };
        service.configure(cfg);
        let _ = service.load();
        service
    }
    pub fn configure(&self, cfg: &NodeConfig) {
        let mut g = self.inner.write().unwrap();
        if g.config == cfg.reset_radar && g.proxy == cfg.default_proxy {
            return;
        }
        g.config = cfg.reset_radar.clone();
        g.proxy = cfg.default_proxy.clone();
        g.revision += 1;
        g.sources.clear();
        g.cache.clear();
        g.checked = None;
        g.stamp = None;
        g.watcher_at = None;
        if g.config.mode == Mode::Builtin {
            for (name, _, enabled) in feeds(&cfg.reset_radar) {
                g.sources.insert(
                    name.into(),
                    SourceHealth {
                        name: name.into(),
                        enabled,
                        ..Default::default()
                    },
                );
            }
        }
    }
    pub fn off(&self) -> bool {
        self.inner.read().unwrap().config.mode == Mode::Off
    }
    pub fn live(&self) -> Value {
        let g = self.inner.read().unwrap();
        g.live(now())
    }
    pub fn diagnostics(&self) -> Value {
        let g = self.inner.read().unwrap();
        let mut summary = g.summary(now());
        summary
            .as_object_mut()
            .unwrap()
            .retain(|k, _| matches!(k.as_str(), "mode" | "healthy" | "stale" | "unread_count"));
        summary["source_count"] = json!(g.sources.values().filter(|s| s.enabled).count());
        summary
    }
    pub fn full(&self) -> Value {
        let g = self.inner.read().unwrap();
        let mut value = g.live(now());
        value["config"] = json!(g.config);
        value["sources"] = json!(g.sources.values().collect::<Vec<_>>());
        value["notices"] = json!(g
            .saved
            .notices
            .iter()
            .filter(|n| n.visible(g.config.mode))
            .collect::<Vec<_>>());
        value
    }
    pub fn on_pool_reset_observed(&self, pool: &str, now_sec: i64) {
        let mut g = self.inner.write().unwrap();
        let mode = g.config.mode;
        let pool = PoolHint::infer(pool);
        let mut changed = false;
        for n in &mut g.saved.notices {
            if n.visible(mode)
                && n.pool.matches(pool)
                && (n.kind == NoticeKind::Forecast
                    || (n.origin == NoticeOrigin::Manual
                        && n.window_start.is_some()
                        && n.window_end.is_some()))
                && n.verified_landed_at.is_none()
                && n.can_verify(now_sec)
            {
                let stamp = match pool {
                    PoolHint::Codex => &mut n.verified_codex_at,
                    PoolHint::Gemini => &mut n.verified_gemini_at,
                    PoolHint::Claude => &mut n.verified_claude_at,
                    _ => continue,
                };
                changed |= stamp.is_none();
                stamp.get_or_insert(now_sec);
                n.verified_landed_at = n.landed();
            }
        }
        if changed {
            g.dirty_rev += 1;
            self.dirty.notify_one();
        }
    }
    fn load(&self) -> io::Result<()> {
        let _guard = self.disk.lock().unwrap();
        {
            let g = self.inner.read().unwrap();
            if g.loaded {
                return Ok(());
            }
        }
        let mut saved: Saved = match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Saved::default(),
            Err(e) => return Err(e),
        };
        saved.limit_feeds();
        for queue in [&mut saved.seen, &mut saved.acked_keys] {
            queue.drain(..queue.len().saturating_sub(2000));
        }
        for n in &mut saved.notices {
            n.acknowledged |= saved.acked_keys.contains(&n.key);
            // Legacy single-pool confirmations are unambiguous. A legacy
            // combined timestamp cannot identify which pool landed.
            match n.pool {
                PoolHint::Codex => {
                    n.verified_codex_at = n.verified_codex_at.or(n.verified_landed_at)
                }
                PoolHint::Gemini => {
                    n.verified_gemini_at = n.verified_gemini_at.or(n.verified_landed_at)
                }
                PoolHint::Claude => {
                    n.verified_claude_at = n.verified_claude_at.or(n.verified_landed_at)
                }
                _ => {}
            }
            n.verified_landed_at = n.landed();
            if !valid_web_url(&n.url) {
                n.url.clear()
            }
            n.title = n.title.chars().take(160).collect();
            n.summary = n.summary.chars().take(280).collect();
        }
        let mut g = self.inner.write().unwrap();
        g.saved = saved;
        g.loaded = true;
        Ok(())
    }
    fn save(&self) -> io::Result<()> {
        let _guard = self.disk.lock().unwrap();
        let (saved, rev) = {
            let g = self.inner.read().unwrap();
            if !g.loaded || g.dirty_rev <= g.saved_rev {
                return Ok(());
            }
            (g.saved.clone(), g.dirty_rev)
        };
        self.write_snapshot(&saved)?;
        self.inner.write().unwrap().saved_rev = rev;
        Ok(())
    }
    fn write_snapshot(&self, saved: &Saved) -> io::Result<()> {
        fs::create_dir_all(self.path.parent().unwrap())?;
        let tmp = self.path.with_extension("json.tmp");
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(&saved)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, &self.path)
    }
}

fn feeds(c: &ResetRadarConfig) -> [(&'static str, &str, bool); 5] {
    [
        (
            "nextreset_codex_rss",
            "https://nextreset.net/feed.xml",
            c.source_nextreset_codex_rss,
        ),
        (
            "nextreset_gemini",
            "https://nextreset.net/",
            c.source_nextreset_gemini,
        ),
        (
            "geminiradar",
            "https://geminiradar.com/",
            c.source_geminiradar,
        ),
        ("codexradar", "https://codexradar.com/", c.source_codexradar),
        ("custom", &c.custom_feed_url, !c.custom_feed_url.is_empty()),
    ]
}
fn client(proxy: &str) -> Result<reqwest::Client, String> {
    let builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("quota-node/", env!("CARGO_PKG_VERSION")));
    match proxy.trim() {
        "direct" => builder.no_proxy(),
        "system" | "" => builder,
        p => builder.proxy(reqwest::Proxy::all(p).map_err(|_| "invalid proxy")?),
    }
    .build()
    .map_err(|_| "cannot build HTTP client".into())
}
type Fetch = Result<Option<(Vec<ResetNotice>, Cache)>, String>;
async fn fetch(client: &reqwest::Client, name: &str, url: &str, cache: Cache) -> Fetch {
    use reqwest::header::*;
    let mut req = client.get(url);
    if let Some(etag) = cache.etag {
        req = req.header(IF_NONE_MATCH, etag)
    }
    if let Some(modified) = cache.modified {
        req = req.header(IF_MODIFIED_SINCE, modified)
    }
    let mut res = req.send().await.map_err(|e| e.without_url().to_string())?;
    if res.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }
    let header = |h| res.headers().get(h)?.to_str().ok().map(str::to_owned);
    let cache = Cache {
        etag: header(ETAG),
        modified: header(LAST_MODIFIED),
    };
    let mut data = Vec::new();
    if res.content_length().is_some_and(|len| len > LIMIT) {
        return Err("body too large".into());
    }
    while let Some(chunk) = res.chunk().await.map_err(|_| "read failed")? {
        if data.len() + chunk.len() > LIMIT as usize {
            return Err("body too large".into());
        }
        data.extend_from_slice(&chunk);
    }
    let body = std::str::from_utf8(&data).map_err(|_| "invalid UTF-8")?;
    let rows = match name {
        "nextreset_codex_rss" => {
            let rows = parse_nextreset_codex_rss(body);
            if rows.is_empty() && !body.contains("</rss>") {
                return Err("invalid RSS".into());
            }
            rows
        }
        "nextreset_gemini" => parse_nextreset_gemini(body)?,
        "geminiradar" => parse_geminiradar(body)?,
        "codexradar" => parse_codexradar(body)?,
        _ => parse_custom_feed(body, url)?,
    };
    Ok(Some((rows, cache)))
}
impl SourceHealth {
    fn record(&mut self, t: i64, start: Instant, result: Result<Option<usize>, String>) {
        self.enabled = true;
        self.last_checked_at = Some(t);
        self.last_ms = Some(start.elapsed().as_millis() as u64);
        self.ok = result.is_ok();
        match result {
            Ok(count) => {
                self.last_ok_at = Some(t);
                self.consecutive_failures = 0;
                self.last_error = None;
                if let Some(count) = count {
                    self.last_count = count
                }
            }
            Err(e) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.last_error = Some(e)
            }
        }
    }
}

type Stamp = (SystemTime, u64);
struct Local {
    stamp: Stamp,
    run: Option<i64>,
    sources: Vec<SourceHealth>,
    rows: Vec<ResetNotice>,
}
fn read_local(path: &Path, previous: Option<Stamp>) -> Result<Option<Local>, String> {
    let meta = path.metadata().map_err(|_| "cannot stat watcher file")?;
    let stamp = (
        meta.modified().map_err(|_| "missing modification time")?,
        meta.len(),
    );
    if !meta.is_file() || stamp.1 > LIMIT {
        return Err("invalid or oversized watcher file".into());
    }
    if previous == Some(stamp) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|_| "cannot read watcher file")?;
    if bytes.len() as u64 != stamp.1
        || path.metadata().and_then(|m| m.modified()).ok() != Some(stamp.0)
    {
        return Err("watcher file changed during read".into());
    }
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid watcher JSON")?;
    if !v.is_object() {
        return Err("invalid watcher state".into());
    }
    if v.get("sources").is_some_and(|x| !x.is_object()) {
        return Err("invalid sources field".into());
    }
    if ["recent_alerts", "notices"]
        .iter()
        .any(|key| v.get(*key).is_some_and(|x| !x.is_array()))
    {
        return Err("invalid notices/recent_alerts field".into());
    }
    if !["last_run_at", "sources", "recent_alerts", "notices"]
        .iter()
        .any(|key| v.get(*key).is_some())
    {
        return Err("incomplete watcher state".into());
    }
    let run = date(&v, &["last_run_at"]);
    let mut sources = Vec::new();
    if let Some(map) = v["sources"].as_object() {
        for (name, x) in map {
            let error = field(x, &["last_error", "error"]);
            let ok = x["ok"].as_bool().unwrap_or(error.is_empty());
            sources.push(SourceHealth {
                name: name.clone(),
                enabled: x["enabled"].as_bool().unwrap_or(true),
                ok,
                last_ok_at: date(x, &["last_ok_at", "last_success_at"]).or(if ok {
                    run
                } else {
                    None
                }),
                last_checked_at: date(x, &["last_checked_at", "checked_at"]).or(run),
                last_ms: x["last_ms"].as_u64().or(x["ms"].as_u64()),
                last_count: x["last_count"]
                    .as_u64()
                    .or(x["count"].as_u64())
                    .unwrap_or(0) as usize,
                consecutive_failures: x["consecutive_failures"]
                    .as_u64()
                    .unwrap_or(u64::from(!ok))
                    .min(u32::MAX as u64) as u32,
                last_error: (!error.is_empty()).then(|| error.chars().take(280).collect()),
            });
        }
    }
    let rows = v["recent_alerts"]
        .as_array()
        .or_else(|| v["notices"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|x| json_notice(x, &v["seen"], "local_file"))
        .collect();
    Ok(Some(Local {
        stamp,
        run,
        sources,
        rows,
    }))
}
impl ResetRadarService {
    fn local(&self, c: &ResetRadarConfig, revision: u64, force: bool) -> bool {
        let start = Instant::now();
        let stamp = {
            let g = self.inner.read().unwrap();
            if revision != g.revision {
                return false;
            }
            g.stamp
        };
        let result = read_local(
            Path::new(&c.local_state_path),
            if force { None } else { stamp },
        );
        let t = now();
        let mut g = self.inner.write().unwrap();
        if revision != g.revision {
            return false;
        }
        if result.is_err() {
            g.stamp = None;
            g.watcher_at = None;
        }
        let mut changed = false;
        let count = result.map(|local| {
            local.map(|local| {
                g.stamp = Some(local.stamp);
                g.watcher_at = local.run;
                g.sources = local
                    .sources
                    .into_iter()
                    .map(|s| (s.name.clone(), s))
                    .collect();
                let count = local.rows.len();
                g.saved.ingest(local.rows, false, t);
                g.dirty_rev += 1;
                changed = true;
                count
            })
        });
        g.checked = Some(t);
        g.sources
            .entry("local_file".into())
            .or_insert_with(|| SourceHealth {
                name: "local_file".into(),
                ..Default::default()
            })
            .record(t, start, count);
        changed
    }
    async fn poll(self: &Arc<Self>, force: bool) {
        let (cfg, proxy, revision) = {
            let g = self.inner.read().unwrap();
            (g.config.clone(), g.proxy.clone(), g.revision)
        };
        if cfg.mode == Mode::Off {
            return;
        }
        let service = self.clone();
        if !matches!(
            tokio::task::spawn_blocking(move || service.load()).await,
            Ok(Ok(()))
        ) {
            let mut g = self.inner.write().unwrap();
            if revision == g.revision {
                g.sources.insert(
                    "storage".into(),
                    SourceHealth {
                        name: "storage".into(),
                        enabled: true,
                        last_error: Some("cannot load radar state".into()),
                        ..Default::default()
                    },
                );
            }
            return;
        }
        {
            let mut g = self.inner.write().unwrap();
            if g.revision != revision {
                return;
            }
            g.sources.remove("storage");
        }
        if cfg.mode == Mode::LocalFile {
            let service = self.clone();
            if tokio::task::spawn_blocking(move || service.local(&cfg, revision, force))
                .await
                .unwrap_or(false)
            {
                self.dirty.notify_one()
            }
            return;
        }
        let http = client(&proxy);
        let mut pending = tokio::task::JoinSet::new();
        for (name, url, enabled) in feeds(&cfg) {
            if !enabled {
                continue;
            }
            let cache = self
                .inner
                .read()
                .unwrap()
                .cache
                .get(name)
                .cloned()
                .unwrap_or_default();
            let url = url.to_owned();
            let http = http.clone();
            pending.spawn(async move {
                let start = Instant::now();
                let result = match http {
                    Ok(client) => fetch(&client, name, &url, cache).await,
                    Err(e) => Err(e),
                };
                (name, hash(&url), start, result)
            });
        }
        while let Some(job) = pending.join_next().await {
            let Ok((name, identity, start, result)) = job else {
                continue;
            };
            self.apply_fetch(revision, name, identity, start, result);
        }
    }

    // A failure must never advance a source baseline or replace its validators.
    fn apply_fetch(
        &self,
        revision: u64,
        name: &str,
        identity: String,
        start: Instant,
        result: Fetch,
    ) {
        let mut g = self.inner.write().unwrap();
        if g.revision != revision {
            return;
        }
        let t = now();
        let count = result.map(|hit| {
            hit.map(|(rows, cache)| {
                let count = rows.len();
                g.cache.insert(name.into(), cache);
                let baseline = g.saved.baselines.get(name) != Some(&identity);
                g.saved.baselines.insert(name.into(), identity);
                g.saved.ingest(rows, baseline, t);
                g.dirty_rev += 1;
                self.dirty.notify_one();
                count
            })
        });
        g.checked = Some(t);
        if let Some(source) = g.sources.get_mut(name) {
            source.record(t, start, count)
        }
    }
    async fn flush(self: &Arc<Self>) {
        let service = self.clone();
        if !matches!(
            tokio::task::spawn_blocking(move || service.save()).await,
            Ok(Ok(()))
        ) {
            eprintln!("[quota-node] could not persist reset radar state");
        }
    }
}
pub async fn run_reset_radar_loop(
    service: Arc<ResetRadarService>,
    mut config_rx: watch::Receiver<u64>,
    mut refresh_rx: mpsc::Receiver<()>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut force = true;
    'supervisor: loop {
        if *shutdown.borrow() {
            break;
        }
        config_rx.borrow_and_update();
        let config = service.inner.read().unwrap().config.clone();
        if config.mode == Mode::Off {
            service.flush().await;
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = service.dirty.notified() => continue,
                change = config_rx.changed() => if change.is_err() { break }
            }
            force = true;
            continue;
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            change = config_rx.changed() => {
                if change.is_err() { break }
                force = true;
                continue
            },
            _ = service.poll(force) => {}
        }
        let delay = Duration::from_secs(if config.mode == Mode::LocalFile {
            5
        } else {
            config.poll_interval_sec
        });
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = shutdown.changed() => break 'supervisor,
                change = config_rx.changed() => {
                    if change.is_err() { break 'supervisor }
                    force = true;
                    break
                },
                msg = refresh_rx.recv() => {
                    if msg.is_none() { break 'supervisor }
                    force = true;
                    break
                },
                _ = service.dirty.notified() => service.flush().await,
                _ = &mut sleep => { force = false; break }
            }
        }
    }
    // Fence a local read still running in spawn_blocking after cancellation.
    service.inner.write().unwrap().revision += 1;
    service.flush().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::PoolCode;
    use crate::regression::{reading, TestDir};
    fn config(dir: &TestDir, mode: Mode) -> NodeConfig {
        NodeConfig {
            data_dir: dir.0.to_string_lossy().into_owned(),
            default_proxy: "direct".into(),
            reset_radar: ResetRadarConfig {
                mode,
                local_state_path: dir.0.join("state.json").to_string_lossy().into_owned(),
                source_nextreset_codex_rss: false,
                source_nextreset_gemini: false,
                source_geminiradar: false,
                source_codexradar: false,
                ..Default::default()
            },
            ..Default::default()
        }
    }
    #[test]
    fn manual_windows_survive_feed_limits_and_sort_independently() {
        let mut g = Inner::default();
        g.config.mode = Mode::LocalFile;
        let t = now();
        for i in (0..20).rev() {
            let mut n = notice(
                "test",
                &i.to_string(),
                PoolHint::Claude,
                "planned",
                "",
                "",
                None,
            );
            n.origin = NoticeOrigin::Manual;
            n.window_start = Some(t + i);
            n.window_end = Some(t + DAY);
            n.detected_at = t - 10;
            n.acknowledged = i == 0;
            g.saved.notices.push(n);
        }
        let rows = (0..60)
            .map(|i| {
                notice(
                    "feed",
                    &i.to_string(),
                    PoolHint::Codex,
                    "reset",
                    "",
                    "",
                    None,
                )
            })
            .collect();
        g.saved.ingest(rows, false, t);
        let live = g.live(t);
        assert_eq!(live["manual_count"], 20);
        assert_eq!(live["unread_count"], 69);
        assert_eq!(live["active_notices"][9]["origin"], "manual");
        assert_eq!(live["active_windows"].as_array().unwrap().len(), 16);
        assert_eq!(live["active_windows"][0]["acknowledged"], true);
        assert_eq!(live["active_windows"][15]["window_start"], t + 15);
    }
    #[tokio::test]
    async fn manual_restart_ack_anchors_and_update() {
        let dir = TestDir::new();
        let cfg = config(&dir, Mode::Off);
        let t = now();
        let body = json!({"pool":"all","key":"test","start":t,"end":t+3600});
        let s = Arc::new(ResetRadarService::new(&cfg));
        assert_eq!(s.upsert(body.clone()).await["manual_count"], 1);
        let s = Arc::new(ResetRadarService::new(&cfg));
        assert_eq!(s.live()["unread_claude"], 1);
        assert_eq!(s.ack(vec![], true).await["unread_count"], 0);
        let s = Arc::new(ResetRadarService::new(&cfg));
        assert_eq!(s.live()["active_notices"], json!([]));
        assert_eq!(s.live()["active_windows"][0]["acknowledged"], true);
        let (_cfg, rx) = watch::channel(1);
        let (_refresh, requests) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let worker = tokio::spawn(run_reset_radar_loop(s.clone(), rx, requests, shutdown));
        let mut node = dir.boot();
        node.reset_radar = s.clone();
        for pool in [PoolCode::Codex, PoolCode::Claude] {
            assert!(node.record_anchor(reading(pool, (t - 4) as f64, 40.), true, true));
            assert!(node.record_anchor(reading(pool, (t - 3) as f64, 60.), true, true));
        }
        let partial = &s.live()["active_windows"][0];
        assert_eq!(partial["verified_codex_at"], t - 3);
        assert_eq!(partial["verified_claude_at"], t - 3);
        assert!(partial["verified_landed_at"].is_null());
        s.on_pool_reset_observed("gemini", t);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let synced = {
                    let g = s.inner.read().unwrap();
                    g.dirty_rev == g.saved_rev
                };
                if synced {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        stop.send_replace(true);
        worker.await.unwrap();
        let s = Arc::new(ResetRadarService::new(&cfg));
        assert_eq!(s.full()["notices"][0]["verified_landed_at"], t);
        let updated = s.upsert(body).await;
        assert_eq!(updated["unread_count"], 1);
        assert_eq!(updated["notice"]["verified_landed_at"], t);
        assert_eq!(ResetRadarService::new(&cfg).live()["unread_count"], 1);
        let changed = s
            .upsert(json!({"pool":"all","key":"test","start":t,"end":t+60}))
            .await;
        for field in [
            "verified_codex_at",
            "verified_gemini_at",
            "verified_claude_at",
            "verified_landed_at",
        ] {
            assert!(changed["notice"][field].is_null());
        }
        assert_eq!(s.clear(json!({"keys":["test"]})).await["removed"], 1);
        assert_eq!(ResetRadarService::new(&cfg).full()["notices"], json!([]));
    }

    #[tokio::test]
    async fn manual_and_legacy_feed_are_isolated() {
        let dir = TestDir::new();
        let mut cfg = config(&dir, Mode::Off);
        let t = now();
        let legacy = json!({"key":"old","pool":"codex","title":"old","kind":"forecast","source":"custom","url":"","summary":"","published_at":null,"detected_at":t,"acknowledged":false,"verified_landed_at":null});
        fs::write(
            dir.0.join("reset_radar_state.json"),
            json!({"notices":[legacy]}).to_string(),
        )
        .unwrap();
        let s = Arc::new(ResetRadarService::new(&cfg));
        assert_eq!(s.full()["notices"], json!([]));
        assert_eq!(
            s.upsert(json!({"key":"old","pool":"all"})).await["ok"],
            false
        );
        s.on_pool_reset_observed("codex", t);
        s.ack(vec![], true).await;
        cfg.reset_radar.mode = Mode::LocalFile;
        s.configure(&cfg);
        let feed = &s.live()["active_notices"][0];
        assert_eq!(feed["origin"], "feed");
        assert!(feed["verified_codex_at"].is_null());
        assert_eq!(s.clear(json!({"all":true})).await["removed"], 0);
    }
    #[tokio::test]
    async fn legacy_off_loads_only_local_state() {
        let dir = TestDir::new();
        let mut legacy: NodeConfig = toml::from_str("display_name='legacy'").unwrap();
        assert_eq!(legacy.reset_radar, ResetRadarConfig::default());
        assert_eq!(legacy.reset_radar.mode, Mode::Off);
        legacy.data_dir = dir.0.to_string_lossy().into_owned();
        let s = Arc::new(ResetRadarService::new(&legacy));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        legacy.reset_radar.custom_feed_url = format!("http://{}", listener.local_addr().unwrap());
        s.configure(&legacy);
        let (_cfg, rx) = watch::channel(1);
        let (tx, refresh) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let worker = tokio::spawn(run_reset_radar_loop(s.clone(), rx, refresh, shutdown));
        tx.send(()).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(tx.capacity(), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
        stop.send_replace(true);
        worker.await.unwrap();
        assert!(s.inner.read().unwrap().loaded);
        assert!(!s.path.exists());
        assert_eq!(s.full()["sources"], json!([]));
    }
    const RSS: &str = r#"<rss><channel><item><title><![CDATA[Codex upcoming reset]]></title><description>One &amp; two &#33;</description><guid>123</guid><link>https://x.com/openai/status/1234567890123456789</link><pubDate>Mon, 28 Dec 2026 00:00:00 +0000</pubDate></item></channel></rss>"#;
    #[test]
    fn rss_atom_json_and_sanitization() {
        let n = &parse_nextreset_codex_rss(RSS)[0];
        assert_eq!(n.key, "x:1234567890123456789");
        assert_eq!(n.summary, "One & two !");
        assert_eq!(n.published_at, timestamp("2026-12-28T00:00:00Z"));
        assert_eq!(n.kind, NoticeKind::Forecast);
        assert_eq!(parse_custom_feed(RSS, "").unwrap()[0].key, n.key);
        let atom = r#"<feed><entry><id>id</id><title>Gemini resetting</title><link href="https://example.org/a"/><summary>Now</summary></entry></feed>"#;
        let rows = parse_custom_feed(atom, "").unwrap();
        assert_eq!(rows[0].url, "https://example.org/a");
        assert_eq!(rows[0].pool, PoolHint::Gemini);
        assert_eq!(rows[0].kind, NoticeKind::ResetConfirmed);
        for v in [
            json!([{"title":"重置券","url":"javascript:alert(1)"}]),
            json!({"notices":[{"title":"补偿","link":"file:///tmp/x"}]}),
            json!({"recent_alerts":[{"title":"banked reset"}]}),
        ] {
            let row = &parse_custom_feed(&v.to_string(), "").unwrap()[0];
            assert_eq!(row.kind, NoticeKind::BankedCredit);
            assert!(row.url.is_empty())
        }
        assert!(status("https://notx.com/a/status/1234567890123456789").is_none());
        assert!(status("https://x.com/a/status/12345678901234567890123").is_none());
    }
    #[test]
    fn gemini_static_preview_and_events() {
        let preview = |clock: &str| {
            parse_nextreset_gemini(&format!(r#"<div id="gemini-next-preview"><div>Gemini preview</div>{clock}</div><article id='gemini-event-24'><h3>已重置</h3></article>"#)).unwrap()
        };
        let first = preview("00:02:59 2026-12-29T00:00:00Z");
        assert_eq!(
            first[0].key,
            preview("00:01:00 2026-12-29T00:01:59Z")[0].key
        );
        assert_ne!(first[0].key, preview("new announcement")[0].key);
        assert_eq!(first[1].kind, NoticeKind::ResetConfirmed);
        for empty in ["暂未公布", "No next reset time announced yet"] {
            assert_eq!(preview(empty).len(), 1)
        }
        assert!(parse_nextreset_gemini("<html>error</html>").is_err());
    }
    #[test]
    fn gemini_cards_and_codex_cross_source() {
        let cards = r#"<script type="application/json">{"categories":[],"cards":[{"date":"2026-12-24T00:00:00Z","title":"event","reset":{}},{"date":"2026-12-25T00:00:00Z","title":"重置预告","category":"quota"},{"title":"unrelated","category":"quota"},{"title":"reset","category":"other"}]}</script>"#;
        let rows = parse_geminiradar(cards).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "重置预告");
        let html = r#"<li id="news/item-1">not relevant</li><li id='news/item-2'>Codex reset card</li><section id="quota-reset-status"><a href="https://twitter.com/a/status/1234567890123456789?s=1">reset</a></section>"#;
        let mut rows = parse_codexradar(html).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, NoticeKind::BankedCredit);
        rows.extend(parse_nextreset_codex_rss(RSS));
        let mut saved = Saved::default();
        saved.ingest(rows, false, 1);
        assert_eq!(saved.notices.len(), 2);
        assert!(parse_geminiradar("bad").is_err() && parse_codexradar("bad").is_err());
    }
    async fn forecast(cfg: &NodeConfig, title: &str) -> Arc<ResetRadarService> {
        let s = Arc::new(ResetRadarService::new(cfg));
        fs::write(
            &cfg.reset_radar.local_state_path,
            json!({
                "last_run_at":now(), "recent_alerts":[{"key":"a","title":title,"at":now()-10}]
            })
            .to_string(),
        )
        .unwrap();
        s.poll(true).await;
        assert_eq!(s.live()["unread_count"], 1);
        s
    }

    #[tokio::test]
    async fn failed_ack_keeps_unread_state() {
        let dir = TestDir::new();
        let cfg = config(&dir, Mode::LocalFile);
        let s = forecast(&cfg, "Codex planned reset").await;
        fs::create_dir(s.path.with_extension("json.tmp")).unwrap();
        let result = s.ack(vec![], true).await;
        assert_eq!(result["ok"], false);
        assert!(result["error"].is_string());
        assert_eq!(s.full()["unread_count"], 1);
        assert_eq!(s.full()["notices"][0]["acknowledged"], false);
        assert!(s.inner.read().unwrap().saved.acked_keys.is_empty());
    }

    #[tokio::test]
    async fn both_requires_each_pool_and_keeps_first_timestamp() {
        let dir = TestDir::new();
        let cfg = config(&dir, Mode::LocalFile);
        let s = forecast(&cfg, "Codex Gemini planned reset").await;
        let t = now();
        s.on_pool_reset_observed("codex", t);
        s.on_pool_reset_observed("codex", t + 1);
        let partial = &s.live()["active_notices"][0];
        assert_eq!(partial["verified_codex_at"], t);
        assert!(partial["verified_gemini_at"].is_null());
        assert!(partial["verified_landed_at"].is_null());
        s.on_pool_reset_observed("gemini", t + 2);
        let complete = &s.full()["notices"][0];
        assert_eq!(complete["verified_codex_at"], t);
        assert_eq!(complete["verified_gemini_at"], t + 2);
        assert_eq!(complete["verified_landed_at"], t + 2);
    }

    #[tokio::test]
    async fn disabling_flushes_verified_notice_before_shutdown() {
        let dir = TestDir::new();
        let cfg = config(&dir, Mode::LocalFile);
        let s = forecast(&cfg, "Codex planned reset").await;
        s.save().unwrap();
        let t = now();
        s.on_pool_reset_observed("codex", t);
        let mut off = cfg.clone();
        off.reset_radar.mode = Mode::Off;
        s.configure(&off);
        let (_tx, rx) = watch::channel(2);
        let (_refresh, requests) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let worker = tokio::spawn(run_reset_radar_loop(s.clone(), rx, requests, shutdown));
        tokio::time::timeout(Duration::from_secs(3), async {
            while {
                let g = s.inner.read().unwrap();
                g.dirty_rev > g.saved_rev
            } {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let restarted = ResetRadarService::new(&cfg);
        restarted.load().unwrap();
        assert_eq!(restarted.full()["notices"][0]["verified_landed_at"], t);
        stop.send_replace(true);
        worker.await.unwrap();
    }

    #[test]
    fn local_file_rejects_malformed_collections() {
        let dir = TestDir::new();
        let cfg = config(&dir, Mode::LocalFile);
        let path = Path::new(&cfg.reset_radar.local_state_path);
        for (bad, error) in [
            (json!({"sources":123}), "invalid sources field"),
            (
                json!({"recent_alerts":{}}),
                "invalid notices/recent_alerts field",
            ),
            (
                json!({"recent_alerts":[], "notices":null}),
                "invalid notices/recent_alerts field",
            ),
        ] {
            fs::write(path, bad.to_string()).unwrap();
            assert_eq!(read_local(path, None).err().as_deref(), Some(error));
        }
    }

    #[tokio::test]
    async fn watcher_requires_structure_and_heartbeat() {
        let dir = TestDir::new();
        let cfg = config(&dir, Mode::LocalFile);
        let s = forecast(&cfg, "Codex planned reset").await;
        let path = Path::new(&cfg.reset_radar.local_state_path);
        for bad in ["{}", r#"{"unrelated":1}"#] {
            fs::write(path, bad).unwrap();
            assert_eq!(
                read_local(path, None).err().as_deref(),
                Some("incomplete watcher state")
            );
            s.poll(true).await;
            assert_eq!(s.full()["sources"][0]["ok"], false);
        }
        for stale in [
            json!({"last_run_at":now()+3600}),
            json!({"sources":{}}),
            json!({"last_run_at":"invalid"}),
        ] {
            fs::write(path, stale.to_string()).unwrap();
            s.poll(true).await;
            assert_eq!(s.live()["stale"], true);
            assert_eq!(s.live()["healthy"], false);
            assert_eq!(s.live()["unread_count"], 1);
        }
    }

    #[tokio::test]
    async fn watcher_bridge_ack_restart_expiry_and_anchor() {
        let dir = TestDir::new();
        let cfg = config(&dir, Mode::LocalFile);
        let t = now();
        let state = json!({"last_run_at":"2026-12-29 08:00:00 +08:00","sources":{"rss":{"ok":true,"count":5}},
 "seen":{"a":{"platform":"codex","summary":"planned"}},
 "recent_alerts":[{"key":"a","title":"Reset","at":t-10},{"key":"b","title":"Gemini 预告","at":t-9},{"key":"overflow","title":"more","at":t-8},{"key":"overflow","title":"more","at":t-7},{"key":"expired","title":"Codex preview","at":t-DAY-10}]});
        fs::write(&cfg.reset_radar.local_state_path, state.to_string()).unwrap();
        let local = read_local(Path::new(&cfg.reset_radar.local_state_path), None)
            .unwrap()
            .unwrap();
        assert_eq!(local.run, timestamp("2026-12-29T00:00:00Z"));
        assert_eq!(local.sources[0].last_count, 5);
        assert!(read_local(
            Path::new(&cfg.reset_radar.local_state_path),
            Some(local.stamp)
        )
        .unwrap()
        .is_none());
        let s = Arc::new(ResetRadarService::new(&cfg));
        s.poll(true).await;
        assert_eq!(s.live()["unread_count"], 4);
        assert_eq!(s.live()["unread_codex"], 1);
        assert_eq!(s.live()["unread_gemini"], 1);
        assert_eq!(
            s.full()["notices"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|n| n["key"].as_str().unwrap().starts_with("overflow:"))
                .count(),
            2
        );
        let mut node = dir.boot();
        node.reset_radar = s.clone();
        let anchor = |ts: i64, rem| reading(PoolCode::Codex, ts as f64, rem);
        assert!(node.record_anchor(anchor(t - 3, 40.), true, true));
        assert!(node.record_anchor(anchor(t - 2, 44.), true, true));
        assert!(s.full()["notices"][3]["verified_landed_at"].is_null());
        assert!(node.record_anchor(anchor(t - 1, 49.), true, true));
        let full = s.full();
        let codex = full["notices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["key"] == "local_file:a")
            .unwrap();
        assert_eq!(codex["verified_landed_at"], t - 1);
        assert_eq!(codex["summary"], "planned");
        assert_eq!(
            s.ack(vec!["local_file:b".into()], false).await["unread_count"],
            3
        );
        let restarted = Arc::new(ResetRadarService::new(&cfg));
        restarted.poll(true).await;
        restarted.on_pool_reset_observed("gemini", t);
        assert_eq!(restarted.live()["unread_gemini"], 0);
        assert_eq!(restarted.live()["unread_count"], 3);
        assert!(
            restarted.full()["notices"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|n| n["verified_landed_at"].is_number())
                .count()
                == 1
        );
        assert_eq!(restarted.ack(vec![], true).await["unread_count"], 0);
    }
    #[tokio::test]
    async fn conditional_fetch_silent_baseline_backfill_and_failure() {
        use axum::{
            http::{HeaderMap, StatusCode},
            routing::get,
            Router,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = TestDir::new();
        let mut cfg = config(&dir, Mode::Builtin);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        cfg.reset_radar.custom_feed_url = format!("http://{}/", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = move |headers: HeaderMap| {
            let step = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                let (status, data) = match step {
                    0 => (StatusCode::OK, json!([{"title":"old"}])),
                    1 => {
                        assert_eq!(headers["if-none-match"], "\"abc\"");
                        assert_eq!(
                            headers["if-modified-since"],
                            "Wed, 21 Oct 2015 07:28:00 GMT"
                        );
                        (StatusCode::NOT_MODIFIED, json!(null))
                    }
                    2 => (StatusCode::BAD_GATEWAY, json!(null)),
                    _ => (
                        StatusCode::OK,
                        json!([
                            {"title":"old"},
                            {"title":"upcoming reset"},
                            {"title":"ancient","published_at":now()-15*DAY}
                        ]),
                    ),
                };
                (
                    status,
                    [
                        ("etag", "\"abc\""),
                        ("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
                    ],
                    data.to_string(),
                )
            }
        };
        let app = Router::new().route("/", get(handler));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let s = Arc::new(ResetRadarService::new(&cfg));
        for healthy in [true, true, false] {
            s.poll(true).await;
            assert_eq!(s.full()["healthy"], healthy);
            assert_eq!(s.live()["unread_count"], 0);
        }
        s.poll(true).await;
        assert_eq!(s.live()["unread_count"], 1);
        assert_eq!(s.live()["healthy"], true);
        server.abort();
    }

    #[test]
    fn isolated_baselines_recovery_and_stale_config_results() {
        let dir = TestDir::new();
        let mut cfg = config(&dir, Mode::Builtin);
        cfg.reset_radar.source_nextreset_codex_rss = true;
        cfg.reset_radar.source_geminiradar = true;
        let s = ResetRadarService::new(&cfg);
        let revision = s.inner.read().unwrap().revision;
        let apply = |name: &str, result: Fetch| {
            s.apply_fetch(revision, name, name.into(), Instant::now(), result)
        };
        let rss = "nextreset_codex_rss";
        let good = |raw: &str| Ok(Some((parse_nextreset_codex_rss(raw), Cache::default())));
        apply("geminiradar", Err("bad HTML".into()));
        apply(rss, good(RSS));
        apply(
            rss,
            good(&RSS.replace("1234567890123456789", "1234567890123456790")),
        );
        assert_eq!(s.live()["unread_count"], 1);
        assert_eq!(s.live()["healthy"], false);
        apply(
            "geminiradar",
            Ok(Some((
                vec![notice(
                    "geminiradar",
                    "old",
                    PoolHint::Gemini,
                    "preview",
                    "",
                    "",
                    None,
                )],
                Cache::default(),
            ))),
        );
        assert_eq!(s.live()["healthy"], true);
        assert_eq!(s.live()["unread_count"], 1);
        cfg.reset_radar.mode = Mode::Off;
        s.configure(&cfg);
        apply(
            rss,
            good(&RSS.replace("1234567890123456789", "1234567890123456791")),
        );
        assert_eq!(s.inner.read().unwrap().saved.notices.len(), 1);
        assert_eq!(s.live()["unread_count"], 0);
    }

    #[tokio::test]
    async fn local_and_http_body_caps() {
        let dir = TestDir::new();
        let path = dir.0.join("large.json");
        fs::File::create(&path).unwrap().set_len(LIMIT + 1).unwrap();
        assert!(read_local(&path, None).is_err());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async { format!("[]{}", " ".repeat(LIMIT as usize)) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = fetch(&client("direct").unwrap(), "custom", &url, Cache::default()).await;
        assert_eq!(result.err().as_deref(), Some("body too large"));
        server.abort();
    }

    #[test]
    fn bounded_state_and_live_view() {
        let dir = TestDir::new();
        let s = ResetRadarService::new(&config(&dir, Mode::LocalFile));
        let t = now();
        let row = notice(
            "custom",
            "x",
            PoolHint::Both,
            &"重".repeat(170),
            &"文".repeat(300),
            "file:///tmp",
            None,
        );
        assert_eq!(row.title.chars().count(), 160);
        assert_eq!(row.summary.chars().count(), 280);
        let mut g = s.inner.write().unwrap();
        for batch in 0..3 {
            let rows = (0..1000)
                .map(|i| ResetNotice {
                    key: format!("{batch}:{i}"),
                    ..row.clone()
                })
                .collect();
            g.saved.ingest(rows, false, t);
        }
        assert_eq!(g.saved.seen.len(), 2000);
        assert_eq!(g.saved.notices.len(), 50);
        assert_eq!(g.active(t + DAY - 1).count(), 50);
        assert_eq!(g.active(t + DAY).count(), 0);
        drop(g);
        assert_eq!(s.live()["active_notices"].as_array().unwrap().len(), 10);
        assert_eq!(s.live()["unread_gemini"], 50);
        assert_eq!(s.live()["unread_codex"], 50);
    }
}
