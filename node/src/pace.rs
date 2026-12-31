//! Causal quota observations. Cumulative consumption is piecewise net, so a
//! refund retracts a temporary charge instead of locking in a false low water.
use serde_json::{json, Value};

const RATIO: f64 = 0.25;
const EPS: f64 = 0.00003;
#[derive(Clone, Copy)]
pub(crate) struct Reading {
    pub t: f64,
    pub week: f64,
    pub short: Option<f64>,
    pub reset: bool,
}
#[derive(Clone, Copy)]
struct Point {
    t: f64,
    total: f64,
    segment: u64,
    inferred: bool,
}
#[derive(Default)]
pub(crate) struct Series {
    points: Vec<Point>,
    pub rejected: u64,
    pub resets: u64,
    pairs: u64,
    matches: u64,
    segment: u64,
    cursor: Cursor,
}

#[derive(Default, Clone, Copy)]
struct Cursor {
    synced: bool,
    previous: Option<Reading>,
    raw: Option<Reading>,
    hold: Option<Reading>,
    cumulative: f64,
    effective: f64,
    stale: Option<f64>,
}

#[derive(Default)]
pub(crate) struct Window {
    pub burn: f64,
    pub covered: f64,
    pub age: Option<f64>,
    pub count: usize,
    pub pending: f64,
    pub consistent: bool,
    pub inferred: bool,
}

impl Series {
    pub fn consistency(&self) -> Option<f64> {
        (self.pairs > 0).then(|| 100. * self.matches as f64 / self.pairs as f64)
    }
    pub fn build(readings: impl Iterator<Item = Reading>) -> Self {
        let mut out = Self::default();
        out.extend(readings);
        out
    }

    pub fn extend(&mut self, readings: impl Iterator<Item = Reading>) {
        let out = self;
        let Cursor {
            mut previous,
            mut raw,
            mut hold,
            mut synced,
            mut cumulative,
            mut effective,
            mut stale,
        } = out.cursor;
        for a in readings {
            let mut inferred = false;
            let adjacent = raw.replace(a);
            out.resets += u64::from(a.reset && previous.is_some());
            if let Some(prev) = previous.filter(|_| !a.reset) {
                let dw = prev.week - a.week;
                let dx = prev
                    .short
                    .zip(a.short)
                    .filter(|(x, y)| *x > 0. && *y > 0. && y <= x && a.t - prev.t <= 180.)
                    .map(|(x, y)| (x - y) * RATIO);
                // The difference of consecutive (week - short/4) offsets.
                let exact = dx.is_some_and(|d| d > 0. && (dw - d).abs() <= EPS);
                let flat = dw.abs() < EPS;
                let derive = synced && flat && dx.is_some_and(|d| d > EPS && d < 0.15);
                let catch_up = (effective - a.week).abs() <= EPS && effective < prev.week;
                let unchanged = flat && dx == Some(0.);
                if prev.short.is_some() && a.short.is_some() && !unchanged {
                    out.pairs += 1;
                    if exact {
                        out.matches += 1;
                    }
                }
                if let Some(p) = hold {
                    if a.week > p.week + 0.01 {
                        stale = Some(p.week);
                        hold = None;
                    }
                }
                // A mismatched drop must dwell before it can move the baseline.
                // Repeated copies of a rejected snapshot never establish a new drop.
                let new_platform = adjacent.is_some_and(|b| {
                    b.t > prev.t
                        && a.t - b.t <= 180.
                        && b.week > a.week
                        && b.short.zip(a.short).is_some_and(|(x, y)| {
                            y > 0. && x > y && ((b.week - a.week) - RATIO * (x - y)).abs() <= EPS
                        })
                });
                let suspect = !exact
                    && !new_platform
                    && !catch_up
                    && dw > 0.
                    && (dw >= 0.15
                        || dx.is_some_and(|d| d > 0. && (dw - d).abs() > 0.01)
                        || stale.is_some_and(|v| (v - a.week).abs() < EPS));
                if suspect {
                    let p = hold.get_or_insert(a);
                    if a.t - p.t < 120. && a.t - prev.t < 300. {
                        out.rejected += 1;
                        out.segment += 1;
                        synced = false;
                        continue;
                    }
                }
                hold = None;
                if !exact && !derive && !unchanged {
                    out.segment += 1;
                    synced = false;
                }
                if exact || new_platform {
                    synced = true;
                }
                let next = if derive {
                    inferred = true;
                    (effective - dx.unwrap_or_default()).max(0.)
                } else if unchanged && effective < prev.week {
                    inferred = true;
                    effective
                } else {
                    a.week
                };
                cumulative += effective - next;
                effective = next;
            } else {
                // A sparse final poll may have dwelled before rollover. Close
                // the old cycle on that poll, never against the new balance.
                if let Some(p) = hold.filter(|p| a.t - p.t >= 120.) {
                    cumulative += effective - p.week;
                    out.points.push(Point {
                        t: p.t,
                        total: cumulative,
                        segment: out.segment,
                        inferred: false,
                    });
                }
                out.segment += 1;
                synced = false;
                hold = None;
                stale = None;
                effective = a.week;
            }
            previous = Some(a);
            out.points.push(Point {
                t: a.t,
                total: cumulative,
                segment: out.segment,
                inferred,
            });
        }
        out.cursor = Cursor {
            previous,
            raw,
            hold,
            synced,
            cumulative,
            effective,
            stale,
        };
    }

