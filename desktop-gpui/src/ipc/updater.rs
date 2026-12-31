use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Stable,
    Beta,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallKind {
    Installed,
    Portable,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Verifying,
    ReadyToApply,
    Applying,
    ManualUpgradeRequired,
    Error,
}
impl State {
    pub fn active(self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Downloading | Self::Verifying | Self::Applying
        )
    }
}

#[derive(Debug, Deserialize)]
pub struct Config {
    pub auto_check: bool,
    pub channel: Channel,
    pub check_interval_hours: u32,
    pub repo: String,
    pub mirror_base_url: Option<String>,
    pub skipped_version: Option<String>,
}
#[derive(Debug, Deserialize)]
pub struct Available {
    pub version: String,
    pub channel: Channel,
    pub published_at: String,
    pub notes: String,
    pub asset_filename: String,
    pub asset_size: u64,
    pub signature_verified: bool,
}
#[derive(Debug, Deserialize)]
pub struct Progress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    RolledBack,
    Failed,
    RollbackFailed,
}
#[derive(Debug, Deserialize)]
pub struct ApplyResult {
    pub status: Outcome,
    pub version: String,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateStatusSnapshot {
    pub current_version: String,
    pub target: String,
    pub install_kind: InstallKind,
    pub pubkey_configured: bool,
    pub config: Config,
    pub state: State,
    pub available: Option<Available>,
    pub progress: Option<Progress>,
    pub staged_version: Option<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub last_apply_result: Option<ApplyResult>,
}
impl UpdateStatusSnapshot {
    pub fn cadence(&self) -> Option<Duration> {
        if self.state.active() {
            Some(Duration::from_millis(500))
        } else if self.config.auto_check {
            Some(Duration::from_secs(60))
        } else {
            None
        }
    }
    pub fn badge(&self) -> Option<(&'static str, &str)> {
        let (label, version) = match self.state {
            State::Available => ("有新版本", self.available.as_ref()?.version.as_str()),
            State::ReadyToApply => ("待重启更新", self.staged_version.as_deref()?),
            _ => return None,
        };
        (!version.is_empty() && self.config.skipped_version.as_deref() != Some(version))
            .then_some((label, version))
    }
}

// The live connection drives discovery. Idle snapshots without auto-check
// remove the deadline entirely, even if /live runs every second.
#[derive(Default)]
pub(super) struct Poll {
    online: bool,
    cadence: Option<Duration>,
    pub due: Option<Instant>,
}
impl Poll {
    pub fn connection(&mut self, online: bool) {
        if online != self.online {
            self.online = online;
            self.cadence = None;
            self.due = online.then(Instant::now);
        }
    }

    pub fn exchange(&mut self, request: Request, requested: bool) -> super::Update {
        let result = request.run();
        self.schedule(&result, requested);
        super::Update::Updater { requested, result }
    }

