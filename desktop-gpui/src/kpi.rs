use crate::layout_plan::{CORE, Capacity};
use crate::{
    ipc::{Live, Pool},
    paint::*,
};
use gpui_kit::{prelude::FluentBuilder, *};

#[derive(Clone, Copy, PartialEq)]
pub enum Density {
    Normal,
    Compact,
    Hidden,
}
impl Density {
    pub const ALL: [Self; 3] = [Self::Normal, Self::Compact, Self::Hidden];
}
const GREEN: u32 = 0x3dd598;
const WARM: u32 = 0xe58e52;
const LABEL: u32 = 0x7d8799;
const VALUE: u32 = 0xc6cedd;
pub fn exhausted(v: f64) -> bool {
    ((v.max(0.) * 100000.).round() + 5.).div_euclid(10.) <= 50.
}
pub fn credits_mode(p: &Pool) -> bool {
    p.credits_mode
        .unwrap_or_else(|| p.rem_pct.is_some_and(exhausted) && p.credits.is_some_and(|v| v > 0.))
}
fn duration(h: Option<f64>) -> String {
    let Some(h) = h.filter(|h| h.is_finite() && *h > 0.) else {
        return "未激活".into();
    };
    let m = (h.fract() * 60.).round() as u64;
    let h = h as u64;
    if h >= 24 {
        format!("{}天 {}小时", h / 24, h % 24)
    } else if h > 0 {
        format!("{h}小时 {m}分")
    } else {
        format!("{}分", m.max(1))
    }
}
fn age(now: f64, t: Option<f64>) -> String {
    let Some(t) = t.filter(|t| *t > 0.) else {
        return String::new();
    };
    let s = (now - t).max(0.) as u64;
    if s < 60 {
        format!(" · {s}s")
    } else if s < 3600 {
        format!(" · {}m", s / 60)
    } else {
        format!(" · {}h", s / 3600)
    }
}
fn credit_summary(v: f64) -> String {
    if v < 0.05 {
        "0cr/h".into()
    } else if v >= 10000. {
        format!("{:.1}kcr/h", (v / 100.).round() / 10.)
    } else if v >= 10. {
        format!("{}cr/h", v.round())
    } else {
        format!("{:.1}cr/h", (v * 10.).round() / 10.)
    }
}
fn burn(v: f64, cr: bool, pending: bool) -> (String, bool) {
    if v >= if cr { 0.05 } else { 0.005 } {
        (
            if cr {
                format!("-{}", credit_summary(v))
            } else {
                format!("-{v:.2}%/h")
            },
            true,
        )
    } else if pending {
        ("···".into(), true)
    } else {
        (if cr { "0cr/h" } else { "0.00%/h" }.into(), false)
    }
}
fn uncertainty(p: &Pool, cr: bool) -> Option<String> {
    p.est_uncertainty_pct
        .filter(|u| !cr && *u > 0.004)
        .map(|u| format!("±{u:.2}%"))
}
fn pace_colors(r: f64) -> (u32, u32) {
    if r <= 0.95 {
        (0x172a26, GREEN)
    } else if r <= 1.35 {
        (0x2e291b, ACCENT)
    } else {
        (0x30241d, WARM)
    }
}
fn advice(r: f64) -> Option<(String, u32, u32)> {
    if r > 1.05 {
        Some((
            format!("降速 -{}%", ((1. - 1. / r) * 100.).round().min(99.)),
            0x30241d,
            WARM,
        ))
    } else if r > 0. && r <= 0.95 {
        Some((
            format!("可扩 +{}%", ((1. / r - 1.) * 100.).round().min(999.)),
            0x172a26,
            GREEN,
        ))
    } else {
        None
    }
}
fn strong(v: String, c: u32) -> Div {
    div()
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(c))
        .child(v)
}
fn pill(label: impl Into<SharedString>, bg: u32, ink: u32) -> Div {
    div()
        .flex_none()
        .rounded(px(4.))
        .px(px(5.))
        .text_size(px(10.5))
        .line_height(px(15.))
        .bg(rgb(bg))
        .text_color(rgb(ink))
        .child(label.into())
}
fn line(height: f32) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .h(px(height))
        .line_height(px(height))
}

pub struct CardLayout {
    pub capacity: Capacity,
    pub horizontal: bool,
    pub density: Density,
}