    pub fn window(&self, now: f64, width: f64, tail: impl FnOnce(f64) -> f64) -> Window {
        let start = now - width;
        let Some(last) = self.points.last() else {
            let pending = tail(start);
            return Window {
                burn: pending,
                pending,
                ..Window::default()
            };
        };
        let inside = self.points.partition_point(|a| a.t <= start);
        let begin = inside.saturating_sub(1);
        let first = &self.points[begin];
        let mut opening = first.total;
        // Interpolate only the opening fraction. Don't book a complete older
        // poll interval into a 30-second window.
        if let Some(next) = self.points.get(begin + 1).filter(|_| first.t < start) {
            opening += (next.total - first.total) * (start - first.t) / (next.t - first.t);
        }
        let pending = tail(start.max(last.t));
        let covered = (last.t.min(now) - first.t.max(start)).clamp(0., width);
        Window {
            // Remove cancellation noise from subtraction of near-equal balances.
            burn: ((last.total - opening).clamp(0., 100.) * 1e10).round() / 1e10 + pending,
            covered,
            pending,
            age: Some((now - last.t).max(0.)),
            count: if last.t < start {
                0
            } else {
                self.points.len() - begin
            },
            consistent: first.segment == self.segment && first.t < last.t && self.cursor.synced,
            inferred: last.inferred && last.t > start,
        }
    }
}

impl Window {
    pub fn confidence(&self, width: f64) -> &'static str {
        if self.covered == 0. && self.pending == 0. && self.burn == 0. {
            "unavailable"
        } else if self.covered >= 0.8 * width
            && self.age.is_some_and(|a| a <= 120.)
            && !self.inferred
        {
            "high"
        } else if self.covered >= 0.5 * width {
            "medium"
        } else {
            "low"
        }
    }
    pub fn source(&self) -> &'static str {
        if self.covered == 0. {
            if self.pending > 0. {
                "calibrated_tokens"
            } else {
                "unavailable"
            }
        } else if self.inferred {
            "gemini_5h_inferred"
        } else if self.pending > 0. {
            "official_with_token_tail"
        } else {
            "official_confirmed"
        }
    }
    pub fn conversion(&self) -> Value {
        json!({"ratio_5h_to_7d":RATIO,"consistent":self.consistent,"used":self.inferred})
    }
}

pub(crate) fn report(rate: f64) -> f64 {
    if rate.is_finite() && rate >= 0.05 {
        rate
    } else {
        0.
    }
}

