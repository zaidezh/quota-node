use super::*;
use ipc::updater::{
    ApplyResult, Channel, InstallKind, Outcome, Patch, Progress, Reply, Request, State,
    UpdateStatusSnapshot,
};

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Show,
    Read,
    SetChannel(Channel),
    Auto(bool),
    Hours(u32),
    SaveMirror,
    ClearMirror,
    Skip,
    ClearSkip,
    Check,
    Download,
    Cancel,
    Apply,
    Releases,
}
#[derive(Default)]
pub(crate) struct Panel {
    pub status: Option<Box<UpdateStatusSnapshot>>,
    pending: Option<Action>,
    error: Option<String>,
    read_error: Option<String>,
}

fn mirror(raw: &str) -> Result<Option<String>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let invalid = || "invalid_mirror".to_owned();
    let url = url::Url::parse(ipc::validate_external_url(raw).ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || raw.contains('@')
    {
        return Err(invalid());
    }
    Ok(Some(url.origin().ascii_serialization()))
}
fn message(raw: &str) -> String {
    let reason = match raw.split(':').next().unwrap_or(raw) {
        "release_public_key_not_configured" => {
            "当前构建尚未配置正式发布公钥，已按安全策略拒绝未签名更新"
        }
        "invalid_mirror" => "请输入 HTTPS 根地址，不含凭据、路径、查询参数或片段",
        "update_network_error" | "incomplete_download" | "invalid_download_response" => {
            "网络请求失败，请检查网络或镜像地址后重试"
        }
        "forbidden_redirect" | "forbidden_update_url" => "已阻止不安全的下载地址或重定向",
        "invalid_release_signature" | "staged_signature_changed" => "Ed25519 签名无效，已拒绝更新",
        "archive_digest_mismatch"
        | "binary_digest_mismatch"
        | "replacement_digest_mismatch"
        | "staged_manifest_changed"
        | "file_changed" => "文件完整性校验失败，可能已被篡改，请重新下载",
        "binary_locked" | "update_locked" | "update_busy" => "更新或文件正被占用，请稍后重试",
        "pending_backup" => "存在未处理的 .old 备份，请检查安装目录",
        "no_valid_release" | "missing_asset" | "unsupported_target" => {
            "未找到适用于当前平台的发行包"
        }
        "open_failed" => "无法打开 GitHub Releases",
        _ => "更新请求失败，请查看 logs/updater.log",
    };
    format!("{reason}  ·  {raw}")
}
fn outcome(r: &ApplyResult) -> (u32, String) {
    match r.status {
        Outcome::Succeeded => (COLORS[1], format!("已成功更新至 v{}", r.version)),
        Outcome::RolledBack => (
            ACCENT,
            format!("更新未能通过健康检查，已自动回滚至 v{}", r.version),
        ),
        Outcome::Failed | Outcome::RollbackFailed => {
            let hint = if matches!(r.status, Outcome::RollbackFailed) {
                "回滚失败，请检查安装目录和 .old 备份"
            } else {
                "更新失败，请检查文件占用及权限"
            };
            (
                ACCENT,
                format!(
                    "{hint} · 查看 logs/updater.log  {}",
                    r.error.as_deref().unwrap_or("")
                ),
            )
        }
    }
}
const MIB: f64 = 1048576.;
fn progress(p: &Progress) -> (f32, String) {
    let fraction = if p.total_bytes == 0 {
        0.
    } else {
        (p.downloaded_bytes as f64 / p.total_bytes as f64).min(1.)
    };
    let speed = p.speed_bps as f64;
    let speed = if speed >= MIB {
        format!("{:.1} MiB/s", speed / MIB)
    } else {
        format!("{:.1} KiB/s", speed / 1024.)
    };
    (
        fraction as f32,
        format!(
            "{:.1} / {:.1} MiB   ·   {:.1}%   ·   {speed}",
            p.downloaded_bytes as f64 / MIB,
            p.total_bytes as f64 / MIB,
            fraction * 100.
        ),
    )
}
fn channel(c: Channel) -> &'static str {
    match c {
        Channel::Stable => "稳定版",
        Channel::Beta => "测试版",
    }
}
fn chip(color: u32, text: impl Into<SharedString>) -> Div {
    div()
        .rounded(px(4.))
        .px(px(7.))
        .py(px(3.))
        .bg(rgb(CONTROL))
        .text_color(rgb(color))
        .whitespace_normal()
        .child(text.into())
}
fn local_time(value: Option<&str>) -> String {
    value
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map_or_else(
            || "尚未检查".into(),
            |t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string(),
        )
}

