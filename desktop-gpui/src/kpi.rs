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
pub fn credit_rate(p: &Pool) -> f64 {
    p.credits_rate_sustained
        .or_else(|| {
            p.credits
                .filter(|c| *c > 0.)
                .zip(p.credits_eta_hours.filter(|h| *h > 0.))
                .map(|(v, h)| v / h)
        })
        .or(p.credits_rate_6h.filter(|r| *r >= 0.1))
        .or(p.credits_rate_1h.filter(|r| *r >= 0.1))
        .or(p.credits_rate_live)
        .unwrap_or_default()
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
pub fn pace(pool: &crate::ipc::Pool, credit: bool) -> Option<f64> {
    if credit {
        pool.credits_pace_ratio
    } else {
        pool.pace_ratio
    }
    .filter(|v| v.is_finite() && *v >= 0.)
}
pub struct CardLayout {
    pub height: f32,
    pub horizontal: bool,
    pub density: Density,
}

#[derive(Debug, PartialEq)]
enum Tier {
    Standard,
    Dense,
    Compact,
    Mini,
}

impl CardLayout {
    fn tier(&self) -> Tier {
        if self.height < 120. {
            Tier::Mini
        } else if self.height < 150. || self.density == Density::Compact {
            Tier::Compact
        } else if self.height < 188. || self.horizontal {
            Tier::Dense
        } else {
            Tier::Standard
        }
    }
}

#[core::prelude::v1::test]
fn responsive_card_tiers() {
    let mut layout = CardLayout {
        height: 194.,
        horizontal: false,
        density: Density::Normal,
    };
    for (h, tier) in [
        (188., Tier::Standard),
        (150., Tier::Dense),
        (121., Tier::Compact),
        (106., Tier::Mini),
    ] {
        layout.height = h;
        assert_eq!(layout.tier(), tier);
        assert!(layout.density == Density::Normal);
    }
    layout.height = 227.;
    layout.density = Density::Compact;
    assert_eq!(layout.tier(), Tier::Compact);
}

pub fn strip(
    live: &Live,
    names: &[String; 3],
    layout: CardLayout,
    lanes: &crate::lanes::LaneWindow,
    scope: Option<(&crate::ipc::History, crate::chart_canvas::Viewport)>,
    reorder: impl Fn(usize) -> Div,
    online: bool,
    alerts: &crate::settings_store::QuotaAlerts,
    forecast: [Option<&str>; 3],
) -> Div {
    let tier = layout.tier();
    let (lh, hero_h, font) = match tier {
        Tier::Standard => (17., 32., 27.),
        Tier::Dense => (14., 25., 22.),
        Tier::Compact => (14., 21., 18.),
        Tier::Mini => (15., 21., 17.),
    };
    let detailed = matches!(tier, Tier::Standard | Tier::Dense);
    let now = chrono::Local::now().timestamp_millis() as f64 / 1000.;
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
                    .px(px(10.))
                    .child(
                        line(18.)
                            .justify_between()
                            .child(id.0.clone())
                            .child(reorder(slot)),
                    )
                    .child("暂无数据"),
            );
            continue;
        };
        let p = pools[i];
        let cr = i == 0 && credits_mode(p);
        let accent = if cr { 0xf59e0b } else { COLORS[i] };
        let (remaining, rate, r1, r6, eta, unit) = if cr {
            (
                p.credits,
                p.credits_rate_live,
                p.credits_rate_1h,
                p.credits_rate_6h,
                p.credits_eta_hours,
                "cr",
            )
        } else {
            (
                p.rem_pct,
                p.rate_live,
                p.rate_1h,
                p.rate_6h,
                p.eta_exhaust_hours,
                "%",
            )
        };
        let empty = if cr {
            remaining.unwrap_or_default() <= 0.005
        } else {
            remaining.is_some_and(exhausted) && p.credits.unwrap_or_default() <= 0.005
        };
        let sustained = if cr {
            p.credits_rate_sustained.unwrap_or_else(|| {
                [
                    p.credits.zip(eta.filter(|h| *h > 0.)).map(|(v, h)| v / h),
                    r6,
                    r1,
                    rate,
                ]
                .into_iter()
                .flatten()
                .find(|v| *v >= 0.1)
                .unwrap_or_default()
            })
        } else {
            p.rate_sustained
                .or(r6.filter(|v| *v >= 0.05))
                .or(r1.filter(|v| *v >= 0.05))
                .unwrap_or_default()
        };
        let runway = eta.or_else(|| remaining.filter(|_| sustained > 0.).map(|v| v / sustained));
        let reset = p.hours_until_reset;
        let danger = empty || runway.zip(reset).is_some_and(|(h, r)| h < r);
        let ratio = pace(p, cr);
        let effective = ratio.or_else(|| {
            reset
                .filter(|h| *h > 0.)
                .zip(remaining.filter(|v| *v > 0. && sustained > 0.))
                .map(|(h, v)| sustained * h / v)
        });
        let active = p.active_count.unwrap_or_else(|| live.active_count(i))
            + p.peer_active_count.unwrap_or_default();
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
            "∞".into()
        } else {
            duration(runway)
        };
        let advice = effective.filter(|_| !empty).and_then(advice);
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
        let metric = if cr {
            p.credits_equiv_pct
                .filter(|_| alerts.show_credits_equiv_pct)
                .map(|v| format!("≈ {v:.1}%"))
        } else if i == 0 {
            p.server_rem_int
                .map(|v| format!("表显 {v:.0}%{}", age(now, p.last_anchor_ts)))
        } else {
            p.window_5h_pct.map(|v| format!("5h {v:.0}%"))
        }
        .unwrap_or_default();
        let countdown = if online {
            format!("◷ 重置 {}", duration(reset))
        } else {
            "离线缓存".into()
        };
        // Query the same indexed event ranges as Buckets without rebuilding bars.
        let mut legend = line(14.).gap(px(4.)).text_size(px(10.)).overflow_hidden();
        let mut summary = String::new();
        let mut cycle = None;
        if let Some((history, v)) = scope {
            let (a, b) = v.domains(history)[i];
            let idx = history.totals();
            let calls = idx.known[i].range(a, b, true).0;
            let mut families: Vec<_> = idx.seconds[i]
                .iter()
                .filter_map(|(name, totals)| {
                    let n = totals.range(a, b, true).0;
                    (n > 0).then_some((std::cmp::Reverse(n), name.as_str()))
                })
                .collect();
            families.sort_unstable();
            let cloud = idx.unlinked[i].range(a, b, true).1 > 0.;
            if cloud {
                families.insert(0, (std::cmp::Reverse(0), "未关联"));
            }
            summary = format!("{calls}次");
            legend = legend.child(
                div()
                    .flex_none()
                    .text_color(rgb(VALUE))
                    .child(summary.clone()),
            );
            if v.axis.is_reset() {
                let stamp = |t: f64| {
                    chrono::DateTime::from_timestamp(t as i64, 0)
                        .map(|d| {
                            d.with_timezone(&chrono::Local)
                                .format("%m/%d %H:%M")
                                .to_string()
                        })
                        .unwrap_or_default()
                };
                cycle = Some(format!("{} → {}", stamp(a), stamp(b)));
            }
            for (j, (n, name)) in families.iter().enumerate() {
                summary.push_str(&format!("  {name}"));
                if n.0 > 0 {
                    summary.push_str(&format!(" {}", n.0));
                }
                if j >= 3 {
                    continue;
                }
                let c = if cloud && j == 0 {
                    0xf472b6
                } else {
                    crate::ipc::family_color(name)
                };
                legend = legend
                    .child(div().flex_none().size(px(6.)).rounded_full().bg(rgb(c)))
                    .child(div().min_w_0().truncate().child((*name).to_owned()));
            }
            if families.len() > 3 {
                legend = legend.child(div().flex_none().child(format!("+{}", families.len() - 3)));
            }
        }
        let tip = [
            cycle.clone().unwrap_or_default(),
            summary,
            format!(
                "{}  {tag}  ×{active}  {}",
                names[i],
                forecast[i].unwrap_or_default()
            ),
            format!("{hero}{unit}  {error}   {burn}"),
            speed.as_ref().map(|v| v.0.clone()).unwrap_or_default(),
            micro.as_ref().map(|v| v.0.clone()).unwrap_or_default(),
            format!(
                "续航 {runway}  {}",
                advice.as_ref().map_or("", |v| v.0.as_str())
            ),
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
        let heading = line(lh)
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
            .child(div().font_family(MONO).flex_none().child(tag))
            .when(active > 0, |d| {
                d.child(pill(format!("×{active}"), 0x172a26, GREEN))
            })
            .child(div().flex_1())
            .when_some(forecast[i], |d, v| {
                d.child(
                    pill(v.to_owned(), 0x362d20, ACCENT)
                        .max_w(px(54.))
                        .truncate(),
                )
            })
            .child(reorder(slot));
        let card = div()
            .id(("kpi", i))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .justify_center()
            .text_color(rgb(LABEL))
            .text_size(px(11.))
            .px(px(10.))
            .bg(rgb(PANEL))
            .overflow_hidden()
            .child(heading)
            .child(
                line(hero_h)
                    .id(("kpi-detail", i))
                    .tooltip(move |_, cx| cx.new(|_| crate::app::Hint(tip.clone())).into())
                    .font_family(MONO)
                    .child(strong(hero, TEXT).text_size(px(font)))
                    .child(unit)
                    .child(error)
                    .child(div().flex_1())
                    .when(cr, |d| d.child(pill("周池已尽", 0x362d20, ACCENT))),
            )
            .when(layout.horizontal, |d| {
                d.child(
                    div()
                        .h(px(3.))
                        .flex_none()
                        .bg(rgb(CANVAS))
                        .child(div().h_full().w(relative(progress as f32)).bg(rgb(accent))),
                )
            })
            .child(
                line(lh)
                    .justify_between()
                    .child(
                        strong(burn, if burning { ACCENT } else { MUTED })
                            .font_family(MONO)
                            .text_size(px(12.)),
                    )
                    .when_some(speed, |d, (label, (bg, ink))| d.child(pill(label, bg, ink))),
            )
            .when_some(micro, |d, (label, c)| {
                d.child(line(lh).text_color(rgb(c)).child(label))
            })
            .child(
                line(lh)
                    .child("续航")
                    .child(strong(runway, if danger { WARM } else { GREEN }))
                    .child(div().flex_1())
                    .when_some(advice, |d, (label, bg, ink)| d.child(pill(label, bg, ink))),
            )
            .when(tier != Tier::Mini, |d| {
                d.child(
                    line(lh)
                        .font_family(MONO)
                        .text_color(rgb(VALUE))
                        .child(rates),
                )
            })
            .when(detailed, |d| {
                d.child(
                    line(lh)
                        .justify_between()
                        .text_color(rgb(VALUE))
                        .child(metric.clone())
                        .when(cap, |d| d.child(pill("5h 0% (周池受限)", 0x30241d, WARM))),
                )
            })
            .child(
                line(lh)
                    .justify_between()
                    .text_color(rgb(MUTED))
                    .child(countdown)
                    .when(!detailed, |d| {
                        d.child(if cap {
                            "5h 0% (周池受限)".into()
                        } else {
                            metric
                        })
                    }),
            )
            .when(scope.is_some(), |d| {
                d.child(legend)
                    .when(detailed && layout.height >= 155., |d| {
                        d.when_some(cycle, |d, label| {
                            d.child(line(14.).font_family(MONO).text_size(px(10.)).child(label))
                        })
                    })
            });
        row = row.child(card)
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
