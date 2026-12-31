#[path = "event_index.rs"]
mod event_index;
pub mod diagnostics;
pub mod updater;
use event_index::EventIndex;
pub(crate) use event_index::family_color;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::HashMap;
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::windows::io::AsRawHandle,
    path::Path,
    ptr,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;

const PIPE: &str = r"\\.\pipe\quota-node-v1";
const MAX_LINE: usize = 64 * 1024 * 1024;

fn de_in_flight<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolOrInt {
        Bool(bool),
        Int(u64),
    }
    Ok(Option::<BoolOrInt>::deserialize(d)?.map(|v| match v {
        BoolOrInt::Bool(b) => u64::from(b),
        BoolOrInt::Int(n) => n,
    }))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ActiveFlight {
    pub flight_id: String,
    pub project_name: String,
    pub short_name: String,
    pub role: String,
    pub elapsed_sec: f64,
    pub peer_id: String,
    pub channel: String,
    pub model: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Pool {
    pub forecast: Option<serde_json::Value>,
    pub rate_window: crate::forecast::Number,
    pub eta_window_hours: crate::forecast::Number,
    pub pace_window_ratio: crate::forecast::Number,
    pub rate_trend: crate::forecast::Number,
    pub eta_trend_hours: crate::forecast::Number,
    pub pace_trend_ratio: crate::forecast::Number,
    pub credits_rate_window: crate::forecast::Number,
    pub credits_eta_window_hours: crate::forecast::Number,
    pub credits_pace_window_ratio: crate::forecast::Number,
    pub credits_rate_trend: crate::forecast::Number,
    pub credits_eta_trend_hours: crate::forecast::Number,
    pub credits_pace_trend_ratio: crate::forecast::Number,

    pub server_rem_int: Option<f64>,
    pub reset_time: Option<String>,
    pub calls_1h: Option<u64>,
    #[serde(deserialize_with = "de_in_flight")]
    pub peer_in_flight: Option<u64>,
    pub peer_active_count: Option<u64>,
    pub active_count: Option<u64>,
    pub credits_rate_1h: Option<f64>,
    pub credits_rate_6h: Option<f64>,
    pub rate_remote: Option<f64>,
    pub alert_tag: Option<String>,
    pub state_rev: Option<u64>,
    pub window_5h_pct: Option<f64>,
    pub est_uncertainty_pct: Option<f64>,
    pub last_anchor_ts: Option<f64>,
    pub rate_peer: Option<f64>,
    pub rate_cloud: Option<f64>,
    pub pace_ratio: Option<f64>,
    pub credits_pace_ratio: Option<f64>,
    pub credits_per_1pct: Option<f64>,
    pub credits_per_1m_equiv_out: Option<f64>,
    pub credits_equiv_pct: Option<f64>,
    pub credits_ratio_status: Option<String>,
    pub rem_pct: Option<f64>,
    pub credits: Option<f64>,
    pub credits_mode: Option<bool>,
    pub rate_live: Option<f64>,
    pub rate_sustained: crate::forecast::Number,
    pub rate_1h: Option<f64>,
    pub rate_6h: Option<f64>,
    pub credits_rate_live: Option<f64>,
    pub credits_rate_sustained: crate::forecast::Number,
    pub hours_until_reset: Option<f64>,
    pub eta_exhaust_hours: Option<f64>,
    pub credits_eta_hours: Option<f64>,
    pub calls_24h: Option<u64>,
    #[serde(deserialize_with = "de_in_flight")]
    pub in_flight: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct ResetRadarConfig {
    pub mode: String,
    pub poll_interval_sec: u64,
    pub local_state_path: String,
    pub source_nextreset_codex_rss: bool,
    pub source_nextreset_gemini: bool,
    pub source_geminiradar: bool,
    pub source_codexradar: bool,
    pub custom_feed_url: String,
    pub auto_expire_hours: u32,
}

impl Default for ResetRadarConfig {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            poll_interval_sec: 600,
            local_state_path: String::new(),
            source_nextreset_codex_rss: true,
            source_nextreset_gemini: true,
            source_geminiradar: true,
            source_codexradar: true,
            custom_feed_url: String::new(),
            auto_expire_hours: 24,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ResetRadarSourceHealth {
    pub name: String,
    pub enabled: bool,
    pub ok: bool,
    pub last_ok_at: Option<i64>,
    pub last_checked_at: Option<i64>,
    pub last_ms: Option<u64>,
    pub last_count: usize,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct ResetRadarFull {
    #[serde(flatten)]
    pub live: ResetRadarLive,
    pub config: ResetRadarConfig,
    pub sources: Vec<ResetRadarSourceHealth>,
    pub notices: Vec<ResetNoticeView>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct ResetNoticeView {
    pub key: String,
    pub pool: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub source: String,
    pub url: String,
    pub published_at: Option<i64>,
    pub detected_at: i64,
    pub acknowledged: bool,
    pub verified_landed_at: Option<i64>,
    #[serde(default)]
    pub verified_codex_at: Option<i64>,
    #[serde(default)]
    pub verified_gemini_at: Option<i64>,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub window_start: Option<i64>,
    #[serde(default)]
    pub window_end: Option<i64>,
    #[serde(default)]
    pub confidence: Option<f32>,
    #[serde(default)]
    pub verified_claude_at: Option<i64>,
}

impl ResetNoticeView {
    pub fn is_manual(&self) -> bool {
        self.origin == "manual"
    }

    pub fn matches_pool(&self, i: usize) -> bool {
        matches!(
            (i, self.pool.as_str()),
            (0, "codex" | "both" | "all") | (1, "gemini" | "both" | "all") | (2, "claude" | "all")
        )
    }

    pub fn confidence_pct(&self) -> Option<u8> {
        self.confidence
            .filter(|v| v.is_finite())
            .map(|v| (v.clamp(0., 1.) * 100.).round() as u8)
    }

    pub fn window(&self) -> Option<(i64, i64)> {
        let start = self.window_start.or(self.window_end)?;
        let end = self.window_end.unwrap_or(start);
        (start <= end).then_some((start, end))
    }

    pub fn format_window_local(&self) -> Option<String> {
        use chrono::{Local, TimeZone};
        let (start, end) = self.window()?;
        let a = Local.timestamp_opt(start, 0).single()?;
        let b = Local.timestamp_opt(end, 0).single()?;
        let mut label = a.format("%m/%d %H:%M").to_string();
        if start != end {
            let fmt = if a.date_naive() == b.date_naive() {
                "–%H:%M"
            } else {
                "–%m/%d %H:%M"
            };
            label.push_str(&b.format(fmt).to_string());
        }
        Some(label)
    }

    pub fn window_details(&self) -> String {
        [
            self.format_window_local(),
            self.confidence_pct().map(|v| format!("{v}%")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    }

    pub fn is_verified_for_pool(&self, pool_idx: usize) -> bool {
        let timestamp = match pool_idx {
            0 => self.verified_codex_at,
            1 => self.verified_gemini_at,
            2 => self.verified_claude_at,
            _ => return false,
        };
        self.matches_pool(pool_idx) && (timestamp.is_some() || self.verified_landed_at.is_some())
    }

    pub fn fully_verified(&self) -> bool {
        match self.pool.as_str() {
            "codex" => self.is_verified_for_pool(0),
            "gemini" => self.is_verified_for_pool(1),
            "claude" => self.is_verified_for_pool(2),
            "all" => (0..3).all(|i| self.is_verified_for_pool(i)),
            "both" => self.is_verified_for_pool(0) && self.is_verified_for_pool(1),
            _ => self.verified_landed_at.is_some(),
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
pub struct ResetRadarLive {
    pub mode: String,
    pub healthy: bool,
    pub stale: bool,
    pub last_checked_at: Option<i64>,
    pub unread_count: usize,
    pub unread_codex: usize,
    pub unread_gemini: usize,
    #[serde(default)]
    pub unread_claude: usize,
    #[serde(default)]
    pub manual_count: usize,
    #[serde(default)]
    pub active_windows: Vec<ResetNoticeView>,
    pub active_notices: Vec<ResetNoticeView>,
}
impl ResetRadarLive {
    pub fn take_unread(&mut self) -> Self {
        Self {
            mode: self.mode.clone(),
            healthy: self.healthy,
            stale: self.stale,
            last_checked_at: self.last_checked_at,
            unread_count: std::mem::take(&mut self.unread_count),
            unread_codex: std::mem::take(&mut self.unread_codex),
            unread_gemini: std::mem::take(&mut self.unread_gemini),
            unread_claude: std::mem::take(&mut self.unread_claude),
            manual_count: self.manual_count,
            active_windows: self.active_windows.clone(),
            active_notices: std::mem::take(&mut self.active_notices),
        }
    }
}
impl Default for ResetRadarLive {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            healthy: true,
            stale: false,
            last_checked_at: None,
            unread_count: 0,
            unread_codex: 0,
            unread_gemini: 0,
            unread_claude: 0,
            manual_count: 0,
            active_windows: vec![],
            active_notices: vec![],
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct LivePeer {
    pub peer_id: String,
    pub online: bool,
    pub active_flights: u64,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Live {
    pub forecast_schema_version: Option<u32>,
    pub t: Option<f64>,
    pub peers: Vec<LivePeer>,
    #[serde(default)]
    pub reset_radar: ResetRadarLive,
    pub peer_sync_mode: Option<String>,
    pub codex: Pool,
    pub gemini: Pool,
    pub claude_agy: Pool,
    pub active_flights: Vec<ActiveFlight>,
    pub pace_window_sec: Option<u64>,
    pub node_id: Option<String>,
}

impl ActiveFlight {
    pub fn pool_index(&self) -> usize {
        let ch = self.channel.to_ascii_lowercase();
        let m = self.model.to_ascii_lowercase();
        if ch == "c"
            || m.starts_with("o3")
            || m.starts_with("o4")
            || ch.contains("codex")
            || m.contains("gpt")
            || m.contains("codex")
            || m.contains("astra")
        {
            0
        } else if ch == "l"
            || ch.contains("claude")
            || m.contains("claude")
            || m.contains("opus")
            || m.contains("sonnet")
            || m.contains("haiku")
        {
            2
        } else {
            1
        }
    }
}

impl Live {
    pub fn online_peers(&self) -> usize {
        self.peers.iter().filter(|p| p.online).count()
    }
    pub fn active_count(&self, pool_idx: usize) -> u64 {
        let from_flights = self
            .active_flights
            .iter()
            .filter(|f| f.pool_index() == pool_idx)
            .count() as u64;
        let pool = [&self.codex, &self.gemini, &self.claude_agy][pool_idx];
        from_flights.max(pool.in_flight.unwrap_or_default())
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Sample {
    pub kind: String,
    pub codex_anchor_ts: Option<f64>,
    pub codex_credits_ts: Option<f64>,
    pub gemini_5h_pct: Option<f64>,
    pub t: f64,
    pub codex_smooth_pct: Option<f64>,
    pub codex_server_pct: Option<f64>,
    pub codex_credits: Option<f64>,
    pub gemini_smooth_pct: Option<f64>,
    pub claude_smooth_pct: Option<f64>,
    pub gemini_weekly_pct: Option<f64>,
    pub claude_weekly_pct: Option<f64>,
}

impl Sample {
    pub fn values(&self) -> [Option<f64>; 3] {
        [
            self.codex_smooth_pct.or(self.codex_server_pct),
            self.gemini_smooth_pct.or(self.gemini_weekly_pct),
            self.claude_smooth_pct.or(self.claude_weekly_pct),
        ]
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Event {
    #[serde(alias = "shortName")]
    pub short_name: Option<String>,
    pub model: String,
    pub dur: f64,
    pub unlinked: bool,
    pub t: f64,
    pub pool: String,
    pub bp: f64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct History {
    pub codex_state_rev: Option<u64>,
    #[serde(skip)]
    pub index: std::sync::OnceLock<EventIndex>,
    pub truncated: Option<bool>,
    pub hours: Option<f64>,
    pub codex_credits: Option<f64>,
    pub codex_credits_mode: Option<bool>,
    pub has_unlinked: Option<bool>,
    pub recent_debits: Vec<RecentDebit>,
    pub t: Option<f64>,
    pub series: Vec<Sample>,
    pub bucket_events: Vec<Event>,
}

pub fn pool_index(name: &str) -> Option<usize> {
    match name {
        "codex" => Some(0),
        "gemini" => Some(1),
        "claude" | "claude_agy" => Some(2),
        _ => None,
    }
}
impl Event {
    pub fn cloud(&self) -> bool {
        self.unlinked || self.model == "__unlinked__"
    }
}
impl History {
    pub fn totals(&self) -> &EventIndex {
        self.index
            .get_or_init(|| EventIndex::new(&self.bucket_events))
    }
    pub fn end(&self) -> f64 {
        self.t
            .or_else(|| self.series.last().map(|s| s.t))
            .unwrap_or_default()
    }
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct RecentDebit {
    pub ts: Value,
    pub origin_node: String,
    pub channel: String,
    pub model: String,
    pub t: Option<f64>,
    pub delta_bp: Option<f64>,
    pub equiv_out_tokens: Option<f64>,
    pub elapsed_sec: Option<f64>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Telemetry {
    pub uptime_sec: Option<f64>,

    pub node: Node,
    pub storage: Storage,
    pub fitting: Fitting,
    pub codec: CodecStats,
    pub credits_ratio: Option<CreditsRatio>,
    pub process: Option<ProcessTelemetry>,
    pub ipc_latency: Option<IpcLatency>,
    pub links: Vec<MeshLink>,
    pub cluster_edges: Vec<ClusterEdge>,
    pub probe: ProbeInfo,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ProbeInfo {
    pub kernel_fs_events: Option<u64>,
    pub official_probes_run: Option<u64>,
    pub official_probes_skipped_by_lease: Option<u64>,
    pub claude_cycle_ping: CyclePing,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct CyclePing {
    pub state: String,
    pub last_model: Option<String>,
    pub last_outcome: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Node {
    pub node_id: String,
    pub display_name: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub default_proxy: String,
    pub e2ee_cipher: String,
    pub pace_window_sec: Option<u64>,
    pub anchor_lease_sec: Option<f64>,
    pub claude_auto_start_cycle: Option<bool>,
    pub eco_qos: Option<bool>,
    pub roles: Vec<String>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct CreditsRatio {
    pub status: String,
    pub cr_per_1pct: Option<f64>,
    pub cr_per_1m_equiv_out: Option<f64>,
    pub equivalent_pct_remaining: Option<f64>,
    pub dispersion_pct: Option<f64>,
    pub total_clean_cr: Option<f64>,
    pub clean_windows: Option<u64>,
    pub rejected_windows: Option<u64>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ProcessTelemetry {
    pub pid: Option<u64>,
    pub rss_bytes: Option<u64>,
    pub private_bytes: Option<u64>,
    pub commit_bytes: Option<u64>,
    pub logical_cpus: Option<u64>,
    pub handles: Option<u64>,
    pub cpu_pct_1core: Option<f64>,
    pub cpu_pct_total: Option<f64>,
    pub eco_qos_active: Option<bool>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct IpcLatency {
    pub live: Latency,
    pub history: Latency,
    pub telemetry: Latency,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Latency {
    pub count: Option<u64>,
    pub last_ms: Option<f64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub max_ms: Option<f64>,
}
// Both wire formats carry the same traffic counters under different names.
pub type ClusterEdge = MeshLink;
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct MeshLink {
    pub src_node: String,
    pub is_local: bool,
    pub deletable: Option<bool>,
    pub header_pct: Option<f64>,
    pub relay_forward: bool,
    #[serde(alias = "link_id")]
    pub id: String,
    pub dst_node: String,
    pub peer_name: String,
    pub transport: String,
    pub endpoint: String,
    pub profile: String,
    pub budget_tier: String,
    pub enabled: Option<bool>,
    pub online: Option<bool>,
    pub budget_throttled: Option<bool>,
    pub tx_packets: Option<u64>,
    pub rx_packets: Option<u64>,
    #[serde(alias = "tx_bytes")]
    pub tx_wire_bytes: Option<u64>,
    #[serde(alias = "rx_bytes")]
    pub rx_wire_bytes: Option<u64>,
    pub active_flights: Option<u64>,
    pub rtt_ms: Option<f64>,
    pub age_sec: Option<f64>,
    pub monthly_actual_mb: Option<f64>,
    pub monthly_est_mb: Option<f64>,
    pub monthly_cap_mb: Option<f64>,
    pub models: Value,
    pub last_error: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct CodecStats {
    pub avg_plain_bytes: Option<f64>,
    pub avg_frame_bytes: Option<f64>,
    pub packets_tx: Option<u64>,
    pub packets_rx: Option<u64>,
    pub dict_models_count: Option<u64>,
    pub residual_hist: Vec<u64>,
    pub wire_version: Option<u64>,
    pub frames_tx: Option<u64>,
    pub frames_rx: Option<u64>,
    pub dedup_dropped: Option<u64>,
    pub relayed_frames: Option<u64>,
    pub anchor_leases_saved: Option<u64>,
    pub payload_compression_ratio: Option<f64>,
    pub compression_ratio: Option<f64>,
    pub total_wire_ratio: Option<f64>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Fitting {
    pub consensus_updates: Option<u64>,
    pub dirty_windows_rejected: Option<u64>,
    pub models: Vec<ModelFit>,
    pub anchor_validation: HashMap<String, PoolValidation>,
    pub cloud_bursts: Vec<Value>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ModelFit {
    pub prefill_bp: Option<f64>,
    pub decode_bps: Option<f64>,
    pub residual_samples: u64,
    pub model: String,
    pub short_name: String,
    pub pool: String,
    pub status: String,
    pub step_count: Option<u64>,
    pub clean_solo_windows: Option<u64>,
    pub mixed_windows: Option<u64>,
    pub oos_windows: Option<u64>,
    pub kappa_bp_per_ktok: Option<f64>,
    pub mae_bp: Option<f64>,
    pub oos_mae_pct: Option<f64>,
    pub oos_rel_err_pct: Option<f64>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct PoolValidation {
    pub bias_pct: Option<f64>,
    pub windows: Option<u64>,
    pub total_drop_windows: Option<u64>,
    pub rejected_windows: Option<u64>,
    pub explained_coverage_pct: Option<f64>,
    pub mae_pct: Option<f64>,
    pub oos_mae_pct: Option<f64>,
    pub rel_err_pct: Option<f64>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ArchiveBlock {
    pub file_name: String,
    pub records: u64,
    pub raw_json_est_bytes: u64,
    pub compressed_bytes: u64,
    pub ratio: f64,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Storage {
    pub archive_blocks: Vec<ArchiveBlock>,
    pub total_debits_in_ram: Option<u64>,
    pub archive_compression_ratio: Option<f64>,
    pub archive_total_raw_est_bytes: Option<u64>,
    pub wal_kb_per_hr: Option<f64>,
    pub corrupt_archive_files: Value,
    pub wal_size_bytes: u64,
    pub archive_total_compressed_bytes: u64,
}
pub fn names_from(path: &Path) -> [String; 3] {
    let config: serde_json::Value = fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    [
        ("openaiName", "openai_name", "Codex"),
        ("googleName", "google_name", "Gemini"),
        ("claudeName", "claude_name", "Claude"),
    ]
    .map(|(camel, snake, default)| {
        config[camel]
            .as_str()
            .or_else(|| config[snake].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains(char::is_control))
            .unwrap_or(default)
            .to_owned()
    })
}

#[derive(Default, Deserialize)]
struct ChartConfig {
    #[serde(default, alias = "modelAliases")]
    model_aliases: event_index::Aliases,
}
fn chart_config() -> ChartConfig {
    std::env::var_os("LOCALAPPDATA")
        .and_then(|root| fs::read(Path::new(&root).join(r"QuotaBar\config.json")).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}
pub fn pool_names() -> [String; 3] {
    if let Some(root) = std::env::var_os("LOCALAPPDATA") {
        names_from(&Path::new(&root).join(r"QuotaBar\config.json"))
    } else {
        ["Codex", "Gemini", "Claude"].map(String::from)
    }
}

#[derive(Deserialize)]
struct Response<T> {
    ok: bool,
    data: Option<T>,
    error: Option<String>,
}

fn parse<T: DeserializeOwned>(line: &[u8]) -> io::Result<T> {
    if !line.ends_with(b"\n") {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let response: Response<T> = serde_json::from_slice(line).map_err(|_| io::ErrorKind::InvalidData)?;
    if !response.ok {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            response.error.unwrap_or_else(|| "节点拒绝操作".into()),
        ));
    }
    response.data.ok_or(io::ErrorKind::InvalidData.into())
}

fn request(path: &str) -> String {
    format!(
        "{{\"method\":\"GET\",\"path\":{},\"body\":null}}\n",
        serde_json::to_string(path).unwrap()
    )
}

fn get<T: DeserializeOwned>(path: &str) -> io::Result<T> {
    use quota_observe::flight::Metric;
    let metric = match path {
        "/live" => Metric::Live,
        "/api/node/telemetry" => Metric::Telemetry,
        p if p.starts_with("/history?") => Metric::History,
        _ => return exchange(PIPE, path),
    };
    let start = Instant::now();
    let result = exchange(PIPE, path);
    crate::observe::ipc(metric, start.elapsed(), result.as_ref().err());
    result
}

fn exchange<T: DeserializeOwned>(endpoint: &str, path: &str) -> io::Result<T> {
    send(endpoint, &request(path))
}
fn send<T: DeserializeOwned>(endpoint: &str, message: &str) -> io::Result<T> {
    send_timeout(endpoint, message, Duration::from_secs(5))
}
// Retry only a busy open. Once connected, never replay a request (it may
// mutate state). Charge this wait against the original exchange deadline.
fn busy_delay(elapsed: Duration, timeout: Duration, attempt: u32) -> Option<Duration> {
    let left = timeout.min(Duration::from_millis(500)).checked_sub(elapsed)?;
    let delay = Duration::from_millis(15 << attempt.min(2));
    (left > delay).then_some(delay)
}

fn send_timeout<T: DeserializeOwned>(
    endpoint: &str,
    message: &str,
    timeout: Duration,
) -> io::Result<T> {
    let start = Instant::now();
    let mut attempt = 0;
    let mut pipe = loop {
        match OpenOptions::new().read(true).write(true).open(endpoint) {
            Err(e) if e.raw_os_error() == Some(231) => {
                let Some(delay) = busy_delay(start.elapsed(), timeout, attempt) else {
                    return Err(e);
                };
                thread::sleep(delay);
                if start.elapsed() >= timeout {
                    return Err(e);
                }
                attempt += 1;
            }
            result => break result?,
        }
    };
    pipe.write_all(message.as_bytes())?;
    pipe.flush()?;
    let mut line = Vec::new();
    let mut buf = [0u8; 16384];
    while start.elapsed() < timeout {
        // SAFETY: only this worker reads the pipe, and available is a valid DWORD.
        // Avoid blocking a synchronous read while the server is preparing its response.
        let mut available = 0;
        if unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut available,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if available == 0 {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let limit = buf.len().min(available as usize);
        let n = pipe.read(&mut buf[..limit])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let end = buf[..n].iter().position(|&b| b == b'\n').map(|i| i + 1);
        line.extend_from_slice(&buf[..end.unwrap_or(n)]);
        if line.len() > MAX_LINE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if end.is_some() {
            return parse(&line);
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub visible: bool,
    pub shell: bool,
    pub refresh_sec: u64,
    pub hours: Option<u16>,
}

pub fn validate_external_url(url: &str) -> Option<&str> {
    if url.len() > 4096
        || url
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        return None;
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    (!rest.starts_with('/') && url::Url::parse(url).ok()?.has_host()).then_some(url)
}

pub fn open_external_url(url: &str) -> bool {
    use windows_sys::{
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        core::w,
    };
    let Some(url) = validate_external_url(url) else {
        return false;
    };
    let wide: Vec<_> = url.encode_utf16().chain([0]).collect();
    // The validated URL is passed as the file, never as a command line.
    unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            w!("open"),
            wide.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        ) as isize
            > 32
    }
}

pub fn get_reset_radar() -> Result<ResetRadarFull, String> {
    get("/api/node/reset-radar").map_err(|e| e.to_string())
}
fn mutate(method: &str, path: &str, body: Value) -> Result<Value, String> {
    let message = serde_json::json!({"method":method,"path":path,"body":body}).to_string() + "\n";
    let v: Value = send(PIPE, &message).map_err(|e| e.to_string())?;
    if v["ok"] == false || !v.is_object() {
        Err(v["error"].as_str().unwrap_or("节点拒绝操作").into())
    } else {
        Ok(v)
    }
}
pub fn ack_reset_radar(keys: Vec<String>, all: bool) -> Result<usize, String> {
    mutate(
        "POST",
        "/api/node/reset-radar/ack",
        serde_json::json!({"keys":keys,"all":all}),
    )?["unread_count"]
        .as_u64()
        .map(|v| v as usize)
        .ok_or_else(|| "未返回未读数".into())
}
pub fn clear_reset_radar_notices(keys: Vec<String>, all: bool) -> Result<usize, String> {
    let reply = mutate(
        "POST",
        "/api/node/reset-radar/notices/clear",
        serde_json::json!({"keys": keys, "all": all}),
    )?;
    reply["unread_count"]
        .as_u64()
        .or_else(|| reply["removed"].as_u64())
        .map(|v| v as usize)
        .ok_or_else(|| "未返回未读数或删除数".into())
}

pub fn refresh_reset_radar() -> Result<(), String> {
    mutate("POST", "/api/node/reset-radar/refresh", Value::Null).map(drop)
}
pub fn put_reset_radar_config(cfg: &ResetRadarConfig) -> Result<(), String> {
    mutate(
        "PUT",
        "/api/node/config",
        serde_json::json!({"reset_radar":cfg}),
    )
    .map(drop)
}
pub fn put_eco_qos(enabled: bool) -> Result<(), String> {
    mutate(
        "PUT",
        "/api/node/config",
        serde_json::json!({"eco_qos":enabled}),
    )
    .map(drop)
}

pub enum Command {
    Updater(updater::Request),
    RadarRead,
    RadarEnable(&'static str),
    RadarSave(ResetRadarConfig),
    RadarAck,
    RadarClear(Vec<String>),
    RadarRefresh,
    Eco(bool),
    SetPolicy(Policy),
    Refresh,
    SetPeerMode(String),
    PatchConfig(Value),
    UpdateNodeRoles(Vec<String>),
    UpdateNodeProxy(String),
    UpdateAnchorLease(u64),
    UpsertLink(Value),
    DeleteLink(String),
    CompactArchive,
    PollEvents { since_seq: Option<u64> },
    FetchDiagnostics,
    Diagnostics(diagnostics::Action),
}

impl Command {
    fn pipe_message(&self) -> Option<String> {
        // The v1 pipe dispatcher takes the literal JSON suffix, unlike the HTTP router.
        if let Self::DeleteLink(id) = self {
            let path = format!("/api/node/links/{id}");
            return Some(
                serde_json::json!({"method":"DELETE","path":path,"body":null}).to_string() + "\n",
            );
        }
        self.message()
    }
    fn message(&self) -> Option<String> {
        use serde_json::json;
        let delete_path;
        let (method, path, body) = match self {
            Self::UpdateNodeRoles(v) => ("PUT", "/api/node/config", json!({"roles":v})),
            Self::UpdateNodeProxy(v) => ("PUT", "/api/node/config", json!({"default_proxy":v})),
            Self::UpdateAnchorLease(v) => {
                ("PUT", "/api/node/config", json!({"anchor_lease_sec":v}))
            }
            Self::UpsertLink(v) => ("POST", "/api/node/links", v.clone()),
            Self::DeleteLink(id) => {
                let mut encoded = String::new();
                for b in id.bytes() {
                    if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                        encoded.push(b as char)
                    } else {
                        encoded.push_str(&format!("%{b:02X}"))
                    }
                }
                delete_path = format!("/api/node/links/{encoded}");
                ("DELETE", delete_path.as_str(), Value::Null)
            }
            Self::CompactArchive => ("POST", "/api/node/archive/compact", Value::Null),
            Self::Updater(_)
            | Self::Diagnostics(_)
            | Self::RadarEnable(_)
            | Self::RadarRead
            | Self::RadarSave(_)
            | Self::RadarAck
            | Self::RadarClear(_)
            | Self::RadarRefresh
            | Self::Eco(_)
            | Self::SetPolicy(_) => return None,
            Self::PollEvents { since_seq } => {
                let query = since_seq.map_or(String::new(), |n| format!("since_seq={n}&"));
                return Some(request(&format!("/api/node/events?{query}limit=80")));
            }
            Self::FetchDiagnostics => return Some(request("/api/node/diagnostics")),
            Self::Refresh => ("POST", "/refresh", Value::Null),
            Self::SetPeerMode(mode) => ("POST", "/peer/mode", serde_json::json!({"mode":mode})),
            Self::PatchConfig(body) => ("PUT", "/api/node/config", body.clone()),
        };
        Some(serde_json::json!({"method":method,"path":path,"body":body}).to_string() + "\n")
    }
}
pub enum Update {
    Updater {
        requested: bool,
        result: updater::Reply,
    },
    Saved(Command, bool),
    Radar(Result<Box<ResetRadarFull>, String>),
    RadarSaved(Result<(), String>),
    RadarClear(Result<usize, String>),
    RadarAck(Result<usize, String>),
    Ack(bool),
    Events(Option<Value>),
    Bundle(Result<String, &'static str>),
    Diagnostics(diagnostics::Reply),
    Live(Option<(Box<Live>, Duration)>),
    History(u16, Option<Arc<History>>),
    Telemetry(Option<Telemetry>),
}

fn fetch_history(hours: u16) -> Option<Arc<History>> {
    get::<History>(&format!("/history?hours={hours}"))
        .ok()
        .map(|mut h| {
            h.series.retain(|s| s.t.is_finite());
            h.series.sort_by(|a, b| a.t.total_cmp(&b.t));
            h.index.get_or_init(|| {
                EventIndex::with_aliases(&h.bucket_events, &chart_config().model_aliases)
            });
            Arc::new(h)
        })
}

// A history timeout must not suspend live/telemetry polling. Only this
// worker reads history, with one replaceable pending range. None cancels
// publication on hide, refresh or disconnect without aborting a pipe read.
fn history_worker(
    replies: async_channel::Sender<Update>,
    fetch: impl Fn(u16) -> Option<Arc<History>> + Send + 'static,
) -> async_channel::Sender<Option<u16>> {
    let (tx, jobs) = async_channel::bounded(1);
    thread::spawn(move || {
        while let Ok(request) = jobs.recv_blocking() {
            let Some(hours) = request else { continue };
            let data = fetch(hours);
            if jobs.is_closed() {
                break;
            }
            if !jobs.is_empty() {
                continue;
            }
            if replies.send_blocking(Update::History(hours, data)).is_err() {
                break;
            }
        }
    });
    tx
}

fn defer_polls_on_failure(
    histories: &async_channel::Sender<Option<u16>>,
    history: &mut Instant,
    telemetry: &mut Instant,
    retry: Instant,
    error: &io::Error,
) {
    // A busy listener does not invalidate another pipe's in-flight reply.
    // Never pull a 15 s history deadline forward to the 1 s live retry.
    if error.raw_os_error() != Some(231) {
        let _ = histories.force_send(None);
    }
    *history = (*history).max(retry);
    *telemetry = (*telemetry).max(retry);
}

pub fn start(mut policy: Policy) -> (mpsc::Sender<Command>, async_channel::Receiver<Update>) {
    let (control, commands) = mpsc::channel::<Command>();
    let (tx, rx) = async_channel::bounded(6);
    let histories = history_worker(tx.clone(), fetch_history);
    // Serialize recording/status transitions without blocking Live during a ZIP export.
    let (diagnostics, actions) = mpsc::channel();
    let replies = tx.clone();
    thread::spawn(move || {
        for action in actions {
            let reply = diagnostics::run(action);
            if replies.send_blocking(Update::Diagnostics(reply)).is_err() {
                break;
            }
        }
    });
    thread::spawn(move || {
        let mut live = Instant::now();
        let mut history = live;
        let mut telemetry = live;
        let mut updates = updater::Poll::default();
        loop {
            let now = Instant::now();
            // Check pending changes between individual requests, including long history reads.
            let next = if !policy.visible && !policy.shell {
                commands
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            } else {
                let mut due = if policy.visible {
                    live.min(telemetry)
                } else {
                    live
                };
                if policy.hours.is_some() {
                    due = due.min(history);
                }
                if let Some(at) = updates.due {
                    due = due.min(at);
                }
                commands.recv_timeout(due.saturating_duration_since(now))
            };
            match next {
                Ok(Command::Updater(request)) => {
                    if tx.send_blocking(updates.exchange(request, true)).is_err() {
                        break;
                    }
                    continue;
                }
                Ok(Command::Diagnostics(action)) => {
                    if diagnostics.send(action).is_err() {
                        break;
                    }
                    continue;
                }
                Ok(Command::SetPolicy(p)) => {
                    if !policy.visible || policy.refresh_sec != p.refresh_sec {
                        live = Instant::now();
                    }
                    if !policy.visible || policy.hours != p.hours {
                        let _ = histories.force_send(None);
                        history = Instant::now();
                    }
                    if !policy.visible {
                        telemetry = Instant::now();
                    }
                    policy = p;
                    continue;
                }

                Ok(Command::RadarRead) => {
                    if tx
                        .send_blocking(Update::Radar(get_reset_radar().map(Box::new)))
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                Ok(
                    cmd @ (Command::RadarEnable(_)
                    | Command::RadarSave(_)
                    | Command::RadarAck
                    | Command::RadarClear(_)
                    | Command::RadarRefresh
                    | Command::Eco(_)),
                ) => {
                    let result = match cmd {
                        Command::RadarEnable(mode) => {
                            Update::RadarSaved(get_reset_radar().and_then(|full| {
                                let mut cfg = full.config;
                                cfg.mode = mode.into();
                                if mode == "builtin" {
                                    cfg.poll_interval_sec = 600;
                                }
                                put_reset_radar_config(&cfg)
                            }))
                        }
                        Command::RadarSave(cfg) => Update::RadarSaved(put_reset_radar_config(&cfg)),
                        Command::RadarClear(keys) => {
                            Update::RadarClear(clear_reset_radar_notices(keys, false))
                        }
                        Command::RadarAck => Update::RadarAck(ack_reset_radar(vec![], true)),
                        Command::RadarRefresh => Update::Ack(refresh_reset_radar().is_ok()),
                        Command::Eco(enabled) => {
                            telemetry = now;
                            Update::Ack(put_eco_qos(enabled).is_ok())
                        }
                        _ => unreachable!(),
                    };
                    if tx.send_blocking(result).is_err() {
                        break;
                    }
                    live = now;
                    continue;
                }
                Ok(cmd) => {
                    let Some(message) = cmd.pipe_message() else {
                        continue;
                    };
                    let result = send::<Value>(PIPE, &message);
                    let update = match cmd {
                        Command::CompactArchive
                        | Command::UpsertLink(_)
                        | Command::UpdateNodeRoles(_)
                        | Command::UpdateNodeProxy(_)
                        | Command::UpdateAnchorLease(_)
                        | Command::PatchConfig(_)
                        | Command::DeleteLink(_) => {
                            let ok = match result {
                                Ok(v) if matches!(cmd, Command::CompactArchive) => v["ok"] == true,
                                Ok(v) if v["node"].is_object() && v["ok"] != false => {
                                    // Publish the authoritative config immediately. Link replies
                                    // omit process metrics, so keep the scheduled refresh too.
                                    if let Ok(snapshot) = serde_json::from_value(v)
                                        && tx
                                            .send_blocking(Update::Telemetry(Some(snapshot)))
                                            .is_err()
                                    {
                                        break;
                                    }
                                    true
                                }
                                _ => false,
                            };
                            Update::Saved(cmd, ok)
                        }
                        Command::PollEvents { .. } => Update::Events(result.ok()),
                        Command::FetchDiagnostics => Update::Bundle(
                            result.map_err(diagnostics::reason).and_then(|v| {
                                if v["ok"] == false {
                                    return Err("节点拒绝诊断请求");
                                }
                                serde_json::to_string_pretty(&v).map_err(|_| "诊断数据格式错误")
                            }),
                        ),
                        _ => {
                            if matches!(cmd, Command::Refresh) {
                                let _ = histories.force_send(None);
                                history = now;
                            }
                            Update::Ack(result.is_ok_and(|v| v["ok"] != false && v != false))
                        }
                    };
                    if matches!(update, Update::Ack(_) | Update::Saved(..)) {
                        live = now;
                        telemetry = now;
                    }
                    if tx.send_blocking(update).is_err() {
                        break;
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            let update = if now >= live {
                live = now + Duration::from_secs(policy.refresh_sec.clamp(1, 3600));
                let result = get("/live");
                if let Err(error) = &result {
                    live = live.max(Instant::now() + Duration::from_millis(100));
                    defer_polls_on_failure(&histories, &mut history, &mut telemetry, live, error);
                }
                updates.connection(result.is_ok());
                Update::Live(result.ok().map(|data| (Box::new(data), now.elapsed())))
            } else if updates.due.is_some_and(|at| now >= at) {
                updates.exchange(updater::Request::Status, false)
            } else if policy.visible && now >= telemetry {
                telemetry = now + Duration::from_secs(5);
                Update::Telemetry(get("/api/node/telemetry").ok())
            } else if let Some(hours) = policy.hours {
                history = now + Duration::from_secs(15);
                if histories.force_send(Some(hours)).is_err() {
                    break;
                }
                continue;
            } else {
                continue;
            };
            if tx.send_blocking(update).is_err() {
                break;
            }
        }
    });
    (control, rx)
}

#[cfg(test)]
mod tests {
    #[test]
    fn busy_open_outlasts_old_window_without_replaying_a_request() {
        let timeout = Duration::from_secs(5);
        let mut elapsed = Duration::ZERO;
        let mut attempts = 0;
        while let Some(delay) = busy_delay(elapsed, timeout, attempts) {
            elapsed += delay;
            attempts += 1;
        }
        assert!(elapsed > Duration::from_millis(140));
        assert!(elapsed <= Duration::from_millis(500));
        assert!(attempts <= 10);
        assert!(busy_delay(Duration::ZERO, Duration::from_millis(10), 0).is_none());
        assert!(busy_delay(timeout, timeout, 0).is_none());
    }

    #[test]
    fn live_retries_do_not_accelerate_history_or_cancel_it_on_busy() {
        let (jobs, pending) = async_channel::bounded(1);
        jobs.force_send(Some(168)).unwrap();
        let start = Instant::now();
        let due = start + Duration::from_secs(15);
        let mut history = due;
        let mut telemetry = start;
        for second in 1..15 {
            let retry = start + Duration::from_secs(second);
            defer_polls_on_failure(
                &jobs,
                &mut history,
                &mut telemetry,
                retry,
                &io::Error::from_raw_os_error(231),
            );
            assert_eq!(history, due);
            assert_eq!(telemetry, retry);
        }
        assert_eq!(pending.try_recv(), Ok(Some(168)));
        let retry = due + Duration::from_secs(1);
        defer_polls_on_failure(
            &jobs,
            &mut history,
            &mut telemetry,
            retry,
            &io::Error::from_raw_os_error(2),
        );
        assert_eq!(history, retry);
        assert_eq!(pending.try_recv(), Ok(None));
    }

    #[test]
    fn blocked_history_allows_live_and_only_publishes_latest_range() {
        let (tx, rx) = async_channel::bounded(6);
        let (started, requests) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let jobs = history_worker(tx.clone(), move |hours| {
            started.send(hours).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            Some(Arc::new(History::default()))
        });
        let next = || requests.recv_timeout(Duration::from_secs(5)).unwrap();
        jobs.force_send(Some(168)).unwrap();
        assert_eq!(next(), 168);
        tx.try_send(Update::Live(None)).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Update::Live(None))));
        jobs.force_send(Some(24)).unwrap();
        assert_eq!(jobs.force_send(Some(720)).unwrap(), Some(Some(24)));
        release.send(()).unwrap();
        assert_eq!(next(), 720);
        assert!(rx.is_empty());
        release.send(()).unwrap();
        assert!(matches!(
            rx.recv_blocking(),
            Ok(Update::History(720, Some(_)))
        ));
        jobs.force_send(Some(168)).unwrap();
        assert_eq!(next(), 168);
        jobs.force_send(None).unwrap();
        release.send(()).unwrap();
        drop(tx);
        drop(jobs);
        assert!(rx.recv_blocking().is_err());
    }

    #[test]
    fn manual_contract_and_ack_preserve_active_windows() {
        let old: ResetNoticeView = serde_json::from_str(r#"{"pool":"both"}"#).unwrap();
        assert!(!old.is_manual());
        assert_eq!(old.format_window_local(), None);
        assert_eq!(old.confidence_pct(), None);
        assert!(old.matches_pool(0) && old.matches_pool(1) && !old.matches_pool(2));
        let mut radar: ResetRadarLive = serde_json::from_str(
            r#"{
            "manual_count":1,"unread_claude":1,"unread_count":1,
            "active_notices":[{"origin":"manual","pool":"claude","confidence":0.948}],
            "active_windows":[{"origin":"manual","pool":"all","window_start":1,"window_end":2,
                "confidence":0.95,"verified_claude_at":3}]
        }"#,
        )
        .unwrap();
        assert_eq!(radar.badge_label(2).as_deref(), Some("⚡预告 95%"));
        let before = radar.take_unread();
        assert!(before.active_notices[0].is_manual());
        assert_eq!(before.unread(2), 1);
        assert_eq!(before.active_windows.len(), 1);
        assert!(radar.active_notices.is_empty());
        assert_eq!((radar.unread(2), radar.manual_count), (0, 1));
        let n = &mut radar.active_windows[0];
        assert_eq!(n.window(), Some((1, 2)));
        assert!((0..3).all(|i| n.matches_pool(i)));
        assert!(!n.matches_pool(3));
        assert!(n.is_verified_for_pool(2) && !n.is_verified_for_pool(0));
        assert!(!n.fully_verified());
        n.verified_codex_at = Some(4);
        n.verified_gemini_at = Some(5);
        assert!(n.fully_verified());
        n.pool = "claude".into();
        assert!(n.fully_verified() && !n.matches_pool(1) && !n.matches_pool(0));
        n.verified_claude_at = None;
        assert!(!n.fully_verified());
        n.verified_landed_at = Some(6);
        assert!(n.fully_verified());
    }

    #[test]
    fn local_window_and_confidence_boundaries() {
        use chrono::{Local, TimeZone};
        let mut n = ResetNoticeView::default();
        for (v, expected) in [
            (-0.2, Some(0)),
            (0.635, Some(64)),
            (1.2, Some(100)),
            (f32::NAN, None),
            (f32::INFINITY, None),
        ] {
            n.confidence = Some(v);
            assert_eq!(n.confidence_pct(), expected);
        }
        let jan = |hour| {
            Local
                .with_ymd_and_hms(2027, 1, 1, hour, 0, 0)
                .single()
                .unwrap()
                .timestamp()
        };
        n.window_start = Some(jan(2));
        n.window_end = n.window_start;
        assert_eq!(n.format_window_local().unwrap(), "01/01 02:00");
        n.window_end = Some(jan(6));
        assert_eq!(n.format_window_local().unwrap(), "01/01 02:00–06:00");
        n.window_start = Some(
            Local
                .with_ymd_and_hms(2026, 12, 31, 22, 0, 0)
                .single()
                .unwrap()
                .timestamp(),
        );
        assert_eq!(n.format_window_local().unwrap(), "12/31 22:00–01/01 06:00");
        n.window_start = Some(jan(7));
        assert_eq!(n.format_window_local(), None);
    }

    #[test]
    fn both_pools_verify_independently() {
        use crate::taskbar::ForecastBadge::*;
        let mut radar: super::ResetRadarLive = serde_json::from_str(
            r#"{
            "unread_codex":1,"unread_gemini":1,
            "active_notices":[{"pool":"both","kind":"forecast","verified_codex_at":123}]
        }"#,
        )
        .unwrap();
        assert_eq!(radar.badge(0), Some(VerifiedLanded));
        assert_eq!(radar.badge(1), Some(Forecast));
        assert!(!radar.active_notices[0].fully_verified());
        radar.active_notices[0].verified_landed_at = Some(124);
        assert_eq!(radar.badge(1), Some(VerifiedLanded));
        assert!(radar.active_notices[0].fully_verified());
    }
    use super::*;
    #[test]
    fn live_legacy_radar_defaults() {
        let live: Live = serde_json::from_str("{}").unwrap();
        assert_eq!(live.reset_radar.mode, "off");
        assert_eq!(live.reset_radar.unread_count, 0);
        assert!(live.reset_radar.active_notices.is_empty());
    }
    #[test]
    fn full_radar_contract() {
        let full: ResetRadarFull = serde_json::from_value(serde_json::json!({
            "mode":"local_file","healthy":true,"unread_count":1,
            "config":{"mode":"local_file","local_state_path":"test.json"},
            "sources":[{"name":"local_file","enabled":true,"ok":true}],
            "notices":[{"pool":"both","kind":"forecast","acknowledged":false,"published_at":123}]
        }))
        .unwrap();
        assert_eq!(full.live.unread_count, 1);
        assert_eq!(full.config.poll_interval_sec, 600);
        assert_eq!(full.config.local_state_path, "test.json");
        assert_eq!(full.notices[0].published_at, Some(123));
        assert!(full.sources[0].ok);
    }
    #[test]
    fn live_radar_badges() {
        use crate::taskbar::ForecastBadge::*;
        let live:Live=serde_json::from_value(serde_json::json!({"reset_radar":{
            "mode":"builtin","healthy":true,"unread_count":3,"unread_codex":2,"unread_gemini":1,
            "active_notices":[{"pool":"codex","kind":"forecast"},{"pool":"gemini","kind":"banked_credit"},{"pool":"codex","kind":"reset_confirmed","verified_landed_at":123}]
        }})).unwrap();
        let mut r = live.reset_radar;
        assert_eq!([r.unread_codex, r.unread_gemini], [2, 1]);
        assert_eq!(r.active_notices[2].verified_landed_at, Some(123));
        assert_eq!(r.badge(0), Some(VerifiedLanded));
        assert_eq!(r.badge(1), Some(BankedCredit));
        assert_eq!(r.badge(2), None);
        let before = r.take_unread();
        assert_eq!(r.badge(0), None);
        assert!(r.active_notices.is_empty());
        assert_eq!(r.mode, "builtin");
        assert_eq!(before.unread_count, 3);
        assert_eq!(before.badge(1), Some(BankedCredit));
    }
    #[test]
    fn external_url_policy() {
        for s in ["https://x.com/example?q=1&n=2", "http://example.com"] {
            assert_eq!(validate_external_url(s), Some(s));
        }
        for s in [
            "javascript:alert(1)",
            "file:///C:/foo",
            "https://",
            "https:///foo",
            "https://x/ a",
            "https://x/\n",
            "https://x/\0",
            "https://x/\"",
            "https://x/'",
            "https://x/\u{3000}",
        ] {
            assert_eq!(validate_external_url(s), None);
        }
        assert!(validate_external_url(&format!("https://x/{}", "a".repeat(4096))).is_none());
    }
    #[test]
    fn fragmented_pipe_response() -> io::Result<()> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::{
            Foundation::{ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE},
            Storage::FileSystem::PIPE_ACCESS_DUPLEX,
            System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS},
        };
        let name = format!(r"\\.\pipe\quota-gpui-test-{}", std::process::id());
        let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
        // SAFETY: the name is NUL-terminated and the server has synchronous byte mode.
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: transfer the newly created handle to a single owner.
        let mut server = unsafe { fs::File::from_raw_handle(handle) };
        let worker = thread::spawn(move || -> io::Result<()> {
            // SAFETY: server owns the synchronous handle until this thread exits.
            if unsafe { ConnectNamedPipe(server.as_raw_handle(), ptr::null_mut()) } == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
                    return Err(err);
                }
            }
            let expected = request("/live");
            let mut message = vec![0; expected.len()];
            server.read_exact(&mut message)?;
            assert_eq!(message, expected.as_bytes());
            server.write_all(br#"{"ok":true,"data":{"gemini":"#)?;
            thread::sleep(Duration::from_millis(15));
            server.write_all(b"{\"rem_pct\":42}}}\nextra\n")?;
            Ok(())
        });
        let result: Live = exchange(&name, "/live")?;
        worker.join().unwrap()?;
        assert_eq!(result.gemini.rem_pct, Some(42.));
        Ok(())
    }
    #[test]
    #[ignore = "requires a running quota-node daemon"]
    fn local_daemon() -> io::Result<()> {
        let before = Instant::now();
        let live: Live = get("/live")?;
        println!("live RTT {:.2} ms", before.elapsed().as_secs_f64() * 1000.);
        let _: Telemetry = get("/api/node/telemetry")?;
        for hours in [0, 3, 6, 24, 72, 168, 720] {
            let h: History = get(&format!("/history?hours={hours}"))?;
            if hours == 168 {
                crate::chart_canvas::check_geometry(&h, &live);
            }
            assert!(h.series.windows(2).all(|w| w[0].t <= w[1].t));
            println!(
                "{hours}h: {} samples, {} events",
                h.series.len(),
                h.bucket_events.len()
            );
        }
        Ok(())
    }

    #[test]
    fn quota_snapshot_fields() {
        let l:Live=serde_json::from_str(r#"{"codex":{"server_rem_int":91,"peer_in_flight":true,"calls_1h":12,"credits_rate_6h":2.5},"peers":[{"peer_id":"one","online":true,"active_flights":3},{}],"active_flights":[{"flight_id":"s","project_name":"x","short_name":"a","role":"worker","elapsed_sec":3.5,"peer_id":"one"}]}"#).unwrap();
        assert_eq!(l.online_peers(), 1);
        assert_eq!(l.peers[0].active_flights, 3);
        assert_eq!(l.codex.peer_in_flight, Some(1));
        assert_eq!(l.codex.server_rem_int, Some(91.));
        assert_eq!(l.active_flights[0].role, "worker");
    }
    #[test]
    fn pipe_preserves_link_id() {
        let cmd = Command::DeleteLink("peer / 测试%".into());
        let v: Value = serde_json::from_str(&cmd.pipe_message().unwrap()).unwrap();
        assert_eq!(v["path"], "/api/node/links/peer / 测试%");
        assert_eq!(v["method"], "DELETE");
        assert!(v["body"].is_null());
    }
    #[test]
    fn extended_telemetry() {
        let t:Telemetry=serde_json::from_value(serde_json::json!({
            "node":{"default_proxy":"system","anchor_lease_sec":120.0},
            "probe":{"claude_cycle_ping":{"state":"attempted","last_model":"opus","last_outcome":null}},
            "storage":{"archive_blocks":[{"file_name":"a","records":8,"ratio":3.4}]},
            "codec":{"avg_plain_bytes":null,"residual_hist":[1,2,3,4,5,6]},
            "cluster_edges":[{"link_id":"l","src_node":"A","dst_node":"B","tx_bytes":7,"monthly_actual_mb":null}],
            "fitting":{"models":[{"prefill_bp":1.2,"decode_bps":2.3,"mae_bp":0.4,"residual_samples":9}]}
        })).unwrap();
        assert_eq!(
            t.probe.claude_cycle_ping.last_model.as_deref(),
            Some("opus")
        );
        assert_eq!(t.storage.archive_blocks[0].records, 8);
        assert_eq!(t.codec.residual_hist, [1, 2, 3, 4, 5, 6]);
        let e = &t.cluster_edges[0];
        assert_eq!(
            (&*e.id, &*e.src_node, &*e.dst_node, e.tx_wire_bytes),
            ("l", "A", "B", Some(7))
        );
        let m = &t.fitting.models[0];
        assert_eq!(
            (m.prefill_bp, m.decode_bps, m.mae_bp, m.residual_samples),
            (Some(1.2), Some(2.3), Some(0.4), 9)
        );
    }
    #[test]
    fn command_messages() {
        use serde_json::json;
        for (cmd, method, path, body) in [
            (
                Command::UpdateNodeRoles(vec!["ui".into()]),
                "PUT",
                "/api/node/config",
                json!({"roles":["ui"]}),
            ),
            (
                Command::UpdateNodeProxy("system".into()),
                "PUT",
                "/api/node/config",
                json!({"default_proxy":"system"}),
            ),
            (
                Command::UpdateAnchorLease(15),
                "PUT",
                "/api/node/config",
                json!({"anchor_lease_sec":15}),
            ),
            (
                Command::UpsertLink(json!({"id":"x"})),
                "POST",
                "/api/node/links",
                json!({"id":"x"}),
            ),
            (
                Command::DeleteLink("a/b ?".into()),
                "DELETE",
                "/api/node/links/a%2Fb%20%3F",
                Value::Null,
            ),
            (
                Command::CompactArchive,
                "POST",
                "/api/node/archive/compact",
                Value::Null,
            ),
            (Command::Refresh, "POST", "/refresh", Value::Null),
            (
                Command::SetPeerMode("low_bw".into()),
                "POST",
                "/peer/mode",
                json!({"mode":"low_bw"}),
            ),
            (
                Command::PatchConfig(json!({"eco_qos":true})),
                "PUT",
                "/api/node/config",
                json!({"eco_qos":true}),
            ),
            (
                Command::PollEvents {
                    since_seq: Some(15),
                },
                "GET",
                "/api/node/events?since_seq=15&limit=80",
                Value::Null,
            ),
            (
                Command::FetchDiagnostics,
                "GET",
                "/api/node/diagnostics",
                Value::Null,
            ),
        ] {
            let line = cmd.message().unwrap();
            assert!(line.ends_with('\n'));
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"method":method,"path":path,"body":body})
            );
        }
    }
    #[test]
    fn generations() {
        let legacy: Telemetry = serde_json::from_str(r#"{"node":{"version":"0.8.1"}}"#).unwrap();
        assert!(legacy.process.is_none() && legacy.links.is_empty());
        let h:History=serde_json::from_str(r#"{"hours":720,"series":[{"gemini_5h_pct":42}],"recent_debits":[{"ts":"today"}],"bucket_events":[{"unlinked":true}]}"#).unwrap();
        assert_eq!(h.series[0].gemini_5h_pct, Some(42.));
        assert!(h.bucket_events[0].cloud());
        for files in [serde_json::json!(2), serde_json::json!(["a"])] {
            let t:Telemetry=serde_json::from_value(serde_json::json!({"node":{"eco_qos":true,"roles":["peer"]},"process":{"pid":42,"rss_bytes":123,"eco_qos_active":true},"ipc_latency":{"history":{"count":4,"p95_ms":2.1}},"credits_ratio":{"status":"ok","clean_windows":9},"links":[{"online":true,"models":["a"]}],"fitting":{"models":[{"step_count":5,"oos_mae_pct":1.2}],"anchor_validation":{"codex":{"windows":5}}},"storage":{"corrupt_archive_files":files}})).unwrap();
            assert_eq!(t.storage.corrupt_archive_files, files);
            assert_eq!(t.process.unwrap().pid, Some(42));
            assert_eq!(t.ipc_latency.unwrap().history.p95_ms, Some(2.1));
            assert_eq!(t.credits_ratio.unwrap().clean_windows, Some(9));
            assert_eq!(t.links[0].online, Some(true));
            assert_eq!(t.fitting.models[0].oos_mae_pct, Some(1.2));
        }
    }
    #[test]
    fn ndjson() {
        assert_eq!(
            request("/live"),
            "{\"method\":\"GET\",\"path\":\"/live\",\"body\":null}\n"
        );
        let data: Live = parse(
            concat!(
                r#"{"ok":true,"data":{"codex":{"credits_mode":true,"credits":12.5,"in_flight":false},"#,
                r#""claude_agy":{"in_flight":true},"active_flights":[{"channel":"agy","model":"gemini-4-neon-xhigh"}],"pace_window_sec":300}}"#,
                "\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(data.codex.credits, Some(12.5));
        assert_eq!(data.codex.in_flight, Some(0));
        assert_eq!(data.claude_agy.in_flight, Some(1));
        assert_eq!(data.active_count(1), 1);
        for bad in [
            "{\"ok\":false,\"data\":{}}\n",
            "{\"ok\":true}\n",
            "{\"ok\":true,\"data\":{}}",
            "bad\n",
        ] {
            assert!(parse::<Live>(bad.as_bytes()).is_err());
        }
    }
    #[test]
    fn history_variants_and_telemetry() {
        let history: History = parse(
            concat!(
                r#"{"ok":true,"data":{"series":["#,
                r#"{"t":10,"codex_server_pct":41,"gemini_weekly_pct":80,"claude_smooth_pct":55},"#,
                r#"{"t":12,"codex_credits":50,"gemini_smooth_pct":75,"claude_weekly_pct":54}],"#,
                r#""bucket_events":[{"t":11,"pool":"claude","bp":3.5}]}}"#,
                "\n"
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            history.series[0].values(),
            [Some(41.), Some(80.), Some(55.)]
        );
        assert_eq!(history.series[1].values(), [None, Some(75.), Some(54.)]);
        assert_eq!(history.bucket_events[0].bp, 3.5);
        let t: Telemetry = parse(
            concat!(
                r#"{"ok":true,"data":{"node":{"version":"0.9.0"},"#,
                r#""storage":{"wal_size_bytes":123,"archive_total_compressed_bytes":456},"#,
                r#""fitting":{"models":[{"step_count":2}]}}}"#,
                "\n"
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(t.storage.archive_total_compressed_bytes, 456);
        assert_eq!(t.fitting.models[0].step_count, Some(2));
    }
    #[test]
    fn config_aliases_are_read_only() {
        let dir = std::env::temp_dir().join(format!("quota-config-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        assert_eq!(names_from(&path), ["Codex", "Gemini", "Claude"]);
        let json = r#"{"openaiName":"  龙娘 ","google_name":"  ","claude_name":"C"}"#;
        fs::write(&path, json).unwrap();
        assert_eq!(names_from(&path), ["龙娘", "Gemini", "C"]);
        assert_eq!(fs::read_to_string(&path).unwrap(), json);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
