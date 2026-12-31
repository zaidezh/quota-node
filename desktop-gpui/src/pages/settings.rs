use super::settings_index::{self, Control, GROUPS, Item};
use super::*;
use crate::settings_store::{self, AppSettings};

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Set(&'static str, fn(&mut AppSettings, usize), usize),
    Aliases(bool),
    Search,
    Clear,
    Export,
    File,
    Import,
    Reset,
    Mcp,
}
const PIPE: &str = r"\\.\pipe\quota-node-mcp-v1";

fn export_file(raw: String) -> Result<String, String> {
    use std::{fs, io::Write};
    let dir = settings_store::directory();
    let path = dir.join(format!(
        "portable-{}.json",
        Local::now().format("%Y%m%d-%H%M%S-%3f")
    ));
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(&dir)?;
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        file.write_all(raw.as_bytes())?;
        file.sync_all()
    };
    write().map_err(|e| e.to_string())?;
    Ok(format!("已导出至 {}", path.display()))
}
impl QuotaGpuiApp {
    pub(crate) fn search_key(&mut self, k: &Keystroke, cx: &mut Context<Self>) -> bool {
        if self.page != Page::Settings {
            return false;
        }
        if self.radar_edit.is_some() && !(k.modifiers.control && k.key.eq_ignore_ascii_case("f")) {
            if !self.composition.is_empty() {
                return false;
            }
            let text = self.radar_edit.as_mut().unwrap();
            match k.key.as_str() {
                "escape" => {
                    self.radar_edit = None;
                    self.feedback.clear();
                }
                "backspace" => {
                    text.pop();
                }
                "space" => text.push(' '),
                "v" if k.modifiers.control => {
                    if let Some(s) = cx.read_from_clipboard().and_then(|c| c.text()) {
                        text.extend(s.chars().filter(|c| !c.is_control()).take(4096));
                    }
                }
                "a" if k.modifiers.control => text.clear(),
                _ if k.modifiers.control || k.modifiers.alt => return false,
                _ => {
                    if let Some(s) = k
                        .key_char
                        .as_deref()
                        .or_else(|| (k.key.chars().count() == 1).then_some(k.key.as_str()))
                    {
                        text.extend(s.chars().filter(|c| !c.is_control()));
                    } else {
                        return false;
                    }
                }
            }
            cx.stop_propagation();
            cx.notify();
            return true;
        }
        if k.modifiers.control && k.key.eq_ignore_ascii_case("f") {
            self.radar_edit = None;
            self.composition.clear();
            self.searching = true;
        } else if k.key == "escape" {
            self.query.clear();
            self.searching = false;
            self.composition.clear();
        } else if !self.searching {
            return false;
        } else if !self.composition.is_empty() {
            return false;
        } else if k.modifiers.control && k.key.eq_ignore_ascii_case("v") {
            if let Some(s) = cx.read_from_clipboard().and_then(|c| c.text()) {
                self.query.extend(s.chars().take(256));
            }
        } else if k.modifiers.control || k.modifiers.alt {
            return false;
        } else if k.key == "backspace" {
            self.query.pop();
        } else if k.key == "space" {
            self.query.push(' ');
        } else if let Some(s) = k
            .key_char
            .as_deref()
            .or_else(|| (k.key.chars().count() == 1 || !k.key.is_ascii()).then_some(k.key.as_str()))
        {
            self.query.extend(s.chars().filter(|c| !c.is_control()));
        } else {
            return false;
        }
        self.query = self.query.chars().take(256).collect();
        self.settings_scroll.set_offset(Default::default());
        cx.stop_propagation();
        cx.notify();
        true
    }
    pub(crate) fn settings_action(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let store = &self.settings_store;
        if matches!(action, Action::Search | Action::Clear) {
            self.radar_edit = None;
            self.composition.clear();
        }
        match action {
            Action::Aliases(clear) => {
                let aliases = aliases(&self.inputs, &self.prefs.appearance.pool_aliases, clear);
                self.prefs = store.update(|s| s.appearance.pool_aliases = aliases)?;
                for i in 0..3 {
                    self.inputs.reset(Field::Alias(i));
                }
                self.sync_settings(window, false);
                Ok("池显示名称已更新".into())
            }
            Action::Search => {
                window.focus(&self.focus, cx);
                self.searching = true;
                Ok(String::new())
            }
            Action::Clear => {
                self.query.clear();
                self.searching = false;
                self.composition.clear();
                self.settings_scroll.set_offset(Default::default());
                Ok(String::new())
            }
            Action::Set(_id, apply, i) => {
                let next = store.update(|s| apply(s, i))?;
                #[cfg(not(test))]
                if self.shell.is_some() {
                    let old = &self.prefs.startup_shortcuts;
                    let new = &next.startup_shortcuts;
                    if crate::autostart::needs_apply(_id, old, new)
                        && let Err(e) = crate::autostart::apply(new.autostart, new.start_hidden)
                    {
                        store.update(|s| s.startup_shortcuts = old.clone())?;
                        return Err(e);
                    }
                }
                self.prefs = next;
                self.sync_settings(window, false);
                Ok("已应用".into())
            }
            Action::Export => {
                cx.write_to_clipboard(ClipboardItem::new_string(store.export_portable_json()?));
                Ok("便携 JSON 已复制".into())
            }
            Action::File => {
                if store.is_unread() {
                    return Err("只读模式，文件导出已停用".into());
                }
                let raw = store.export_portable_json()?;
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { export_file(raw) })
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        app.feedback = result.unwrap_or_else(|e| e);
                        cx.notify();
                    });
                })
                .detach();
                Ok("正在导出…".into())
            }
            Action::Mcp => {
                let snippet =
                    json!({"transport":"named_pipe","path":PIPE,"readOnly":true,"sameUser":true});
                cx.write_to_clipboard(ClipboardItem::new_string(snippet.to_string()));
                Ok("已复制只读管道配置片段".into())
            }
            Action::Import | Action::Reset => {
                let reset = matches!(action, Action::Reset);
                self.prefs = if reset {
                    store.update(|s| {
                        let mut defaults = AppSettings::default();
                        defaults.startup_shortcuts.autostart = s.startup_shortcuts.autostart;
                        defaults.startup_shortcuts.start_hidden = s.startup_shortcuts.start_hidden;
                        *s = defaults;
                    })?
                } else {
                    let raw = cx
                        .read_from_clipboard()
                        .and_then(|c| c.text())
                        .ok_or("剪贴板没有文本")?;
                    store.import_portable_json(&raw)?
                };
                for i in 0..3 {
                    self.inputs.reset(Field::Alias(i));
                }
                self.sync_settings(window, true);
                Ok(if reset {
                    "已恢复默认设置"
                } else {
                    "已导入便携设置"
                }
                .into())
            }
        }
    }
    pub(in crate::app) fn pace_controls(&self, id: usize, cx: &Context<Self>) -> Div {
        use crate::forecast::{PRESETS, label, readable};
        let current = self.live.pace_window_sec.unwrap_or(300);
        if self.rtt.is_none() {
            return col().child(format!("{} · 节点离线", label(current)));
        }
        if let Some(pending) = &self.pending_pace {
            return col().child(format!(
                "{} → {} 待生效",
                label(current),
                label(pending.seconds)
            ));
        }
        let default = current.to_string();
        let value = self.inputs.value(Field::Pace, &default);
        col()
            .gap(px(5.))
            .children(PRESETS.chunks(3).enumerate().map(|(k, chunk)| {
                row()
                    .gap(px(4.))
                    .children(chunk.iter().enumerate().map(|(i, &v)| {
                        self.button(id + k * 3 + i, label(v), v == current, Choice::Pace(v), cx)
                            .w(px(65.))
                    }))
            }))
            .child(
                row()
                    .gap(px(5.))
                    .child(self.input(Field::Pace, &default, "30–86400", cx).w(px(95.)))
                    .child("秒")
                    .child(control("pace-apply", "应用", false, cx, |a, w, c| {
                        a.commit_input(Field::Pace, w, c)
                    })),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(MUTED))
                    .child(format!(
                        "30–86400s · {}",
                        pace(value).map_or("请输入秒数".into(), readable)
                    )),
            )
    }
    pub(super) fn controls(
        &self,
        item: &Item,
        t: &Telemetry,
        id: usize,
        cx: &Context<Self>,
    ) -> Div {
        let n = &t.node;
        let mut r = row().flex_wrap().gap(px(5.));
        let b = |offset, label: &str, selected, choice| {
            self.button(id + offset, label.to_string(), selected, choice, cx)
        };
        let action = |offset, label: &str, a| b(offset, label, false, Choice::Settings(a));
        if let Control::Options {
            labels,
            selected,
            apply,
        } = item.control
        {
            let current = selected(&self.prefs);
            r = r
                .bg(rgb(TROUGH))
                .p(px(2.))
                .gap(px(2.))
                .rounded(px(7.))
                .children(labels.iter().enumerate().map(|(i, l)| {
                    b(
                        i,
                        l,
                        current == Some(i),
                        Choice::Settings(Action::Set(item.id, apply, i)),
                    )
                }));
            return match item.id {
                "crash_guard_enabled" => r.child(self.graphics.status_label()),
                "render_mode" => r.child(self.mode.status()),
                _ => r,
            };
        }
        match item.id {
            "updater" => self.update_controls(cx),
            "reset_radar" => self.radar_controls(cx),
            "onboarding" => r.child(b(
                0,
                "重新打开首次引导",
                false,
                Choice::Onboard(super::onboarding::Action::Open),
            )),
            "wand_style" => {
                col()
                    .child(r.children(
                        WandStyle::ALL.into_iter().enumerate().map(|(i, w)| {
                            b(i, w.label(), self.wand_style == w, Choice::WandStyle(w))
                        }),
                    ))
                    .child(
                        div()
                            .text_color(rgb(MUTED))
                            .whitespace_normal()
                            .child(self.wand_style.hint()),
                    )
            }
            "eco" => r
                .child(b(0, flag(n.eco_qos), n.eco_qos == Some(true), Choice::Eco))
                .child(format!(
                    "实际状态   {}",
                    flag(t.process.as_ref().and_then(|p| p.eco_qos_active))
                )),
            "claude" => r.child(b(
                0,
                flag(n.claude_auto_start_cycle),
                n.claude_auto_start_cycle == Some(true),
                Choice::Claude,
            )),
            "pool_aliases" => r
                .children(["Codex", "Gemini", "Claude"].into_iter().enumerate().map(
                    |(i, label)| {
                        row().gap(px(4.)).child(label).child(
                            self.input(
                                Field::Alias(i),
                                &self.prefs.appearance.pool_aliases[i],
                                crate::chart_canvas::pool_label(i, &self.inherited_names[i]),
                                cx,
                            )
                            .w(px(114.)),
                        )
                    },
                ))
                .child(action(0, "保存", Action::Aliases(false)))
                .child(action(1, "清空恢复", Action::Aliases(true))),
            "pace" => self.pace_controls(id, cx),
            "preview" => r.child(b(0, "查看预览", false, Choice::Page(Page::Components))),
            "hotkey" => r.child(self.prefs.startup_shortcuts.global_hotkey.clone()),
            "wal" => r.child(format!(
                "WAL  {:.2} MiB    ·    归档  {:.2} MiB",
                t.storage.wal_size_bytes as f64 / 1048576.,
                t.storage.archive_total_compressed_bytes as f64 / 1048576.
            )),
            "dir" => {
                let path = &self.prefs.storage_data.custom_data_dir;
                r.child(if path.is_empty() {
                    "使用后端默认目录".to_owned()
                } else {
                    path.clone()
                })
            }
            "mesh" => r
                .child(format!(
                    "{}  ·  {}  ·  {} 条链路  ·  {}",
                    n.roles.join(" / "),
                    n.e2ee_cipher,
                    t.links.len(),
                    self.live.peer_sync_mode.as_deref().unwrap_or("—")
                ))
                .child(b(0, "打开多节点", false, Choice::Page(Page::Mesh))),
            "pipe" => r
                .child(PIPE)
                .child(action(0, "复制 MCP 配置片段", Action::Mcp)),
            "dev_mode" => r.child(b(0, flag(Some(self.dev_mode)), self.dev_mode, Choice::Dev)),
            "dev_hud" => r.child(b(0, flag(Some(self.dev_hud)), self.dev_hud, Choice::Hud)),
            "diagnostics" => r.child(b(0, "打开诊断", false, Choice::Page(Page::Diagnostics))),
            "export" => r
                .child(action(0, "导出便携 JSON 到剪贴板", Action::Export))
                .child(action(1, "导出便携 JSON 到文件", Action::File)),
            "import" => r.child(action(0, "从剪贴板导入 JSON", Action::Import)),
            "reset" => r.child(action(0, "恢复默认设置", Action::Reset)),
            _ => r.child(format!("{}   {}   {}", n.display_name, n.os, n.version)),
        }
    }
    pub(super) fn settings(&self, t: &Telemetry, cx: &Context<Self>) -> Div {
        let results = settings_index::search(&self.query);
        let filtered = !self.query.trim().is_empty();
        let clear = |id, label| self.button(id, label, false, Choice::Settings(Action::Clear), cx);
        let rail = col()
            .flex_none()
            .w(px(196.))
            .child(
                row()
                    .gap(px(4.))
                    .p(px(5.))
                    .rounded(px(7.))
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(if self.searching { LINE_STRONG } else { LINE }))
                    .child(
                        self.button(
                            800,
                            if self.query.is_empty() && self.composition.is_empty() {
                                "搜索设置  Ctrl+F".to_owned()
                            } else {
                                format!(
                                    "{}{}{}",
                                    self.query,
                                    self.composition,
                                    if self.searching { "▏" } else { "" }
                                )
                            },
                            self.searching,
                            Choice::Settings(Action::Search),
                            cx,
                        )
                        .cursor_text()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .justify_start()
                        .relative()
                        .when(self.searching, |d| {
                            let root = cx.entity();
                            let focus = self.focus.clone();
                            d.child(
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
                    .when(!self.query.is_empty(), |d| d.child(clear(801, "×"))),
            )
            .child(
                div()
                    .id("settings-rail")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(col().gap(px(4.)).children(GROUPS.iter().enumerate().map(
                        |(i, title)| {
                            let count = results.iter().filter(|s| s.group == i).count();
                            let label = if filtered {
                                format!("{title}   ·   {count}")
                            } else {
                                title.to_string()
                            };
                            self.button(
                                810 + i,
                                label,
                                !filtered && self.setting == i,
                                Choice::Setting(i),
                                cx,
                            )
                            .h(px(31.))
                            .justify_start()
                            .px(px(12.))
                        },
                    ))),
            );
        let body = col()
            .flex_1()
            .max_w(px(900.))
            .child(
                row()
                    .justify_between()
                    .h(px(32.))
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(if filtered {
                                format!("共找到 {} 项设置", results.len())
                            } else {
                                GROUPS[self.setting].to_string()
                            }),
                    )
                    .when(filtered, |d| d.child(clear(802, "清空搜索"))),
            )
            .child(
                div()
                    .id("settings-body")
                    .track_scroll(&self.settings_scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        col().pb(px(10.)).children(
                            results
                                .into_iter()
                                .filter(|i| filtered || i.group == self.setting)
                                .enumerate()
                                .map(|(index, item)| {
                                    col()
                                        .flex_none()
                                        .p(px(13.))
                                        .gap(px(7.))
                                        .rounded(px(9.))
                                        .bg(rgb(SURFACE))
                                        .border_1()
                                        .border_color(rgb(if filtered {
                                            LINE_STRONG
                                        } else {
                                            LINE
                                        }))
                                        .child(
                                            row()
                                                .when(filtered, |d| {
                                                    d.child(
                                                        div()
                                                            .px(px(6.))
                                                            .rounded(px(4.))
                                                            .bg(rgb(ACTIVE_BG))
                                                            .text_color(rgb(TEXT))
                                                            .child(GROUPS[item.group]),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .child(item.title),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_color(rgb(MUTED))
                                                .whitespace_normal()
                                                .child(item.summary),
                                        )
                                        .child(self.controls(item, t, 1000 + index * 12, cx))
                                }),
                        ),
                    ),
            )
            .child(
                row()
                    .justify_between()
                    .text_color(rgb(ACCENT))
                    .child(div().flex_1().truncate().child(self.feedback.clone()))
                    .child(format!("设置存储 · {}", self.settings_store.status_label())),
            );
        col()
            .flex_1()
            .when(self.settings_store.is_unread(), |d| {
                d.child(
                    div()
                        .bg(rgb(0x382c19))
                        .text_color(rgb(ACCENT))
                        .p(px(9.))
                        .child("设置文件被外部程序锁定，当前以只读默认模式运行，不会覆盖原配置"),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(16.))
                    .child(rail)
                    .child(body),
            )
    }
}

// Windows delivers IME composition separately from ordinary key-down events.
// Keep the marked suffix out of the search index until the user commits it.
use std::ops::Range;
impl EntityInputHandler for QuotaGpuiApp {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<_> = self
            .input_text()
            .encode_utf16()
            .chain(self.composition.encode_utf16())
            .collect();
        String::from_utf16(units.get(range)?).ok()
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end =
            self.input_text().encode_utf16().count() + self.composition.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let start = self.input_text().encode_utf16().count();
        (!self.composition.is_empty())
            .then(|| start..start + self.composition.encode_utf16().count())
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.composition.clear();
        cx.notify();
    }
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inputs.active.is_none() && !self.searching && self.radar_edit.is_none() {
            return;
        }
        self.composition.clear();
        let mut units: Vec<_> = self.input_text().encode_utf16().collect();
        let end = units.len();
        let r = range.unwrap_or(end..end);
        if r.start <= r.end && r.start <= end {
            units.splice(r.start..r.end.min(end), text.encode_utf16().take(512));
            if let Ok(s) = String::from_utf16(&units) {
                if let Some(field) = self.inputs.active {
                    self.inputs.drafts.insert(field, field.clean(&s));
                } else {
                    let limit = if self.radar_edit.is_some() { 4096 } else { 256 };
                    *self.radar_edit.as_mut().unwrap_or(&mut self.query) =
                        s.chars().filter(|c| !c.is_control()).take(limit).collect();
                }
            }
        }
        if self.searching {
            self.settings_scroll.set_offset(Default::default());
        }
        cx.notify();
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composition = text.chars().take(256).collect();
        cx.notify();
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Field {
    Mirror,
    Pace,
    Alias(usize),
    Proxy,
    Lease,
    Peer,
    Endpoint,
    LinkProxy,
    Cap,
    Remote,
}
impl Field {
    fn clean(self, raw: &str) -> String {
        raw.chars()
            .filter(|c| match self {
                Self::Pace | Self::Lease => c.is_ascii_digit(),
                Self::Cap => c.is_ascii_digit() || *c == '.',
                _ => !c.is_control(),
            })
            .take(4096)
            .collect()
    }
}
#[derive(Default)]
pub(crate) struct Inputs {
    pub active: Option<Field>,
    before: Option<String>,
    drafts: std::collections::HashMap<Field, String>,
}
impl Inputs {
    pub fn value<'a>(&'a self, f: Field, default: &'a str) -> &'a str {
        self.drafts.get(&f).map_or(default, String::as_str)
    }
    pub fn reset(&mut self, f: Field) {
        if self.active == Some(f) {
            self.active = None;
        }
        self.drafts.remove(&f);
    }
}
fn aliases(inputs: &Inputs, old: &[String; 3], clear: bool) -> [String; 3] {
    if clear {
        Default::default()
    } else {
        std::array::from_fn(|i| inputs.value(Field::Alias(i), &old[i]).trim().into())
    }
}
pub(crate) fn pool_names(aliases: &[String; 3], old: &[String; 3]) -> [String; 3] {
    std::array::from_fn(|i| {
        if aliases[i].is_empty() {
            crate::chart_canvas::pool_label(i, &old[i]).to_owned()
        } else {
            aliases[i].clone()
        }
    })
}
use crate::forecast::seconds as pace;
impl QuotaGpuiApp {
    fn input_text(&self) -> &str {
        if let Some(f) = self.inputs.active {
            self.inputs.value(f, "")
        } else {
            self.radar_edit.as_ref().unwrap_or(&self.query)
        }
    }
    pub(super) fn input(
        &self,
        f: Field,
        default: &str,
        hint: &str,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let active = self.inputs.active == Some(f);
        let value = self.inputs.value(f, default).to_owned();
        let placeholder = value.is_empty() && !active;
        let label = if placeholder {
            hint.into()
        } else if active {
            format!("{value}{}▏", self.composition)
        } else {
            value.clone()
        };
        div()
            .id(SharedString::from(format!("edit-{f:?}")))
            .relative()
            .flex()
            .items_center()
            .min_w_0()
            .h(px(27.))
            .px(px(7.))
            .rounded(px(4.))
            .bg(rgb(CANVAS))
            .border_1()
            .border_color(rgb(if active { ACCENT } else { LINE_STRONG }))
            .cursor_text()
            .text_size(px(11.5))
            .font_family(MONO)
            .text_color(rgb(if placeholder { MUTED } else { TEXT }))
            .overflow_hidden()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .flex()
                    .when(active, |d| d.justify_end())
                    .child(div().flex_none().child(label)),
            )
            .when(active, |d| {
                let focus = self.focus.clone();
                let root = cx.entity();
                d.child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, _, window, cx| {
                            window.handle_input(&focus, ElementInputHandler::new(bounds, root), cx)
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
            })
            .on_click(cx.listener(move |a, _, w, c| {
                w.focus(&a.focus, c);
                if a.inputs.active != Some(f) {
                    a.inputs.before = a.inputs.drafts.insert(f, value.clone());
                    a.inputs.active = Some(f);
                    a.searching = false;
                    a.radar_edit = None;
                    a.composition.clear();
                }
                c.notify();
            }))
    }
    pub(super) fn commit_input(&mut self, f: Field, w: &mut Window, c: &mut Context<Self>) {
        self.inputs.active = None;
        self.composition.clear();
        match f {
            Field::Mirror => self.update_action(super::updater::Action::SaveMirror),
            Field::Pace => {
                if let Some(v) = pace(
                    self.inputs
                        .value(f, &self.live.pace_window_sec.unwrap_or(300).to_string()),
                ) {
                    self.choose(Choice::Pace(v), w, c)
                } else {
                    self.inputs.reset(f)
                }
            }
            Field::Alias(_) => self.choose(Choice::Settings(Action::Aliases(false)), w, c),
            Field::Proxy | Field::Lease => self.save_config_field(f),
            _ => self.save_link(),
        }
    }
    pub(crate) fn input_key(
        &mut self,
        k: &Keystroke,
        w: &mut Window,
        c: &mut Context<Self>,
    ) -> bool {
        let Some(f) = self.inputs.active else {
            return false;
        };
        if k.modifiers.control && k.key.eq_ignore_ascii_case("f") && self.page == Page::Settings {
            self.inputs.active = None;
            return false;
        }
        if !self.composition.is_empty() {
            return false;
        }
        let ctrl = k.modifiers.control;
        let value = self.inputs.drafts.entry(f).or_default();
        match k.key.as_str() {
            "escape" => {
                self.inputs.active = None;
                if let Some(v) = self.inputs.before.take() {
                    *value = v
                } else {
                    self.inputs.reset(f)
                }
            }
            "enter" | "return" => self.commit_input(f, w, c),
            "backspace" => {
                value.pop();
            }
            "a" if ctrl => value.clear(),
            "v" if ctrl => {
                if let Some(s) = c.read_from_clipboard().and_then(|i| i.text()) {
                    value.push_str(&s);
                    *value = f.clean(value)
                }
            }
            _ if ctrl || k.modifiers.alt => return false,
            key => {
                let Some(s) = k.key_char.as_deref().or_else(|| {
                    if key == "space" {
                        Some(" ")
                    } else {
                        (key.chars().count() == 1).then_some(key)
                    }
                }) else {
                    return false;
                };
                value.push_str(s);
                *value = f.clean(value)
            }
        }
        c.stop_propagation();
        c.notify();
        true
    }
}
#[cfg(test)]
mod tests {
    use super::{AppSettings, Field, Inputs, aliases, pace, pool_names};
    #[test]
    fn custom_seconds() {
        assert_eq!(pace("0"), Some(30));
        assert_eq!(pace("123"), Some(123));
        assert_eq!(pace("999999"), Some(86400));
        assert_eq!(pace(""), None);
    }
    #[test]
    fn alias_apply_and_clear() {
        let inherited = ["Codex", "Gemini", "Claude"].map(String::from);
        let mut fields = Inputs::default();
        fields.drafts.insert(Field::Alias(0), " Pro ".into());
        fields.drafts.insert(Field::Alias(2), "Claude".into());
        let mut prefs = AppSettings::default();
        let saved = &mut prefs.appearance.pool_aliases;
        *saved = aliases(&fields, saved, false);
        assert_eq!(pool_names(saved, &inherited), ["Pro", "哈基米", "Claude"]);
        *saved = aliases(&fields, saved, true);
        assert_eq!(pool_names(saved, &inherited), ["龙娘", "哈基米", "大小姐"]);
    }
}