fn metric(p: &Pool, cr: bool, show_equiv: bool, now: f64) -> String {
    if cr {
        return p
            .credits_equiv_pct
            .filter(|_| show_equiv)
            .map(|v| format!("≈ {v:.1}%"))
            .unwrap_or_default();
    }
    let mut label = p
        .server_rem_int
        .map(|v| format!("表显 {v:.0}%{}", age(now, p.last_anchor_ts)))
        .unwrap_or_default();
    if let Some(v) = p.window_5h_pct {
        if !label.is_empty() {
            label.push_str("  ");
        }
        label.push_str(&format!("5h {v:.0}%"));
    }
    label
}
fn notice(live: &Live, i: usize) -> Option<String> {
    live.reset_radar
        .active_windows
        .iter()
        .find(|n| n.matches_pool(i) && n.window().is_some())
        .map(|n| n.window_details())
}
fn stamp(t: f64) -> String {
    chrono::DateTime::from_timestamp(t as i64, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%m/%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}
fn cycle(f: crate::forecast::Lane, now: f64) -> Option<(String, f64)> {
    let end = f.reset?;
    let start = end - crate::chart_canvas::WEEK;
    if !(start..end).contains(&now) {
        return None;
    }
    Some((
        format!("{} → {}", stamp(start), stamp(end)),
        (now - start) / crate::chart_canvas::WEEK,
    ))
}
fn projection(p: crate::forecast::Projection, cr: bool) -> (String, String) {
    let rate = match p.rate {
        None => "—".into(),
        Some(v) if cr => credit_summary(v),
        Some(v) => format!("{v:.2}%/h"),
    };
    let eta = match (p.rate, p.eta) {
        (Some(0.), _) => "∞".into(),
        (_, Some(h)) if h <= 0. => "已耗尽".into(),
        (_, Some(h)) => duration(Some(h)),
        _ => "—".into(),
    };
    (rate, eta)
}

#[derive(Default)]
struct Models<'a> {
    calls: usize,
    families: Vec<(&'a str, usize, f64)>,
    total: f64,
    cloud: bool,
}
impl<'a> Models<'a> {
    fn new(h: &'a crate::ipc::History, i: usize, (a, b): (f64, f64)) -> Self {
        let idx = h.totals();
        let mut families: Vec<_> = idx.seconds[i]
            .iter()
            .filter_map(|(name, t)| {
                let (calls, seconds) = t.range(a, b, true);
                (calls > 0).then_some((name.as_str(), calls, seconds))
            })
            .collect();
        families.sort_unstable_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(b.0)));
        Self {
            calls: idx.known[i].range(a, b, true).0,
            total: families.iter().map(|f| f.2).sum(),
            families,
            cloud: idx.unlinked[i].range(a, b, true).1 > 0.,
        }
    }
    fn other(&self) -> Option<(usize, f64)> {
        let tail = self.families.get(3..)?;
        (!tail.is_empty()).then(|| (tail.len(), tail.iter().map(|f| f.2).sum()))
    }
    fn summary(&self) -> String {
        let mut label = format!("{}次", self.calls);
        for (name, n, _) in &self.families {
            label.push_str(&format!("  {name} {n}"));
        }
        if self.cloud {
            label.push_str("  未关联云端消耗");
        }
        label
    }
}
fn text_cell(s: impl Into<SharedString>) -> Div {
    div().min_w_0().truncate().child(s.into())
}
fn meter(label: &str, f: f64, c: u32, width: f32) -> Div {
    line(18.)
        .child(text_cell(label.to_owned()).flex_1().text_color(rgb(VALUE)))
        .child(
            div()
                .flex_none()
                .w(px(width))
                .h(px(3.))
                .bg(rgb(LINE))
                .child(
                    div()
                        .h_full()
                        .w(relative(f.clamp(0., 1.) as f32))
                        .bg(rgb(c)),
                ),
        )
        .child(
            div()
                .flex_none()
                .font_family(MONO)
                .w(px(34.))
                .text_right()
                .child(format!("{:.0}%", f * 100.)),
        )
}
fn model_rows(
    mut card: Stateful<Div>,
    models: &Models,
    expanded: bool,
    accent: u32,
) -> Stateful<Div> {
    let mut legend = line(18.).gap(px(4.)).text_size(px(10.)).overflow_hidden();
    if expanded {
        legend = legend.child("模型耗时").child(div().flex_1());
    }
    legend = legend.child(
        div()
            .flex_none()
            .text_color(rgb(VALUE))
            .child(format!("{}次", models.calls)),
    );
    if models.cloud {
        legend = legend.child(div().flex_none().text_color(rgb(0xf472b6)).child("未关联"));
    }
    if !expanded {
        for &(name, _, _) in models.families.iter().take(3) {
            legend = legend
                .child(
                    div()
                        .flex_none()
                        .size(px(6.))
                        .rounded_full()
                        .bg(rgb(crate::ipc::family_color(name))),
                )
                .child(text_cell(name.to_owned()));
        }
        if let Some((n, _)) = models.other() {
            legend = legend.child(div().flex_none().child(format!("+{n}")));
        }
        return card.child(legend);
    }
    card = card.child(legend);
    if models.total > 0. {
        for &(name, _, seconds) in models.families.iter().take(3) {
            card = card.child(meter(name, seconds / models.total, accent, 54.));
        }
        if let Some((n, seconds)) = models.other() {
            card = card.child(meter(
                &format!("其他 +{n}"),
                seconds / models.total,
                MUTED,
                54.,
            ));
        }
    }
    card
}

