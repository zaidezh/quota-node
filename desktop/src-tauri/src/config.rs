use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
    /// Optional custom name for the Google-billed Claude pool (empty = follow custom google_name, or "Claude" when default)
    #[serde(default)]
    pub claude_name: String,
    /// Optional custom model alias overrides (e.g. {"carbon": "C", "neon": "N"})
    #[serde(default)]
    pub model_aliases: BTreeMap<String, String>,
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
            claude_name: String::new(),
            model_aliases: BTreeMap::new(),
        }
    }
}

impl UserConfig {
    pub fn effective_claude_name(&self) -> String {
        let custom = self.claude_name.trim();
        if !custom.is_empty() {
            return custom.to_string();
        }
        let g = self.google_name.trim();
        if !g.is_empty() && g != "Google Ultra" {
            return g.to_string();
        }
        "Claude".to_string()
    }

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
        self.claude_name = self.claude_name.trim().to_string();
        let cleaned_aliases = self
            .model_aliases
            .iter()
            .filter_map(|(k, v)| {
                let kt = k.trim();
                let vt = v.trim();
                if kt.is_empty() || vt.is_empty() {
                    None
                } else {
                    Some((kt.to_string(), vt.to_string()))
                }
            })
            .collect();
        self.model_aliases = cleaned_aliases;
    }

    pub fn preferred_bar_width(&self) -> f64 {
        if self.mode == "compact" {
            324.0
        } else {
            488.0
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_claude_name_follows_custom_google_unless_overridden() {
        let mut cfg = UserConfig::default();
        assert_eq!(cfg.effective_claude_name(), "Claude");

        cfg.google_name = "哈基米".to_string();
        assert_eq!(cfg.effective_claude_name(), "哈基米");

        cfg.claude_name = "曼波".to_string();
        assert_eq!(cfg.effective_claude_name(), "曼波");
    }

    #[test]
    fn model_aliases_sanitize_trims_and_drops_empty_entries() {
        let mut cfg = UserConfig::default();
        cfg.model_aliases
            .insert(" carbon ".to_string(), " C ".to_string());
        cfg.model_aliases.insert("".to_string(), "X".to_string());
        cfg.model_aliases
            .insert("neon".to_string(), "   ".to_string());
        cfg.sanitize();
        assert_eq!(cfg.model_aliases.len(), 1);
        assert_eq!(
            cfg.model_aliases.get("carbon").map(String::as_str),
            Some("C")
        );
    }
}
