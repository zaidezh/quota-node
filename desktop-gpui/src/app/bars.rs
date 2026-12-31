use super::*;
use gpui_fps::fps_monitor;

const CAPTION_WIDTH: f32 = 46.;
const REFRESH_WIDTH: f32 = 46.;
const REFRESH_GAP: f32 = 10.;
const IDENTITY_WIDTH: f32 = 360.;
const UPDATE_WIDTH: f32 = 168.;
const LABELS: [&str; 6] = ["额度", "网络·传输", "引擎·存储", "任务栏", "设置", "诊断"];
const WINDOWS: [(u16, &str); 6] = [
    (3, "3h"),
    (6, "6h"),
    (24, "24h"),
    (72, "3d"),
    (168, "7d"),
    (0, "全部"),
];
const SIZES: [(BucketDensity, &str); 3] = [
    (BucketDensity::Standard, "标准"),
    (BucketDensity::Fine, "细桶"),
    (BucketDensity::Ultra, "极细"),
];
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Menu {
    Pace,
    Performance,
}
const CHART_SPANS: [usize; 3] = [2, 1, 1];
const GAP_PX: f32 = 3.;
const PAD_X: f32 = 2.5;
use layout_plan::{PAGER as PAGER_HEIGHT, SLIM, WIDE};
const TRACK: f32 = (CARD_WIDTH - PAD_X * 2. - GAP_PX * 5.) / 6.;
fn tile_width(span: usize) -> f32 {
    span as f32 * (TRACK + GAP_PX) - GAP_PX
}
const STEP: f32 = 1. / 200.;
pub(super) struct Rail {
    pub(super) width: f32,
    velocity: f32,
    pub(super) collapsed: bool,
    tick: Option<Instant>,
}
impl Default for Rail {
    fn default() -> Self {
        Self {
            width: WIDE,
            velocity: 0.,
            collapsed: false,
            tick: None,
        }
    }
}
impl Rail {
    fn target(&self) -> f32 {
        if self.collapsed { SLIM } else { WIDE }
    }
    pub(super) fn toggle(&mut self, reduce_motion: bool) {
        self.collapsed = !self.collapsed;
        if reduce_motion {
            self.width = self.target();
            self.velocity = 0.;
            self.tick = None;
        } else {
            self.tick = Some(Instant::now());
        }
    }
    pub(super) fn advance(&mut self, now: Instant) -> bool {
        let Some(last) = self.tick else { return false };
        let elapsed = now.saturating_duration_since(last);
        let steps = (elapsed.as_millis() / 5).min(100) as u32;
        let goal = self.target();
        for _ in 0..steps {
            crate::motion::spring(&mut self.width, &mut self.velocity, goal, 35., STEP);
            if (self.width - goal).abs() < 0.05 {
                self.width = goal;
                self.velocity = 0.;
                self.tick = None;
                return false;
            }
        }
        self.tick = Some(last + std::time::Duration::from_millis(5 * steps as u64));
        true
    }
}

#[core::prelude::v1::test]
fn sidebar_spring_sleeps_after_settling() {
    let mut rail = Rail::default();
    for goal in [SLIM, WIDE] {
        rail.toggle(false);
        let start = rail.tick.unwrap();
        for n in 1..=100 {
            let before = (goal - rail.width).abs();
            if !rail.advance(start + std::time::Duration::from_millis(5 * n)) {
                break;
            }
            assert!((goal - rail.width).abs() < before);
        }
        assert_eq!(rail.width, goal);
        assert_eq!(rail.velocity, 0.);
        assert!(!rail.advance(start + std::time::Duration::from_secs(2)));
    }
    rail.toggle(true);
    assert_eq!(rail.width, SLIM);
    assert!(rail.tick.is_none());
}

