use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserConfig {
    /// "detailed" (详尽) | "compact" (极简)
    pub mode: String,
    /// "right" (默认, BeforeNotificationArea) | "left_start" | "left_edge" | "auto"
    pub placement: String,
    /// Refresh interval in seconds (default 1)
    pub refresh_sec: u64,
    /// "solid" (default) | "acrylic"
    pub material: String,
    /// Multi-machine sync protocol mode: "low_bw" (default) | "realtime" | "eco"
    #[serde(default = "default_peer_sync_mode")]
    pub peer_sync_mode: String,
    /// UI language: "zh" (default) | "en"
    #[serde(default = "default_lang")]
    pub lang: String,
    /// Customizable subscription display names
    pub openai_name: String,
    pub google_name: String,
}

fn default_peer_sync_mode() -> String {
    "low_bw".to_string()
}

fn default_lang() -> String {
    "zh".to_string()
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            mode: "detailed".to_string(),
            placement: "right".to_string(),
            refresh_sec: 1,
            material: "solid".to_string(),
            peer_sync_mode: "low_bw".to_string(),
            lang: "zh".to_string(),
            openai_name: "OpenAI Pro".to_string(),
            google_name: "Google Ultra".to_string(),
        }
    }
}

impl UserConfig {
    pub fn sanitize(&mut self) {
        if self.mode != "compact" {
            self.mode = "detailed".to_string();
        }
        if !matches!(
            self.placement.as_str(),
            "right" | "left_start" | "left_edge" | "auto"
        ) {
            self.placement = "right".to_string();
        }
        self.refresh_sec = self.refresh_sec.clamp(1, 30);
        if self.material != "acrylic" {
            self.material = "solid".to_string();
        }
        if !matches!(self.peer_sync_mode.as_str(), "low_bw" | "realtime" | "eco") {
            self.peer_sync_mode = "low_bw".to_string();
        }
        if self.lang != "en" {
            self.lang = "zh".to_string();
        }
        if self.openai_name.trim().is_empty() {
            self.openai_name = "OpenAI Pro".to_string();
        }
        if self.google_name.trim().is_empty() {
            self.google_name = "Google Ultra".to_string();
        }
    }

    pub fn preferred_bar_width(&self) -> f64 {
        if self.mode == "compact" {
            380.0
        } else {
            468.0
        }
    }
}

fn config_path() -> PathBuf {
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let dir = PathBuf::from(local_app).join("QuotaBar");
        let _ = fs::create_dir_all(&dir);
        return dir.join("config.json");
    }
    PathBuf::from("config.json")
}

pub fn load_config() -> UserConfig {
    let p = config_path();
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(mut cfg) = serde_json::from_str::<UserConfig>(&raw) {
            cfg.sanitize();
            return cfg;
        }
    }
    UserConfig::default()
}

pub fn save_config(cfg: &UserConfig) {
    let p = config_path();
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = fs::write(p, json);
    }
}
