use super::*;

pub(crate) struct OnboardingDraft {
    pub radar_opt_in: bool,
    pub radar_mode_choice: &'static str,
    pub taskbar_style: &'static str,
}
impl Default for OnboardingDraft {
    fn default() -> Self {
        Self {
            radar_opt_in: false,
            radar_mode_choice: "off",
            taskbar_style: "card",
        }
    }
}
impl OnboardingDraft {
    pub(crate) fn new(p: &AppSettings) -> Self {
        let t = &p.taskbar_tray;
        Self {
            taskbar_style: if t.engine == "tray_only" || t.style == "tray" {
                "tray"
            } else if matches!(t.style.as_str(), "pure_text_eco" | "text") {
                "text"
            } else {
                "card"
            },
            ..Self::default()
        }
    }
    fn mode(&self) -> Option<&'static str> {
        match self.radar_mode_choice {
            "builtin" if self.radar_opt_in => Some("builtin"),
            "local_file" => Some("local_file"),
            _ => None,
        }
    }
}
#[derive(Clone, Copy)]
pub(crate) enum Action {
    Open,
    Style(&'static str),
    Mode(&'static str),
    Finish(bool),
}
impl QuotaGpuiApp {
    pub fn open_onboarding(&mut self) {
        self.onboarding_draft = OnboardingDraft::new(&self.prefs);
        self.onboarding_open = true;
        self.searching = false;
        self.radar_edit = None;
        self.composition.clear();
        self.feedback.clear();
    }
    pub(crate) fn onboard(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let draft = &mut self.onboarding_draft;
        match action {
            Action::Open => self.open_onboarding(),
            Action::Style(s) => draft.taskbar_style = s,
            Action::Mode(mode) => {
                draft.radar_mode_choice = if draft.radar_mode_choice == mode {
                    "off"
                } else {
                    mode
                };
                draft.radar_opt_in = draft.radar_mode_choice == "builtin";
            }
            Action::Finish(save) => {
                let result = self.settings_store.update(|s| {
                    s.onboarding_completed = true;
                    if save {
                        let t = &mut s.taskbar_tray;
                        if draft.taskbar_style == "tray" {
                            t.engine = "tray_only".into();
                        } else {
                            if t.engine == "tray_only" {
                                t.engine = "native_layered".into();
                            }
                            t.style = if draft.taskbar_style == "text" {
                                "pure_text_eco"
                            } else {
                                "card"
                            }
                            .into();
                        }
                    }
                });
                match result {
                    Ok(p) => self.prefs = p,
                    Err(e) => {
                        self.feedback = e;
                        if !save {
                            self.onboarding_open = false;
                        }
                        return;
                    }
                }
                let mode = draft.mode().filter(|_| save);
                self.onboarding_open = false;
                self.sync_settings(window, false);
                if let Some(mode) = mode {
                    if mode == "local_file" {
                        self.show_radar_settings();
                    }
                    self.radar_saving = true;
                    let _ = self.control.send(Command::RadarEnable(mode));
                }
                cx.notify();
            }
        }
    }
    pub(crate) fn onboarding(&self, cx: &Context<Self>) -> Div {
        let d = &self.onboarding_draft;
        let button = |id, label: &str, on, a| {
            self.button(id, label.to_owned(), on, Choice::Onboard(a), cx)
                .h(px(32.))
                .px(px(12.))
        };
        let local = d.radar_mode_choice == "local_file";
        let heading = |title: &'static str| {
            div()
                .mt(px(6.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(14.))
                .child(title)
        };
        let styles = [
            ("card", "原版液态卡片"),
            ("text", "纯文字省电风 T3"),
            ("tray", "仅托盘常驻"),
        ];
        let checkbox = format!(
            "[{}] 启用外部公开重置预告源（nextreset / codexradar / geminiradar）",
            if d.radar_opt_in { "✓" } else { " " }
        );
        let mode = match d.mode() {
            Some("builtin") => "内置公开源（可选）",
            Some(_) => "本地 state.json（零联网）",
            None => "关闭（默认，不连接外部网站）",
        };
        let disclosure = "默认完全不连接任何外部网站。勾选后由本机节点每 10 分钟读取公开重置预告源，与个人额度无关；亦可选择仅读取本地 state.json 或随时在设置中关闭。";
        let actions = row()
            .mt(px(8.))
            .justify_end()
            .child(button(
                905,
                "跳过（保持默认关闭）",
                false,
                Action::Finish(false),
            ))
            .child(
                button(906, "保存并开始使用", true, Action::Finish(true))
                    .bg(rgb(0x2f343f))
                    .border_color(rgb(ACCENT))
                    .hover(|s| s.bg(rgb(LINE_STRONG)))
                    .text_color(rgb(TEXT)),
            );
        let panel = col()
            .w(px(596.))
            .p(px(26.))
            .gap(px(12.))
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(LINE))
            .rounded(px(16.))
            .child(
                div()
                    .text_size(px(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("欢迎使用 Quota Node 0.9"),
            )
            .child(heading("任务栏外观"))
            .child(
                row().children(styles.into_iter().enumerate().map(|(i, (s, label))| {
                    button(900 + i, label, d.taskbar_style == s, Action::Style(s))
                })),
            )
            .child(heading("重置预告提醒（可选 · 默认关闭）"))
            .child(button(903, &checkbox, d.radar_opt_in, Action::Mode("builtin")).justify_start())
            .child(
                div()
                    .whitespace_normal()
                    .text_color(rgb(MUTED))
                    .child(disclosure),
            )
            .child(
                row()
                    .child(button(
                        904,
                        "或使用本地状态文件（零联网）",
                        local,
                        Action::Mode("local_file"),
                    ))
                    .child(div().text_color(rgb(ACCENT)).child(mode)),
            )
            .when(self.live.reset_radar.mode != "off", |v| {
                v.child(div().text_color(rgb(ACCENT)).child(
                    "节点已启用预告。跳过或不选择来源会保留现有设置，可在配额与预警中关闭。",
                ))
            })
            .when(!self.feedback.is_empty(), |v| {
                v.child(div().truncate().child(self.feedback.clone()))
            })
            .child(actions);
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(0x090a0cbc))
            .flex()
            .items_center()
            .justify_center()
            .child(panel)
    }
}
#[cfg(test)]
mod tests {
    use super::{AppSettings, OnboardingDraft};
    #[test]
    fn reopening_preserves_style_only() {
        let mut p = AppSettings::default();
        p.onboarding_completed = true;
        p.taskbar_tray.style = "pure_text_eco".into();
        assert_eq!(OnboardingDraft::new(&p).taskbar_style, "text");
        p.taskbar_tray.engine = "tray_only".into();
        let draft = OnboardingDraft::new(&p);
        assert_eq!(draft.taskbar_style, "tray");
        assert_eq!(draft.mode(), None);
    }
    #[test]
    fn onboarding_requires_explicit_consent() {
        let prefs = AppSettings::default();
        assert!(!prefs.onboarding_completed);
        for mut d in [OnboardingDraft::default(), OnboardingDraft::new(&prefs)] {
            assert!(!d.radar_opt_in);
            assert_eq!(d.radar_mode_choice, "off");
            assert_eq!(d.mode(), None);
            d.radar_mode_choice = "builtin";
            assert_eq!(d.mode(), None);
            d.radar_opt_in = true;
            assert_eq!(d.mode(), Some("builtin"));
        }
    }
}