pub fn strip(
    live: &Live,
    names: &[String; 3],
    layout: CardLayout,
    lanes: &crate::lanes::LaneWindow,
    scope: Option<(&crate::ipc::History, crate::chart_canvas::Viewport)>,
    reorder: impl Fn(usize) -> Div,
    pace_button: impl Fn(usize) -> Div,
    online: bool,
    alerts: &crate::settings_store::QuotaAlerts,
    forecast: [Option<String>; 3],
) -> Div {
    let level = if layout.density == Density::Compact {
        layout.capacity.level.min(2)
    } else {
        layout.capacity.level
    };
    let spacious = level == 8;
    let [heading_h, hero_h, burn_h, eta_h, reset_h] = CORE;
    let (hero_h, font) = if spacious { (34., 28.) } else { (hero_h, 22.) };
    let now = chrono::Local::now().timestamp_millis() as f64 / 1000.;
    let domains = scope.map(|(h, v)| (h, v.domains(h)));
    let mut row = div().flex().flex_col().gap(px(crate::lanes::GAP));
    let pools = [&live.codex, &live.gemini, &live.claude_agy];
    for (slot, id, source) in lanes.slots() {
        let Some(i) = source else {
            row = row.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .bg(rgb(PANEL))
                    .px(px(crate::layout_plan::INSET))
                    .child(
                        line(heading_h)
                            .justify_between()
                            .child(text_cell(id.0.clone()))
                            .child(reorder(slot)),
                    )
                    .child("暂无数据"),
            );
            continue;
        };
        let p = pools[i];
        let cr = i == 0 && credits_mode(p);
        let accent = if cr { 0xf59e0b } else { COLORS[i] };
        let (remaining, rate, r1, r6, unit) = if cr {
            (
                p.credits,
                p.credits_rate_live,
                p.credits_rate_1h,
                p.credits_rate_6h,
                "cr",
            )
        } else {
            (p.rem_pct, p.rate_live, p.rate_1h, p.rate_6h, "%")
        };
        let empty = if cr {
            remaining.unwrap_or_default() <= 0.005
        } else {
            remaining.is_some_and(exhausted) && p.credits.unwrap_or_default() <= 0.005
        };
        let seconds = live.pace_window_sec.unwrap_or(300);
        let prediction = crate::forecast::Lane::new(p, cr, seconds, live.t.unwrap_or(now));
        let eta = prediction.and_then(|f| f.window.eta);
        let runway = eta;
        let reset = prediction
            .and_then(|f| f.reset)
            .map(|t| (t - live.t.unwrap_or(now)) / 3600.)
            .or(p.hours_until_reset);
        let danger = empty || prediction.is_some_and(|f| f.window.before == Some(true));
        let ratio = prediction.and_then(|f| f.window.ratio);
        let local = p.active_count.unwrap_or_else(|| live.active_count(i));
        let peer = p.peer_active_count.unwrap_or_default();
        let active = local.saturating_add(peer);
        let (burn, burning) = burn(
            rate.unwrap_or_default(),
            cr,
            p.in_flight.unwrap_or_default() > 0 || cr && p.peer_in_flight.unwrap_or_default() > 0,
        );
        let micro = if cr {
            None
        } else if let Some(v) = p.rate_cloud.filter(|v| *v >= 0.005) {
            Some((format!("☁ 未关联 -{v:.2}%/h"), 0xf472b6))
        } else if let Some(v) = p.rate_peer.filter(|v| *v >= 0.005) {
            Some((format!("联动 -{v:.2}%/h"), 0xa896f5))
        } else if p.peer_in_flight.unwrap_or_default() > 0 {
            Some(("联动 ···".into(), 0xa896f5))
        } else {
            None
        };
        let hero = match remaining {
            None => if cr { "--" } else { "--.--" }.into(),
            Some(n) if cr && n >= 1_000_000. => format!("{:.2}M", n / 1_000_000.),
            Some(n) if cr && n >= 100. => n.round().to_string(),
            Some(n) if cr && n >= 10. => format!("{:.1}", (n * 10.).round() / 10.),
            Some(n) => format!(
                "{:.2}",
                if cr {
                    (n.max(0.) * 100.).round() / 100.
                } else {
                    n
                }
            ),
        };
        let progress = if cr {
            if remaining.unwrap_or_default() > 0. {
                1.
            } else {
                0.
            }
        } else {
            (remaining.unwrap_or_default() / 100.).clamp(0., 1.)
        };
        let tag = if cr { "CR" } else { ["GPT", "GEM", "CLD"][i] };
        let cap = !cr && alerts.binding_cap_projection && weekly_binding_cap(p);
        let error = uncertainty(p, cr).unwrap_or_default();
        let speed = ratio.map(|r| {
            let suffix = eta
                .filter(|h| *h > 0. && r > 0.95)
                .map_or(String::new(), |h| {
                    if h < 1. {
                        format!(" · {}m", (h * 60.).round().max(1.))
                    } else if h < 10. {
                        format!(" · {h:.1}h")
                    } else {
                        format!(" · {}h", h.round())
                    }
                });
            (format!("{r:.2}×{suffix}"), pace_colors(r))
        });
        let runway = if empty {
            "已耗尽".into()
        } else if runway.is_none() {
            if prediction.is_some_and(|f| f.window.rate == Some(0.)) {
                "∞".into()
            } else {
                "—".into()
            }
        } else {
            duration(runway)
        };
        let advice = ratio.filter(|_| !empty).and_then(advice);
        let rates = [("1h", r1), ("6h", r6)]
            .into_iter()
            .filter_map(|(label, v)| {
                let v = v?;
                let value = if cr {
                    credit_summary(v)
                } else {
                    format!("{v:.2}")
                };
                Some(format!("{label} {value}"))
            })
            .collect::<Vec<_>>()
            .join("     ");
        let metric = metric(p, cr, alerts.show_credits_equiv_pct, now);
        let countdown = if online {
            format!("◷ 重置 {}", duration(reset))
        } else {
            "离线缓存".into()
        };
        // The cached KPI section reads prefix sums only, never raw bucket events.
        let models = domains.map(|(history, domains)| Models::new(history, i, domains[i]));
        let cycle = prediction.and_then(|f| cycle(f, live.t.unwrap_or(now)));
        let window = notice(live, i);
        let tip = [
            cycle.as_ref().map(|v| v.0.clone()).unwrap_or_default(),
            models.as_ref().map(Models::summary).unwrap_or_default(),
            window.clone().unwrap_or_default(),
            format!(
                "{}  {tag}  ×{active}  {}",
                names[i],
                forecast[i].as_deref().unwrap_or_default()
            ),
            format!("{hero}{unit}  {error}   {burn}"),
            speed.as_ref().map(|v| v.0.clone()).unwrap_or_default(),
            micro.as_ref().map(|v| v.0.clone()).unwrap_or_default(),
            format!(
                "续航 {runway}  {}",
                advice.as_ref().map_or("", |v| v.0.as_str())
            ),
            prediction.map_or(String::new(), |f| {
                format!(
                    "{} {}\n{} {}",
                    f.titles()[0],
                    f.window.eta_text(live.t.unwrap_or(now)),
                    f.titles()[1],
                    f.trend.eta_text(live.t.unwrap_or(now))
                )
            }),
            rates.clone(),
            metric.clone(),
            countdown.clone(),
            if cap {
                "5h 0% (周池受限)"
            } else if cr {
                "周池已尽"
            } else {
                ""
            }
            .into(),
        ]
        .into_iter()
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        let heading = line(heading_h)
            .gap(px(3.))
            .overflow_hidden()
            .child(
                div()
                    .size(px(7.))
                    .flex_none()
                    .rounded_full()
                    .bg(rgb(if burning { ACCENT } else { accent })),
            )
            .child(
                strong(names[i].clone(), TEXT)
                    .text_size(px(12.))
                    .min_w_0()
                    .truncate(),
            )
            .when(active == 0 || forecast[i].is_none(), |d| {
                d.child(div().font_family(MONO).flex_none().child(tag))
            })
            .when(active > 0, |d| {
                d.child(pill(
                    if active > 99 {
                        "×99+".into()
                    } else {
                        format!("×{active}")
                    },
                    0x172a26,
                    GREEN,
                ))
            })
            .child(div().flex_1().min_w_0())
            .when_some(forecast[i].as_deref(), |d, v| {
                let (bg, ink) = if v == crate::taskbar::ForecastBadge::VerifiedLanded.label() {
                    (0x172a26, GREEN)
                } else {
                    (0x362d20, ACCENT)
                };
                d.child(pill(v.to_owned(), bg, ink).max_w(px(78.)).truncate())
            })
            .child(reorder(slot));
        let mut content_h = if level == layout.capacity.level {
            layout.capacity.content_h
        } else {
            crate::layout_plan::COST[..=level].iter().sum()
        };
        if level >= 2 && models.is_none() {
            content_h -= 18.;
        }
        if level >= 6 {
            let rows = models.as_ref().map_or(0, |m| m.families.len().min(4));
            content_h -= 18. * (4 - rows) as f32;
        }
        if level >= 3 && prediction.is_none() {
            content_h -= 36.;
        }
        if level >= 4 && metric.is_empty() {
            content_h -= 18.;
        }
        if level >= 5 && cycle.is_none() {
            content_h -= 52.;
        }
        let frame = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .justify_center()
            .text_color(rgb(LABEL))
            .text_size(px(11.))
            .px(px(crate::layout_plan::INSET))
            .bg(rgb(PANEL))
            .overflow_hidden();
        // Reserve optional rows below the controls, so a transient alert cannot move a target.
        let mut card = div()
            .id(("kpi", i))
            .flex()
            .flex_col()
            .flex_none()
            .h(px(content_h))
            .child(heading)
            .child(
                line(hero_h)
                    .id(("kpi-detail", i))
                    .tooltip(move |_, cx| cx.new(|_| crate::app::Hint(tip.clone())).into())
                    .font_family(MONO)
                    .child(
                        strong(hero.clone(), TEXT)
                            .text_size(px(font))
                            .min_w_0()
                            .truncate(),
                    )
                    .child(unit)
                    .child(text_cell(error))
                    .child(div().flex_1())
                    .when(cr, |d| d.child(pill("周池已尽", 0x362d20, ACCENT))),
            )
            .child(
                line(burn_h)
                    .justify_between()
                    .child(
                        strong(burn, if burning { ACCENT } else { MUTED })
                            .min_w_0()
                            .truncate()
                            .font_family(MONO)
                            .text_size(px(12.)),
                    )
                    .when_some(speed, |d, (label, (bg, ink))| {
                        d.child(pill(label, bg, ink).max_w(px(98.)).truncate())
                    }),
            )
            .child(
                line(eta_h)
                    .child("续航")
                    .child(
                        strong(runway, if danger { WARM } else { GREEN })
                            .min_w_0()
                            .truncate(),
                    )
                    .child(div().flex_1())
                    .child(pace_button(i)),
            )
            .child(
                line(reset_h)
                    .justify_between()
                    .when(layout.horizontal, |d| {
                        d.relative().child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .h(px(2.))
                                .w(relative(progress as f32))
                                .bg(rgb(accent)),
                        )
                    })
                    .child(text_cell(countdown).text_color(rgb(MUTED)))
                    .when(cap, |d| d.child(pill("5h 0% (周池受限)", 0x30241d, WARM)))
                    .when(!cap, |d| {
                        if let Some((label, c)) = &micro
                            && level < 7
                        {
                            d.child(text_cell(label.clone()).text_color(rgb(*c)))
                        } else if level < 4 {
                            d.child(text_cell(metric.clone()).text_color(rgb(VALUE)))
                        } else {
                            d
                        }
                    }),
            );

        if level >= 1 {
            card = card.child(
                line(18.)
                    .font_family(MONO)
                    .text_color(rgb(VALUE))
                    .child(text_cell(rates)),
            );
        }
        if level >= 3
            && let Some(f) = prediction
        {
            for (label, proj) in [
                ("━ 窗口", f.window),
                (
                    match f.trend.reference {
                        Some("6h 参考") => "┄ 6h 参考",
                        Some("1h 参考") => "┄ 1h 参考",
                        _ => "┄ 趋势",
                    },
                    f.trend,
                ),
            ] {
                let (rate, eta) = projection(proj, cr);
                card = card.child(
                    line(18.)
                        .justify_between()
                        .text_size(px(10.5))
                        .child(div().flex_none().text_color(rgb(accent)).child(label))
                        .child(text_cell(rate).font_family(MONO).text_color(rgb(VALUE)))
                        .child(text_cell(eta).text_color(rgb(if proj.before == Some(true) {
                            WARM
                        } else {
                            VALUE
                        }))),
                );
            }
        }
        if level >= 4 && !metric.is_empty() {
            card = card.child(line(18.).text_color(rgb(VALUE)).child(text_cell(metric)));
        }
        if spacious {
            card = card.child(div().flex_none().h(px(8.)));
        }
        if level >= 5
            && let Some((dates, time)) = cycle
        {
            if cr {
                card = card
                    .child(
                        line(18.)
                            .child(text_cell(format!("余额 {hero} cr")))
                            .when_some(p.credits_ratio_status.clone(), |d, status| {
                                d.child(text_cell(status))
                            }),
                    )
                    .child(line(18.).child(text_cell(format!("周池恢复 {}", duration(reset)))));
            } else {
                card = card.child(meter("周期已过", time, MUTED, 94.)).child(meter(
                    "额度消耗",
                    1. - progress,
                    accent,
                    94.,
                ));
            }
            card = card.child(line(16.).font_family(MONO).text_size(px(10.)).child(dates));
        }
        if spacious {
            card = card.child(div().flex_none().h(px(8.)));
        }
        if level >= 2
            && let Some(models) = models
        {
            card = model_rows(card, &models, level >= 6, accent);
        }
        if level >= 7 {
            card = card.child(
                line(18.)
                    .justify_between()
                    .child(text_cell(format!("本机 {local} · 联动 {peer}")))
                    .when_some(micro, |d, (label, c)| {
                        d.child(text_cell(label).text_color(rgb(c)))
                    }),
            );
            if let Some(label) = window {
                card = card.child(
                    line(18.)
                        .text_color(rgb(ACCENT))
                        .text_size(px(10.))
                        .child(text_cell(format!("预告 {label}"))),
                );
            }
        }
        row = row.child(frame.child(card))
    }
    row
}