#[core::prelude::v1::test]
fn tiled_dock_budget() {
    for pager in [true, false] {
        assert_eq!(
            layout_plan::tile_height(pager) * 3.
                + 4. * GAP_PX
                + if pager { PAGER_HEIGHT + GAP_PX } else { 0. },
            DOCK
        );
    }
    let edges = |i: usize, span| {
        let x = PAD_X + i as f32 * (tile_width(span) + GAP_PX);
        (x, x + tile_width(span))
    };
    let [mode, preset, toggle] = CHART_SPANS;
    let presets = std::array::from_fn::<_, 6, _>(|i| edges(i, preset));
    let toggles = std::array::from_fn::<_, 6, _>(|i| edges(i, toggle));
    assert_eq!(presets, toggles);
    for i in 0..3 {
        assert_eq!(edges(i, mode), (presets[2 * i].0, toggles[2 * i + 1].1));
    }
    assert_eq!(presets[5].1 + PAD_X, CARD_WIDTH);
}

fn group() -> Div {
    div()
        .flex()
        .flex_none()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(7.))
        .items_center()
        .border_1()
        .border_color(rgba(0xffffff14))
        .bg(rgb(CANVAS))
}
fn dot(color: u32) -> Div {
    div().size(px(7.)).rounded_full().bg(rgb(color))
}
fn stat(label: &'static str, value: String) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .text_size(px(11.))
        .text_color(rgb(MUTED))
        .child(label)
        .child(div().font_family(MONO).text_color(rgb(TEXT)).child(value))
}
fn bytes(n: u64) -> String {
    format!("{:.2} MiB", n as f64 / 1048576.)
}

impl QuotaGpuiApp {
    pub(super) fn button(
        &self,
        id: usize,
        label: impl Into<SharedString>,
        selected: bool,
        choice: Choice,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        div()
            .relative()
            .id(("control", id))
            .flex()
            .flex_none()
            .h(px(21.))
            .px(px(6.))
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .when(selected, |d| d.font_weight(FontWeight::SEMIBOLD))
            .cursor_pointer()
            .on_mouse_move(cursor_fx::track(&self.cursor, ("control", id)))
            .text_size(px(11.5))
            .border_1()
            .border_color(rgb(if selected { CONTROL } else { CANVAS }))
            .bg(rgb(if selected { CONTROL } else { CANVAS }))
            .text_color(rgb(if selected { ACCENT } else { 0x9aa3b2 }))
            .when(!selected, |d| {
                d.hover(|s| s.bg(rgb(HOVER)).text_color(rgb(TEXT)))
            })
            .child(label.into())
            .on_click(cx.listener(move |app, _, window, cx| app.choose(choice, window, cx)))
    }

