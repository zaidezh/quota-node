pub mod apply;
pub mod archive;
mod net;
pub mod verify;
use crate::config::{NodeConfig, UpdateChannel, UpdaterConfig};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;
use verify::*;

type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
const CURRENT: &str = env!("CARGO_PKG_VERSION");
fn target() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}
#[derive(Serialize)]
struct AvailableUpdateSummary {
    version: String,
    channel: UpdateChannel,
    published_at: String,
    notes: String,
    asset_filename: String,
    asset_size: u64,
    signature_verified: bool,
}
#[derive(Serialize)]
struct DownloadProgress {
    downloaded_bytes: u64,
    total_bytes: u64,
    speed_bps: u64,
}
#[derive(Serialize, Deserialize)]
struct ApplyResultRecord {
    status: String,
    version: String,
    error: Option<String>,
}
#[derive(Serialize)]
struct UpdateStatusSnapshot {
    current_version: &'static str,
    target: String,
    install_kind: &'static str,
    pubkey_configured: bool,
    config: UpdaterConfig,
    state: &'static str,
    available: Option<AvailableUpdateSummary>,
    progress: Option<DownloadProgress>,
    staged_version: Option<String>,
    last_checked_at: Option<String>,
    last_error: Option<String>,
    last_apply_result: Option<ApplyResultRecord>,
}
struct Candidate {
    raw: Vec<u8>,
    sig: Vec<u8>,
    manifest: ReleaseManifest,
    url: String,
}
struct Inner {
    status: UpdateStatusSnapshot,
    candidate: Option<Arc<Candidate>>,
    cache: Option<net::Cache>,
    cancel: Arc<Notify>,
}
impl Inner {
    fn busy(&self) -> bool {
        matches!(
            self.status.state,
            "checking" | "downloading" | "verifying" | "applying"
        )
    }
    fn reset(&mut self) {
        self.candidate = None;
        self.status.available = None;
        self.status.staged_version = None;
        self.status.progress = None;
        self.status.last_error = None;
        self.status.state = "idle";
    }
    fn fail(&mut self, e: Error) {
        self.status.last_error = Some(if let Some(err) = e.downcast_ref::<reqwest::Error>() {
            format!("update_network_error: {:?}", err.status())
        } else {
            e.to_string()
        });
        self.status.state = "error";
    }
}
pub struct Service {
    inner: Mutex<Inner>,
    root: PathBuf,
    endpoint: String,
    changed: Notify,
    pub shutdown: Notify,
}
impl Service {
    pub fn new(cfg: &NodeConfig) -> Arc<Self> {
        let root = cfg.data_path().join("updates");
        let installed = std::env::current_exe().ok().is_some_and(|p| {
            p.parent() == Some(crate::config::default_data_dir().join("bin").as_path())
        });
        let status = UpdateStatusSnapshot {
            current_version: CURRENT,
            target: target(),
            install_kind: if installed { "installed" } else { "portable" },
            pubkey_configured: key(OFFICIAL_RELEASE_PUBKEY_B64).is_ok(),
            config: cfg.updater.clone(),
            state: "idle",
            available: None,
            progress: None,
            staged_version: None,
            last_checked_at: None,
            last_error: None,
            last_apply_result: None,
        };
        Arc::new(Self {
            inner: Mutex::new(Inner {
                status,
                candidate: None,
                cache: None,
                cancel: Default::default(),
            }),
            root,
            endpoint: cfg.ipc_endpoint.clone(),
            changed: Notify::new(),
            shutdown: Notify::new(),
        })
    }
    fn snapshot(&self) -> Value {
        let last = fs::read(self.root.join("last-apply.json"))
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok());
        let mut g = self.inner.lock().unwrap();
        g.status.last_apply_result = last;
        json!(g.status)
    }
    pub async fn background(self: Arc<Self>) {
        loop {
            let cfg = self.inner.lock().unwrap().status.config.clone();
            if !cfg.auto_check {
                self.changed.notified().await;
                continue;
            }
            tokio::select! {
            _=self.changed.notified()=>continue,
            _=tokio::time::sleep(Duration::from_secs(u64::from(cfg.check_interval_hours)*3600))=>{
            let _=self.start("check",json!({}),true);
            }}
        }
    }
    fn start(self: &Arc<Self>, op: &str, body: Value, auto: bool) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if op == "cancel" && g.status.state == "downloading" {
            g.cancel.notify_one();
            return Ok(());
        }
        if g.busy() {
            return Err("update_busy".into());
        }
        let mut cfg = g.status.config.clone();
        let service = self.clone();
        match op {
            "check" => {
                if auto && (!cfg.auto_check || g.status.state == "ready_to_apply") {
                    return Ok(());
                }
                if let Some(channel) = body.get("channel") {
                    cfg.channel = serde_json::from_value(channel.clone())?;
                }
                g.reset();
                g.status.last_checked_at = Some(chrono::Utc::now().to_rfc3339());
                let public = match key(OFFICIAL_RELEASE_PUBKEY_B64) {
                    Ok(k) => k,
                    Err(e) => {
                        g.fail(e);
                        return Ok(());
                    }
                };
                g.status.state = "checking";
                tokio::spawn(async move {
                    let result = net::check(&service, &cfg, &public).await;
                    let mut g = service.inner.lock().unwrap();
                    if let Err(e) = result.and_then(|c| {
                        let m = &c.manifest;
                        g.status.state = eligibility(m, CURRENT, &cfg)?;
                        if g.status.state != "up_to_date" {
                            let a = &m.assets[&target()];
                            g.status.available = Some(AvailableUpdateSummary {
                                version: m.version.clone(),
                                channel: m.channel,
                                published_at: m.published_at.clone(),
                                notes: m.notes.clone(),
                                asset_filename: a.filename.clone(),
                                asset_size: a.size,
                                signature_verified: true,
                            });
                            g.candidate = Some(Arc::new(c));
                        }
                        Ok(())
                    }) {
                        g.fail(e)
                    }
                });
            }
            "download" | "apply" => {
                let c = g.candidate.clone().ok_or("no_update")?;
                if eligibility(&c.manifest, CURRENT, &cfg)? != "available" {
                    return Err("update_ineligible".into());
                }
                let dir = self.root.join("staging").join(&c.manifest.version);
                if op == "download" {
                    g.status.state = "downloading";
                    g.status.last_error = None;
                    g.status.progress = None;
                    g.status.staged_version = None;
                    let cancel = Arc::new(Notify::new());
                    g.cancel = cancel.clone();
                    tokio::spawn(async move {
                        let result = service.stage(&cfg, &c, dir, cancel).await;
                        let mut g = service.inner.lock().unwrap();
                        match result {
                            Ok(true) => {
                                g.status.state = "ready_to_apply";
                                g.status.staged_version = Some(c.manifest.version.clone())
                            }
                            Ok(false) => g.status.state = "available",
                            Err(e) => g.fail(e),
                        }
                    });
                } else {
                    if g.status.state != "ready_to_apply" || self.endpoint.is_empty() {
                        return Err("not_ready_or_ipc_disabled".into());
                    }
                    let visible = body
                        .get("relaunch_visible")
                        .map(|v| serde_json::from_value(v.clone()))
                        .transpose()?
                        .unwrap_or(false);
                    g.status.state = "applying";
                    tokio::spawn(async move {
                        let worker = service.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            apply::launch(&worker, dir, &c, visible)
                        })
                        .await;
                        if let Err(e) = result.map_err(Error::from).and_then(|r| r) {
                            service.inner.lock().unwrap().fail(e)
                        }
                    });
                }
            }
            "cancel" => {}
            _ => return Err("unknown_update_command".into()),
        }
        Ok(())
    }
    async fn stage(
        &self,
        cfg: &UpdaterConfig,
        c: &Arc<Candidate>,
        dir: PathBuf,
        cancel: Arc<Notify>,
    ) -> Result<bool> {
        fs::create_dir_all(&dir)?;
        let _lock = apply::lock(&self.root)?;
        let a = &c.manifest.assets[&target()];
        let part = dir.join(format!("{}.part", a.filename));
        let net = net::Network::new(cfg)?;
        tokio::select! {
        biased;
        _=cancel.notified()=>return Ok(false),
        result=net::transfer(&net,&c.url,&part,a.size,|progress|self.inner.lock().unwrap().status.progress=Some(progress))=>result?
        }
        self.inner.lock().unwrap().status.state = "verifying";
        let c = c.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let a = &c.manifest.assets[&target()];
            let path = dir.join(&a.filename);
            fs::rename(part, &path)?;
            let files = dir.join("files");
            if files.try_exists()? {
                fs::remove_dir_all(&files)?;
            }
            archive::extract(&path, &files, a)?;
            for (name, contents) in [(MANIFEST, &c.raw), (SIG, &c.sig)] {
                let tmp = dir.join(format!("{}.tmp", rand::random::<u64>()));
                fs::write(&tmp, contents)?;
                fs::rename(tmp, dir.join(name))?;
            }
            Ok(())
        })
        .await??;
        Ok(true)
    }
}
pub async fn dispatch(ctx: &crate::api::ApiCtx, op: &str, body: Value) -> Value {
    let s = &ctx.updater;
    let result = if op == "config" {
        let _guard = ctx.config_writer.lock().await;
        let mut state = ctx.state.write().await;
        (|| -> Result<()> {
            let mut g = s.inner.lock().unwrap();
            if g.busy() {
                return Err("update_busy".into());
            }
            let mut merged = json!(g.status.config);
            for (k, v) in body.as_object().ok_or("expected_config_object")? {
                merged[k] = v.clone();
            }
            let mut cfg: UpdaterConfig = serde_json::from_value(merged)?;
            cfg.normalize()?;
            let mut candidate = state.config.clone();
            candidate.updater = cfg.clone();
            crate::config::save_config(&ctx.config_path, &candidate)?;
            state.config.updater = cfg.clone();
            g.status.config = cfg;
            g.reset();
            g.cache = None;
            s.changed.notify_one();
            Ok(())
        })()
    } else if op == "status" {
        Ok(())
    } else {
        s.start(op, body, false)
    };
    match result {
        Ok(()) => s.snapshot(),
        Err(e) => json!({"ok":false,"error":e.to_string()}),
    }
}
#[cfg(test)]
mod tests;