impl QuotaGpuiApp {
    pub(crate) fn receive_update(&mut self, requested: bool, result: Reply) {
        let panel = &mut self.updater;
        let action = if requested {
            panel.pending.take()
        } else {
            None
        };
        match result {
            Ok(status) => {
                panel.read_error = None;
                if matches!(action, Some(Action::SaveMirror | Action::ClearMirror)) {
                    self.inputs.reset(Field::Mirror);
                }
                if requested {
                    panel.error = None;
                }
                panel.status = Some(status);
            }
            Err(e) if !requested || matches!(action, Some(Action::Read)) => {
                panel.read_error = Some(message(&e));
            }
            Err(e) => panel.error = Some(message(&e)),
        }
    }
    pub(crate) fn update_action(&mut self, a: Action) {
        use self::Action::*;
        if self.updater.pending.is_some() {
            return;
        }
        let s = self.updater.status.as_deref();
        let request = match a {
            Show => return,
            Read => Request::Status,
            SetChannel(c) => Request::Config(Patch::Channel(c)),
            Auto(on) => Request::Config(Patch::AutoCheck(on)),
            Hours(h) => Request::Config(Patch::CheckIntervalHours(h)),
            ClearMirror => Request::Config(Patch::MirrorBaseUrl(None)),
            SaveMirror => {
                let default = s
                    .and_then(|s| s.config.mirror_base_url.as_deref())
                    .unwrap_or("");
                match mirror(self.inputs.value(Field::Mirror, default)) {
                    Ok(value) => Request::Config(Patch::MirrorBaseUrl(value)),
                    Err(e) => {
                        self.updater.error = Some(message(&e));
                        return;
                    }
                }
            }
            Skip => {
                let Some(candidate) = s.and_then(|s| s.available.as_ref()) else {
                    return;
                };
                Request::Config(Patch::SkippedVersion(Some(candidate.version.clone())))
            }
            ClearSkip => Request::Config(Patch::SkippedVersion(None)),
            Check => Request::Check(None),
            Download => Request::Download,
            Cancel => Request::Cancel,
            Apply => Request::Apply {
                relaunch_visible: self.visible,
            },
            Releases => {
                if let Some(s) = s
                    && !ipc::open_external_url(&format!(
                        "https://github.com/{}/releases",
                        s.config.repo
                    ))
                {
                    self.updater.error = Some(message("open_failed"));
                }
                return;
            }
        };
        if self.control.send(Command::Updater(request)).is_ok() {
            self.updater.pending = Some(a);
            self.updater.error = None;
        } else {
            self.updater.error = Some("节点连接已断开".into())
        }
    }