#[core::prelude::v1::test]
fn kpi_readouts() {
    assert_eq!(
        [106., 6. + 35. / 60., 25. / 60.].map(|h| duration(Some(h))),
        ["4天 10小时", "6小时 35分", "25分"]
    );
    assert_eq!(burn(0., false, false).0, "0.00%/h");
    assert_eq!(burn(0., false, true).0, "···");
    let p = Pool {
        est_uncertainty_pct: Some(0.004),
        server_rem_int: Some(91.),
        last_anchor_ts: Some(100.),
        ..Default::default()
    };
    assert_eq!(uncertainty(&p, false), None);
    assert_eq!(
        format!(
            "表显 {:.0}%{}",
            p.server_rem_int.unwrap(),
            age(111., p.last_anchor_ts)
        ),
        "表显 91% · 11s"
    );
    assert_eq!(pace_colors(1.67).1, 0xe58e52);
    assert_eq!(advice(1.67).unwrap().2, 0xe58e52);
    assert_eq!(advice(0.8).unwrap().0, "可扩 +25%");
}

fn weekly_binding_cap(p: &Pool) -> bool {
    p.rem_pct.is_some_and(|v| v <= 0.05) && p.hours_until_reset.is_some_and(|h| h > 0.)
}
#[core::prelude::v1::test]
fn compact_weekly_binding_cap() {
    let mut p = Pool {
        rem_pct: Some(0.),
        hours_until_reset: Some(4.),
        window_5h_pct: Some(100.),
        ..Default::default()
    };
    assert!(weekly_binding_cap(&p));
    p.rem_pct = Some(1.);
    assert!(!weekly_binding_cap(&p));
}

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use crate::forecast::{Lane, Number};
    #[core::prelude::v1::test]
    fn credits_and_short_pool_use_distinct_units() {
        let p = Pool {
            credits_mode: Some(true),
            credits: Some(60.),
            rem_pct: Some(0.),
            credits_rate_window: Number::Value(2.),
            credits_rate_trend: Number::Value(3.),
            credits_equiv_pct: Some(8.5),
            window_5h_pct: Some(95.),
            rate_window: Number::Value(0.),
            hours_until_reset: Some(84.),
            ..Default::default()
        };
        assert!(credits_mode(&p));
        let f = Lane::new(&p, true, 300, 100.).unwrap();
        assert_eq!(
            projection(f.window, true),
            ("2.0cr/h".into(), "1天 6小时".into())
        );
        assert_eq!(
            projection(f.trend, true),
            ("3.0cr/h".into(), "20小时 0分".into())
        );
        assert_eq!(metric(&p, true, true, 100.), "≈ 8.5%");
        assert_eq!(metric(&p, true, false, 100.), "");
        assert_eq!(metric(&p, false, false, 100.), "5h 95%");
        assert!(weekly_binding_cap(&p));
        assert_eq!(cycle(f, 100.).unwrap().1, 0.5);
        assert!(cycle(f, f.reset.unwrap()).is_none());
        assert!(cycle(Lane { reset: None, ..f }, 100.).is_none());
    }
    #[core::prelude::v1::test]
    fn timed_families_use_scoped_index_not_request_count() {
        let history: crate::ipc::History = serde_json::from_str(
            r#"{"bucket_events":[
            {"pool":"codex","model":"A","t":1,"dur":2},
            {"pool":"codex","model":"A","t":2,"dur":1},
            {"pool":"codex","model":"B","t":1,"dur":8},
            {"pool":"codex","model":"C","t":1,"dur":8},
            {"pool":"codex","model":"D","t":2,"dur":20},
            {"pool":"codex","model":"E","t":2,"dur":1},
            {"pool":"codex","model":"F","t":3,"dur":100},
            {"pool":"gemini","model":"G","t":1,"dur":120}
        ]}"#,
        )
        .unwrap();
        let m = Models::new(&history, 0, (1., 2.));
        assert_eq!(m.calls, 6);
        assert_eq!(
            &m.families[..3],
            &[("D", 1, 20.), ("B", 1, 8.), ("C", 1, 8.)]
        );
        assert_eq!(m.other(), Some((2, 4.)));
        assert_eq!(m.total, 40.);
        assert_eq!(Models::new(&history, 0, (3., 3.)).other(), None);
        assert_eq!(Models::new(&history, 0, (4., 5.)).total, 0.);
    }
    #[core::prelude::v1::test]
    fn active_window_is_pool_specific_and_localized() {
        let mut live = Live::default();
        let n = crate::ipc::ResetNoticeView {
            pool: "gemini".into(),
            window_start: Some(1000),
            window_end: Some(4600),
            confidence: Some(0.947),
            ..Default::default()
        };
        let expected = format!("{} · 95%", n.format_window_local().unwrap());
        live.reset_radar.active_windows.push(n);
        assert_eq!(notice(&live, 1), Some(expected));
        assert_eq!(notice(&live, 0), None);
    }
    #[core::prelude::v1::test]
    fn all_card_layers_fit_with_every_optional_row_present() {
        // Independent sum of the rendered core, metrics, forecasts, cycle,
        // legend plus four model rows, concurrency, notice and large type.
        let mut used = CORE.iter().sum::<f32>();
        for (level, extra) in [
            0.,
            18.,
            18.,
            2. * 18.,
            18.,
            2. * 18. + 16.,
            4. * 18.,
            2. * 18.,
            8. + 2. * 8.,
        ]
        .into_iter()
        .enumerate()
        {
            used += extra;
            let c = Capacity::fit(used + 8.);
            assert_eq!(c.level, level);
            assert_eq!(c.content_h, used);
        }
    }
}
