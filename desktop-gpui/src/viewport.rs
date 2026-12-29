use crate::ipc::{History, Live, Pool};
pub type Domain = (f64, f64);
pub const WEEK: f64 = 604800.;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AxisMode {
    #[default]
    ResetAlign,
    ResetSplit,
    TimeAlign,
    Unified,
}
impl AxisMode {
    pub fn is_reset(self) -> bool {
        matches!(self, Self::ResetAlign | Self::ResetSplit)
    }
}
fn reset_unix(p: &Pool, now: f64) -> Option<f64> {
    p.reset_time
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis() as f64 / 1000.)
        .or_else(|| {
            p.hours_until_reset
                .filter(|h| *h > 0.)
                .map(|h| now + h * 3600.)
        })
}
pub fn cycle_domain(reset: Option<f64>, now: f64) -> Domain {
    let to = reset.filter(|r| *r > now - 86400.).unwrap_or(now);
    (to - WEEK, to)
}
pub fn show_now((a, b): Domain, now: f64) -> bool {
    now >= a && now <= b && now < b - 60.
}
pub fn countdown(sec: f64) -> String {
    if sec <= 0. {
        return "重置".into();
    }
    let d = (sec / 86400.).floor() as u64;
    let h = ((sec % 86400.) / 3600.).round() as u64;
    match (d, h) {
        (0, _) => format!("-{}h", h.max(1)),
        (_, 0) => format!("-{d}d"),
        _ => format!("-{d}d{h}h"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub hours: u16,
    pub clock: f64,
    pub axis: AxisMode,
    // A manual gesture can land exactly on the original preset bounds.
    pub manual: bool,
    // A calendar selection stays absolute even when its end coincides with now.
    pub fixed_dates: bool,
    pub resets: [Option<f64>; 3],
    pub all_span: f64,
    pub view_start: f64,
    pub view_end: f64,
    pub selection: Option<(f64, f64)>,
    pub exact_selection: Option<(f64, f64)>,
    pub pinned_frac: Option<f64>,
}
impl Default for Viewport {
    fn default() -> Self {
        Self {
            hours: 168,
            clock: 0.,
            axis: AxisMode::ResetAlign,
            manual: false,
            fixed_dates: false,
            resets: [None; 3],
            all_span: WEEK,
            view_start: 0.,
            view_end: 1.,
            selection: None,
            exact_selection: None,
            pinned_frac: None,
        }
    }
}
impl Viewport {
    pub fn fetch_hours(self) -> u16 {
        if self.axis != AxisMode::Unified {
            168
        } else if self.hours == 0
            || (1. - self.view_start) * self.duration() > 165. * 3600.
                && self.custom()
                && self.hours <= 168
        {
            0
        } else {
            self.hours.max(168)
        }
    }
    pub fn duration(self) -> f64 {
        if self.hours == 0 {
            self.all_span.max(300.)
        } else {
            self.hours as f64 * 3600.
        }
    }
    pub fn now(self, h: &History) -> f64 {
        self.clock.max(h.end())
    }
    pub fn sync(&mut self, h: &History, live: &Live) {
        let now = live.t.unwrap_or_default().max(self.now(h));
        self.advance(self.now(h), now);
        self.clock = now;
        if self.hours == 0 && !self.custom() {
            self.all_span = (now
                - h.series
                    .first()
                    .map(|s| s.t.floor())
                    .or_else(|| h.bucket_events.iter().map(|e| e.t).reduce(f64::min))
                    .unwrap_or(now - 86400.))
            .max(300.);
        }
        self.resets = [&live.codex, &live.gemini, &live.claude_agy].map(|p| reset_unix(p, now));
    }
    pub fn domains(self, h: &History) -> [Domain; 3] {
        if !self.axis.is_reset() {
            [self.range(h); 3]
        } else {
            self.resets.map(|t| cycle_domain(t, self.now(h)))
        }
    }
    pub fn unify(&mut self, h: &History, lane: Option<usize>) {
        self.manual = true;
        if self.axis == AxisMode::Unified {
            return;
        }
        let (a, b) = lane.map_or_else(|| self.range(h), |i| self.domains(h)[i]);
        self.axis = AxisMode::Unified;
        self.view_start = 1. + (a - self.now(h)) / self.duration();
        self.view_end = 1. + (b - self.now(h)) / self.duration();
        self.selection = None;
        self.exact_selection = None;
        self.pinned_frac = None;
    }
    pub fn span(self) -> f64 {
        self.view_end - self.view_start
    }
    pub fn at(self, x: f64) -> f64 {
        self.view_start + x * self.span()
    }
    pub fn range(self, h: &History) -> (f64, f64) {
        if self.axis == AxisMode::TimeAlign {
            let now = self.now(h);
            (now - 6. * 86400., now + 86400.)
        } else if self.axis == AxisMode::Unified {
            (self.time(h, self.view_start), self.time(h, self.view_end))
        } else {
            cycle_domain(
                self.resets[1].or(self.resets[0]).or(self.resets[2]),
                self.now(h),
            )
        }
    }
    pub fn time(self, h: &History, f: f64) -> f64 {
        if self.axis != AxisMode::Unified {
            return self.range(h).0 + f * WEEK;
        }
        self.now(h) - (1. - f) * self.duration()
    }
    pub fn set(&mut self, a: f64, b: f64) {
        self.manual = true;
        self.fixed_dates = false;
        let low = self.view_start.min(0.);
        let high = self.view_end.max(1.);
        let span = (b - a).clamp((300. / self.duration()).min(1.), high - low);
        self.view_start = ((a + b - span) * 0.5).clamp(low, (high - span).max(low));
        self.view_end = self.view_start + span;
    }
    pub fn preset(self) -> Option<u16> {
        (self.axis == AxisMode::Unified && !self.manual && !self.custom()).then_some(self.hours)
    }
    pub fn custom(self) -> bool {
        self.fixed_dates || self.view_start != 0. || self.view_end != 1.
    }
    pub fn zoom(&mut self, x: f64, factor: f64) {
        let span = (self.span() * factor).clamp(
            (300. / self.duration()).min(1.),
            self.view_end.max(1.) - self.view_start.min(0.),
        );
        let a = self.at(x) - span * x;
        self.set(a, a + span);
    }
    // Keep selections tied to the original clock time as the daemon window advances.
    pub fn rebase(&mut self, old: &History, new: &History) {
        self.advance(self.now(old), self.now(new));
    }
    fn advance(&mut self, old: f64, new: f64) {
        if self.axis != AxisMode::Unified || old == 0. || old == new {
            return;
        }
        let duration = self.duration();
        let frac = |t: f64| (1. + (t - new) / duration).clamp(0., 1.);
        if let Some((a, b)) = self.selection {
            let (a, b) = self
                .exact_selection
                .unwrap_or_else(|| (old + (a - 1.) * duration, old + (b - 1.) * duration));
            self.selection = (frac(b) > frac(a)).then_some((frac(a), frac(b)));
            self.exact_selection = self.selection.map(|_| (a.max(new - duration), b.min(new)));
        }
        if let Some(p) = self.pinned_frac {
            let t = old + (p - 1.) * duration;
            self.pinned_frac = (t >= new - duration).then_some(frac(t));
        }
        if self.fixed_dates || self.view_end != 1. {
            let shift = (old - new) / duration;
            self.view_start += shift;
            self.view_end += shift;
        }
    }
    pub fn focus(&mut self, h: &History, a: f64, b: f64) {
        self.axis = AxisMode::Unified;
        let frac = |t: f64| 1. + (t - self.now(h)) / self.duration();
        self.set(frac(a), frac(b));
        self.exact_selection = Some((a, b));
        self.selection = None;
        self.pinned_frac = None;
    }
}
#[test]
fn zoom_and_bounds() {
    let mut v = Viewport::default();
    v.zoom(0.25, 0.82);
    assert!((v.at(0.25) - 0.25).abs() < 1e-5);
    v.set(0.999, 1.);
    assert_eq!(v.view_end, 1.);
    assert!((v.span() * v.duration() - v.duration() * 0.001).abs() < 1e-5);
}

#[core::prelude::v1::test]
fn exact_cell_survives_refresh() {
    let old = History {
        t: Some(3000000.),
        ..Default::default()
    };
    let new = History {
        t: Some(3000015.),
        ..Default::default()
    };
    let mut v = Viewport {
        hours: 720,
        ..Default::default()
    };
    v.focus(&old, 2502000., 2505600.);
    v.selection = Some((0.8, 0.81));
    v.rebase(&old, &new);
    assert_eq!(v.exact_selection, Some((2502000., 2505600.)));
    assert!((v.time(&new, v.selection.unwrap().0) - 2502000.).abs() < 0.2);
}

#[test]
fn cycles_and_ticks() {
    let mut v = Viewport::default();
    let h = History {
        t: Some(1e6),
        ..Default::default()
    };
    assert_eq!(v.axis, AxisMode::ResetAlign);
    assert_eq!(v.hours, 168);
    v.resets = [Some(1.1e6), Some(1.2e6), Some(1.)];
    for axis in [AxisMode::ResetAlign, AxisMode::ResetSplit] {
        v.axis = axis;
        assert_eq!(v.domains(&h).map(|d| d.1), [1.1e6, 1.2e6, 1e6]);
        assert_eq!(v.range(&h), (1.2e6 - WEEK, 1.2e6));
    }
    v.unify(&h, None);
    assert_eq!(v.domains(&h), [(1.2e6 - WEEK, 1.2e6); 3]);
    assert_eq!(
        [WEEK, 7. * WEEK / 8., WEEK / 8., 0.].map(countdown),
        ["-7d", "-6d3h", "-21h", "重置"]
    );
    assert!(!show_now((0., 100.), 100.));
    assert!(!show_now((0., 100.), 40.));
    assert!(show_now((0., 100.), 0.));
    assert!(!show_now((0., 100.), -1.));
}

#[test]
fn presets_live_clock_and_iso() {
    let h = History {
        t: Some(1000000.),
        ..Default::default()
    };
    let mut l = Live {
        t: Some(1000010.),
        ..Default::default()
    };
    l.codex.reset_time = Some("1970-01-13T08:00:00+08:00".into());
    l.codex.hours_until_reset = Some(1.);
    l.gemini.hours_until_reset = Some(5.);
    let mut v = Viewport::default();
    v.sync(&h, &l);
    assert_eq!(v.domains(&h)[0].1, 12. * 86400.);
    assert_eq!(v.range(&h).1, 1000010. + 18000.);
    v.axis = AxisMode::Unified;
    for hours in [0, 3, 6, 24, 72, 168] {
        v.hours = hours;
        v.sync(&h, &l);
        assert_eq!(v.fetch_hours(), if hours == 0 { 0 } else { 168 });
        assert_eq!(v.range(&h).1, 1000010.);
        assert!(!show_now(v.range(&h), v.now(&h)));
    }
    v.view_end = 0.9;
    let range = v.range(&h);
    l.t = Some(1000020.);
    v.sync(&h, &l);
    assert_eq!(range, v.range(&h));
}

#[test]
fn rolling_week_and_manual_window_lighting() {
    let h = History::default();
    let modes = [
        AxisMode::ResetAlign,
        AxisMode::ResetSplit,
        AxisMode::TimeAlign,
    ];
    let mut v = Viewport {
        axis: AxisMode::TimeAlign,
        resets: [Some(100.), None, Some(300.)],
        ..Default::default()
    };
    for now in [1800000000., 1800000123., 1800130000.] {
        v.sync(
            &h,
            &Live {
                t: Some(now),
                ..Default::default()
            },
        );
        assert_eq!(v.preset(), None);
        for (a, b) in v.domains(&h) {
            assert_eq!((a, b), (now - 518400., now + 86400.));
            assert_eq!((now - a) / (b - a), 6. / 7.);
        }
    }
    let range = v.range(&h);
    v.unify(&h, Some(0));
    assert_eq!(range, v.range(&h));
    assert!(!modes.contains(&v.axis));
    for hours in [3, 6, 24, 72, 168, 0] {
        let mut v = Viewport {
            axis: AxisMode::Unified,
            hours,
            ..Default::default()
        };
        assert_eq!(v.preset(), Some(hours));
        assert!(!modes.contains(&v.axis));
        v.unify(&h, None);
        assert_eq!(v.preset(), None);
        v.zoom(0.5, 0.8);
        v.set(0., 1.);
        assert_eq!(v.preset(), None);
        assert!(!modes.contains(&v.axis));
    }
}
