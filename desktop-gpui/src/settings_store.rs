use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppSettings {
    pub onboarding_completed: bool,
    pub appearance: Appearance,
    pub performance: Performance,
    pub taskbar_tray: TaskbarTray,
    pub startup_shortcuts: StartupShortcuts,
    pub quota_alerts: QuotaAlerts,
    pub storage_data: StorageData,
    pub ai_mcp: AiMcp,
    pub developer: Developer,
    pub backup_updates: BackupUpdates,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub language: String,
    pub theme: String,
    pub mica: bool,
    pub kpi_density: String,
    pub lane_order: Vec<crate::lanes::LaneId>,
    pub default_quota_view: String,
    pub default_hours: u16,
    pub wand_style: usize,
    pub show_breakdown_default: bool,
    pub pool_aliases: [String; 3],
}
impl Default for Appearance {
    fn default() -> Self {
        Self {
            language: "zh-CN".into(),
            theme: "dark".into(),
            mica: false,
            kpi_density: "normal".into(),
            lane_order: crate::lanes::sources(),
            default_quota_view: "buckets".into(),
            default_hours: 24u16,
            wand_style: 0usize,
            show_breakdown_default: false,
            pool_aliases: Default::default(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Performance {
    pub render_mode: String,
    pub reduce_motion: bool,
    pub custom_cursor: bool,
    pub fg_refresh_sec: u64,
    pub bg_refresh_sec: u64,
    pub idle_trim_minutes: u64,
    pub pause_on_hide_lock: bool,
    pub hardware_accel: bool,
    pub gpu_preference: String,
}
impl Default for Performance {
    fn default() -> Self {
        Self {
            render_mode: "fluid".into(),
            reduce_motion: false,
            custom_cursor: true,
            fg_refresh_sec: 1u64,
            bg_refresh_sec: 5u64,
            idle_trim_minutes: 10u64,
            pause_on_hide_lock: true,
            hardware_accel: true,
            gpu_preference: "auto".into(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskbarTray {
    pub engine: String,
    pub style: String,
    pub placement: String,
    pub compression_tier: String,
    pub tray_style: String,
    pub tray_hover_card: bool,
    pub close_to_tray: bool,
    pub floating_bar: bool,
    pub floating_click_through: bool,
    pub floating_topmost: bool,
}
impl Default for TaskbarTray {
    fn default() -> Self {
        Self {
            engine: "native_layered".into(),
            style: "card".into(),
            placement: "right".into(),
            compression_tier: "auto".into(),
            tray_style: "icon".into(),
            tray_hover_card: true,
            close_to_tray: true,
            floating_bar: false,
            floating_click_through: false,
            floating_topmost: true,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartupShortcuts {
    pub autostart: bool,
    pub start_hidden: bool,
    pub global_hotkey: String,
    pub remember_window_bounds: bool,
}
impl Default for StartupShortcuts {
    fn default() -> Self {
        Self {
            autostart: false,
            start_hidden: false,
            global_hotkey: "Ctrl+Alt+Q".into(),
            remember_window_bounds: true,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaAlerts {
    pub remaining_warn_pct: f64,
    pub remaining_crit_pct: f64,
    pub credits_warn_cr: f64,
    pub alert_before_credits: bool,
    pub alert_unlinked_burst: bool,
    pub alert_model_drift: bool,
    pub show_credits_equiv_pct: bool,
    pub binding_cap_projection: bool,
}
impl Default for QuotaAlerts {
    fn default() -> Self {
        Self {
            remaining_warn_pct: 20.0,
            remaining_crit_pct: 5.0,
            credits_warn_cr: 500.0,
            alert_before_credits: true,
            alert_unlinked_burst: true,
            alert_model_drift: true,
            show_credits_equiv_pct: true,
            binding_cap_projection: true,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageData {
    pub retention_days: u32,
    pub export_format: String,
    pub custom_data_dir: String,
}
impl Default for StorageData {
    fn default() -> Self {
        Self {
            retention_days: 90u32,
            export_format: "json".into(),
            custom_data_dir: "".into(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiMcp {
    pub local_mcp_enabled: bool,
}
impl Default for AiMcp {
    fn default() -> Self {
        Self {
            local_mcp_enabled: false,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Developer {
    pub dev_mode: bool,
    pub dev_hud: bool,
    pub stall_watchdog_ms: u64,
    pub crash_guard_enabled: bool,
}
impl Default for Developer {
    fn default() -> Self {
        Self {
            dev_mode: false,
            dev_hud: false,
            stall_watchdog_ms: 2000u64,
            crash_guard_enabled: true,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupUpdates {
    pub auto_check_updates: bool,
    pub update_channel: String,
}
impl Default for BackupUpdates {
    fn default() -> Self {
        Self {
            auto_check_updates: true,
            update_channel: "stable".into(),
        }
    }
}
pub fn directory() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("QuotaNode")
}
pub fn sparse_diff(current: &AppSettings, default: &AppSettings) -> Value {
    fn diff(a: Value, b: &Value) -> Value {
        match a {
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .filter_map(|(k, v)| {
                        let base = &b[&k];
                        (v != *base).then(|| (k, diff(v, base)))
                    })
                    .collect(),
            ),
            other => other,
        }
    }
    diff(json!(current), &json!(default))
}
pub fn apply_local_exclusions(target: &mut AppSettings, baseline: &AppSettings) {
    target.performance.hardware_accel = baseline.performance.hardware_accel;
    target
        .performance
        .gpu_preference
        .clone_from(&baseline.performance.gpu_preference);
    target.onboarding_completed = baseline.onboarding_completed;
    target.startup_shortcuts.start_hidden = baseline.startup_shortcuts.start_hidden;
    target.startup_shortcuts.autostart = baseline.startup_shortcuts.autostart;
    target.startup_shortcuts.remember_window_bounds =
        baseline.startup_shortcuts.remember_window_bounds;
    target
        .storage_data
        .custom_data_dir
        .clone_from(&baseline.storage_data.custom_data_dir);
    target.ai_mcp.local_mcp_enabled = baseline.ai_mcp.local_mcp_enabled;
}
fn suffix(path: &Path, end: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(end);
    name.into()
}
fn persist(path: &Path, data: &AppSettings) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = suffix(path, ".tmp");
    let bytes = serde_json::to_vec_pretty(&sparse_diff(data, &AppSettings::default()))?;
    // Never truncate a file reached through a stale temp link.
    if let Ok(meta) = fs::symlink_metadata(&tmp) {
        if !meta.is_file() {
            return Err(io::Error::other("设置临时路径不可用"));
        }
        fs::remove_file(&tmp)?;
    }
    let mut file = fs::File::create_new(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    // Windows rename uses replace-existing. Never unlink the last good file on a sharing violation.
    match fs::rename(&tmp, path) {
        #[cfg(windows)]
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_file() => {
            fs::remove_file(path)?;
            fs::rename(tmp, path)
        }
        result => result,
    }
}
#[derive(Default)]
struct State {
    data: AppSettings,
    revision: u64,
}
#[derive(Default)]
struct WriterStatus {
    saved: u64,
    failed: bool,
}
pub struct SettingsStore {
    state: Arc<Mutex<State>>,
    status: Arc<Mutex<WriterStatus>>,
    wake: Option<mpsc::SyncSender<()>>,
    worker: Option<thread::JoinHandle<()>>,
    pub quarantined_bad: bool,
}
impl Drop for SettingsStore {
    fn drop(&mut self) {
        self.wake.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl SettingsStore {
    pub fn load() -> Self {
        Self::load_from(directory().join("gpui-settings.json"))
    }
    pub fn load_from(path: PathBuf) -> Self {
        let mut data = AppSettings::default();
        let mut quarantined_bad = false;
        let mut unread = false;
        for attempt in 0..=3 {
            match fs::read(&path) {
                Ok(bytes) => {
                    match serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes)
                        .and_then(|fields| serde_json::from_value(Value::Object(fields)))
                    {
                        Ok(parsed) => data = parsed,
                        Err(_) => {
                            quarantined_bad = fs::rename(&path, suffix(&path, ".bad")).is_ok();
                            unread = !quarantined_bad;
                        }
                    }
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(_) if attempt < 3 => thread::sleep(Duration::from_millis(50)),
                Err(_) => unread = true,
            }
        }
        let state = Arc::new(Mutex::new(State { data, revision: 0 }));
        let status = Arc::new(Mutex::new(WriterStatus::default()));
        let (wake, rx) = mpsc::sync_channel(1);
        let worker = (!unread).then(|| {
            let state = state.clone();
            let status = status.clone();
            thread::spawn(move || {
                let mut last = 0;
                while rx.recv().is_ok() {
                    let (revision, data) = {
                        let s = state.lock().unwrap();
                        (s.revision, s.data.clone())
                    };
                    if last == revision {
                        continue;
                    }
                    last = revision;
                    let failed = persist(&path, &data).is_err();
                    let mut result = status.lock().unwrap();
                    result.failed = failed;
                    if !failed {
                        result.saved = revision;
                    }
                }
            })
        });
        Self {
            state,
            status,
            wake: (!unread).then_some(wake),
            worker,
            quarantined_bad,
        }
    }
    pub fn is_unread(&self) -> bool {
        self.wake.is_none()
    }
    pub fn status_label(&self) -> &'static str {
        let rev = self.state.lock().unwrap().revision;
        let status = self.status.lock().unwrap();
        if self.is_unread() {
            "只读 unread"
        } else if status.failed {
            "保存失败"
        } else if status.saved < rev {
            "保存中"
        } else if self.quarantined_bad {
            "已隔离损坏文件"
        } else {
            "正常"
        }
    }
    pub fn current(&self) -> AppSettings {
        self.state.lock().unwrap().data.clone()
    }
    pub fn update(&self, change: impl FnOnce(&mut AppSettings)) -> Result<AppSettings, String> {
        let tx = self.wake.as_ref().ok_or("只读模式，无法保存设置")?;
        let mut s = self.state.lock().unwrap();
        change(&mut s.data);
        s.revision += 1;
        // A full queue already guarantees a read of this revision or a later one.
        if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(()) {
            return Err("保存线程不可用".into());
        }
        Ok(s.data.clone())
    }
    pub fn export_portable_json(&self) -> Result<String, String> {
        let mut clean = self.current();
        let defaults = AppSettings::default();
        apply_local_exclusions(&mut clean, &defaults);
        let envelope = json!({
            "schema":"quota-node-gpui-settings",
            "format_version":1,
            "app_version":env!("CARGO_PKG_VERSION"),
            "exported_at":chrono::Utc::now().to_rfc3339(),
            "settings":sparse_diff(&clean,&defaults)
        });
        serde_json::to_string_pretty(&envelope).map_err(|e| e.to_string())
    }
    pub fn import_portable_json(&self, raw: &str) -> Result<AppSettings, String> {
        if raw.len() > 4 * 1024 * 1024 {
            return Err("文件超过 4 MiB".into());
        }
        let mut envelope: Value = serde_json::from_str(raw).map_err(|_| "JSON 已损坏")?;
        if envelope["schema"] != "quota-node-gpui-settings" {
            return Err("不是 Quota Node 设置文件".into());
        }
        if envelope["format_version"] != 1 {
            return Err("不支持此设置格式版本，请检查更新".into());
        }
        if !envelope["settings"].is_object() {
            return Err("设置内容已损坏".into());
        }
        let mut imported: AppSettings =
            serde_json::from_value(envelope["settings"].take()).map_err(|_| "设置字段格式错误")?;
        self.update(move |current| {
            apply_local_exclusions(&mut imported, current);
            *current = imported;
        })
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn cursor_preferences_round_trip() {
        let mut prefs: AppSettings =
            serde_json::from_str(r#"{"performance":{"render_mode":"balanced"}}"#).unwrap();
        assert!(prefs.performance.custom_cursor);
        prefs.performance.custom_cursor = false;
        let saved = serde_json::to_string(&prefs).unwrap();
        assert_eq!(serde_json::from_str::<AppSettings>(&saved).unwrap(), prefs);
        assert!(AppSettings::default().performance.custom_cursor);
        let p = path("custom-cursor");
        let store = SettingsStore::load_from(p.clone());
        store
            .update(|s| s.performance.custom_cursor = false)
            .unwrap();
        drop(store);
        assert!(
            !SettingsStore::load_from(p.clone())
                .current()
                .performance
                .custom_cursor
        );
        let _ = fs::remove_file(p);
    }

    #[test]
    fn lane_order_round_trip_and_legacy_settings() {
        let mut p: super::AppSettings =
            serde_json::from_str(r#"{"appearance":{"theme":"dark"}}"#).unwrap();
        assert_eq!(p.appearance.lane_order, crate::lanes::sources());
        p.appearance.lane_order.swap(0, 2);
        let raw = serde_json::to_string(&p).unwrap();
        let q: super::AppSettings = serde_json::from_str(&raw).unwrap();
        assert_eq!(q.appearance.lane_order, p.appearance.lane_order);
        assert_eq!(q.appearance.lane_order[0].0, "claude");
    }
    #[test]
    fn quota_default_preserves_explicit_choice() {
        assert_eq!(super::Appearance::default().default_quota_view, "buckets");
        let a: super::Appearance =
            serde_json::from_str(r#"{"default_quota_view":"overlay"}"#).unwrap();
        assert_eq!(a.default_quota_view, "overlay");
    }
    use super::*;
    fn path(id: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "quota-{}-{id}-{}.json",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ))
    }
    #[test]
    fn sparse_round_trip() {
        let p = path("diff");
        let store = SettingsStore::load_from(p.clone());
        for i in 1..=100 {
            store.update(|s| s.storage_data.retention_days = i).unwrap();
        }
        drop(store);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&p).unwrap()).unwrap(),
            json!({"storage_data":{"retention_days":100}})
        );
        assert_eq!(
            SettingsStore::load_from(p.clone())
                .current()
                .storage_data
                .retention_days,
            100
        );
        fs::remove_file(p).unwrap();
    }
    #[test]
    fn quarantine() {
        let p = path("bad");
        fs::write(&p, "{").unwrap();
        let store = SettingsStore::load_from(p.clone());
        assert!(store.quarantined_bad);
        assert_eq!(store.current(), AppSettings::default());
        let bad = suffix(&p, ".bad");
        assert_eq!(fs::read(&bad).unwrap(), b"{");
        fs::remove_file(bad).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn locked() {
        use std::os::windows::fs::OpenOptionsExt;
        let p = path("lock");
        fs::write(&p, "{}").unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&p)
            .unwrap();
        let store = SettingsStore::load_from(p.clone());
        drop(lock);
        assert!(store.is_unread());
        assert!(store.update(|s| s.appearance.mica = true).is_err());
        assert!(
            store
                .import_portable_json(&store.export_portable_json().unwrap())
                .is_err()
        );
        assert_eq!(fs::read(&p).unwrap(), b"{}");
        fs::remove_file(p).unwrap();
    }
    #[test]
    fn portable() {
        let p = path("portable");
        let store = SettingsStore::load_from(p.clone());
        let local = store
            .update(|s| {
                s.performance.hardware_accel = false;
                s.performance.gpu_preference = "dgpu".into();
                s.onboarding_completed = true;
                s.startup_shortcuts.autostart = true;
                s.startup_shortcuts.remember_window_bounds = false;
                s.storage_data.custom_data_dir = "local".into();
                s.ai_mcp.local_mcp_enabled = true;
            })
            .unwrap();
        let mut v: Value = serde_json::from_str(&store.export_portable_json().unwrap()).unwrap();
        assert_eq!(v["settings"], json!({}));
        v["settings"] = json!(AppSettings::default());
        assert_eq!(store.import_portable_json(&v.to_string()).unwrap(), local);
        store.update(|s| *s = AppSettings::default()).unwrap();
        v["settings"] = json!(local);
        assert_eq!(
            store.import_portable_json(&v.to_string()).unwrap(),
            AppSettings::default()
        );
        drop(store);
        fs::remove_file(p).unwrap();
    }
    #[test]
    fn portable_replaces_missing_fields_with_defaults() {
        let p = path("replace");
        let store = SettingsStore::load_from(p.clone());
        store
            .update(|s| {
                s.performance.render_mode = "eco".into();
                s.appearance.pool_aliases[1] = "本地名称".into();
                s.developer.dev_hud = true;
            })
            .unwrap();
        let mut envelope: Value =
            serde_json::from_str(&store.export_portable_json().unwrap()).unwrap();
        assert_eq!(
            envelope["settings"]["performance"],
            json!({"render_mode":"eco"})
        );
        assert_eq!(
            envelope["settings"]["appearance"]["pool_aliases"][1],
            "本地名称"
        );
        envelope["settings"] = json!({"appearance":{"mica":"wrong type"}});
        assert!(store.import_portable_json(&envelope.to_string()).is_err());
        assert!(store.current().developer.dev_hud);
        envelope["settings"] = json!({"appearance":{"mica":true}});
        let imported = store.import_portable_json(&envelope.to_string()).unwrap();
        assert!(imported.appearance.mica);
        assert!(!imported.developer.dev_hud);
        assert_eq!(imported.performance.render_mode, "fluid");
        drop(store);
        assert_eq!(SettingsStore::load_from(p.clone()).current(), imported);
        fs::remove_file(p).unwrap();
    }
    #[test]
    fn rejects_invalid() {
        let store = SettingsStore::load_from(path("reject"));
        for (s, reason) in [
            (" ".repeat(4194305), "4 MiB"),
            ("{".into(), "JSON"),
            ("{}".into(), "不是"),
            (
                r#"{"schema":"quota-node-gpui-settings","format_version":2}"#.into(),
                "版本",
            ),
        ] {
            assert!(store.import_portable_json(&s).unwrap_err().contains(reason));
        }
    }
}
