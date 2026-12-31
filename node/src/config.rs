use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_PACE_WINDOW_SEC: u64 = 300;
pub const MIN_PACE_WINDOW_SEC: u64 = 30;
pub const MAX_PACE_WINDOW_SEC: u64 = 86400;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NodeRole {
    Probe,
    Ui,
    Backup,
    Relay,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkTransport {
    LanUdp,
    TcpE2ee,
    Wss,
    SshStdio,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncProfile {
    /// Local/LAN ultra-low-latency edge push + 1s sync heartbeat
    Turbo,
    /// Edge-triggered instant push + 30s NAT keepalive (<50MB/mo internet target)
    #[default]
    LowBw,
    /// Micro-batched ultra-frugal mode
    Eco,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SyncTopic {
    Flights,
    Debits,
    Anchors,
    Curves,
    History,
}

impl SyncTopic {
    pub fn all() -> Vec<Self> {
        vec![Self::Flights, Self::Debits, Self::Anchors, Self::Curves]
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LinkConfig {
    pub id: String,
    pub peer_name: String,
    pub transport: LinkTransport,
    /// UDP socket address, WebSocket URL, or SSH alias.
    pub endpoint: String,
    /// Optional remote command override for SshStdio
    pub remote_cmd: Option<String>,
    /// Direct, system, SOCKS5 or HTTP proxy.
    pub proxy: String,
    pub profile: SyncProfile,
    pub enabled: bool,
    /// Topics this node sends over this link
    pub send_topics: Vec<SyncTopic>,
    /// Topics accepted from this link
    pub recv_topics: Vec<SyncTopic>,
    /// Whether packets received on this link may be forwarded (relayed) to other links (loop-free via TTL+VersionVector)
    pub relay_forward: bool,
    /// Hard monthly traffic cap in MB (full L3/L4 header-inclusive budget governor; 0 = unlimited, e.g. LAN)
    #[serde(deserialize_with = "deserialize_monthly_cap")]
    pub monthly_cap_mb: f64,
    /// Micro-batch coalesce window in ms (0 = immediate 0ms edge push)
    pub coalesce_ms: u64,
}

fn deserialize_monthly_cap<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let cap = f64::deserialize(d)?;
    if !cap.is_finite() || cap < 0.0 || !(cap * crate::state::MB).is_finite() {
        return Err(serde::de::Error::custom(
            "monthly_cap_mb must be finite and non-negative, including after conversion to bytes",
        ));
    }
    Ok(cap)
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            id: "link-1".to_string(),
            peer_name: "peer".to_string(),
            transport: LinkTransport::LanUdp,
            endpoint: format!("{}:31750", std::net::Ipv4Addr::LOCALHOST),
            remote_cmd: None,
            proxy: "direct".to_string(),
            profile: SyncProfile::LowBw,
            enabled: true,
            send_topics: SyncTopic::all(),
            recv_topics: SyncTopic::all(),
            relay_forward: true,
            monthly_cap_mb: 50.0,
            coalesce_ms: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetRadarMode {
    #[default]
    Off,
    Builtin,
    LocalFile,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResetRadarConfig {
    pub mode: ResetRadarMode,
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
            mode: ResetRadarMode::Off,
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

pub fn valid_web_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url.contains(['\\', ' ', '\r', '\n', '\t'])
        && reqwest::Url::parse(url).is_ok_and(|u| u.has_host())
}

impl ResetRadarConfig {
    pub fn normalize(&mut self) -> Result<(), String> {
        self.poll_interval_sec = self.poll_interval_sec.clamp(60, 86400);
        self.auto_expire_hours = self.auto_expire_hours.clamp(1, 168);
        if !self.custom_feed_url.is_empty() && !valid_web_url(&self.custom_feed_url) {
            return Err("custom_feed_url must be empty or an HTTP(S) URL".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdaterConfig {
    pub auto_check: bool,
    pub channel: UpdateChannel,
    pub check_interval_hours: u32,
    pub repo: String,
    pub mirror_base_url: Option<String>,
    pub skipped_version: Option<String>,
}
impl Default for UpdaterConfig {
    fn default() -> Self {
        Self {
            auto_check: false,
            channel: UpdateChannel::Stable,
            check_interval_hours: 12,
            repo: "zaidezh/quota-node".into(),
            mirror_base_url: None,
            skipped_version: None,
        }
    }
}
impl UpdaterConfig {
    pub fn normalize(&mut self) -> Result<(), String> {
        self.check_interval_hours = self.check_interval_hours.clamp(1, 168);
        let (owner, name) = self.repo.split_once('/').ok_or("invalid_repo")?;
        if !crate::updater::verify::basename(name)
            || owner.len() > 39
            || !crate::updater::verify::basename(owner)
            || owner.contains(['.', '_'])
            || owner.ends_with('-')
        {
            return Err("invalid_repo".into());
        }
        if let Some(v) = &self.skipped_version {
            crate::updater::verify::version(v).map_err(|e| e.to_string())?;
        }
        if let Some(base) = &self.mirror_base_url {
            let url = reqwest::Url::parse(base).map_err(|_| "invalid_mirror")?;
            if !(url.scheme() == "https"
                || (cfg!(test)
                    && url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))))
                || url.host().is_none()
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err("invalid_mirror".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeConfig {
    #[serde(default)]
    pub updater: UpdaterConfig,
    pub reset_radar: ResetRadarConfig,
    pub node_id: String,
    pub display_name: String,
    pub roles: Vec<NodeRole>,
    /// OS-native local IPC endpoint (Windows Named Pipe `\\.\pipe\quota-node-v1` or Unix Domain Socket)
    pub ipc_endpoint: String,
    /// Optional local HTTP/WS API bind, disabled by default.
    pub api_bind: String,
    /// Optional Mesh UDP listen port (only bound on-demand when a `lan_udp` link exists or explicitly configured)
    pub udp_bind: String,
    /// Optional legacy JSON UDP port (empty by default = zero legacy exposure)
    pub legacy_udp_bind: String,
    /// Optional Mesh WSS/HTTP listen bind, empty to disable.
    pub mesh_ws_bind: String,
    /// Pre-shared cluster secret for ChaCha20-Poly1305 E2EE (auto-generated random 256-bit hex on first boot)
    pub cluster_psk: String,
    /// Anchor lease deduplication TTL in seconds (skip redundant official CLI probes if fresh peer anchor < lease_sec)
    pub anchor_lease_sec: f64,
    /// Burn-rate window for ETA, pace and chart forecasts, in seconds.
    pub pace_window_sec: u64,
    #[serde(default)]
    pub claude_auto_start_cycle: bool,
    #[serde(default)]
    pub eco_qos: bool,
    /// Data directory for append-only WAL & daily columnar Zstd blocks
    pub data_dir: String,
    /// Global default outbound proxy ("system" | "direct" | "socks5://..." | "http://...")
    pub default_proxy: String,
    /// Default peer sync mode label ("turbo" | "low_bw" | "eco")
    pub peer_sync_mode: String,
    /// Declarative outbound/bidirectional mesh links
    pub links: Vec<LinkConfig>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("quota-node-{}", &generate_random_psk()[..8]));
        let data_dir = default_data_dir().to_string_lossy().to_string();
        Self {
            node_id: host.clone(),
            display_name: host,
            roles: vec![
                NodeRole::Probe,
                NodeRole::Ui,
                NodeRole::Backup,
                NodeRole::Relay,
            ],
            ipc_endpoint: default_ipc_endpoint(),
            api_bind: String::new(),
            udp_bind: String::new(),
            legacy_udp_bind: String::new(),
            mesh_ws_bind: String::new(),
            cluster_psk: generate_random_psk(),
            anchor_lease_sec: 135.0,
            pace_window_sec: DEFAULT_PACE_WINDOW_SEC,
            claude_auto_start_cycle: false,
            eco_qos: false,
            data_dir,
            updater: Default::default(),
            reset_radar: Default::default(),
            default_proxy: "system".to_string(),
            peer_sync_mode: "low_bw".to_string(),
            links: Vec::new(),
        }
    }
}

impl NodeConfig {
    pub fn effective_pace_window_sec(&self) -> u64 {
        self.pace_window_sec
            .clamp(MIN_PACE_WINDOW_SEC, MAX_PACE_WINDOW_SEC)
    }

    pub fn has_role(&self, role: NodeRole) -> bool {
        self.roles.contains(&role)
    }

    pub fn data_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir)
    }

    pub fn effective_proxy(&self, link_proxy: &str) -> String {
        let p = link_proxy.trim();
        if p.is_empty() || p.eq_ignore_ascii_case("default") {
            self.default_proxy.clone()
        } else {
            p.to_string()
        }
    }
}

fn generate_random_psk() -> String {
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{:02x}", b);
    }
    hex
}

pub fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("QuotaNode");
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        return PathBuf::from(home).join(".config").join("quota-node");
    }
    PathBuf::from(".quota-node")
}

pub fn default_ipc_endpoint() -> String {
    #[cfg(target_os = "windows")]
    {
        r"\\.\pipe\quota-node-v1".to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
            return PathBuf::from(rt)
                .join("quota-node-v1.sock")
                .to_string_lossy()
                .to_string();
        }
        default_data_dir()
            .join("quota-node-v1.sock")
            .to_string_lossy()
            .to_string()
    }
}

pub fn default_config_path() -> PathBuf {
    default_data_dir().join("node.toml")
}

/// Loads an existing config strictly; ONLY creates defaults if the file does not exist (`NotFound`).
/// Malformed TOML or unreadable files are NEVER overwritten!
pub fn load_or_create_config(path: &Path) -> Result<NodeConfig, String> {
    match fs::read_to_string(path) {
        Ok(raw) => toml::from_str::<NodeConfig>(&raw)
            .map_err(|e| {
                format!(
                    "Invalid TOML in '{}' ({e}). Original file was preserved untouched.",
                    path.display()
                )
            })
            .and_then(|mut cfg| {
                cfg.reset_radar.normalize()?;
                cfg.updater.normalize()?;
                Ok(cfg)
            }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let cfg = NodeConfig::default();
            save_config(path, &cfg).map_err(|se| {
                format!(
                    "Failed to create default config at '{}': {se}",
                    path.display()
                )
            })?;
            Ok(cfg)
        }
        Err(e) => Err(format!("Failed to read config '{}': {e}", path.display())),
    }
}

pub fn save_config(path: &Path, cfg: &NodeConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = toml::to_string_pretty(cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("toml.tmp");
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_data()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r12_06_rejects_caps_that_overflow_in_bytes() {
        let error = toml::from_str::<LinkConfig>("monthly_cap_mb = 1e308").unwrap_err();
        assert!(error.to_string().contains("conversion to bytes"));
        assert!(toml::from_str::<LinkConfig>("monthly_cap_mb = 1e300").is_ok());
    }

    #[test]
    fn r10_01_rejects_invalid_caps_on_every_link_without_overwriting_config() {
        let dir = crate::regression::TestDir::new();
        let path = dir.0.join("node.toml");
        for cap in ["nan", "inf", "-inf", "-0.1"] {
            let raw = format!("[[links]]\nmonthly_cap_mb = 0\n[[links]]\nmonthly_cap_mb = {cap}\n");
            fs::write(&path, &raw).unwrap();
            let error = load_or_create_config(&path).unwrap_err();
            assert!(error.contains("must be finite and non-negative"), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        }
    }

    #[test]
    fn test_malformed_config_never_overwritten() {
        let dir =
            std::env::temp_dir().join(format!("qnode_cfg_test_{}", &generate_random_psk()[..8]));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("node.toml");
        let broken = "node_id = \"my-node\"\nlinks = [broken_toml\n";
        fs::write(&p, broken).unwrap();

        let res = load_or_create_config(&p);
        assert!(res.is_err(), "Malformed config must return Err");
        let after = fs::read_to_string(&p).unwrap();
        assert_eq!(
            after, broken,
            "Malformed config file must be preserved byte-for-byte"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
