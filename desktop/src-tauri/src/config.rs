use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(
        lp_existing_file_name: *const u16,
        lp_new_file_name: *const u16,
        dw_flags: u32,
    ) -> i32;
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserConfigPatch {
    pub visual_style: Option<String>,
    pub mode: Option<String>,
    pub placement: Option<String>,
    pub refresh_sec: Option<u64>,
    pub material: Option<String>,
    pub peer_sync_mode: Option<String>,
    pub lang: Option<String>,
    pub openai_name: Option<String>,
    pub google_name: Option<String>,
    pub claude_name: Option<String>,
    pub model_aliases: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserConfig {
    /// Max taskbar display mode:
    /// "detailed" (3行详尽) | "compact" (2行极简) | "stacked" (3行叠条) |
    /// "mini" (迷你细条) | "icon" (迷你图标) | "tray" (仅托盘·隐藏底栏)
    pub mode: String,
    #[serde(default = "default_visual_style")]
    pub visual_style: String,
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
    /// Monotonic runtime configuration revision (not persisted to disk; guards frontend against stale IPC responses)
    #[serde(default)]
    pub rev: u64,
}

fn default_peer_sync_mode() -> String {
    "low_bw".to_string()
}

fn default_visual_style() -> String {
    "card".to_string()
}

fn default_lang() -> String {
    "zh".to_string()
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            visual_style: default_visual_style(),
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
            rev: 0,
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

    pub fn is_tray_only(&self) -> bool {
        self.mode == "tray"
    }

    pub fn apply_patch(&mut self, patch: UserConfigPatch) {
        if let Some(v) = patch.visual_style {
            self.visual_style = v;
        }
        if let Some(v) = patch.mode {
            self.mode = v;
        }
        if let Some(v) = patch.placement {
            self.placement = v;
        }
        if let Some(v) = patch.refresh_sec {
            self.refresh_sec = v;
        }
        if let Some(v) = patch.material {
            self.material = v;
        }
        if let Some(v) = patch.peer_sync_mode {
            self.peer_sync_mode = v;
        }
        if let Some(v) = patch.lang {
            self.lang = v;
        }
        if let Some(v) = patch.openai_name {
            self.openai_name = v;
        }
        if let Some(v) = patch.google_name {
            self.google_name = v;
        }
        if let Some(v) = patch.claude_name {
            self.claude_name = v;
        }
        if let Some(v) = patch.model_aliases {
            self.model_aliases = v;
        }
        self.sanitize();
    }

    pub fn sanitize(&mut self) {
        if !matches!(
            self.mode.as_str(),
            "detailed" | "compact" | "stacked" | "mini" | "icon" | "tray"
        ) {
            self.mode = "detailed".to_string();
        }
        if !matches!(
            self.placement.as_str(),
            "right" | "left_start" | "left_edge" | "auto"
        ) {
            self.placement = "right".to_string();
        }
        self.refresh_sec = self.refresh_sec.clamp(1, 30);
        if self.visual_style != "text" {
            self.visual_style = default_visual_style();
        }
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
        match self.mode.as_str() {
            "detailed" => 488.0,
            "compact" => 324.0,
            "stacked" => 184.0,
            "mini" => 96.0,
            "icon" => 48.0,
            "tray" => 0.0,
            _ => 488.0,
        }
    }

    pub fn preferred_flyout_width(&self) -> f64 {
        match self.mode.as_str() {
            "detailed" => 488.0,
            "compact" => 388.0,
            _ => 420.0,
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
            cfg.rev = 0;
            cfg.sanitize();
            return cfg;
        }
    }
    UserConfig::default()
}

fn atomic_replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}

pub fn save_config_to_path(cfg: &UserConfig, p: &Path) -> io::Result<()> {
    let mut disk_cfg = cfg.clone();
    disk_cfg.rev = 0;
    let json = serde_json::to_string_pretty(&disk_cfg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = SAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = p
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let tmp = p.with_file_name(format!("{file_name}.{pid}.{seq}.tmp"));

    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = atomic_replace_file(&tmp, p) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn save_config(cfg: &UserConfig) -> io::Result<()> {
    let p = config_path();
    save_config_to_path(cfg, &p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_config_and_visual_style_patch() {
        let mut old = serde_json::to_value(UserConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("visualStyle");
        let mut cfg: UserConfig = serde_json::from_value(old).unwrap();
        assert_eq!(cfg.visual_style, "card");
        for (raw, expected) in [("text", "text"), ("unknown", "card")] {
            cfg.apply_patch(
                serde_json::from_value(serde_json::json!({"visualStyle": raw})).unwrap(),
            );
            assert_eq!(serde_json::to_value(&cfg).unwrap()["visualStyle"], expected);
        }
    }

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

    #[test]
    fn sanitize_preserves_all_six_modes_and_falls_back_unknown() {
        let cases = [
            ("detailed", 488.0, 488.0, false),
            ("compact", 324.0, 388.0, false),
            ("stacked", 184.0, 420.0, false),
            ("mini", 96.0, 420.0, false),
            ("icon", 48.0, 420.0, false),
            ("tray", 0.0, 420.0, true),
        ];
        for (mode, bar_w, fly_w, tray_only) in cases {
            let mut cfg = UserConfig {
                mode: mode.to_string(),
                ..UserConfig::default()
            };
            cfg.sanitize();
            assert_eq!(cfg.mode, mode);
            assert_eq!(cfg.preferred_bar_width(), bar_w);
            assert_eq!(cfg.preferred_flyout_width(), fly_w);
            assert_eq!(cfg.is_tray_only(), tray_only);
        }

        let mut invalid = UserConfig {
            mode: "bogus".to_string(),
            ..UserConfig::default()
        };
        invalid.sanitize();
        assert_eq!(invalid.mode, "detailed");
        assert!(!invalid.is_tray_only());
    }

    #[test]
    fn apply_patch_updates_only_supplied_fields_without_clobbering_concurrent_changes() {
        let mut cfg = UserConfig {
            mode: "tray".to_string(),
            lang: "zh".to_string(),
            placement: "left_edge".to_string(),
            ..UserConfig::default()
        };
        cfg.apply_patch(UserConfigPatch {
            lang: Some("en".to_string()),
            ..UserConfigPatch::default()
        });
        assert_eq!(cfg.mode, "tray");
        assert_eq!(cfg.placement, "left_edge");
        assert_eq!(cfg.lang, "en");
    }

    #[test]
    fn save_config_to_path_atomically_replaces_and_preserves_existing_on_error() {
        let dir = std::env::temp_dir().join(format!("quota-bar-cfg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");

        let mut c1 = UserConfig::default();
        c1.mode = "compact".to_string();
        c1.rev = 7;
        save_config_to_path(&c1, &cfg_file).unwrap();
        let raw1 = fs::read_to_string(&cfg_file).unwrap();
        let parsed1: UserConfig = serde_json::from_str(&raw1).unwrap();
        assert_eq!(parsed1.mode, "compact");
        assert_eq!(parsed1.rev, 0);

        let mut c2 = c1.clone();
        c2.mode = "tray".to_string();
        save_config_to_path(&c2, &cfg_file).unwrap();
        let parsed2: UserConfig =
            serde_json::from_str(&fs::read_to_string(&cfg_file).unwrap()).unwrap();
        assert_eq!(parsed2.mode, "tray");

        // Destination as an existing directory must fail atomic replace without corrupting anything
        let bad_dst = dir.join("occupied-dir");
        fs::create_dir_all(&bad_dst).unwrap();
        assert!(save_config_to_path(&c2, &bad_dst).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