pub(crate) fn eta(rem: Option<f64>, rate: f64) -> Option<f64> {
    match rem {
        Some(0.) => Some(0.),
        Some(v) if v > 0. && rate > 0. => Some(v / rate).filter(|v| v.is_finite()),
        _ => None,
    }
}
pub(crate) fn ratio(rem: Option<f64>, rate: f64, reset: Option<f64>) -> Option<f64> {
    rem.filter(|v| *v > 0.1)
        .zip(reset.filter(|h| *h > 0.25))
        .map(|(v, h)| rate / (v / h))
        .filter(|v| v.is_finite())
}
pub(crate) fn before(eta: Option<f64>, reset: Option<f64>) -> Option<bool> {
    eta.zip(reset).map(|(e, r)| e < r)
}
pub(crate) fn trend(blend: bool, rates: [Option<f64>; 3]) -> (f64, &'static str) {
    match rates {
        [Some(a), Some(b), _] if blend => (report(0.5 * a + 0.5 * b), "blend_1h_6h"),
        [Some(a), ..] => (report(a), "1h"),
        [_, Some(b), _] => (report(b), "6h"),
        [_, _, Some(c)] => (report(c), "24h"),
        _ => (0., "unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn read(t: f64, week: f64, x: f64) -> Reading {
        Reading {
            t,
            week,
            short: Some(x),
            reset: false,
        }
    }
    fn calc(rows: &[Reading]) -> Window {
        Series::build(rows.iter().copied()).window(rows.last().unwrap().t, 300., |_| 0.)
    }
    #[test]
    fn synchronous_then_week_lags_and_catches_up_once() {
        let mut rows = vec![
            read(0., 80., 90.),
            read(25., 79.9, 89.6),
            read(50., 79.9, 89.4),
        ];
        let w = calc(&rows);
        assert!(w.inferred && w.consistent);
        assert_eq!(w.source(), "gemini_5h_inferred");
        assert!((w.burn - 0.15).abs() < 1e-10);
        rows.push(read(75., 79.85, 89.4));
        let w = calc(&rows);
        assert!(!w.inferred);
        assert!((w.burn - 0.15).abs() < 1e-10);
    }
    #[test]
    fn offset_jump_short_rollover_and_exhaustion_break_conversion() {
        for x in [80., 100., 0.] {
            let w = calc(&[
                read(0., 80., 90.),
                read(25., 79.9, 89.6),
                read(50., 79.9, x),
            ]);
            assert!(!w.inferred && !w.consistent);
            assert!((w.burn - 0.1).abs() < 1e-10);
        }
    }
    #[test]
    fn weekly_rollover_never_subtracts_across_segments() {
        let w = calc(&[
            read(0., 80., 90.),
            read(25., 79.9, 89.6),
            Reading {
                reset: true,
                ..read(50., 75., 89.2)
            },
            read(75., 74.9, 88.8),
        ]);
        assert!((w.burn - 0.2).abs() < 1e-10);
        assert!(!w.consistent);
    }
    #[test]
    fn fractional_open_and_token_tail_do_not_overlap() {
        let s = Series::build(
            [
                read(0., 80., 90.),
                read(25., 79.9, 89.6),
                read(50., 79.8, 89.2),
            ]
            .into_iter(),
        );
        let w = s.window(60., 30., |since| {
            assert_eq!(since, 50.);
            0.01
        });
        assert!((w.burn - 0.09).abs() < 1e-10);
        assert_eq!(w.covered, 20.);
        assert_eq!(w.source(), "official_with_token_tail");
    }
    #[test]
    fn trend_fallback_and_reporting_floor() {
        assert_eq!(
            trend(true, [Some(1.), Some(3.), Some(9.)]),
            (2., "blend_1h_6h")
        );
        assert_eq!(trend(true, [None, Some(3.), Some(9.)]), (3., "6h"));
        assert_eq!(trend(false, [None, None, Some(9.)]), (9., "24h"));
        assert_eq!(report(0.05), 0.05);
        for r in [0.04999, f64::NAN, f64::INFINITY, -1.] {
            assert_eq!(report(r), 0.);
            assert_eq!(eta(Some(1.), report(r)), None);
            assert_eq!(eta(Some(0.), report(r)), Some(0.));
        }
        assert_eq!(before(eta(Some(2.), 0.05), Some(10.)), Some(false));
    }
}