    fn version(&self) -> &str {
        self.telemetry
            .as_ref()
            .map(|t| t.node.version.trim_start_matches('v'))
            .filter(|s| !s.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"))
    }
    fn update_badge(&self) -> Option<(&'static str, &str)> {
        self.rtt?;
        self.updater.status.as_ref()?.badge()
    }

    fn identity_width(&self) -> f32 {
        IDENTITY_WIDTH
            + if self.update_badge().is_some() {
                UPDATE_WIDTH
            } else {
                0.
            }
    }

    // GPUI 0.3 replays ordinary hitboxes on cached frames, but clears the
    // separate window_control_hitboxes list. Register just the four transparent
    // native targets on every frame, keeping the complete visual row cached.
    pub(super) fn titlebar(&self) -> Div {
        let target = |area| {
            div()
                .flex_none()
                .w(px(CAPTION_WIDTH))
                .h_full()
                .window_control_area(area)
        };
        div()
            .relative()
            .w_full()
            .flex_none()
            .h(px(TITLE_HEIGHT))
            .child(self.sections[0].clone().cached(row_style(TITLE_HEIGHT)))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .pl(px(self.identity_width()))
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .mr(px(REFRESH_WIDTH + REFRESH_GAP))
                            .window_control_area(WindowControlArea::Drag),
                    )
                    .child(target(WindowControlArea::Min))
                    .child(target(WindowControlArea::Max))
                    .child(target(WindowControlArea::Close)),
            )
    }

    pub(super) fn top(&self, window: &Window, cx: &Context<Self>) -> Div {
        let online = self.rtt.is_some();
        let title = if self.page == Page::Quota && self.view == QuotaView::Heatmap {
            "热力图"
        } else {
            LABELS[PAGES.iter().position(|p| *p == self.page).unwrap()]
        };
        let caption = |id: &'static str, glyph: &'static str, hover| {
            div()
                .id(id)
                .w(px(CAPTION_WIDTH))
                .h(px(TITLE_HEIGHT))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .font_family("Segoe MDL2 Assets")
                .text_size(px(10.))
                .hover(move |s| s.bg(rgb(hover)).text_color(rgb(0xffffff)))
                .child(glyph)
        };
        let identity = div()
            .w(px(self.identity_width()))
            .flex_none()
            .flex()
            .items_center()
            .overflow_hidden()
            .pl(px(14.))
            .bg(rgb(0x12151b))
            .child(dot(ACCENT))
            .child(
                div()
                    .mx(px(9.))
                    .font_family(MONO)
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(13.))
                    .child("QUOTA·NODE"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .bg(rgb(CONTROL))
                    .text_size(px(11.))
                    .text_color(rgb(MUTED))
                    .px(px(8.))
                    .h(px(20.))
                    .rounded_full()
                    .child(dot(if online { COLORS[1] } else { COLORS[2] }))
                    .child(if online {
                        format!("在线 v{}", self.version())
                    } else {
                        "离线".into()
                    }),
            )
            .when_some(self.update_badge(), |d, (label, version)| {
                d.child(
                    self.button(
                        9800,
                        format!("{label} v{version}"),
                        true,
                        Choice::Updater(pages::updater::Action::Show),
                        cx,
                    )
                    .ml(px(8.))
                    .rounded_full()
                    .max_w(px(UPDATE_WIDTH - 8.))
                    .truncate()
                    .text_color(rgb(COLORS[1]))
                    .hover(|s| s.bg(rgb(ACTIVE_BG))),
                )
            })
            .child(div().ml(px(14.)).child(title))
            .when(self.dev_mode, |d| {
                d.child(div().ml(px(8.)).text_color(rgb(ACCENT)).child("DEV"))
            });
        div()
            .flex()
            .items_center()
            .bg(rgb(0x12151b))
            .child(identity)
            .child(div().flex_1())
            .child(
                self.button(1, "刷新", false, Choice::Refresh, cx)
                    .w(px(REFRESH_WIDTH))
                    .mr(px(REFRESH_GAP)),
            )
            .child(caption("minimize", "\u{e921}", HOVER))
            .child(caption(
                "maximize",
                if window.is_maximized() {
                    "\u{e923}"
                } else {
                    "\u{e922}"
                },
                HOVER,
            ))
            .child(caption("close", "\u{e8bb}", 0xc42b1c))
    }

    pub(super) fn navigation(&self, window: &Window, cx: &Context<Self>) -> Div {
        let divider = px(PixelGrid(window.scale_factor()).thickness(1.));
        let heat = self.page == Page::Quota && self.view == QuotaView::Heatmap;
        let item = |id: usize, icon: &'static str, label: &'static str, active: bool, choice| {
            div()
                .id(("nav", id))
                .flex()
                .flex_none()
                .h(px(36.))
                .items_center()
                .gap(px(8.))
                .rounded(px(5.))
                .cursor_pointer()
                .on_mouse_move(cursor_fx::track(&self.cursor, ("nav", id)))
                .when(active, |d| d.bg(rgb(CONTROL)).text_color(rgb(ACCENT)))
                .when(!active, |d| {
                    d.text_color(rgb(MUTED))
                        .hover(|s| s.bg(rgb(HOVER)).text_color(rgb(TEXT)))
                })
                .child(
                    div()
                        .w(px(18.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family("Segoe MDL2 Assets")
                        .text_size(px(15.))
                        .child(icon),
                )
                .pl(px(9.))
                .overflow_hidden()
                .when(self.plan.nav_w > 64., |d| {
                    d.child(
                        div()
                            .flex_none()
                            .opacity(((self.plan.nav_w - 64.) / 48.).clamp(0., 1.))
                            .child(label),
                    )
                })
                .when(self.plan.nav_w < 100., |d| d.hint(&self.hints, label))
                .on_click(cx.listener(move |app, _, window, cx| app.choose(choice, window, cx)))
        };
        let page = |i: usize, icon| {
            item(
                i,
                icon,
                LABELS[i],
                self.page == PAGES[i] && !heat,
                Choice::Page(PAGES[i]),
            )
        };
        div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .p(px(6.))
            .bg(rgb(0x12151b))
            .border_r(divider)
            .border_color(rgb(LINE))
            .child(page(0, "\u{e9d2}"))
            .child(item(
                6,
                "\u{e80a}",
                "热力图",
                heat,
                Choice::View(QuotaView::Heatmap),
            ))
            .child(div().my(px(5.)).h(divider).bg(rgb(LINE)))
            .child(page(1, "\u{e968}"))
            .child(page(2, "\u{eeda}"))
            .child(page(3, "\u{e7f4}"))
            .child(div().flex_1())
            .when(self.dev_mode, |d| d.child(page(5, "\u{e9d9}")))
            .child(page(4, "\u{e713}"))
            .child(item(
                7,
                if self.rail.collapsed {
                    "\u{e76c}"
                } else {
                    "\u{e76b}"
                },
                if self.plan.auto_collapsed_nav {
                    "固定收起"
                } else if self.rail.collapsed {
                    "展开导航"
                } else {
                    "收起导航"
                },
                false,
                Choice::Collapse,
            ))
    }

    fn dock(&self, window: &Window, cx: &Context<Self>) -> Div {
        let heat = self.view == QuotaView::Heatmap;
        let pager = self.lanes.order.len() > lanes::VISIBLE;
        let height = self.plan.tile_h;
        let [mode, preset, toggle] = CHART_SPANS;
        let overlay = self.view == QuotaView::Overlay;
        let cell = |id: usize, span, label: &str, on: bool, choice: Choice, tip: &str| {
            let disabled = matches!(choice, Choice::BucketSize(_)) && overlay;
            div()
                .id(("tile", id))
                .flex_none()
                .w(px(tile_width(span)))
                .h(px(height))
                .flex()
                .justify_center()
                .items_center()
                .rounded(px(4.))
                .bg(rgb(if on { ACTIVE_BG } else { PANEL }))
                .text_color(rgb(if on { ACCENT } else { TEXT }))
                .text_size(px(11.))
                .hint(&self.hints, tip.to_owned())
                .when(disabled, |d| d.opacity(0.45))
                .when(!disabled, |d| {
                    d.cursor_pointer()
                        .on_mouse_move(cursor_fx::track(&self.cursor, ("tile", id)))
                        .hover(|s| s.bg(rgb(HOVER)).text_color(rgb(ACCENT)))
                        .on_click(
                            cx.listener(move |app, _, window, cx| app.choose(choice, window, cx)),
                        )
                })
                .child(label.to_owned())
        };
        let row = || div().flex().gap(px(GAP_PX)).h(px(height)).flex_none();
        let mut first = row();
        let mut second = row();
        let mut third = row();
        if heat {
            first = first
                .child(cell(
                    30,
                    3,
                    "7天",
                    self.heat_hours == 168,
                    Choice::Hours(168),
                    "最近 7 天",
                ))
                .child(cell(
                    31,
                    3,
                    "30天",
                    self.heat_hours == 720,
                    Choice::Hours(720),
                    "最近 30 天",
                ));
            second = second.children([3, 0, 1, 2].map(|i| {
                let label = self.names.get(i).map_or("全部", String::as_str);
                cell(
                    50 + i,
                    1,
                    &label.chars().take(4).collect::<String>(),
                    self.pool == i,
                    Choice::Pool(i),
                    label,
                )
                .w(px((tile_width(6) - 3. * GAP_PX) / 4.))
            }));
            if self.floating_anomalies(window) {
                third = third.child(cell(
                    29,
                    2,
                    "异常事件",
                    self.show_anomalies,
                    Choice::Anomalies,
                    "显示或隐藏异常事件",
                ));
            } else {
                third = third.child(div().w(px(tile_width(2))));
            }
        } else {
            let modes = [
                (
                    AxisMode::ResetAlign,
                    "重置对齐",
                    "各池按各自 7 天重置周期对齐，右侧统一对齐重置时刻",
                ),
                (
                    AxisMode::ResetSplit,
                    "重置分离",
                    "各池按真实时间独立展示至下次重置",
                ),
                (
                    AxisMode::TimeAlign,
                    "时间对齐",
                    "所有泳道统一 7 天视野，当前时刻固定在第 6 天并随时间推进",
                ),
            ];
            first = first.children(
                modes
                    .into_iter()
                    .enumerate()
                    .map(|(i, (axis, label, tip))| {
                        cell(
                            26 + i,
                            mode,
                            label,
                            self.viewport.axis == axis,
                            Choice::Axis(axis),
                            tip,
                        )
                    }),
            );
            second = second.children(WINDOWS.into_iter().enumerate().map(|(i, (h, label))| {
                let tip = if h == 0 {
                    "显示全部历史记录".into()
                } else {
                    format!("显示最近 {label} 的记录")
                };
                cell(
                    30 + i,
                    preset,
                    if h == 0 { "全" } else { label },
                    self.viewport.preset() == Some(h),
                    Choice::Hours(h),
                    &tip,
                )
            }));
            let index = SIZES
                .iter()
                .position(|(size, _)| *size == self.bucket_options.density)
                .unwrap();
            let label = SIZES[index].1;
            let step = fmt_bucket_label(self.bucket_step());
            let (next, next_label) = SIZES[(index + 1) % SIZES.len()];
            let action = if overlay {
                "叠图下不可切换".into()
            } else {
                format!("点击切换至{next_label}")
            };
            third = third
                .child(cell(
                    43,
                    toggle,
                    label,
                    false,
                    Choice::BucketSize(next),
                    &format!("粒度 {label} · 步长 {step} · {action}"),
                ))
                .child(cell(
                    46,
                    toggle,
                    "5h",
                    self.bucket_options.show_5h,
                    Choice::Show5h,
                    "显示或隐藏 5h 参考线",
                ))
                .child(cell(
                    47,
                    toggle,
                    "Y轴",
                    self.bucket_options.auto_zoom,
                    Choice::AutoZoom,
                    if self.bucket_options.auto_zoom {
                        "Y 轴自适应 · 点击切换全量程"
                    } else {
                        "Y 轴全量程 · 点击切换自适应"
                    },
                ))
                .child(cell(
                    21,
                    toggle,
                    "叠图",
                    overlay,
                    Choice::View(if overlay {
                        QuotaView::Buckets
                    } else {
                        QuotaView::Overlay
                    }),
                    "切换叠图模式与独立泳道",
                ));
        }
        let span = if heat { 2 } else { toggle };
        third = third
            .child(cell(
                41,
                span,
                "明细",
                self.show_breakdown,
                Choice::Drawer,
                "展开或收起底部明细抽屉",
            ))
            .child(cell(
                40,
                span,
                "全窗",
                !self.cards_visible(),
                Choice::Full,
                "切换全窗绘图与侧栏卡片",
            ));
        div()
            .flex()
            .flex_col()
            .px(px(PAD_X))
            .py(px(GAP_PX))
            .gap(px(GAP_PX))
            .bg(rgb(CONTROL))
            .when(pager, |d| {
                let o = self.lanes.offset;
                d.child(
                    row()
                        .h(px(PAGER_HEIGHT))
                        .justify_center()
                        .child(
                            cell(36, 1, "‹", false, Choice::PageLanes(-1), "上一组泳道")
                                .h_full()
                                .when(o == 0, |d| d.opacity(0.4)),
                        )
                        .child(
                            div()
                                .w(px(tile_width(2)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(10.))
                                .child(format!("{}–{}", o + 1, o + self.lanes.visible().len())),
                        )
                        .child(
                            cell(37, 1, "›", false, Choice::PageLanes(1), "下一组泳道")
                                .h_full()
                                .when(self.lanes.shift(1) == o, |d| d.opacity(0.4)),
                        ),
                )
            })
            .child(first)
            .child(second)
            .child(third)
    }
    pub(super) fn header(&self, window: &Window, cx: &Context<Self>) -> Div {
        let bar = div().flex().items_center().gap(px(5.)).overflow_hidden();
        let filters = || {
            group().children([3, 0, 1, 2].map(|i| {
                self.button(
                    50 + i,
                    self.names
                        .get(i)
                        .map_or("全部", String::as_str)
                        .chars()
                        .take(4)
                        .collect::<String>(),
                    self.pool == i,
                    Choice::Pool(i),
                    cx,
                )
            }))
        };

        match self.page {
            Page::Quota => self.dock(window, cx),
            Page::Mesh => bar.child(
                group().children(["turbo", "low_bw", "eco"].into_iter().enumerate().map(
                    |(i, m)| {
                        self.button(
                            60 + i,
                            m,
                            self.live.peer_sync_mode.as_deref() == Some(m),
                            Choice::Peer(m),
                            cx,
                        )
                    },
                )),
            ),
            Page::Models => bar.child(filters()),
            Page::Components => bar.children(
                ["原版液态卡片", "纯文字极简省电风 T3"]
                    .into_iter()
                    .enumerate()
                    .map(|(i, m)| {
                        self.button(70 + i, m, self.preview == i, Choice::Preview(i), cx)
                    }),
            ),
            Page::Settings => bar,
            Page::Diagnostics => bar
                .child(self.button(81, "FPS HUD", self.dev_hud, Choice::Hud, cx))
                .child(self.button(82, "刷新诊断包", false, Choice::Fetch, cx)),
        }
    }
    pub(super) fn pace_button(&self, i: usize, cx: &Context<Self>) -> Div {
        let enabled = self.rtt.is_some() && self.pending_pace.is_none();
        let mut label = crate::forecast::label(self.live.pace_window_sec.unwrap_or(300));
        if self.pending_pace.is_some() {
            label.push('…')
        } else if enabled {
            label.push_str(" ▾")
        }
        let tag = div()
            .id(("pace-window", i))
            .w(px(layout_plan::PACE))
            .h(px(layout_plan::PACE_HEIGHT))
            .line_height(px(layout_plan::PACE_HEIGHT))
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .px(px(3.))
            .rounded(px(3.))
            .bg(rgb(CONTROL))
            .text_size(px(10.))
            .text_color(rgb(if enabled { ACCENT } else { MUTED }))
            .child(label)
            .when(enabled, |d| {
                d.cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|app, _, w, c| {
                        c.stop_propagation();
                        app.choose(Choice::Menu(Menu::Pace), w, c)
                    }))
            });
        div().flex_none().child(tag)
    }
    pub(super) fn popup(&self, menu: Menu, cx: &Context<Self>) -> Div {
        let popup = div()
            .absolute()
            .occlude()
            .flex()
            .flex_col()
            .p(px(6.))
            .gap(px(3.))
            .w(px(140.))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(LINE))
            .bg(rgb(PANEL));
        if let Some(r) = self.plan.popup_rect.filter(|_| menu == Menu::Pace) {
            return popup
                .left(px(r.x))
                .top(px(r.y))
                .w(px(r.w))
                .h(px(r.h))
                .line_height(px(16.))
                .p(px(12.))
                .gap(px(8.))
                .text_size(px(12.))
                .text_color(rgb(TEXT))
                .child("消耗预测窗口")
                .child(self.pace_controls(9010, cx))
                .child("━━ 窗口预测    ┄┄ 长期趋势")
                .child(
                    div()
                        .text_color(rgb(MUTED))
                        .child("全部泳道同步 · 影响续航和配速"),
                );
        }
        popup
            .bottom(px(STATUS_HEIGHT + 2.))
            .right(px(12.))
            .children(
                Mode::ALL.into_iter().enumerate().map(|(i, m)| {
                    self.button(110 + i, m.label(), self.mode == m, Choice::Mode(m), cx)
                }),
            )
    }
    pub(super) fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mut side = div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(self.plan.hud_w))
            .overflow_hidden()
            .rounded(px(10.))
            .bg(rgb(PANEL))
            .child(fps_monitor(window, cx))
            .child(div().flex_1());
        let h = f32::from(window.viewport_size().height);
        let (obs_fps, avg_ms, p95_ms) = self.paint_meter.borrow().stats(Instant::now());
        side = side.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .px(px(14.))
                .pt(px(10.))
                .child(
                    div()
                        .text_color(rgb(TEXT))
                        .text_size(px(11.))
                        .child("画布实测重绘"),
                )
                .child(stat("实测 FPS", format!("{obs_fps:.0} Hz")))
                .child(stat(
                    "平均帧间隔",
                    avg_ms.map_or("—".into(), |v| format!("{v:.2} ms")),
                ))
                .child(stat(
                    "P95 帧间隔",
                    p95_ms.map_or("—".into(), |v| format!("{v:.2} ms")),
                )),
        );
        #[cfg(debug_assertions)]
        if self.dev_hud {
            let [paint, present] = self.client_cursor.latency_us();
            let row = |label, [a, b, c]: [u64; 3]| stat(label, format!("{a}/{b}/{c}"));
            side = side.child(
                div()
                    .px(px(10.))
                    .pt(px(6.))
                    .text_size(px(10.))
                    .text_color(rgb(ACCENT))
                    .child("输入延迟 μs · P50/95/99")
                    .child(row("绘制", paint))
                    .child(row("提交", present)),
            );
        }
        if self.dev_hud && h >= 660. {
            let m = self.wand_metrics.get();
            let idle = self.view == QuotaView::Heatmap
                || (m.velocity == 0. && m.acceleration == 0. && m.jerk == 0.);
            let value = |v: f32| {
                if idle {
                    "—".into()
                } else {
                    format!("{v:.1}")
                }
            };
            side = side.child(
                div()
                    .flex()
                    .flex_col()
                    .px(px(14.))
                    .pt(px(8.))
                    .gap(px(2.))
                    .child(
                        div()
                            .text_color(rgb(ACCENT))
                            .text_size(px(11.))
                            .child("游标动力学"),
                    )
                    .child(stat("速度 v (px/s)", value(m.velocity)))
                    .child(stat("加速度 a (k/s²)", value(m.acceleration / 1e3)))
                    .child(stat("加加速度 j (M/s³)", value(m.jerk / 1e6))),
            );
        }
        if h >= 615. {
            let data = self.telemetry.as_ref();
            let value = |f: fn(&Telemetry) -> String| data.map_or("—".into(), f);
            side = side.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(if h < 740. { 3. } else { 8. }))
                    .px(px(14.))
                    .py(px(if h < 740. { 7. } else { 14. }))
                    .child(
                        div()
                            .text_color(rgb(ACCENT))
                            .text_size(px(11.))
                            .child("节点遥测"),
                    )
                    .child(stat("WAL", value(|t| bytes(t.storage.wal_size_bytes))))
                    .child(stat(
                        "压缩归档",
                        value(|t| bytes(t.storage.archive_total_compressed_bytes)),
                    ))
                    .child(stat(
                        "有拟合记录的模型",
                        value(|t| {
                            format!(
                                "{}/{}",
                                t.fitting
                                    .models
                                    .iter()
                                    .filter(|m| m.step_count.unwrap_or(0) > 0)
                                    .count(),
                                t.fitting.models.len()
                            )
                        }),
                    ))
                    .child(stat(
                        "速率窗口",
                        self.live
                            .pace_window_sec
                            .map_or("—".into(), |s| format!("{s} s")),
                    )),
            );
        }
        side.child(
            div()
                .px(px(12.))
                .pb(px(12.))
                .text_color(rgb(MUTED))
                .text_size(px(11.))
                .child("右键 HUD 切换实测 / MAX FPS"),
        )
    }

    pub(super) fn status(&self, cx: &Context<Self>) -> Div {
        let node = self.telemetry.as_ref().map(|t| &t.node);
        // The React footer counts configured links, not every discovered peer.
        let (online, total) = self.telemetry.as_ref().map_or_else(
            || (self.live.online_peers(), self.live.peers.len()),
            |t| {
                (
                    t.links.iter().filter(|l| l.online == Some(true)).count(),
                    t.links.len(),
                )
            },
        );
        let name = node
            .map(|n| n.display_name.as_str())
            .filter(|s| !s.is_empty())
            .or(self.live.node_id.as_deref())
            .unwrap_or("—")
            .to_string();
        let cipher = node
            .map(|n| n.e2ee_cipher.as_str())
            .unwrap_or_default()
            .to_string();
        div()
            .h(px(STATUS_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .px(px(10.))
            .gap(px(8.))
            .overflow_hidden()
            .text_size(px(11.))
            .font_family(MONO)
            .text_color(rgb(0x7d8799))
            .bg(rgb(0x101318))
            .border_t_1()
            .border_color(rgb(LINE))
            .child(dot(if self.rtt.is_some() {
                COLORS[1]
            } else {
                COLORS[2]
            }))
            .child(
                div()
                    .max_w(px(180.))
                    .truncate()
                    .text_color(rgb(0xc6cedd))
                    .child(name),
            )
            .child("IPC · 零端口")
            .child(format!("{}/{} 在线", online, total))
            .when_some(self.rtt, |d, v| d.child(format!("IPC {v:.1} ms")))
            .when(self.dev_mode, |d| {
                d.child(self.button(90, "HUD", self.dev_hud, Choice::Hud, cx))
            })
            .when(self.history.truncated == Some(true), |d| {
                d.child("事件已截断")
            })
            .when(
                self.live.reset_radar.mode != "off"
                    && (!self.live.reset_radar.healthy || self.live.reset_radar.stale),
                |d| {
                    d.child(
                        self.button(
                            92,
                            if self.live.reset_radar.stale {
                                "预告已过期"
                            } else {
                                "预告源异常"
                            },
                            false,
                            Choice::Radar(pages::radar::Action::Settings),
                            cx,
                        )
                        .h(px(20.))
                        .bg(rgb(0x453319))
                        .text_color(rgb(ACCENT)),
                    )
                },
            )
            .child(div().min_w_0().truncate().child(self.notice))
            .when(self.history_error, |d| d.child("历史刷新失败"))
            .child(div().flex_1())
            .child(div().min_w_0().truncate().child(cipher))
            .child(format!("v{}", self.version()))
            .child(self.button(
                91,
                format!("●  {}  ▾", self.mode.label()),
                false,
                Choice::Menu(Menu::Performance),
                cx,
            ))
    }
}
