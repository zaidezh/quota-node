use super::*;
mod components;
mod diagnostics;
pub(super) mod mesh;
mod models;
pub(super) mod onboarding;
pub(super) mod radar;
pub(super) mod settings;
mod settings_index;
pub(super) mod updater;

pub(super) fn stamp(t: f64) -> String {
    chrono::DateTime::from_timestamp(t as i64, 0).map_or("—".into(), |dt| {
        dt.with_timezone(&Local).format("%m/%d %H:%M").to_string()
    })
}
fn num(n: Option<f64>) -> String {
    n.map_or("—".into(), |v| format!("{v:.2}"))
}
fn count(n: Option<u64>) -> String {
    n.map_or("—".into(), |v| v.to_string())
}
fn flag(n: Option<bool>) -> &'static str {
    match n {
        Some(true) => "开",
        Some(false) => "关",
        None => "—",
    }
}
fn row() -> Div {
    div().flex().items_center().gap(px(10.)).flex_none()
}
fn col() -> Div {
    div().flex().flex_col().gap(px(9.)).min_w_0().min_h_0()
}
fn card(title: impl Into<SharedString>) -> Div {
    col()
        .flex_1()
        .p(px(14.))
        .rounded(px(10.))
        .border_1()
        .border_color(rgb(LINE))
        .bg(rgb(PANEL))
        .child(
            div()
                .text_color(rgb(TEXT))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
}
fn field(width: f32, text: impl Into<SharedString>) -> Div {
    div()
        .w(px(width))
        .flex_none()
        .truncate()
        .font_family(MONO)
        .child(text.into())
}
fn line() -> Div {
    row()
        .py(px(9.))
        .border_b_1()
        .border_color(rgb(LINE))
        .hover(|s| s.bg(rgb(HOVER)))
}
pub(super) fn meter(f: f64, c: u32) -> Div {
    div().h(px(4.)).rounded_full().bg(rgb(LINE)).child(
        div()
            .h_full()
            .rounded_full()
            .w(relative(f.clamp(0., 1.) as f32))
            .bg(rgb(c)),
    )
}
impl QuotaGpuiApp {
    pub(super) fn page_body(&self, scale: f32, cx: &Context<Self>) -> Div {
        let empty = Telemetry::default();
        let t = self.telemetry.as_ref().unwrap_or(&empty);
        let content = match self.page {
            Page::Mesh => self.mesh(t, cx),
            Page::Models => self.models(t, cx),
            Page::Components => self.components(scale, cx),
            Page::Settings => self.settings(t, cx),
            Page::Diagnostics => self.diagnostics(t, cx),
            Page::Quota => div(),
        };
        if matches!(self.page, Page::Diagnostics | Page::Settings) {
            return content;
        }
        div().flex_1().min_h_0().child(
            div()
                .id(("page", self.page as usize))
                .size_full()
                .overflow_y_scroll()
                .child(content),
        )
    }
    pub(super) fn anomaly_panel(&self, cx: &Context<Self>) -> Div {
        card("异常事件")
            .flex()
            .flex_col()
            .min_h_0()
            .flex_none()
            .w(px(270.))
            .h_full()
            .child(
                div()
                    .id("anomaly-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pb(px(6.))
                    .when(self.anomalies.is_empty(), |d| d.child("暂无异常"))
                    .children(self.anomalies.iter().enumerate().map(|(i, (t, title))| {
                        let t = *t;
                        col()
                            .id(("anomaly", i))
                            .on_mouse_move(cursor_fx::track(&self.cursor, ("anomaly", i)))
                            .cursor_pointer()
                            .py(px(7.))
                            .border_b_1()
                            .border_color(rgb(LINE))
                            .hover(|s| s.bg(rgb(LINE)))
                            .child(field(210., stamp(t)).text_color(rgb(MUTED)))
                            .child(title.clone())
                            .on_click(cx.listener(move |app, _, window, cx| {
                                app.choose(Choice::Focus(t - 5400., t + 5400.), window, cx)
                            }))
                    })),
            )
    }
}

const SURFACE: u32 = 0x15181e;
const SUB: u32 = 0x9aa3b2;
const FAINT: u32 = 0x7d8799;
const GREEN: u32 = COLORS[1];
const RED: u32 = 0xff897e;
fn control(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    cx: &Context<QuotaGpuiApp>,
    action: impl Fn(&mut QuotaGpuiApp, &mut Window, &mut Context<QuotaGpuiApp>) + 'static,
) -> Stateful<Div> {
    let id = id.into();
    div()
        .on_mouse_move(cursor_fx::page_target(cx, &id))
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .rounded(px(4.))
        .h(px(26.))
        .px(px(9.))
        .border_1()
        .border_color(rgb(if active { 0x705931 } else { LINE_STRONG }))
        .bg(rgb(if active { 0x342f23 } else { 0x1d2129 }))
        .text_size(px(11.5))
        .text_color(rgb(if active { ACCENT } else { 0xc6cedd }))
        .hover(|s| s.bg(rgb(HOVER)).text_color(rgb(TEXT)))
        .child(label.into())
        .on_click(cx.listener(move |a, _, w, c| {
            action(a, w, c);
            c.notify()
        }))
}
fn panel() -> Div {
    col()
        .gap_0()
        .rounded(px(6.))
        .bg(rgb(SURFACE))
        .border_1()
        .border_color(rgb(LINE))
        .overflow_hidden()
}
fn heading(label: &'static str) -> Div {
    row()
        .justify_between()
        .h(px(43.))
        .px(px(14.))
        .border_b_1()
        .border_color(rgb(LINE))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0xd7dce6))
                .child(label),
        )
}
fn badge(label: impl Into<SharedString>, color: u32) -> Div {
    div()
        .flex_none()
        .px(px(6.))
        .py(px(2.))
        .rounded(px(3.))
        .text_size(px(10.5))
        .text_color(rgb(color))
        .bg(rgba((color << 8) | 0x18))
        .child(label.into())
}
fn foot(left: impl Into<SharedString>, right: impl Into<SharedString>) -> Div {
    row()
        .justify_between()
        .text_size(px(11.))
        .text_color(rgb(FAINT))
        .child(left.into())
        .child(right.into())
}
fn hero(
    title: &'static str,
    value: String,
    unit: impl Into<SharedString>,
    color: u32,
    footer: Div,
    tag: Option<Div>,
) -> Div {
    let glow = match title {
        "载荷压缩率" | "归档压缩率" => Some(color),
        _ => None,
    };
    panel()
        .relative()
        .when_some(glow, |d, tone| {
            d.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        let r = Rect::from(bounds);
                        let mut p = Painter { window, cx };
                        for i in 1..=18 {
                            let f = i as f32 / 18.;
                            let width = r.w * f;
                            p.rect_alpha(
                                Rect::new(r.x + (r.w - width) / 2., r.y - 60. * f, width, 120. * f),
                                60. * f,
                                tone,
                                0.004,
                            );
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
        })
        .flex_1()
        .p(px(14.))
        .h(px(114.))
        .justify_between()
        .child(
            row()
                .justify_between()
                .text_size(px(11.))
                .text_color(rgb(SUB))
                .child(title)
                .children(tag),
        )
        .child(
            row()
                .gap(px(6.))
                .items_baseline()
                .font_family(MONO)
                .child(
                    div()
                        .truncate()
                        .text_size(px(if value.len() > 6 { 24. } else { 32. }))
                        .line_height(px(35.))
                        .font_weight(FontWeight::BOLD)
                        .child(value),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(rgb(color))
                        .child(unit.into()),
                ),
        )
        .child(footer)
}
fn bytes(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=1048575 => format!("{:.1} KB", n as f64 / 1024.),
        _ => format!("{:.2} MB", n as f64 / 1048576.),
    }
}
fn fixed(n: Option<f64>, digits: usize, unit: &str) -> String {
    n.map_or_else(|| "—".into(), |v| format!("{v:.digits$}{unit}"))
}
fn table_row(header: bool) -> Div {
    line()
        .gap(px(6.))
        .px(px(12.))
        .py(px(8.))
        .text_size(px(11.5))
        .font_family(MONO)
        .text_color(rgb(0xc6cedd))
        .when(header, |d| {
            d.bg(rgb(0x12151b))
                .font_family(UI)
                .text_size(px(11.))
                .text_color(rgb(FAINT))
        })
}
fn cell(text: impl Into<SharedString>) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .text_right()
        .truncate()
        .child(text.into())
}
fn table_head(labels: &[&'static str]) -> Div {
    table_row(true).children(
        labels
            .iter()
            .enumerate()
            .map(|(i, s)| cell(*s).when(i == 0, |d| d.text_left())),
    )
}
fn empty(label: &'static str) -> Div {
    div()
        .text_center()
        .py(px(20.))
        .text_color(rgb(FAINT))
        .child(label)
}
