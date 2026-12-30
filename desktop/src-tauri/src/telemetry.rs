use crate::config::UserConfig;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ipc_client::request;

#[derive(Clone, Debug, Serialize)]
pub struct SparkPoint {
    pub t: f64,
    pub v: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaPoolData {
    #[serde(flatten)]
    pub forecast_fields: serde_json::Map<String, Value>,
    pub id: String,
    pub label: String,
    pub short_tag: String,
    /// Low-luminance matte outer base & inner remaining-fill colors for crisp white text contrast
    pub bg_base: String,
    pub bg_fill: String,
    pub edge_color: String,
    pub accent: String,
    pub rem_pct: Option<f64>,
    #[serde(rename = "stateRev")]
    pub state_rev: Option<u64>,
    pub last_anchor_ts: Option<f64>,
    pub last_anchor_rem_pct: Option<f64>,
    pub est_uncertainty_pct: Option<f64>,
    pub sub_int_pct: Option<f64>,
    pub window_5h_pct: Option<f64>,
    pub in_flight: bool,
    pub peer_in_flight: bool,
    pub active_count: usize,
    pub peer_active_count: usize,
    pub active_model: Option<String>,
    pub active_models: Vec<ModelFlightCount>,
    pub calls_1h: u64,
    pub credits: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits_mode: Option<bool>,
    pub credits_rate_live: Option<f64>,
    pub credits_rate_sustained: Option<f64>,
    pub credits_rate_1h: Option<f64>,
    pub credits_rate_6h: Option<f64>,
    pub credits_rate_24h: Option<f64>,
    pub credits_eta_hours: Option<f64>,
    pub credits_pace_ratio: Option<f64>,
    pub alert_tag: Option<String>,
    pub rate_live: Option<f64>,
    pub rate_remote: Option<f64>,
    pub rate_peer: Option<f64>,
    pub rate_cloud: Option<f64>,
    // Older nodes omit the rate, which lets the dashboard use its legacy fallback.
    #[serde(rename = "rateSustained", skip_serializing_if = "Option::is_none")]
    pub rate_sustained: Option<f64>,
    pub rate_1h: Option<f64>,
    pub rate_6h: Option<f64>,
    pub rate_24h: Option<f64>,
    pub pace_ratio: Option<f64>,
    pub eta_exhaust_hours: Option<f64>,
    pub hours_until_reset: Option<f64>,
    pub reset_time: Option<String>,
    pub bp_to_next_step: Option<f64>,
    pub sparkline: Vec<SparkPoint>,
}

fn effective_credits_mode(mode: Option<bool>, rem_pct: Option<f64>, credits: Option<f64>) -> bool {
    mode.unwrap_or_else(|| {
        // Legacy nodes use half-up rounding to four decimal places on the UBP scale.
        rem_pct.is_some_and(|pct| {
            let rem_ubp = (pct * 100_000.0).round() as i64;
            rem_ubp.saturating_add(5) / 10 <= 50
        }) && credits.is_some_and(|cr| cr > 0.0)
    })
}

// Preserve missing versus explicit null when crossing the JS bridge.
// The nested metadata remains in the daemon's wire format.
fn forecast_fields(pool: Option<&Value>) -> serde_json::Map<String, Value> {
    let mut fields: serde_json::Map<String, Value> = [
        ("rate_window", "rateWindow"),
        ("eta_window_hours", "etaWindowHours"),
        ("pace_window_ratio", "paceWindowRatio"),
        ("rate_trend", "rateTrend"),
        ("eta_trend_hours", "etaTrendHours"),
        ("pace_trend_ratio", "paceTrendRatio"),
        ("credits_rate_window", "creditsRateWindow"),
        ("credits_eta_window_hours", "creditsEtaWindowHours"),
        ("credits_pace_window_ratio", "creditsPaceWindowRatio"),
        ("credits_rate_trend", "creditsRateTrend"),
        ("credits_eta_trend_hours", "creditsEtaTrendHours"),
        ("credits_pace_trend_ratio", "creditsPaceTrendRatio"),
        ("forecast", "forecast"),
    ]
    .into_iter()
    .filter_map(|(src, dst)| Some((dst.into(), pool?.get(src)?.clone())))
    .collect();
    // The legacy Option<f64> skips None. Preserve a wire null without
    // duplicating the normal field when it holds a number.
    if pool.and_then(|v| v.get("rate_sustained")) == Some(&Value::Null) {
        fields.insert("rateSustained".into(), Value::Null);
    }
    fields
}

impl QuotaPoolData {
    pub fn uses_credits(&self) -> bool {
        effective_credits_mode(self.credits_mode, self.rem_pct, self.credits)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelFlightCount {
    pub model: String,
    pub short_name: String,
    pub count: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountCardData {
    pub id: String,
    pub name: String,
    pub active_count: usize,
    pub active_model: Option<String>,
    pub active_models: Vec<ModelFlightCount>,
    pub calls_1h: u64,
    pub calls_6h: u64,
    pub credits: Option<f64>,
    pub alert_tag: Option<String>,
    pub pools: Vec<QuotaPoolData>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ActiveFlightBrief {
    pub flight_id: String,
    pub project_name: String,
    pub model: String,
    #[serde(rename = "shortName")]
    pub short_name: String,
    pub role: String,
    pub elapsed_sec: f64,
    pub channel: String,
    pub peer_id: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerNodeSummary {
    pub peer_id: String,
    pub addr: String,
    pub online: bool,
    pub age_sec: f64,
    pub mode: String,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub active_flights: usize,
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetNoticeItem {
    pub key: String,
    pub pool: String,
    pub kind: String,
    pub title: String,
    pub source_url: Option<String>,
    pub verified_landed_at: Option<i64>,
    pub verified_codex_at: Option<i64>,
    pub verified_gemini_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetRadarSummary {
    pub mode: String,
    pub healthy: bool,
    pub stale: bool,
    pub unread_count: u64,
    pub unread_codex: u64,
    pub unread_gemini: u64,
    pub active_notices: Vec<ResetNoticeItem>,
}

fn parse_reset_radar(r: &Value) -> ResetRadarSummary {
    let active_notices = r["active_notices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| n["unread"] != false && n["acked"] != true)
        .map(|n| ResetNoticeItem {
            key: as_str(n.get("key").or_else(|| n.get("notice_key"))).unwrap_or_default(),
            pool: as_str(n.get("pool").or_else(|| n.get("provider"))).unwrap_or_default(),
            kind: as_str(n.get("kind")).unwrap_or_default(),
            title: as_str(n.get("title")).unwrap_or_default(),
            source_url: as_str(n.get("source_url").or_else(|| n.get("url"))),
            verified_landed_at: n["verified_landed_at"].as_i64(),
            verified_codex_at: n["verified_codex_at"].as_i64(),
            verified_gemini_at: n["verified_gemini_at"].as_i64(),
        })
        .collect();
    ResetRadarSummary {
        mode: as_str(r.get("mode")).unwrap_or_else(|| "off".into()),
        healthy: r["healthy"].as_bool().unwrap_or(true),
        stale: as_bool(r.get("stale")),
        unread_count: as_u64(r.get("unread_count")),
        unread_codex: as_u64(r.get("unread_codex")),
        unread_gemini: as_u64(r.get("unread_gemini")),
        active_notices,
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySnapshot {
    pub t: Option<f64>,
    pub forecast_schema_version: Option<u32>,
    pub reset_radar: ResetRadarSummary,
    #[serde(rename = "daemonGen")]
    pub daemon_gen: Option<u64>,
    #[serde(rename = "paceWindowSec")]
    pub pace_window_sec: Option<u64>,
    pub source: String, // "live_mem" | "local_file" | "none"
    pub transport: Option<String>,
    pub fetched_at_ms: u64,
    pub updated_at: Option<String>,
    pub error: Option<String>,
    pub peer_sync_mode: String,
    pub peers: Vec<PeerNodeSummary>,
    pub accounts: Vec<AccountCardData>,
    pub active_flights: Vec<ActiveFlightBrief>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySeriesPoint {
    pub t: f64,
    pub kind: String,
    pub codex_smooth_pct: Option<f64>,
    pub codex_server_pct: Option<f64>,
    #[serde(rename = "codexAnchorTs")]
    pub codex_anchor_ts: Option<f64>,
    pub codex_credits: Option<f64>,
    #[serde(rename = "codexCreditsTs")]
    pub codex_credits_ts: Option<f64>,
    pub gemini_weekly_pct: Option<f64>,
    pub gemini_5h_pct: Option<f64>,
    pub claude_weekly_pct: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebitEventItem {
    pub ts: String,
    pub t: f64,
    pub channel: String,
    pub model: String,
    pub delta_bp: f64,
    pub equiv_out_tokens: u64,
    pub elapsed_sec: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BucketDebitEvent {
    pub t: f64,
    pub pool: String,
    pub model: String,
    pub short_name: String,
    pub bp: f64,
    pub dur: f64,
    #[serde(default)]
    pub unlinked: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryBundle {
    #[serde(rename = "daemonGen")]
    pub daemon_gen: Option<u64>,
    pub t: f64,
    #[serde(rename = "codexStateRev")]
    pub codex_state_rev: Option<u64>,
    #[serde(rename = "codexCreditsMode")]
    pub codex_credits_mode: Option<bool>,
    #[serde(rename = "codexCredits")]
    pub codex_credits: Option<f64>,
    pub hours: f64,
    pub series: Vec<HistorySeriesPoint>,
    pub recent_debits: Vec<DebitEventItem>,
    pub bucket_events: Vec<BucketDebitEvent>,
}

#[derive(Clone, Debug, Default)]
pub struct CachedExtras {
    pub sparklines: HashMap<String, Vec<SparkPoint>>,
}

impl TelemetrySnapshot {
    pub fn empty(err: Option<String>) -> Self {
        Self {
            reset_radar: parse_reset_radar(&Value::Null),
            daemon_gen: None,
            t: None,
            forecast_schema_version: None,
            pace_window_sec: None,
            source: "none".to_string(),
            transport: None,
            fetched_at_ms: now_ms(),
            updated_at: None,
            error: err,
            peer_sync_mode: "low_bw".to_string(),
            peers: vec![],
            accounts: vec![],
            active_flights: vec![],
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn as_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| x.as_f64()).filter(|n| n.is_finite())
}

fn as_u64(v: Option<&Value>) -> u64 {
    v.and_then(|x| x.as_u64())
        .or_else(|| v.and_then(|x| x.as_f64()).map(|n| n.max(0.0) as u64))
        .unwrap_or(0)
}

fn as_str(v: Option<&Value>) -> Option<String> {
    v.and_then(|x| x.as_str()).map(|s| s.to_string())
}

fn as_bool(v: Option<&Value>) -> bool {
    v.and_then(|x| x.as_bool()).unwrap_or(false)
}

fn compact_model_name(m: &str) -> String {
    let low = m.to_lowercase();
    if low.contains("opus") {
        return "Opus".to_string();
    }
    if low.contains("sonnet") {
        return "Sonnet".to_string();
    }
    if low.contains("haiku") {
        return "Haiku".to_string();
    }
    if low.contains("claude") {
        return "Claude".to_string();
    }
    if low.contains("flash") {
        return "Flash".to_string();
    }
    m.chars().take(12).collect()
}

fn ultra_short_model_name(m: &str) -> String {
    let low = m.to_lowercase();
    if low.contains("opus") {
        return "Opus".to_string();
    }
    if low.contains("sonnet") {
        return "Son".to_string();
    }
    if low.contains("haiku") {
        return "Haik".to_string();
    }
    if low.contains("claude") {
        return "Cld".to_string();
    }
    if low.contains("flash") {
        return "Flsh".to_string();
    }
    // Generic zero-maintenance short name
    let parts: Vec<&str> = m
        .split(|c: char| c == '-' || c == '_' || c == '/' || c == ':')
        .filter(|s| !s.is_empty())
        .collect();
    let ver = parts
        .iter()
        .find(|p| {
            p.chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
        })
        .copied();
    let skip = [
        "gpt", "gemini", "claude", "high", "medium", "low", "pro", "preview", "latest",
    ];
    let stem = parts.iter().find(|p| {
        let lp = p.to_lowercase();
        !skip.contains(&lp.as_str())
            && !p
                .chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
    });
    match (ver, stem) {
        (Some(v), Some(s)) => {
            let lead = s.chars().next().unwrap_or('X').to_ascii_uppercase();
            v.chars().take(3).chain(std::iter::once(lead)).collect()
        }
        (Some(v), None) => v.chars().take(5).collect(),
        (None, Some(s)) => s.chars().take(5).collect(),
        (None, None) => m.chars().take(6).collect(),
    }
}

fn extract_sparkline(
    series: &[Value],
    extractor: impl Fn(&Value) -> Option<f64>,
) -> Vec<SparkPoint> {
    let mut raw: Vec<SparkPoint> = Vec::new();
    let max_t = series
        .iter()
        .rev()
        .find_map(|p| as_f64(p.get("t")))
        .unwrap_or(0.0);
    let cutoff = max_t - 6.0 * 3600.0;

    for pt in series {
        let Some(t) = as_f64(pt.get("t")) else {
            continue;
        };
        if t < cutoff {
            continue;
        }
        let Some(v) = extractor(pt) else { continue };
        if let Some(last) = raw.last_mut() {
            if (t - last.t).abs() < 1e-3 {
                last.v = v;
                continue;
            }
        }
        raw.push(SparkPoint { t, v });
    }

    if raw.len() <= 36 {
        return raw;
    }
    let step = (raw.len() - 1) as f64 / 35.0;
    let mut sampled = Vec::with_capacity(36);
    for i in 0..36 {
        let idx = ((i as f64) * step).round() as usize;
        sampled.push(raw[idx.min(raw.len() - 1)].clone());
    }
    sampled
}

fn parse_flights(arr: Option<&Vec<Value>>) -> Vec<ActiveFlightBrief> {
    let mut out = Vec::new();
    if let Some(list) = arr {
        for fl in list.iter().take(64) {
            let model = as_str(fl.get("model")).unwrap_or_else(|| "unknown".to_string());
            out.push(ActiveFlightBrief {
                flight_id: as_str(fl.get("flight_id")).unwrap_or_default(),
                project_name: as_str(fl.get("project_name")).unwrap_or_else(|| "host".to_string()),
                short_name: ultra_short_model_name(&model),
                model,
                role: as_str(fl.get("role")).unwrap_or_else(|| "worker".to_string()),
                elapsed_sec: as_f64(fl.get("elapsed_sec"))
                    .or_else(|| as_f64(fl.get("age_sec")))
                    .unwrap_or(0.0),
                channel: as_str(fl.get("channel")).unwrap_or_default(),
                peer_id: as_str(fl.get("peer_id")).unwrap_or_default(),
            });
        }
    }
    out
}

fn parse_peers(arr: Option<&Vec<Value>>) -> Vec<PeerNodeSummary> {
    let mut out = Vec::new();
    if let Some(list) = arr {
        for p in list.iter().take(32) {
            let models = p
                .get("models")
                .map(|v| {
                    if let Some(a) = v.as_array() {
                        a.iter()
                            .filter_map(|x| x.as_str().map(|s| compact_model_name(s)))
                            .collect()
                    } else if let Some(s) = v.as_str() {
                        s.split(',')
                            .map(|x| x.trim())
                            .filter(|x| !x.is_empty())
                            .map(compact_model_name)
                            .collect()
                    } else {
                        vec![]
                    }
                })
                .unwrap_or_default();
            out.push(PeerNodeSummary {
                peer_id: as_str(p.get("peer_id")).unwrap_or_default(),
                addr: as_str(p.get("addr")).unwrap_or_default(),
                online: as_bool(p.get("online")),
                age_sec: as_f64(p.get("age_sec")).unwrap_or(0.0),
                mode: as_str(p.get("mode")).unwrap_or_else(|| "low_bw".to_string()),
                rx_packets: as_u64(p.get("rx_packets")),
                rx_bytes: as_u64(p.get("rx_bytes")),
                active_flights: as_u64(p.get("active_flights")) as usize,
                models,
            });
        }
    }
    out
}

// Keep precedence and fallback in sync with PoolCode::from_channel_and_model.
fn flight_pool(flight: &ActiveFlightBrief) -> &'static str {
    let channel = flight.channel.to_lowercase();
    let model = flight.model.to_lowercase();
    if matches!(channel.as_str(), "codex" | "c")
        || model == "codex"
        || ["gpt", "o3", "o4"]
            .iter()
            .any(|prefix| model.starts_with(prefix))
    {
        "codex"
    } else if matches!(channel.as_str(), "claude" | "l")
        || ["claude", "opus", "sonnet", "haiku"]
            .iter()
            .any(|alias| model.contains(alias))
    {
        "claude"
    } else {
        "gemini"
    }
}

fn pool_flight_summary(
    flights: &[ActiveFlightBrief],
    pool_kind: &str, // "codex" | "gemini" | "claude"
) -> (usize, usize, Option<String>, Vec<ModelFlightCount>) {
    let matching: Vec<&ActiveFlightBrief> = flights
        .iter()
        .filter(|f| flight_pool(f) == pool_kind)
        .collect();
    let local_cnt = matching.iter().filter(|f| f.peer_id.is_empty()).count();
    let peer_cnt = matching.iter().filter(|f| !f.peer_id.is_empty()).count();
    let (summary_label, models) = summarize_models(&matching);
    (local_cnt, peer_cnt, summary_label, models)
}

fn summarize_models(flights: &[&ActiveFlightBrief]) -> (Option<String>, Vec<ModelFlightCount>) {
    // Only the UI can merge models by label after applying user aliases.
    let mut grouped: HashMap<&str, ModelFlightCount> = HashMap::new();
    for f in flights {
        let entry = grouped.entry(&f.model).or_insert_with(|| ModelFlightCount {
            model: f.model.clone(),
            short_name: f.short_name.clone(),
            count: 0,
        });
        entry.count += 1;
    }
    let mut models: Vec<ModelFlightCount> = grouped.into_values().collect();
    models.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.model.cmp(&b.model)));
    let summary_label = if models.is_empty() {
        None
    } else if models.len() == 1 {
        Some(models[0].short_name.clone())
    } else {
        Some(format!("{}+{}", models[0].short_name, models.len() - 1))
    };
    (summary_label, models)
}

fn account_flight_summary(
    flights: &[ActiveFlightBrief],
    channel: &str,
) -> (usize, Option<String>, Vec<ModelFlightCount>) {
    let matching: Vec<&ActiveFlightBrief> = flights
        .iter()
        .filter(|f| match channel {
            "codex" => flight_pool(f) == "codex",
            _ => flight_pool(f) != "codex",
        })
        .collect();
    let (summary_label, models) = summarize_models(&matching);
    (matching.len(), summary_label, models)
}

fn parse_live_fast(root: &Value, cfg: &UserConfig, extras: &CachedExtras) -> TelemetrySnapshot {
    let flights = parse_flights(root.get("active_flights").and_then(|v| v.as_array()));
    let peers = parse_peers(root.get("peers").and_then(|v| v.as_array()));
    let peer_sync_mode =
        as_str(root.get("peer_sync_mode")).unwrap_or_else(|| cfg.peer_sync_mode.clone());
    let (codex_act, codex_mod, codex_mods) = account_flight_summary(&flights, "codex");
    let (google_act, google_mod, google_mods) = account_flight_summary(&flights, "agy");

    let (c_loc, c_peer, c_mod, c_mods) = pool_flight_summary(&flights, "codex");
    let (g_loc, g_peer, g_mod, g_mods) = pool_flight_summary(&flights, "gemini");
    let (cl_loc, cl_peer, cl_mod, cl_mods) = pool_flight_summary(&flights, "claude");

    let c = root.get("codex");
    let g = root.get("gemini");
    let cl = root.get("claude_agy");

    let codex_eta = as_f64(c.and_then(|x| x.get("eta_exhaust_hours")));
    let codex_rem_pct = as_f64(c.and_then(|x| x.get("rem_pct")));
    let codex_credits = as_f64(c.and_then(|x| x.get("credits")));
    let credits_mode = c
        .and_then(|x| x.get("credits_mode"))
        .and_then(Value::as_bool);
    let codex_credits_mode = effective_credits_mode(credits_mode, codex_rem_pct, codex_credits);
    let codex_sparkline = extras.sparklines.get(if codex_credits_mode {
        "codex-gpt-credits"
    } else {
        "codex-gpt"
    });
    let codex_credits_eta = as_f64(c.and_then(|x| x.get("credits_eta_hours")));
    let credits_rate_live = as_f64(c.and_then(|x| x.get("credits_rate_live")));
    let credits_rate_1h = as_f64(c.and_then(|x| x.get("credits_rate_1h")));
    let credits_rate_6h = as_f64(c.and_then(|x| x.get("credits_rate_6h")));
    let credits_rate_sustained = match c.and_then(|x| x.get("credits_rate_sustained")) {
        // An explicit null means the daemon has no sustained estimate.
        Some(value) => as_f64(Some(value)),
        None if codex_credits_mode => codex_credits
            .zip(codex_credits_eta)
            .filter(|&(_, hours)| hours > 0.)
            .map(|(balance, hours)| balance / hours)
            .filter(|rate| rate.is_finite())
            .or_else(|| {
                [credits_rate_6h, credits_rate_1h, credits_rate_live]
                    .into_iter()
                    .flatten()
                    .find(|&rate| rate >= 0.1)
            }),
        None => None,
    };
    let alert_eta = if codex_credits_mode {
        codex_credits_eta
    } else {
        codex_eta
    };
    let codex_h_reset = as_f64(c.and_then(|x| x.get("hours_until_reset")));
    let codex_alert = match (alert_eta, codex_h_reset) {
        (Some(eta), Some(hr)) if eta < hr * 0.7 && eta < 48.0 => {
            Some(format!("约{}h尽", eta.round() as i64))
        }
        _ => None,
    };

    let g5 = as_f64(g.and_then(|x| x.get("window_5h_pct")));
    let gem_eta = as_f64(g.and_then(|x| x.get("eta_exhaust_hours")));
    let gem_h_reset = as_f64(g.and_then(|x| x.get("hours_until_reset")));
    let google_alert = if let Some(v5) = g5 {
        if v5 < 70.0 {
            Some(format!("5h {}%", v5.round() as i64))
        } else {
            match (gem_eta, gem_h_reset) {
                (Some(eta), Some(hr)) if eta < hr * 0.7 && eta < 48.0 => {
                    Some(format!("约{}h尽", eta.round() as i64))
                }
                _ => None,
            }
        }
    } else {
        None
    };

    let codex_calls_1h = as_u64(c.and_then(|x| x.get("calls_1h")));
    let gem_calls_1h = as_u64(g.and_then(|x| x.get("calls_1h")));
    let cl_calls_1h = as_u64(cl.and_then(|x| x.get("calls_1h")));
    let cl_calls_6h = as_u64(cl.and_then(|x| x.get("calls_6h")));

    let openai_card = AccountCardData {
        id: "openai".to_string(),
        name: cfg.openai_name.clone(),
        active_count: codex_act,
        active_model: codex_mod,
        active_models: codex_mods,
        calls_1h: codex_calls_1h,
        calls_6h: as_u64(c.and_then(|x| x.get("calls_6h"))),
        credits: codex_credits,
        alert_tag: codex_alert.clone(),
        pools: vec![QuotaPoolData {
            forecast_fields: forecast_fields(c),
            id: "codex-gpt".to_string(),
            label: "GPT (Codex)".to_string(),
            short_tag: "GPT".to_string(),
            bg_base: "#1E304F".to_string(),
            bg_fill: "#254D8A".to_string(),
            edge_color: "#60A5FA".to_string(),
            accent: "#3B82F6".to_string(),
            rem_pct: codex_rem_pct,
            state_rev: c.and_then(|x| x.get("state_rev")).and_then(Value::as_u64),
            last_anchor_ts: as_f64(c.and_then(|x| x.get("last_anchor_ts"))),
            last_anchor_rem_pct: as_f64(c.and_then(|x| x.get("last_anchor_rem_pct"))),
            est_uncertainty_pct: as_f64(c.and_then(|x| x.get("est_uncertainty_pct"))),
            sub_int_pct: as_f64(c.and_then(|x| x.get("server_rem_int"))),
            window_5h_pct: as_f64(c.and_then(|x| x.get("window_5h_pct"))),
            in_flight: as_bool(c.and_then(|x| x.get("in_flight"))),
            peer_in_flight: as_bool(c.and_then(|x| x.get("peer_in_flight"))),
            active_count: c_loc,
            peer_active_count: c_peer,
            active_model: c_mod,
            active_models: c_mods,
            calls_1h: codex_calls_1h,
            credits: codex_credits,
            credits_mode,
            credits_rate_live,
            credits_rate_sustained,
            credits_rate_1h,
            credits_rate_6h,
            credits_rate_24h: as_f64(c.and_then(|x| x.get("credits_rate_24h"))),
            credits_eta_hours: codex_credits_eta,
            credits_pace_ratio: as_f64(c.and_then(|x| x.get("credits_pace_ratio"))),
            alert_tag: codex_alert,
            rate_live: as_f64(c.and_then(|x| x.get("rate_live"))),
            rate_remote: as_f64(c.and_then(|x| x.get("rate_remote"))),
            rate_peer: as_f64(c.and_then(|x| x.get("rate_peer"))),
            rate_cloud: as_f64(c.and_then(|x| x.get("rate_cloud"))),
            rate_sustained: as_f64(c.and_then(|x| x.get("rate_sustained"))),
            rate_1h: as_f64(c.and_then(|x| x.get("rate_1h"))),
            rate_6h: as_f64(c.and_then(|x| x.get("rate_6h"))),
            rate_24h: as_f64(c.and_then(|x| x.get("rate_24h"))),
            pace_ratio: as_f64(c.and_then(|x| x.get("pace_ratio"))),
            eta_exhaust_hours: codex_eta,
            hours_until_reset: codex_h_reset,
            reset_time: as_str(c.and_then(|x| x.get("reset_time"))),
            bp_to_next_step: as_f64(c.and_then(|x| x.get("bp_to_next_step"))),
            sparkline: codex_sparkline.cloned().unwrap_or_default(),
        }],
    };

    let google_card = AccountCardData {
        id: "google".to_string(),
        name: cfg.google_name.clone(),
        active_count: google_act,
        active_model: google_mod,
        active_models: google_mods,
        calls_1h: gem_calls_1h + cl_calls_1h,
        calls_6h: as_u64(g.and_then(|x| x.get("calls_6h"))) + cl_calls_6h,
        credits: None,
        alert_tag: google_alert.clone(),
        pools: vec![
            QuotaPoolData {
                forecast_fields: forecast_fields(g),
                id: "google-gemini".to_string(),
                label: "Gemini".to_string(),
                short_tag: "GEM".to_string(),
                bg_base: "#183834".to_string(),
                bg_fill: "#1A5C4D".to_string(),
                edge_color: "#34D399".to_string(),
                accent: "#10B981".to_string(),
                rem_pct: as_f64(g.and_then(|x| x.get("rem_pct"))),
                state_rev: None,
                last_anchor_ts: as_f64(g.and_then(|x| x.get("last_anchor_ts"))),
                last_anchor_rem_pct: as_f64(g.and_then(|x| x.get("last_anchor_rem_pct"))),
                est_uncertainty_pct: as_f64(g.and_then(|x| x.get("est_uncertainty_pct"))),
                sub_int_pct: None,
                window_5h_pct: g5,
                in_flight: as_bool(g.and_then(|x| x.get("in_flight"))),
                peer_in_flight: as_bool(g.and_then(|x| x.get("peer_in_flight"))),
                active_count: g_loc,
                peer_active_count: g_peer,
                active_model: g_mod,
                active_models: g_mods,
                calls_1h: gem_calls_1h,
                credits: None,
                credits_mode: Some(false),
                credits_rate_live: None,
                credits_rate_sustained: None,
                credits_rate_1h: None,
                credits_rate_6h: None,
                credits_rate_24h: None,
                credits_eta_hours: None,
                credits_pace_ratio: None,
                alert_tag: google_alert,
                rate_live: as_f64(g.and_then(|x| x.get("rate_live"))),
                rate_remote: as_f64(g.and_then(|x| x.get("rate_remote"))),
                rate_peer: as_f64(g.and_then(|x| x.get("rate_peer"))),
                rate_cloud: as_f64(g.and_then(|x| x.get("rate_cloud"))),
                rate_sustained: as_f64(g.and_then(|x| x.get("rate_sustained"))),
                rate_1h: as_f64(g.and_then(|x| x.get("rate_1h"))),
                rate_6h: as_f64(g.and_then(|x| x.get("rate_6h"))),
                rate_24h: as_f64(g.and_then(|x| x.get("rate_24h"))),
                pace_ratio: as_f64(g.and_then(|x| x.get("pace_ratio"))),
                eta_exhaust_hours: gem_eta,
                hours_until_reset: gem_h_reset,
                reset_time: as_str(g.and_then(|x| x.get("reset_time"))),
                bp_to_next_step: None,
                sparkline: extras
                    .sparklines
                    .get("google-gemini")
                    .cloned()
                    .unwrap_or_default(),
            },
            QuotaPoolData {
                forecast_fields: forecast_fields(cl),
                id: "google-claude".to_string(),
                label: cfg.effective_claude_name(),
                short_tag: "CLD".to_string(),
                bg_base: "#342922".to_string(),
                bg_fill: "#6B4A20".to_string(),
                edge_color: "#FBBF24".to_string(),
                accent: "#F59E0B".to_string(),
                rem_pct: as_f64(cl.and_then(|x| x.get("rem_pct"))),
                state_rev: None,
                last_anchor_ts: as_f64(cl.and_then(|x| x.get("last_anchor_ts"))),
                last_anchor_rem_pct: as_f64(cl.and_then(|x| x.get("last_anchor_rem_pct"))),
                est_uncertainty_pct: as_f64(cl.and_then(|x| x.get("est_uncertainty_pct"))),
                sub_int_pct: None,
                window_5h_pct: as_f64(cl.and_then(|x| x.get("window_5h_pct"))),
                in_flight: as_bool(cl.and_then(|x| x.get("in_flight"))),
                peer_in_flight: as_bool(cl.and_then(|x| x.get("peer_in_flight"))),
                active_count: cl_loc,
                peer_active_count: cl_peer,
                active_model: cl_mod,
                active_models: cl_mods,
                calls_1h: cl_calls_1h,
                credits: None,
                credits_mode: Some(false),
                credits_rate_live: None,
                credits_rate_sustained: None,
                credits_rate_1h: None,
                credits_rate_6h: None,
                credits_rate_24h: None,
                credits_eta_hours: None,
                credits_pace_ratio: None,
                alert_tag: None,
                rate_live: as_f64(cl.and_then(|x| x.get("rate_live"))),
                rate_remote: as_f64(cl.and_then(|x| x.get("rate_remote"))),
                rate_peer: as_f64(cl.and_then(|x| x.get("rate_peer"))),
                rate_cloud: as_f64(cl.and_then(|x| x.get("rate_cloud"))),
                rate_sustained: as_f64(cl.and_then(|x| x.get("rate_sustained"))),
                rate_1h: as_f64(cl.and_then(|x| x.get("rate_1h"))),
                rate_6h: as_f64(cl.and_then(|x| x.get("rate_6h"))),
                rate_24h: as_f64(cl.and_then(|x| x.get("rate_24h"))),
                pace_ratio: as_f64(cl.and_then(|x| x.get("pace_ratio"))),
                eta_exhaust_hours: as_f64(cl.and_then(|x| x.get("eta_exhaust_hours"))),
                hours_until_reset: as_f64(cl.and_then(|x| x.get("hours_until_reset"))),
                reset_time: as_str(cl.and_then(|x| x.get("reset_time"))),
                bp_to_next_step: None,
                sparkline: extras
                    .sparklines
                    .get("google-claude")
                    .cloned()
                    .unwrap_or_default(),
            },
        ],
    };

    TelemetrySnapshot {
        reset_radar: parse_reset_radar(&root["reset_radar"]),
        daemon_gen: root.get("daemon_gen").and_then(Value::as_u64),
        t: as_f64(root.get("t")),
        forecast_schema_version: root
            .get("forecast_schema_version")
            .and_then(Value::as_u64)
            .and_then(|v| v.try_into().ok()),
        pace_window_sec: root.get("pace_window_sec").and_then(Value::as_u64),
        source: "live_mem".to_string(),
        transport: None,
        fetched_at_ms: now_ms(),
        updated_at: as_str(root.get("updated_at")),
        error: None,
        peer_sync_mode,
        peers,
        accounts: vec![openai_card, google_card],
        active_flights: flights,
    }
}

pub fn extract_extras_from_series(root: &Value) -> CachedExtras {
    let mut sparklines = HashMap::new();
    let series = root
        .get("series")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);

    let percent = |v: f64| v.clamp(0.0, 100.0);
    let codex_pct = |p: &Value| {
        as_f64(p.get("codex_smooth_pct"))
            .or_else(|| as_f64(p.get("codex_inferred_pct")))
            .or_else(|| as_f64(p.get("codex_server_pct")))
            .map(percent)
    };
    let credits = |p: &Value| as_f64(p.get("codex_credits")).filter(|&v| v >= 0.0);
    sparklines.insert(
        "codex-gpt".to_string(),
        extract_sparkline(series, codex_pct),
    );
    sparklines.insert(
        "codex-gpt-credits".to_string(),
        extract_sparkline(series, credits),
    );
    sparklines.insert(
        "google-gemini".to_string(),
        extract_sparkline(series, |p| as_f64(p.get("gemini_weekly_pct")).map(percent)),
    );
    sparklines.insert(
        "google-claude".to_string(),
        extract_sparkline(series, |p| as_f64(p.get("claude_weekly_pct")).map(percent)),
    );

    CachedExtras { sparklines }
}

fn parse_history_bundle(root: &Value, hours: f64) -> HistoryBundle {
    let mut series = Vec::new();
    if let Some(arr) = root.get("series").and_then(|v| v.as_array()) {
        for pt in arr {
            let Some(t) = as_f64(pt.get("t")) else {
                continue;
            };
            series.push(HistorySeriesPoint {
                t,
                kind: as_str(pt.get("kind")).unwrap_or_default(),
                codex_smooth_pct: as_f64(pt.get("codex_smooth_pct"))
                    .or_else(|| as_f64(pt.get("codex_inferred_pct"))),
                codex_server_pct: as_f64(pt.get("codex_server_pct")),
                codex_anchor_ts: as_f64(pt.get("codex_anchor_ts")),
                codex_credits: as_f64(pt.get("codex_credits")),
                codex_credits_ts: as_f64(pt.get("codex_credits_ts")),
                gemini_weekly_pct: as_f64(pt.get("gemini_weekly_pct")),
                gemini_5h_pct: as_f64(pt.get("gemini_5h_pct")),
                claude_weekly_pct: as_f64(pt.get("claude_weekly_pct")),
            });
        }
    }

    let mut debits = Vec::new();
    if let Some(arr) = root.get("recent_debits").and_then(|v| v.as_array()) {
        for d in arr.iter().take(60) {
            debits.push(DebitEventItem {
                ts: as_str(d.get("ts")).unwrap_or_default(),
                t: as_f64(d.get("t")).unwrap_or(0.0),
                channel: as_str(d.get("channel")).unwrap_or_default(),
                model: as_str(d.get("model")).unwrap_or_default(),
                delta_bp: as_f64(d.get("delta_bp")).unwrap_or(0.0),
                equiv_out_tokens: as_u64(d.get("equiv_out_tokens")),
                elapsed_sec: as_f64(d.get("elapsed_sec")).unwrap_or(0.0),
            });
        }
    }

    let mut bucket_events = Vec::new();
    if let Some(arr) = root.get("bucket_events").and_then(|v| v.as_array()) {
        bucket_events.reserve(arr.len());
        let mut names = HashMap::new();
        for ev in arr {
            let Some(t) = as_f64(ev.get("t")) else {
                continue;
            };
            let model = ev.get("model").and_then(Value::as_str).unwrap_or_default();
            bucket_events.push(BucketDebitEvent {
                t,
                pool: as_str(ev.get("pool")).unwrap_or_default(),
                short_name: names
                    .entry(model)
                    .or_insert_with(|| ultra_short_model_name(model))
                    .clone(),
                unlinked: as_bool(ev.get("unlinked")) || model == "__unlinked__",
                model: model.to_owned(),
                bp: as_f64(ev.get("bp")).unwrap_or(0.0),
                dur: as_f64(ev.get("dur")).unwrap_or(0.0),
            });
        }
    }

    HistoryBundle {
        t: as_f64(root.get("t")).unwrap_or_else(|| (now_ms() as f64) / 1000.0),
        daemon_gen: root.get("daemon_gen").and_then(Value::as_u64),
        codex_state_rev: root.get("codex_state_rev").and_then(Value::as_u64),
        codex_credits_mode: root.get("codex_credits_mode").and_then(Value::as_bool),
        codex_credits: as_f64(root.get("codex_credits")),
        hours,
        series,
        recent_debits: debits,
        bucket_events,
    }
}

pub async fn fetch_extras(client: &reqwest::Client) -> Option<CachedExtras> {
    let (data, _) = request(
        client,
        "GET",
        "/history?hours=6&sparkline_only=1",
        None,
        1200,
    )
    .await
    .ok()?;
    Some(extract_extras_from_series(&data))
}

pub async fn fetch_history_bundle(
    client: &reqwest::Client,
    hours: f64,
) -> Result<HistoryBundle, String> {
    let (data, _) = request(
        client,
        "GET",
        &format!("/history?hours={hours}"),
        None,
        4000,
    )
    .await?;
    Ok(parse_history_bundle(&data, hours))
}

pub async fn fetch_fast_telemetry(
    client: &reqwest::Client,
    cfg: &UserConfig,
    extras: &CachedExtras,
) -> (TelemetrySnapshot, Option<CachedExtras>) {
    let snap = match request(client, "GET", "/live", None, 1000).await {
        Ok((data, transport)) => {
            let mut snap = parse_live_fast(&data, cfg, extras);
            snap.transport = Some(transport.to_owned());
            snap
        }
        Err(error) => TelemetrySnapshot::empty(Some(error)),
    };
    (snap, None)
}

pub async fn push_peer_sync_mode(client: &reqwest::Client, mode: &str) -> Result<(), String> {
    request(
        client,
        "POST",
        "/peer/mode",
        Some(serde_json::json!({"mode":mode})),
        1200,
    )
    .await
    .map(|_| ())
    .map_err(|error| {
        eprintln!("peer mode update failed: {error}");
        error
    })
}

pub async fn trigger_force_refresh(
    client: &reqwest::Client,
    cfg: &UserConfig,
    extras: &CachedExtras,
) -> (TelemetrySnapshot, Option<CachedExtras>) {
    if let Err(error) = request(client, "POST", "/refresh", None, 1200).await {
        return (TelemetrySnapshot::empty(Some(error)), None);
    }
    tokio::time::sleep(Duration::from_millis(850)).await;
    let new_ex = fetch_extras(client).await;
    let ex_ref = new_ex.as_ref().unwrap_or(extras);
    let (snap, ex2) = fetch_fast_telemetry(client, cfg, ex_ref).await;
    (snap, new_ex.or(ex2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn forecast_wire_preserves_null_zero_and_absence() {
        let live = json!({"t":100.0,"forecast_schema_version":1,
            "codex":{"credits_rate_window":0.0,"credits_rate_trend":null,"forecast":{"window":{"anchor_count":3}}},
            "gemini":{"rate_sustained":null,"rate_window":null,"rate_trend":1.2,"eta_trend_hours":21,"pace_window_ratio":0.0}});
        let v = serde_json::to_value(parse_live_fast(
            &live,
            &UserConfig::default(),
            &CachedExtras::default(),
        ))
        .unwrap();
        assert_eq!(v["forecastSchemaVersion"], 1);
        assert_eq!(v["t"], 100.0);
        let c = &v["accounts"][0]["pools"][0];
        assert_eq!(c["creditsRateWindow"], 0.0);
        assert_eq!(c.get("creditsRateTrend"), Some(&Value::Null));
        assert_eq!(c["forecast"]["window"]["anchor_count"], 3);
        let g = &v["accounts"][1]["pools"][0];
        assert_eq!(g.get("rateWindow"), Some(&Value::Null));
        assert_eq!(g.get("rateSustained"), Some(&Value::Null));
        assert_eq!(g["rateTrend"], 1.2);
        assert_eq!(g["etaTrendHours"], 21);
        assert_eq!(g["paceWindowRatio"], 0.0);
        assert!(v["accounts"][1]["pools"][1].get("rateTrend").is_none());
    }

    #[test]
    fn radar_bridge_defaults_and_maps_unread() {
        let bridge = |live| {
            serde_json::to_value(parse_live_fast(
                &live,
                &UserConfig::default(),
                &CachedExtras::default(),
            ))
            .unwrap()
        };
        assert_eq!(
            bridge(json!({}))["resetRadar"],
            json!({
                "mode":"off","healthy":true,"stale":false,"unreadCount":0,
                "unreadCodex":0,"unreadGemini":0,"activeNotices":[]
            })
        );
        let live = bridge(json!({"reset_radar":{"mode":"builtin","unread_count":1,
            "unread_gemini":1,"active_notices":[{"key":"k","pool":"gemini",
            "kind":"forecast","title":"Soon","source_url":"https://example.org",
            "verified_landed_at":123,"verified_codex_at":0,"verified_gemini_at":456}]}}));
        let radar = &live["resetRadar"];
        let notice = &radar["activeNotices"][0];
        assert_eq!(notice["verifiedLandedAt"], 123);
        assert_eq!(notice["verifiedCodexAt"], 0);
        assert_eq!(notice["verifiedGeminiAt"], 456);
        assert_eq!(radar["unreadGemini"], 1);
        assert_eq!(radar["unreadCodex"], 0);
        assert_eq!(
            radar["activeNotices"][0]["sourceUrl"],
            "https://example.org"
        );
    }

    #[test]
    fn live_bridges_pace_window_and_sustained_rates_for_all_pools() {
        let live = json!({
            "pace_window_sec": 300,
            "codex": {"rate_sustained": 25.12345},
            "gemini": {"rate_sustained": 0.0},
            "claude_agy": {"rate_sustained": 1.25}
        });
        let snapshot = parse_live_fast(&live, &UserConfig::default(), &CachedExtras::default());
        let bridged = serde_json::to_value(snapshot).unwrap();
        assert_eq!(bridged["paceWindowSec"], 300);
        let accounts = &bridged["accounts"];
        assert_eq!(accounts[0]["pools"][0]["rateSustained"], 25.12345);
        assert_eq!(accounts[1]["pools"][0]["rateSustained"], 0.0);
        assert_eq!(accounts[1]["pools"][1]["rateSustained"], 1.25);

        let legacy = parse_live_fast(&json!({}), &UserConfig::default(), &CachedExtras::default());
        assert_eq!(TelemetrySnapshot::empty(None).pace_window_sec, None);
        assert_eq!(legacy.pace_window_sec, None);
        let pool = serde_json::to_value(&legacy.accounts[0].pools[0]).unwrap();
        assert!(pool.get("rateSustained").is_none());
    }

    #[test]
    fn daemon_generation_survives_both_bridge_paths() {
        for generation in [1, (1 << 53) - 1, u64::MAX] {
            let root = json!({"daemon_gen": generation});
            let snapshot = parse_live_fast(&root, &UserConfig::default(), &CachedExtras::default());
            let history = parse_history_bundle(&root, 6.);
            assert_eq!(
                serde_json::to_value(snapshot).unwrap()["daemonGen"],
                generation
            );
            assert_eq!(
                serde_json::to_value(history).unwrap()["daemonGen"],
                generation
            );
        }
        assert_eq!(TelemetrySnapshot::empty(None).daemon_gen, None);
        assert_eq!(parse_history_bundle(&json!({}), 6.).daemon_gen, None);
    }

    #[test]
    fn r25_04_codex_revisions_round_trip_through_live_and_history() {
        for rev in [0, 42, u64::MAX] {
            let live = json!({
                "codex": {"state_rev": rev},
                "gemini": {"state_rev": rev},
                "claude_agy": {"state_rev": rev}
            });
            let snapshot = parse_live_fast(&live, &UserConfig::default(), &CachedExtras::default());
            let accounts = serde_json::to_value(snapshot.accounts).unwrap();
            assert_eq!(accounts[0]["pools"][0]["stateRev"], rev);
            for pool in accounts[1]["pools"].as_array().unwrap() {
                assert_eq!(pool.get("stateRev"), Some(&Value::Null));
            }
            let history = parse_history_bundle(&json!({"codex_state_rev": rev}), 6.);
            assert_eq!(serde_json::to_value(history).unwrap()["codexStateRev"], rev);
        }
        let legacy = parse_live_fast(&json!({}), &UserConfig::default(), &CachedExtras::default());
        assert_eq!(legacy.accounts[0].pools[0].state_rev, None);
        assert_eq!(parse_history_bundle(&json!({}), 6.).codex_state_rev, None);
    }

    #[test]
    fn r28_01_history_bridges_endpoint_credits_including_zero_and_legacy_absence() {
        for (mode, credits) in [(true, 0.), (false, 0.), (true, 12.34)] {
            let history = parse_history_bundle(
                &json!({"codex_credits_mode": mode, "codex_credits": credits}),
                1.,
            );
            let bridged = serde_json::to_value(history).unwrap();
            assert_eq!(bridged["codexCreditsMode"], mode);
            assert_eq!(bridged["codexCredits"], credits);
        }
        let legacy = parse_history_bundle(&json!({}), 1.);
        assert_eq!(legacy.codex_credits_mode, None);
        assert_eq!(legacy.codex_credits, None);
    }

    #[test]
    fn credit_mode_bridges_rates_and_alerts_on_credit_eta_only() {
        let mut live = json!({"codex": {
            "credits": 5331.82, "credits_mode": true, "eta_exhaust_hours": 0.,
            "credits_rate_sustained": 444.3,
            "credits_rate_live": 842., "credits_rate_1h": 90., "credits_rate_6h": 20.,
            "credits_rate_24h": 5., "credits_eta_hours": 12., "credits_pace_ratio": 2.,
            "hours_until_reset": 24.
        }});
        let parse =
            |v: &Value| parse_live_fast(v, &UserConfig::default(), &CachedExtras::default());
        let accounts = serde_json::to_value(parse(&live).accounts).unwrap();
        let p = &accounts[0]["pools"][0];
        assert_eq!(p["creditsMode"], true);
        assert_eq!(p["creditsRateLive"], 842.);
        assert_eq!(p["creditsRateSustained"], 444.3);
        for pool in accounts[1]["pools"].as_array().unwrap() {
            assert_eq!(pool.get("creditsRateSustained"), Some(&Value::Null));
        }
        assert_eq!(p["creditsRate1h"], 90.);
        assert_eq!(p["creditsRate6h"], 20.);
        assert_eq!(p["creditsRate24h"], 5.);
        assert_eq!(p["creditsEtaHours"], 12.);
        assert_eq!(p["creditsPaceRatio"], 2.);
        assert_eq!(p["alertTag"], "约12h尽");
        assert_eq!(accounts[0]["alertTag"], p["alertTag"]);
        assert_eq!(accounts[1]["pools"][0]["creditsMode"], false);
        assert!(accounts[1]["pools"][1]["creditsRateLive"].is_null());
        live["codex"]["credits_eta_hours"] = Value::Null;
        assert!(parse(&live).accounts[0].alert_tag.is_none());
        assert_eq!(parse(&json!({})).accounts[0].pools[0].credits_mode, None);
    }

    #[test]
    fn r31_09_live_credit_mode_preserves_omission_and_explicit_booleans() {
        for mode in [None, Some(false), Some(true)] {
            let mut live = json!({"codex": {"rem_pct": 0., "credits": 5.}});
            if let Some(value) = mode {
                live["codex"]["credits_mode"] = json!(value);
            }
            let snap = parse_live_fast(&live, &UserConfig::default(), &CachedExtras::default());
            let pool = &snap.accounts[0].pools[0];
            assert_eq!(pool.uses_credits(), mode.unwrap_or(true));
            let serialized = serde_json::to_value(pool).unwrap();
            assert_eq!(
                serialized.get("creditsMode").cloned(),
                mode.map(Value::Bool)
            );
        }
    }

    #[test]
    fn only_legacy_credit_mode_infers_a_missing_sustained_rate() {
        let mut live = json!({"codex": {
            "credits_mode": true, "credits": 12., "credits_rate_6h": 6.,
            "credits_rate_1h": 3., "credits_rate_live": 1.
        }});
        let rate = |v: &Value| {
            parse_live_fast(v, &UserConfig::default(), &CachedExtras::default()).accounts[0].pools
                [0]
            .credits_rate_sustained
        };
        assert_eq!(rate(&live), Some(6.));
        live["codex"]["credits_rate_6h"] = json!(0.09);
        assert_eq!(rate(&live), Some(3.));
        live["codex"]["credits_rate_1h"] = Value::Null;
        assert_eq!(rate(&live), Some(1.));
        live["codex"]["credits_eta_hours"] = json!(3.);
        assert_eq!(rate(&live), Some(4.));
        live["codex"]["credits_mode"] = json!(false);
        assert_eq!(rate(&live), None);
        live["codex"]["credits_mode"] = json!(true);
        live["codex"]["credits_rate_sustained"] = Value::Null;
        assert_eq!(rate(&live), None);
    }

    #[test]
    fn legacy_credit_mode_drives_alerts_unless_explicitly_disabled() {
        let mut live = json!({"codex": {
            "rem_pct": 0.005, "credits": 5., "eta_exhaust_hours": 1.,
            "credits_eta_hours": 12., "hours_until_reset": 24.
        }});
        let check = |v: &Value, mode, tag| {
            let snap = parse_live_fast(v, &UserConfig::default(), &CachedExtras::default());
            let card = &snap.accounts[0];
            assert_eq!(card.pools[0].uses_credits(), mode);
            assert_eq!(card.alert_tag.as_deref(), Some(tag));
            assert_eq!(card.alert_tag, card.pools[0].alert_tag);
        };
        check(&live, true, "约12h尽");
        for rem in [0.005045, 0.005048, 0.00505] {
            live["codex"]["rem_pct"] = json!(rem);
            check(&live, false, "约1h尽");
        }
        live["codex"]["rem_pct"] = json!(0.00504);
        check(&live, true, "约12h尽");
        live["codex"]["credits"] = json!(0.);
        check(&live, false, "约1h尽");
        live["codex"]["credits"] = json!(5.);
        live["codex"]["credits_mode"] = json!(false);
        check(&live, false, "约1h尽");
    }

    #[test]
    fn r21_03_history_preserves_codex_observation_times_across_the_bridge() {
        let history = json!({"series": [
            {"t": 1100., "codex_smooth_pct": 0., "codex_anchor_ts": 1000.1,
             "codex_credits": 470., "codex_credits_ts": 1101.2},
            {"t": 1200., "codex_server_pct": 0., "codex_credits": 470.}
        ]});
        let bundle = serde_json::to_value(parse_history_bundle(&history, 1.)).unwrap();
        assert_eq!(bundle["series"][0]["codexAnchorTs"], 1000.1);
        assert_eq!(bundle["series"][0]["codexCreditsTs"], 1101.2);
        assert!(bundle["series"][1]["codexAnchorTs"].is_null());
        assert!(bundle["series"][1]["codexCreditsTs"].is_null());
    }

    #[test]
    fn credit_history_and_sparkline_keep_values_above_one_hundred() {
        let mut history = json!({"series": [
            {"t": 10., "codex_smooth_pct": 0., "codex_credits": 5292.14},
            {"t": 20., "codex_smooth_pct": 0., "codex_credits": 5277.38},
            {"t": 30., "gemini_weekly_pct": 80.}
        ]});
        let bundle = serde_json::to_value(parse_history_bundle(&history, 1.)).unwrap();
        assert_eq!(bundle["series"][1]["codexCredits"], 5277.38);
        let extras = extract_extras_from_series(&history);
        assert_eq!(extras.sparklines["codex-gpt-credits"][0].v, 5292.14);
        assert_eq!(extras.sparklines["codex-gpt-credits"][1].v, 5277.38);
        let last = |extras: &CachedExtras, mode: bool| {
            let live = json!({"codex": {"credits_mode": mode}});
            let snap = parse_live_fast(&live, &UserConfig::default(), extras);
            snap.accounts[0].pools[0].sparkline.last().map(|p| p.v)
        };
        assert_eq!(last(&extras, false), Some(0.));
        assert_eq!(last(&extras, true), Some(5277.38));
        assert_eq!(last(&extras, false), Some(0.));
        let pct_only = extract_extras_from_series(&json!({"series": [
            {"t": 10., "codex_server_pct": 15.}
        ]}));
        assert_eq!(last(&pct_only, true), None);
        assert_eq!(last(&pct_only, false), Some(15.));
        history["series"][1]["codex_smooth_pct"] = json!(100.);
        assert_eq!(
            extract_extras_from_series(&history).sparklines["codex-gpt"][1].v,
            100.
        );
    }

    #[test]
    fn history_preserves_cloud_flag_and_recognizes_sentinel_and_legacy_calls() {
        let h = parse_history_bundle(
            &json!({"bucket_events":[
                {"t":1,"pool":"codex","model":"__unlinked__","bp":100},
                {"t":2,"model":"cloud","unlinked":true},
                {"t":3,"model":"gpt-5"}
            ]}),
            1.,
        );
        assert!(h.bucket_events[0].unlinked);
        assert!(h.bucket_events[1].unlinked);
        assert!(!h.bucket_events[2].unlinked);
        assert_eq!(
            serde_json::to_value(h).unwrap()["bucketEvents"][0]["unlinked"],
            true
        );
    }

    #[test]
    fn live_anchor_fields_preserve_unknown_and_zero_across_the_bridge() {
        let live = json!({
            "codex": {"last_anchor_ts": 1000.1, "last_anchor_rem_pct": 68.0, "window_5h_pct": 82.5, "est_uncertainty_pct": 0.0},
            "gemini": {"est_uncertainty_pct": 0.012},
            "claude_agy": {}
        });
        let snap = parse_live_fast(&live, &UserConfig::default(), &CachedExtras::default());
        let accounts = serde_json::to_value(snap.accounts).unwrap();
        let codex = &accounts[0]["pools"][0];
        assert_eq!(codex["window5hPct"], 82.5);
        assert_eq!(codex["lastAnchorTs"], 1000.1);
        assert_eq!(codex["lastAnchorRemPct"], 68.0);
        assert_eq!(codex["estUncertaintyPct"], 0.0);
        assert_eq!(accounts[1]["pools"][0]["estUncertaintyPct"], 0.012);
        assert!(accounts[1]["pools"][1]["estUncertaintyPct"].is_null());
    }

    #[test]
    fn flight_summaries_match_codec_for_codex_and_unknown_models() {
        let rows = json!([
            {"model":"CoDeX"}, {"channel":"agy","model":"GPT-5","peer_id":"peer"},
            {"channel":"codex","model":"opus"}, {"model":"unknown"},
            {"channel":"other","model":"codex-like","peer_id":"peer"}
        ]);
        let flights = parse_flights(rows.as_array());
        let (local, peer, ..) = pool_flight_summary(&flights, "codex");
        assert_eq!((local, peer), (2, 1));
        let (local, peer, ..) = pool_flight_summary(&flights, "gemini");
        assert_eq!((local, peer), (1, 1));
        assert_eq!(account_flight_summary(&flights, "codex").0, 3);
        assert_eq!(account_flight_summary(&flights, "agy").0, 2);
    }

    #[test]
    fn claude_aliases_count_once_in_the_google_account() {
        let rows = json!([
            {"model":"HAIKU", "channel":"agy"}, {"model":"opus"},
            {"model":"Sonnet"}, {"model":"claude"}
        ]);
        let flights = parse_flights(rows.as_array());
        assert_eq!(pool_flight_summary(&flights, "claude").0, 4);
        assert_eq!(pool_flight_summary(&flights, "gemini").0, 0);
        assert_eq!(account_flight_summary(&flights, "agy").0, 4);
        assert_eq!(account_flight_summary(&flights, "codex").0, 0);
    }

    #[test]
    fn flight_summaries_preserve_full_model_ids_for_aliases() {
        let rows = json!([
            {"model": "gemini-4-carbon-medium"},
            {"model": "gemini-4-neon-medium"},
            {"model": "gemini-4-carbon-high"},
            {"model": "gemini-4-carbon-medium"}
        ]);
        let flights = parse_flights(rows.as_array());
        assert_eq!(flights[0].model, "gemini-4-carbon-medium");
        assert_eq!(flights[1].model, "gemini-4-neon-medium");

        let (_, _, _, pool) = pool_flight_summary(&flights, "gemini");
        let (_, _, account) = account_flight_summary(&flights, "agy");
        for models in [pool, account] {
            let counts: Vec<_> = models
                .iter()
                .map(|m| (m.model.as_str(), m.short_name.as_str(), m.count))
                .collect();
            assert_eq!(
                counts,
                [
                    ("gemini-4-carbon-medium", "4C", 2),
                    ("gemini-4-carbon-high", "4C", 1),
                    ("gemini-4-neon-medium", "4N", 1),
                ]
            );
        }
    }
}
