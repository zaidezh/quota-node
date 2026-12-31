use super::*;
use ipc::ResetNoticeView;

fn active_manual<'a>(
    r: &'a ipc::ResetRadarLive,
    history: &'a [ResetNoticeView],
    now: i64,
) -> impl Iterator<Item = &'a ResetNoticeView> {
    let mut seen = std::collections::HashSet::new();
    r.active_windows
        .iter()
        .chain(&r.active_notices)
        .chain(
            history
                .iter()
                .filter(move |n| n.window_end.or(n.window_start).is_none_or(|t| t >= now)),
        )
        .filter(move |n| n.is_manual() && seen.insert(n.key.as_str()))
}

fn pool_tag(n: &ResetNoticeView) -> &'static str {
    match n.pool.as_str() {
        "codex" => "龙娘",
        "gemini" => "哈基米",
        "claude" => "大小姐",
        "both" => "双池",
        "all" => "全池",
        _ => "通用",
    }
}

fn landed_pools(n: &ResetNoticeView) -> String {
    ["龙娘", "哈基米", "大小姐"]
        .into_iter()
        .enumerate()
        .filter_map(|(i, name)| n.is_verified_for_pool(i).then_some(name))
        .collect::<Vec<_>>()
        .join("、")
}

fn format_synergy_hint(n: &ResetNoticeView, live: &Live) -> String {
    if n.is_manual() || n.pool == "all" {
        let landed = landed_pools(n);
        return if landed.is_empty() || n.fully_verified() {
            String::new()
        } else {
            format!("{landed} ✅已到账")
        };
    }
    if n.fully_verified() {
        return "官方锚点已实测到账".into();
    }
    if n.kind != "forecast" || n.acknowledged {
        return String::new();
    }
    let remaining = |p: &ipc::Pool| {
        if p.credits_mode == Some(true) {
            p.credits.map(|v| format!("{v:.0} cr"))
        } else {
            p.rem_pct.map(|v| format!("{v:.1}%"))
        }
    };
    if n.pool == "both" {
        for (idx, landed, other, pool) in [
            (0, "龙娘", "哈基米", &live.gemini),
            (1, "哈基米", "龙娘", &live.codex),
        ] {
            if n.is_verified_for_pool(idx) {
                let quota = remaining(pool).unwrap_or_else(|| "配额".into());
                return format!("{landed} ✅已到账，{other} 可用掉剩余 {quota}");
            }
        }
    }
    let value = match n.pool.as_str() {
        "codex" => remaining(&live.codex),
        "gemini" => remaining(&live.gemini),
        "both" => remaining(&live.codex)
            .zip(remaining(&live.gemini))
            .map(|(a, b)| format!("龙娘 {a} / 哈基米 {b}")),
        _ => None,
    };
    value.map_or_else(String::new, |v| format!("当前剩 {v}，可放开并发用掉"))
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Ack,
    Refresh,
    Open,
    Settings,
    Mode(&'static str),
    Source(usize),
    Interval(u64),
    Edit,
    Save,
    Read,
}

impl QuotaGpuiApp {
    fn delete_notice(&self, n: &ResetNoticeView, cx: &Context<Self>) -> Stateful<Div> {
        let key = n.key.clone();
        div()
            .id(SharedString::from(format!("delete-notice-{key}")))
            .flex_none()
            .cursor_pointer()
            .rounded(px(4.))
            .px(px(6.))
            .py(px(3.))
            .bg(rgb(CANVAS))
            .text_color(rgb(MUTED))
            .text_size(px(11.5))
            .hover(|s| s.bg(rgb(HOVER)).text_color(rgb(TEXT)))
            .child("删除")
            .on_click(cx.listener(move |app, _, _, cx| {
                let _ = app.control.send(Command::RadarClear(vec![key.clone()]));
                app.feedback = "正在删除手动预告…".into();
                cx.notify();
            }))
    }

    fn manual_notices(&self, cx: &Context<Self>) -> Vec<Div> {
        let r = &self.live.reset_radar;
        let now = self
            .live
            .t
            .map_or_else(|| chrono::Local::now().timestamp(), |t| t as i64);
        let history = self
            .radar
            .as_ref()
            .map_or(&[][..], |full| full.notices.as_slice());
        active_manual(r, history, now)
            .map(|n| {
                let landed = landed_pools(n);
                let status = if n.fully_verified() {
                    "✅已到账".into()
                } else if !landed.is_empty() {
                    format!("✅{landed}已到账")
                } else if n.acknowledged {
                    "已读".into()
                } else {
                    "未读".into()
                };
                row()
                    .gap(px(6.))
                    .text_size(px(11.5))
                    .child(pool_tag(n))
                    .child(
                        div()
                            .flex_none()
                            .text_color(rgb(ACCENT))
                            .child(n.window_details()),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(n.title.clone()))
                    .child(
                        div()
                            .flex_none()
                            .text_color(rgb(if landed.is_empty() { MUTED } else { COLORS[1] }))
                            .child(status),
                    )
                    .child(self.delete_notice(n, cx))
            })
            .collect()
    }

    pub(crate) fn radar_banner(&self, n: &ResetNoticeView, cx: &Context<Self>) -> Div {
        let kind = if n.fully_verified() {
            "✅ 已实测到账"
        } else {
            match n.kind.as_str() {
                "forecast" => "⚡ 即将重置预告",
                "reset_confirmed" => "↻ 重置已触发",
                "banked_credit" => "🎁 重置卡/补偿",
                _ => "ℹ 重置动态",
            }
        };
        let details = n.window_details();
        let (bg, ink) = if n.fully_verified() {
            (0x172a26, COLORS[1])
        } else {
            (0x30271b, ACCENT)
        };
        row()
            .gap(px(6.))
            .text_size(px(12.))
            .h(px(38.))
            .px(px(10.))
            .rounded(px(7.))
            .bg(rgb(bg))
            .child(div().flex_none().text_color(rgb(ink)).child(kind))
            .child(
                div()
                    .flex_none()
                    .rounded(px(4.))
                    .px(px(5.))
                    .bg(rgb(LINE))
                    .child(pool_tag(n)),
            )
            .when(!details.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .rounded(px(6.))
                        .px(px(6.))
                        .bg(rgb(CONTROL))
                        .text_color(rgb(ink))
                        .child(details),
                )
            })
            .child(div().flex_1().min_w_0().truncate().child(n.title.clone()))
            .child(
                div()
                    .text_color(rgb(MUTED))
                    .min_w_0()
                    .truncate()
                    .child(format_synergy_hint(n, &self.live)),
            )
            .when(ipc::validate_external_url(&n.url).is_some(), |d| {
                d.child(self.button(930, "打开原文 ↗", false, Choice::Radar(Action::Open), cx))
            })
            .when(n.is_manual(), |d| d.child(self.delete_notice(n, cx)))
            .child(self.button(931, "标记已读", true, Choice::Radar(Action::Ack), cx))
    }
    pub(crate) fn show_radar_settings(&mut self) {
        self.page = Page::Settings;
        self.setting = 4;
        self.query.clear();
        self.composition.clear();
        self.searching = false;
        self.radar_edit = None;
        self.settings_scroll.set_offset(Default::default());
        let _ = self.control.send(Command::RadarRead);
    }
    pub(crate) fn radar_action(&mut self, a: Action, window: &mut Window, cx: &mut Context<Self>) {
        use self::Action::*;
        let cmd = match a {
            Settings => {
                self.show_radar_settings();
                return;
            }
            Read => Command::RadarRead,
            Open => {
                if let Some(n) = self.live.reset_radar.active_notices.first()
                    && !ipc::open_external_url(&n.url)
                {
                    self.notice = "无法打开原文";
                }
                return;
            }
            Ack => {
                if self.radar_ack_pending.is_some() {
                    return;
                }
                self.radar_ack_pending = Some(self.live.reset_radar.take_unread());
                self.publish_shell();
                Command::RadarAck
            }
            Refresh => Command::RadarRefresh,
            _ => {
                if self.radar_saving {
                    return;
                }
                let Some(full) = &self.radar else {
                    return;
                };
                let mut cfg = full.config.clone();
                self.searching = false;
                self.composition.clear();
                match a {
                    Mode(mode) => {
                        cfg.mode = mode.into();
                        self.radar_edit = None;
                    }
                    Source(i) => {
                        let flag = match i {
                            0 => &mut cfg.source_nextreset_codex_rss,
                            1 => &mut cfg.source_nextreset_gemini,
                            2 => &mut cfg.source_geminiradar,
                            _ => &mut cfg.source_codexradar,
                        };
                        *flag = !*flag;
                    }
                    Interval(sec) => cfg.poll_interval_sec = sec,
                    Edit => {
                        window.focus(&self.focus, cx);
                        self.radar_edit.get_or_insert(if cfg.mode == "builtin" {
                            cfg.custom_feed_url
                        } else {
                            cfg.local_state_path
                        });
                        self.feedback = "Ctrl+V 粘贴 · Ctrl+A 清空输入 · Esc 取消".into();
                        return;
                    }
                    Save => {
                        let Some(value) = self.radar_edit.as_deref().map(str::trim) else {
                            return;
                        };
                        if cfg.mode == "builtin" {
                            if !value.is_empty() && ipc::validate_external_url(value).is_none() {
                                self.feedback = "请输入有效的 HTTP(S) 地址，或留空以停用".into();
                                return;
                            }
                            cfg.custom_feed_url = value.into();
                        } else if cfg.mode == "local_file" {
                            cfg.local_state_path = value.into();
                        }
                        self.radar_edit = None;
                    }
                    _ => unreachable!(),
                }
                self.radar_saving = true;
                Command::RadarSave(cfg)
            }
        };
        self.feedback = "正在请求节点…".into();
        let _ = self.control.send(cmd);
    }
    pub(super) fn radar_controls(&self, cx: &Context<Self>) -> Div {
        let b = |id, label: &str, on, a| {
            self.button(940 + id, label.to_string(), on, Choice::Radar(a), cx)
        };
        let Some(full) = &self.radar else {
            return col()
                .child(row().child("需要 v0.9 节点连接").child(b(
                    0,
                    "读取配置",
                    false,
                    Action::Read,
                )))
                .children(self.manual_notices(cx));
        };
        let c = &full.config;
        let r = &self.live.reset_radar;
        let enabled = full.sources.iter().filter(|s| s.enabled);
        let ok = enabled.clone().filter(|s| s.ok).count();
        let status = if self.rtt.is_none() {
            "节点离线".into()
        } else if r.mode == "off" {
            "外部源关闭".into()
        } else {
            let health = if r.stale {
                "已过期"
            } else if r.healthy {
                "正常"
            } else {
                "异常"
            };
            if r.mode == "builtin" {
                format!("内置源 · {ok}/{} {health}", enabled.count())
            } else {
                format!("本地文件 · {health}")
            }
        };
        let mut panel = col().child(
            row()
                .children(
                    [
                        ("off", "关闭 (默认)"),
                        ("builtin", "内置公开源"),
                        ("local_file", "本地状态文件"),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(i, (m, l))| b(i, l, c.mode == m, Action::Mode(m))),
                )
                .child(div().text_color(rgb(ACCENT)).child(status)),
        );
        if c.mode == "builtin" {
            panel = panel
                .child(
                    row().flex_wrap().children(
                        [
                            ("nextreset Codex RSS", c.source_nextreset_codex_rss),
                            ("nextreset Gemini", c.source_nextreset_gemini),
                            ("geminiradar", c.source_geminiradar),
                            ("codexradar", c.source_codexradar),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(i, (label, on))| {
                            b(
                                3 + i,
                                &format!("[{}] {label}", if on { "✓" } else { " " }),
                                on,
                                Action::Source(i),
                            )
                        }),
                    ),
                )
                .child(row().child("轮询间隔").children(
                    [5, 10, 15, 30].into_iter().enumerate().map(|(i, m)| {
                        b(
                            7 + i,
                            &format!("{m}m"),
                            c.poll_interval_sec == m * 60,
                            Action::Interval(m * 60),
                        )
                    }),
                ));
        }
        if matches!(c.mode.as_str(), "builtin" | "local_file") {
            let (label, value, placeholder) = if c.mode == "builtin" {
                ("自定义 RSS/JSON 源", &c.custom_feed_url, "https://…")
            } else {
                (
                    "本地 state.json 路径",
                    &c.local_state_path,
                    r"C:\QuotaNode\state.json",
                )
            };
            let display = match &self.radar_edit {
                Some(text) => format!("{text}{}▏", self.composition),
                None if value.is_empty() => placeholder.to_string(),
                None => value.clone(),
            };
            panel = panel.child(
                row()
                    .child(label)
                    .child(
                        b(11, &display, self.radar_edit.is_some(), Action::Edit)
                            .cursor_text()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .relative()
                            .when(self.radar_edit.is_none(), |v| v.justify_start())
                            .when(self.radar_edit.is_some(), |v| {
                                let root = cx.entity();
                                let focus = self.focus.clone();
                                v.justify_end().child(
                                    canvas(
                                        |_, _, _| (),
                                        move |bounds, _, window, cx| {
                                            window.handle_input(
                                                &focus,
                                                ElementInputHandler::new(bounds, root),
                                                cx,
                                            );
                                        },
                                    )
                                    .absolute()
                                    .inset_0(),
                                )
                            }),
                    )
                    .child(b(12, "保存", self.radar_edit.is_some(), Action::Save)),
            );
        }
        panel
            .child(
                row()
                    .child(b(13, "立即刷新预告", false, Action::Refresh))
                    .child(b(14, "全部标记已读", false, Action::Ack))
                    .child(format!(
                        "未读 {} / 历史 {}",
                        full.live.unread_count,
                        full.notices.len()
                    )),
            )
            .children(self.manual_notices(cx))
    }
}
#[cfg(test)]
mod tests {
    use super::{Live, ResetNoticeView, format_synergy_hint};
    #[test]
    fn settings_merge_manual_history_with_current_windows() {
        let mut live = Live::default();
        let r = &mut live.reset_radar;
        let notice = |key: &str, end| ResetNoticeView {
            key: key.into(),
            origin: "manual".into(),
            window_end: Some(end),
            ..Default::default()
        };
        let history = [
            notice("old", 5),
            notice("new", 20),
            notice("other", 30),
            ResetNoticeView::default(),
        ];
        r.active_windows.push(ResetNoticeView {
            acknowledged: true,
            ..notice("new", 20)
        });
        r.active_notices.push(notice("unread", 40));
        for mode in ["off", "builtin", "local_file"] {
            r.mode = mode.into();
            let items: Vec<_> = super::active_manual(r, &history, 10).collect();
            assert!(items[0].acknowledged);
            assert_eq!(
                items.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
                ["new", "unread", "other"]
            );
        }
    }

    #[test]
    fn partial_landing_only_warns_the_other_pool() {
        let mut live = Live::default();
        live.gemini.rem_pct = Some(42.);
        let notice = ResetNoticeView {
            pool: "both".into(),
            kind: "forecast".into(),
            verified_codex_at: Some(1),
            ..Default::default()
        };
        assert_eq!(
            format_synergy_hint(&notice, &live),
            "龙娘 ✅已到账，哈基米 可用掉剩余 42.0%"
        );
    }

    #[test]
    fn synergy_tracks_units_and_landing() {
        let mut live = Live::default();
        live.codex.rem_pct = Some(57.5);
        let mut n = ResetNoticeView {
            pool: "codex".into(),
            kind: "forecast".into(),
            ..Default::default()
        };
        assert_eq!(
            format_synergy_hint(&n, &live),
            "当前剩 57.5%，可放开并发用掉"
        );
        live.codex.credits_mode = Some(true);
        live.codex.credits = Some(2409.);
        assert!(format_synergy_hint(&n, &live).contains("2409 cr"));
        n.verified_landed_at = Some(1);
        assert_eq!(format_synergy_hint(&n, &live), "官方锚点已实测到账");
    }
}
