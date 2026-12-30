use crate::ipc::Pool;
use serde::{Deserialize, Deserializer};

// A PUT response carries configuration only. The first matching live snapshot
// supplies the rates and the label together.
pub struct PendingWindow {
    pub seconds: u64,
    pub started: std::time::Instant,
    pub saved: bool,
}
impl PendingWindow {
    pub fn confirmed(&self, live_window: Option<u64>) -> bool {
        self.saved && live_window == Some(self.seconds)
    }
}

pub const PRESETS: [u64; 6] = [60, 300, 900, 1800, 3600, 21600];
pub fn seconds(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok().map(|n| n.clamp(30, 86400))
}
pub fn label(s: u64) -> String {
    if s % 3600 == 0 {
        format!("{}h", s / 3600)
    } else if s % 60 == 0 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}
pub fn readable(s: u64) -> String {
    [(s / 3600, "小时"), (s / 60 % 60, "分"), (s % 60, "秒")]
        .into_iter()
        .filter(|(v, _)| *v > 0)
        .map(|(v, u)| format!("{v}{u}"))
        .collect()
}

// Missing fields allow legacy fallbacks. Explicit null and zero never do.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub enum Number {
    #[default]
    Missing,
    Null,
    Value(f64),
}
impl<'de> Deserialize<'de> for Number {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Option::<f64>::deserialize(d)?
            .filter(|v| v.is_finite() && *v >= 0.)
            .map_or(Self::Null, Self::Value))
    }
}
impl Number {
    fn resolve(self, old: Option<f64>) -> Option<f64> {
        match self {
            Self::Missing => old.filter(|v| v.is_finite() && *v >= 0.),
            Self::Null => None,
            Self::Value(v) => Some(v),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    Percent,
    Credits,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Projection {
    pub rate: Option<f64>,
    pub eta: Option<f64>,
    pub ratio: Option<f64>,
    pub reference: Option<&'static str>,
    pub low: bool,
    pub before: Option<bool>,
}
impl Projection {
    pub fn value(self, current: f64, dt: f64) -> Option<f64> {
        Some((current - self.rate? * dt.max(0.) / 3600.).max(0.))
    }
    // Clip in data space, before LaneGeometry clamps the normalized Y coordinate.
    pub fn segment(self, current: f64, span: f64, (lo, hi): (f64, f64)) -> Option<[(f64, f64); 2]> {
        let rate = self.rate?;
        if rate <= 0. || current <= lo.max(0.) {
            return None;
        }
        let a = ((current - hi) * 3600. / rate).max(0.);
        let b = span.min((current - lo.max(0.)) * 3600. / rate);
        (b > a).then(|| {
            [
                (a, self.value(current, a).unwrap()),
                (b, self.value(current, b).unwrap()),
            ]
        })
    }
    pub fn eta_text(self, now: f64) -> String {
        match (self.rate, self.eta) {
            (None, _) => "不可用".into(),
            (Some(0.), _) => "暂无消耗".into(),
            (_, Some(h)) if h <= 0. => "已耗尽".into(),
            (_, Some(h)) => {
                let date = chrono::DateTime::from_timestamp((now + h * 3600.) as i64, 0)
                    .map(|v| {
                        v.with_timezone(&chrono::Local)
                            .format("%m/%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_default();
                let hint = if self.before == Some(false) {
                    "重置前不耗尽 · 理论"
                } else {
                    "耗尽"
                };
                let minutes = (h * 60.).ceil() as u64;
                let duration = if minutes >= 60 {
                    format!("{}h{:02}m", minutes / 60, minutes % 60)
                } else {
                    format!("{}m", minutes.max(1))
                };
                format!("{hint} {date} · {duration}")
            }
            _ => "ETA —".into(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lane {
    pub current: f64,
    pub unit: Unit,
    pub seconds: u64,
    pub reset: Option<f64>,
    pub window: Projection,
    pub trend: Projection,
}
impl Lane {
    pub fn new(p: &Pool, cr: bool, seconds: u64, now: f64) -> Option<Self> {
        let current =
            if cr { p.credits } else { p.rem_pct }.filter(|v| v.is_finite() && *v >= 0.)?;
        let reset = p
            .reset_time
            .as_deref()
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
            .map(|x| x.timestamp_millis() as f64 / 1000.)
            .or_else(|| p.hours_until_reset.map(|h| now + h * 3600.));
        let (
            window_rate,
            window_eta,
            window_pace,
            trend_rate,
            trend_eta,
            trend_pace,
            old,
            eta,
            ratio,
            six,
            one,
        ) = if cr {
            (
                p.credits_rate_window,
                p.credits_eta_window_hours,
                p.credits_pace_window_ratio,
                p.credits_rate_trend,
                p.credits_eta_trend_hours,
                p.credits_pace_trend_ratio,
                p.credits_rate_sustained,
                p.credits_eta_hours,
                p.credits_pace_ratio,
                p.credits_rate_6h,
                p.credits_rate_1h,
            )
        } else {
            (
                p.rate_window,
                p.eta_window_hours,
                p.pace_window_ratio,
                p.rate_trend,
                p.eta_trend_hours,
                p.pace_trend_ratio,
                p.rate_sustained,
                p.eta_exhaust_hours,
                p.pace_ratio,
                p.rate_6h,
                p.rate_1h,
            )
        };
        let rate = window_rate
            .resolve(old.resolve(eta.filter(|h| *h > 0.).map(|h| current / h).or(six).or(one)));
        let fallback = six
            .map(|v| (v, "6h 参考"))
            .or_else(|| one.map(|v| (v, "1h 参考")));
        let make = |key: &str,
                    rate: Option<f64>,
                    hours: Number,
                    pace: Number,
                    old_eta: Option<f64>,
                    old_ratio: Option<f64>,
                    reference| {
            let meta = p
                .forecast
                .as_ref()
                .filter(|m| {
                    m.get("unit").is_none_or(|u| {
                        u == if cr {
                            "credits_per_hour"
                        } else {
                            "pct_per_hour"
                        }
                    })
                })
                .and_then(|m| m.get(key));
            let low = meta
                .and_then(|v| v.get("confidence"))
                .is_some_and(|v| v == "low" || v.as_f64().is_some_and(|n| n < 0.5));
            let computed = rate.filter(|r| *r > 0.).map(|r| current / r);
            let eta = computed.and_then(|h| hours.resolve(old_eta.or(Some(h))));
            let ratio = rate.and_then(|r| {
                pace.resolve(if r == 0. {
                    Some(0.)
                } else {
                    old_ratio.or_else(|| {
                        p.hours_until_reset
                            .filter(|h| *h > 0. && current > 0.)
                            .map(|h| r * h / current)
                    })
                })
            });
            let before = meta
                .and_then(|m| m.get("exhausts_before_reset"))
                .and_then(|v| v.as_bool())
                .or_else(|| computed.zip(reset).map(|(h, t)| now + h * 3600. < t));
            Projection {
                rate,
                eta,
                ratio,
                reference,
                low,
                before,
            }
        };
        Some(Self {
            current,
            unit: if cr { Unit::Credits } else { Unit::Percent },
            seconds,
            reset,
            window: make("window", rate, window_eta, window_pace, eta, ratio, None),
            trend: make(
                "trend",
                trend_rate.resolve(fallback.map(|v| v.0)),
                trend_eta,
                trend_pace,
                None,
                None,
                if trend_rate == Number::Missing {
                    fallback.map(|v| v.1)
                } else {
                    None
                },
            ),
        })
    }
    pub fn with_balance(mut self, current: f64, now: f64) -> Self {
        if self.current != current {
            self.current = current;
            for p in [&mut self.window, &mut self.trend] {
                // A corrected history endpoint invalidates ETA, except explicit unavailable estimates.
                if p.eta.is_some() {
                    p.eta = p.rate.filter(|r| *r > 0.).map(|r| current / r);
                    p.before = p.eta.zip(self.reset).map(|(h, t)| now + h * 3600. < t);
                }
            }
        }
        self
    }
    pub fn credit(self) -> bool {
        self.unit == Unit::Credits
    }
    pub fn titles(self) -> [String; 2] {
        [
            format!("━━ {} 窗口", label(self.seconds)),
            format!("┄┄ {}", self.trend.reference.unwrap_or("长期趋势")),
        ]
    }
    pub fn readout(self, p: Projection, now: f64, t: f64) -> String {
        if self.reset.is_some_and(|r| t >= r) {
            return "已跨重置".into();
        }
        let Some(v) = p.value(self.current, t - now) else {
            return "—".into();
        };
        format!(
            "{v:.2}{}{}",
            if self.credit() { " cr" } else { "%" },
            if v <= 0. { " · 已耗尽" } else { "" }
        )
    }
}

pub fn future(times: [f64; 3], now: f64) -> [bool; 3] {
    times.map(|t| t > now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn lane(v: serde_json::Value, cr: bool) -> Lane {
        Lane::new(&serde_json::from_value(v).unwrap(), cr, 300, 1000.).unwrap()
    }
    #[test]
    fn explicit_null_and_zero_are_not_missing() {
        for rate in [json!(null), json!(0)] {
            let f = lane(
                json!({"rem_pct":60,"rate_window":rate,"rate_sustained":31,"eta_exhaust_hours":2,
                "rate_live":450,"rate_trend":rate,"rate_6h":3}),
                false,
            );
            assert_eq!(f.window.rate, rate.as_f64());
            assert_eq!(f.window.eta, None);
            assert_eq!(f.trend.rate, rate.as_f64());
            assert_eq!(f.trend.reference, None);
            assert_eq!(f.trend.value(60., 3600.), rate.as_f64().map(|_| 60.));
        }
    }
    #[test]
    fn old_daemon_and_explicit_eta() {
        let unknown = lane(
            json!({"rem_pct":60,"rate_sustained":null,"rate_6h":1,"rate_live":90}),
            false,
        );
        assert_eq!(unknown.window.rate, None);
        assert_eq!(unknown.trend.rate, Some(1.));
        let f = lane(
            json!({"rem_pct":60,"rate_sustained":30,"rate_6h":2,"rate_1h":3,"pace_ratio":8}),
            false,
        );
        assert_eq!((f.window.eta, f.window.ratio), (Some(2.), Some(8.)));
        assert_eq!(
            (f.trend.eta, f.trend.reference),
            (Some(30.), Some("6h 参考"))
        );
        let f = lane(
            json!({"rem_pct":60,"rate_window":6,"eta_window_hours":null,"eta_exhaust_hours":9,
            "pace_window_ratio":null,"pace_ratio":12,"rate_1h":2}),
            false,
        );
        assert_eq!((f.window.eta, f.window.ratio), (None, None));
        assert_eq!(f.trend.reference, Some("1h 参考"));
    }
    #[test]
    fn projections_stop_at_zero_or_visible_range() {
        let f = lane(
            json!({"rem_pct":60,"rate_window":30,"rate_trend":1,"hours_until_reset":3,
            "forecast":{"unit":"pct_per_hour","window":{"confidence":"low"}}}),
            false,
        );
        assert!(f.window.low);
        assert_eq!(f.window.before, Some(true));
        assert_eq!(f.trend.before, Some(false));
        assert_eq!(
            f.window.segment(60., 10800., (0., 100.)),
            Some([(0., 60.), (7200., 0.)])
        );
        assert_eq!(
            f.window.segment(60., 10800., (55., 75.)),
            Some([(0., 60.), (600., 55.)])
        );
        assert_eq!(
            f.trend.segment(60., 10800., (0., 100.)),
            Some([(0., 60.), (10800., 57.)])
        );
        assert_eq!(f.window.segment(60., 10800., (61., 75.)), None);
        assert_eq!(f.readout(f.window, 1000., 9000.), "0.00% · 已耗尽");
        assert_eq!(f.readout(f.window, 1000., 11800.), "已跨重置");
    }
    #[test]
    fn credits_never_mix_with_pct() {
        let f = lane(
            json!({"rem_pct":0,"credits":500,"rate_window":6,"rate_trend":1,
            "credits_rate_window":100,"credits_rate_trend":25,"credits_pace_window_ratio":2,
            "credits_eta_trend_hours":20}),
            true,
        );
        assert_eq!(f.window.eta, Some(5.));
        assert_eq!(f.window.ratio, Some(2.));
        assert_eq!(f.trend.eta, Some(20.));
        assert_eq!(f.readout(f.trend, 1000., 4600.), "475.00 cr");
    }
    #[test]
    fn window_edits_preserve_trend_and_same_balance() {
        let p:Pool=serde_json::from_value(json!({"rem_pct":60,"rate_window":6,"rate_trend":12,"pace_trend_ratio":1.5,
          "forecast":{"unit":"pct_per_hour","trend":{"confidence":"low","exhausts_before_reset":false}}})).unwrap();
        let a = Lane::new(&p, false, 60, 1000.).unwrap();
        let b = Lane::new(&p, false, 1800, 1000.).unwrap();
        assert_eq!(a.trend, b.trend);
        assert_ne!(a.titles()[0], b.titles()[0]);
        assert_eq!(b.trend.ratio, Some(1.5));
        assert!(b.trend.low && b.trend.eta_text(1000.).contains("重置前不耗尽"));
        let f = b.with_balance(48., 1000.);
        assert_eq!(f.window.eta, Some(8.));
        assert_eq!(f.trend.eta, Some(4.));
        assert_eq!(f.window.value(f.current, 0.), f.trend.value(f.current, 0.));
    }
    #[test]
    fn window_confirmation_requires_both_responses() {
        let mut pending = PendingWindow {
            seconds: 900,
            saved: false,
            started: std::time::Instant::now(),
        };
        assert!(!pending.confirmed(Some(900)));
        pending.saved = true;
        assert!(!pending.confirmed(None));
        assert!(!pending.confirmed(Some(300)));
        assert!(pending.confirmed(Some(900)));
    }
    #[test]
    fn presets_and_custom_seconds() {
        assert_eq!(PRESETS.map(label), ["1m", "5m", "15m", "30m", "1h", "6h"]);
        assert_eq!(readable(3661), "1小时1分1秒");
        assert_eq!(
            ["29", "30", "123", "86400", "86401", ""].map(seconds),
            [
                Some(30),
                Some(30),
                Some(123),
                Some(86400),
                Some(86400),
                None
            ]
        );
    }
    #[test]
    fn reset_align_uses_each_lane_clock() {
        let now = 1000000.;
        let times = [1., 2., 3.].map(|hours| now + hours * 3600. - 7200.);
        assert_eq!(future(times, now), [false, false, true]);
    }
}