    pub(super) fn update_controls(&self, cx: &Context<Self>) -> Div {
        use self::Action::*;
        let b = |id, label: &'static str, selected, a| {
            self.button(9810 + id, label, selected, Choice::Updater(a), cx)
                .h(px(25.))
                .px(px(9.))
                .rounded(px(5.))
        };
        let mut panel = col().flex_none().gap(px(8.));
        if let Some(e) = &self.updater.read_error {
            panel = panel.child(chip(ACCENT, e.clone()));
        }
        if let Some(e) = &self.updater.error {
            panel = panel.child(chip(ACCENT, e.clone()));
        }
        let Some(s) = self.updater.status.as_deref() else {
            return panel.child(row().child("尚未获取版本信息").child(b(
                0,
                "读取状态",
                false,
                Read,
            )));
        };
        let cfg = &s.config;
        if self.updater.read_error.is_some() {
            panel = panel.child(row().child(b(0, "重新读取状态", false, Read)));
        }
        let green = COLORS[1];
        let mut meta = row()
            .flex_wrap()
            .gap(px(6.))
            .child(format!("v{}", s.current_version))
            .child(chip(
                MUTED,
                match s.install_kind {
                    InstallKind::Installed => "安装版",
                    InstallKind::Portable => "便携版",
                },
            ))
            .child(if s.pubkey_configured {
                chip(green, "Ed25519 公钥已锁定")
            } else {
                chip(ACCENT, "公钥未配置")
            });
        if s.available.as_ref().is_some_and(|a| a.signature_verified) {
            meta = meta.child(chip(green, "Ed25519 已验签"))
        }
        panel = panel
            .child(meta)
            .child(div().text_color(rgb(MUTED)).child(format!(
                "{}   ·   上次检查  {}",
                s.target,
                local_time(s.last_checked_at.as_deref())
            )));
        if let Some(r) = &s.last_apply_result {
            let (color, text) = outcome(r);
            panel = panel.child(chip(color, text));
        }
        if let Some(e) = &s.last_error {
            panel = panel.child(chip(ACCENT, message(e)))
        }
        let mut actions = row().flex_wrap().gap(px(6.));
        match s.state {
            State::Idle | State::UpToDate | State::Error => {
                actions = actions.child(b(1, "检查更新", true, Check));
                if s.state == State::UpToDate {
                    actions = actions.child("当前通道暂无可用更新")
                }
                if let Some(v) = &cfg.skipped_version {
                    actions = actions.child(format!("已跳过 v{v}")).child(b(
                        2,
                        "清除跳过版本",
                        false,
                        ClearSkip,
                    ));
                }
            }
            State::Checking => actions = actions.child("正在检查并验证 Ed25519 签名…"),
            State::Available => {
                if let Some(a) = &s.available {
                    panel = panel.child(
                        row()
                            .flex_wrap()
                            .child(chip(
                                green,
                                format!(
                                    "v{}   ·   {}   ·   {:.1} MiB",
                                    a.version,
                                    channel(a.channel),
                                    a.asset_size as f64 / MIB
                                ),
                            ))
                            .child(div().text_color(rgb(MUTED)).truncate().child(format!(
                                "{}   {}",
                                local_time(Some(&a.published_at)),
                                a.asset_filename
                            ))),
                    );
                    if !a.notes.is_empty() {
                        panel = panel.child(
                            div()
                                .id("release-notes")
                                .flex_none()
                                .max_h(px(112.))
                                .overflow_y_scroll()
                                .bg(rgb(TROUGH))
                                .rounded(px(5.))
                                .p(px(9.))
                                .whitespace_normal()
                                .child(a.notes.clone()),
                        );
                    }
                    actions = actions.child(b(3, "下载更新", true, Download)).child(b(
                        4,
                        "跳过此版本",
                        false,
                        Skip,
                    ));
                }
            }
            State::Downloading => {
                if let Some(p) = &s.progress {
                    let (fraction, text) = progress(p);
                    panel = panel.child(
                        div().h(px(4.)).rounded_full().bg(rgb(TROUGH)).child(
                            div()
                                .h_full()
                                .rounded_full()
                                .w(relative(fraction))
                                .bg(rgb(green)),
                        ),
                    );
                    actions = actions.child(div().font_family(MONO).child(text));
                } else {
                    actions = actions.child("正在下载…")
                }
                actions = actions.child(b(5, "取消下载", false, Cancel));
            }
            State::Verifying => actions = actions.child("正在校验 SHA-256 与 Ed25519 签名…"),
            State::ReadyToApply => {
                if let Some(v) = &s.staged_version {
                    actions = actions
                        .child(chip(green, format!("v{v} 已下载并通过全部校验")))
                        .child(b(6, "立即更新并重启", true, Apply));
                }
            }
            State::Applying => actions = actions.child("正在安全替换并重启，请稍候…"),
            State::ManualUpgradeRequired => {
                actions = actions
                    .child(chip(ACCENT, "此版本要求先手动安装过渡版本，已禁止自动覆盖"))
                    .child(b(7, "GitHub Releases", false, Releases))
            }
        }
        if self.updater.pending.is_some() {
            actions = actions.child(div().text_color(rgb(MUTED)).child("正在请求节点…"));
        }
        panel = panel.child(actions);
        if s.state.active() {
            return panel;
        }
        let mut options = row()
            .flex_wrap()
            .child("更新通道")
            .child(
                row()
                    .gap(px(2.))
                    .bg(rgb(TROUGH))
                    .rounded(px(6.))
                    .p(px(2.))
                    .child(b(
                        8,
                        "稳定版",
                        cfg.channel == Channel::Stable,
                        SetChannel(Channel::Stable),
                    ))
                    .child(b(
                        9,
                        "测试版",
                        cfg.channel == Channel::Beta,
                        SetChannel(Channel::Beta),
                    )),
            )
            .child("后台静默检查更新")
            .child(b(
                10,
                if cfg.auto_check { "开" } else { "关" },
                cfg.auto_check,
                Auto(!cfg.auto_check),
            ));
        if cfg.auto_check {
            let mut presets = row().gap(px(3.)).child("检查间隔");
            for (i, (h, label)) in [(6, "6h"), (12, "12h"), (24, "24h"), (72, "72h")]
                .into_iter()
                .enumerate()
            {
                presets = presets.child(b(11 + i, label, cfg.check_interval_hours == h, Hours(h)));
            }
            options = options.child(presets);
        }
        panel
            .child(div().h(px(1.)).bg(rgb(LINE)))
            .child(options)
            .child(
                div()
                    .text_color(rgb(MUTED))
                    .whitespace_normal()
                    .child(format!(
                        "默认关闭（零后台外联），开启后每 {} 小时仅检查版本，不自动下载或重启",
                        cfg.check_interval_hours
                    )),
            )
            .child(
                row().flex_wrap().child("自定义镜像源（可选）").child(
                    div()
                        .text_color(rgb(MUTED))
                        .child("仍强制校验 Ed25519 官方签名与 SHA-256"),
                ),
            )
            .child(
                row()
                    .child(
                        self.input(
                            Field::Mirror,
                            cfg.mirror_base_url.as_deref().unwrap_or(""),
                            "https://  根地址 · 留空使用官方源",
                            cx,
                        )
                        .flex_1(),
                    )
                    .child(b(15, "保存", true, SaveMirror))
                    .child(b(16, "清除", false, ClearMirror)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Progress, UpdateStatusSnapshot, json, message, mirror, outcome, progress};
    #[test]
    fn result_banners() {
        for (status, expected) in [
            ("succeeded", "已成功更新至 v1.0.0"),
            ("rolled_back", "已自动回滚至 v1.0.0"),
            ("failed", "logs/updater.log"),
            ("rollback_failed", ".old"),
        ] {
            let s:UpdateStatusSnapshot=serde_json::from_value(json!({
 "current_version":"1.0.0","target":"windows-x86_64","install_kind":"installed","pubkey_configured":true,
 "config":{"auto_check":false,"channel":"stable","check_interval_hours":24,"repo":"org/repo"},
 "state":"idle","last_apply_result":{"status":status,"version":"1.0.0","error":null}
 })).unwrap();
            let text = outcome(&s.last_apply_result.unwrap()).1;
            assert!(text.contains(expected));
            if status.ends_with("failed") {
                assert!(!text.contains("1.0.0"))
            }
        }
    }
    #[test]
    fn feedback() {
        for (code, hint) in [
            ("release_public_key_not_configured", "公钥"),
            ("update_network_error: None", "网络"),
            ("invalid_release_signature", "签名"),
            ("archive_digest_mismatch", "篡改"),
            ("binary_locked", "占用"),
        ] {
            let text = message(code);
            assert!(text.contains(code) && text.contains(hint));
        }
        let mut p = Progress {
            downloaded_bytes: 1048576,
            total_bytes: 2097152,
            speed_bps: 5120,
        };
        assert_eq!(
            progress(&p),
            (0.5, "1.0 / 2.0 MiB   ·   50.0%   ·   5.0 KiB/s".into())
        );
        p.total_bytes = 0;
        p.speed_bps = 2097152;
        assert_eq!(progress(&p).0, 0.);
        assert!(progress(&p).1.contains("2.0 MiB/s"));
    }
    #[test]
    fn mirror_is_an_https_origin() {
        assert_eq!(mirror(" ").unwrap(), None);
        assert_eq!(
            mirror("https://example.org:8443/").unwrap().as_deref(),
            Some("https://example.org:8443")
        );
        for s in [
            "http://example.org",
            "https://example.org/path",
            "https://a@example.org",
            "https://example.org?q",
            "https://example.org#f",
            "https:///",
        ] {
            assert!(mirror(s).is_err());
        }
    }
}