    fn schedule(&mut self, result: &Reply, requested: bool) {
        let delay = match result {
            Ok(s) => {
                self.cadence = s.cadence();
                self.cadence
            }
            // Reconcile a rejected command once. Never replay a mutation.
            Err(_) if requested => Some(Duration::from_secs(2)),
            // A missed progress reply must not strand a transfer mid-download.
            Err(_) => self.cadence.map(|d| d.max(Duration::from_secs(2))),
        };
        self.due = delay.map(|d| Instant::now() + d);
    }
}

// Each control patches just one key. None explicitly clears a nullable setting.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Patch {
    AutoCheck(bool),
    Channel(Channel),
    CheckIntervalHours(u32),
    MirrorBaseUrl(Option<String>),
    SkippedVersion(Option<String>),
}
pub enum Request {
    Status,
    Config(Patch),
    Check(Option<Channel>),
    Download,
    Cancel,
    Apply { relaunch_visible: bool },
}
pub type Reply = Result<Box<UpdateStatusSnapshot>, String>;
impl Request {
    fn message(&self) -> String {
        let (op, body) = match self {
            Self::Status => return super::request("/api/node/update/status"),
            Self::Config(p) => ("config", json!(p)),
            Self::Check(Some(c)) => ("check", json!({"channel":c})),
            Self::Check(None) => ("check", json!({})),
            Self::Download => ("download", json!({})),
            Self::Cancel => ("cancel", json!({})),
            Self::Apply { relaunch_visible } => {
                ("apply", json!({"relaunch_visible":relaunch_visible}))
            }
        };
        json!({"method":"POST","path":format!("/api/node/update/{op}"),"body":body}).to_string()
            + "\n"
    }
    pub fn run(&self) -> Reply {
        super::send(super::PIPE, &self.message()).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    fn snapshot(state: &str) -> UpdateStatusSnapshot {
        let mut data = json!({
        "current_version":"0.9.0","target":"windows-x86_64","install_kind":"portable","pubkey_configured":true,
        "config":{"auto_check":false,"channel":"stable","check_interval_hours":12,"repo":"org/repo","mirror_base_url":null,"skipped_version":null},
        "state":state,"available":null,"progress":null,"staged_version":null,"last_checked_at":null,"last_error":null,"last_apply_result":null
        });
        if matches!(
            state,
            "available" | "downloading" | "manual_upgrade_required" | "ready_to_apply"
        ) {
            data["available"] = json!({"version":"1.0.0","channel":"stable","published_at":"2026-01-01T00:00:00Z","notes":"<script>","asset_filename":"bundle.tar.zst","asset_size":100,"signature_verified":true});
        }
        match state {
            "ready_to_apply" => data["staged_version"] = json!("1.0.0"),
            "downloading" => {
                data["progress"] = json!({"downloaded_bytes":20,"total_bytes":100,"speed_bps":5})
            }
            "error" => data["last_error"] = json!("invalid_release_signature"),
            _ => {}
        }
        let line = json!({"ok":true,"data":data}).to_string() + "\n";
        super::super::parse(line.as_bytes()).unwrap()
    }
    #[test]
    fn connection_and_recovery() {
        let mut poll = Poll::default();
        poll.connection(true);
        assert!(poll.due.is_some());
        poll.schedule(&Ok(Box::new(snapshot("idle"))), false);
        for _ in 0..120 {
            poll.connection(true);
            assert!(poll.due.is_none());
        }
        poll.schedule(&Err("update_busy".into()), true);
        assert!(poll.due.is_some());
        poll.schedule(&Err("offline".into()), false);
        assert!(poll.due.is_none());
        poll.schedule(&Ok(Box::new(snapshot("downloading"))), true);
        poll.schedule(&Err("busy".into()), false);
        assert!(poll.due.is_some());
        poll.connection(false);
        assert!(poll.due.is_none());
        poll.connection(true);
        assert!(poll.due.is_some());
    }
    #[test]
    fn states_and_polling() {
        for state in [
            "idle",
            "up_to_date",
            "available",
            "manual_upgrade_required",
            "ready_to_apply",
            "error",
        ] {
            let mut s = snapshot(state);
            assert_eq!(s.cadence(), None);
            s.config.auto_check = true;
            assert_eq!(s.cadence(), Some(Duration::from_secs(60)));
        }
        for state in ["checking", "downloading", "verifying", "applying"] {
            let mut s = snapshot(state);
            for auto in [true, false] {
                s.config.auto_check = auto;
                assert_eq!(s.cadence(), Some(Duration::from_millis(500)));
            }
        }
        assert_eq!(
            snapshot("downloading").progress.unwrap().downloaded_bytes,
            20
        );
        assert_eq!(snapshot("available").available.unwrap().notes, "<script>");
        assert_eq!(
            snapshot("error").last_error.as_deref(),
            Some("invalid_release_signature")
        );
    }
    #[test]
    fn badge_only_for_unskipped_updates() {
        for state in [
            "idle",
            "up_to_date",
            "manual_upgrade_required",
            "checking",
            "downloading",
            "verifying",
            "applying",
            "error",
        ] {
            assert!(snapshot(state).badge().is_none());
        }
        for state in ["available", "ready_to_apply"] {
            let mut s = snapshot(state);
            assert_eq!(s.badge().unwrap().1, "1.0.0");
            s.config.skipped_version = Some("1.0.0".into());
            assert_eq!(s.badge(), None);
        }
    }
    #[test]
    fn pipe_contract() {
        let status: Value = serde_json::from_str(&Request::Status.message()).unwrap();
        assert_eq!(status["method"], "GET");
        assert_eq!(status["path"], "/api/node/update/status");
        assert!(status["body"].is_null());
        for (request, path, body) in [
            (
                Request::Config(Patch::MirrorBaseUrl(None)),
                "config",
                json!({"mirror_base_url":null}),
            ),
            (
                Request::Config(Patch::SkippedVersion(None)),
                "config",
                json!({"skipped_version":null}),
            ),
            (
                Request::Config(Patch::AutoCheck(false)),
                "config",
                json!({"auto_check":false}),
            ),
            (Request::Check(None), "check", json!({})),
            (
                Request::Check(Some(Channel::Beta)),
                "check",
                json!({"channel":"beta"}),
            ),
            (Request::Download, "download", json!({})),
            (Request::Cancel, "cancel", json!({})),
            (
                Request::Apply {
                    relaunch_visible: true,
                },
                "apply",
                json!({"relaunch_visible":true}),
            ),
            (
                Request::Apply {
                    relaunch_visible: false,
                },
                "apply",
                json!({"relaunch_visible":false}),
            ),
        ] {
            assert_eq!(
                serde_json::from_str::<Value>(&request.message()).unwrap(),
                json!({"method":"POST","path":format!("/api/node/update/{path}"),"body":body})
            );
        }
        let line = json!({"ok":false,"error":"update_locked"}).to_string() + "\n";
        assert_eq!(
            super::super::parse::<UpdateStatusSnapshot>(line.as_bytes())
                .unwrap_err()
                .to_string(),
            "update_locked"
        );
    }
}
