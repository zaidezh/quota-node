use super::{series_break, viewport::Domain};
use crate::ipc::{History, Sample};
type Pt = (f64, f64);
#[derive(Default, Clone, Copy, PartialEq)]
pub(super) struct Signals {
    pub server: Option<f64>,
    pub anchor: Option<f64>,
    pub rev: Option<u64>,
    pub credits: Option<f64>,
    pub mode: Option<bool>,
    pub rem: [Option<f64>; 3],
}
fn push(out: &mut Vec<Pt>, pt: Pt) {
    if out.last().is_some_and(|p| p.0 == pt.0) {
        out.pop();
    }
    out.push(pt)
}
fn build_continuous_codex_series<'a>(series: impl Iterator<Item = &'a Sample>) -> Vec<Pt> {
    let mut out: Vec<Pt> = Vec::new();
    for s in series {
        let Some(v) = s.codex_smooth_pct.filter(|v| v.is_finite()) else {
            continue;
        };
        if s.kind == "server_step"
            && let Some(&(_, prev)) = out.last()
            && (v - prev).abs() > 0.05
            && ((v - prev) * 10000.).round() < 50000.
            && !(v >= 99.5 && v - prev > 1.5)
        {
            out.push((s.t, prev))
        }
        out.push((s.t, v))
    }
    out
}
fn smooth_high_precision_series(
    series: &[Sample],
    get: impl Fn(&Sample) -> Option<f64>,
) -> Vec<Pt> {
    let (mut all, mut polls) = (Vec::new(), Vec::new());
    for s in series {
        if let Some(v) = get(s).filter(|v| v.is_finite()) {
            push(&mut all, (s.t, v));
            if matches!(s.kind.as_str(), "agy_poll" | "server_step" | "live_now") {
                push(&mut polls, (s.t, v))
            }
        }
    }
    let mut pts = if polls.len() >= 4 { polls } else { all };
    let mut start = 0;
    for end in 1..=pts.len() {
        if end < pts.len()
            && pts[end].0 - pts[end - 1].0 <= 4500.
            && ((pts[end].1 - pts[end - 1].1) * 10000.).round() < 50000.
        {
            continue;
        }
        let cycle = &mut pts[start..end];
        start = end;
        let n = cycle.len();
        if n < 2 {
            continue;
        }
        let mut clean: Vec<_> = cycle.iter().map(|p| p.1).collect();
        for i in 1..n - 1 {
            clean[i] = clean[i].min(cycle[i - 1].1.max(cycle[i + 1].1));
        }
        let mut values = clean.clone();
        for i in (0..n - 1).rev() {
            values[i] = values[i].max(values[i + 1]);
        }
        // Interpolate in clock time between unheld readings, then smooth in poll order.
        let mut a = 0;
        for b in 1..n {
            if clean[b] < values[b] - 1e-6 {
                continue;
            }
            let dt = (cycle[b].0 - cycle[a].0).max(1e-6);
            for k in a + 1..b {
                values[k] = values[a] + (values[b] - values[a]) * (cycle[k].0 - cycle[a].0) / dt;
            }
            a = b;
        }
        for _ in 0..2 {
            let mut prev = values[0];
            for i in 1..n - 1 {
                let cur = values[i];
                values[i] = 0.25 * prev + 0.5 * cur + 0.25 * values[i + 1];
                prev = cur;
            }
        }
        for (p, v) in cycle.iter_mut().zip(values) {
            p.1 = v;
        }
    }
    pts
}
#[derive(Default)]
pub(super) struct Clean {
    corrected: bool,
    pub pools: [Vec<Pt>; 3],
    pub five: Vec<Pt>,
    pub credits: Vec<Pt>,
    steps: Vec<Pt>,
    anchor: Option<f64>,
    cr_anchor: Option<f64>,
    rev: Option<u64>,
}
fn tick(t: f64) -> f64 {
    (t * 10.).round()
}
// Only a newer revision may correct the history tail. AGY/debit ticks can carry
// older observations, so compare the observation clock, not the sample clock.
fn corrected_tail(h: &History, live: Signals) -> Option<(usize, Vec<Sample>)> {
    if live.rev? <= h.codex_state_rev? {
        return None;
    }
    let anchor = live.anchor?;
    let target = tick(anchor);
    let srv = live.server.or_else(|| live.rem[0].map(f64::round));
    let start = h.series.partition_point(|s| s.t < anchor - 10.);
    let observed = |s: &Sample| {
        s.codex_anchor_ts
            .or_else(|| (s.kind.is_empty() || s.kind == "server_step").then_some(s.t))
    };
    let mut last = h.series[..start]
        .iter()
        .rev()
        .filter(|p| p.values()[0].is_some())
        .find_map(observed);
    let (mut pct, mut cr, mut newer) = (false, false, false);
    let mut clocks = Vec::new();
    for p in &h.series[start..] {
        let has = p.values()[0].is_some();
        if has {
            last = observed(p).or(last)
        }
        let obs = tick(p.codex_anchor_ts.or(last).unwrap_or(p.t));
        let credits = tick(
            p.codex_credits_ts
                .unwrap_or_else(|| p.codex_anchor_ts.unwrap_or(p.t).max(p.t)),
        );
        clocks.push((obs, credits));
        newer |= has && obs > target || p.codex_credits.is_some() && credits > target;
        if has
            && obs == target
            && (tick(p.t) <= target || p.kind.is_empty() || p.kind == "server_step")
        {
            pct |= p
                .codex_server_pct
                .zip(srv)
                .is_some_and(|(a, b)| a.round() != b.round())
                || p.codex_smooth_pct
                    .zip(live.rem[0])
                    .is_some_and(|(a, b)| a < b - 0.01);
        }
        cr |= credits == target
            && p.codex_credits
                .zip(live.credits)
                .is_some_and(|(a, b)| (a * 100.).round() != (b * 100.).round());
    }
    if !pct && !cr && !newer {
        return None;
    }
    let mut tail = h.series[start..].to_vec();
    for (p, (obs, credits)) in tail.iter_mut().zip(clocks) {
        let after = tick(p.t) > target;
        if p.values()[0].is_some() {
            if obs > target || pct && obs == target && after {
                p.codex_smooth_pct = None;
                p.codex_server_pct = None;
                p.codex_anchor_ts = None;
            } else if pct && obs == target && live.rem[0].is_some() {
                p.codex_smooth_pct = live.rem[0];
                p.codex_server_pct = srv;
                p.codex_anchor_ts = Some(anchor);
            }
        }
        if p.codex_credits.is_some() {
            if credits > target
                || credits == target && (cr && after || pct && live.credits.is_none())
            {
                p.codex_credits = None;
                p.codex_credits_ts = None;
            } else if cr && credits == target {
                p.codex_credits = live.credits;
                p.codex_credits_ts = Some(anchor);
            }
        }
    }
    Some((start, tail))
}
impl Clean {
    pub fn reconcile(&mut self, h: &History, live: Signals) {
        let correction = corrected_tail(h, live);
        if correction.is_none() && !self.corrected {
            return;
        }
        self.corrected = correction.is_some();
        let (prefix, tail) = correction.unwrap_or((h.series.len(), vec![]));
        let samples = || h.series[..prefix].iter().chain(&tail);
        self.pools[0] = build_continuous_codex_series(samples());
        self.steps.clear();
        self.credits.clear();
        self.anchor = None;
        self.cr_anchor = None;
        self.read_codex(samples().filter(|p| p.t <= h.end()));
    }
    fn read_codex<'a>(&mut self, points: impl Iterator<Item = &'a Sample>) {
        for p in points {
            if let Some(v) = p.codex_credits.filter(|v| *v >= 0.) {
                push(&mut self.credits, (p.t, v));
                self.cr_anchor = Some(
                    p.codex_credits_ts
                        .unwrap_or(p.t)
                        .max(self.cr_anchor.unwrap_or_default()),
                );
            }
            if let Some(v) = p.codex_server_pct
                && self.steps.last().is_none_or(|q| q.1 != v)
            {
                self.steps.push((p.t, v))
            }
            if p.values()[0].is_some()
                && let Some(obs) = p
                    .codex_anchor_ts
                    .or_else(|| (p.kind.is_empty() || p.kind == "server_step").then_some(p.t))
            {
                self.anchor = Some(obs.max(self.anchor.unwrap_or_default()));
            }
        }
    }

    pub fn new(h: &History) -> Self {
        let s = &h.series;
        let mut data = Self {
            pools: [
                build_continuous_codex_series(s.iter()),
                smooth_high_precision_series(s, |p| p.gemini_weekly_pct.or(p.gemini_smooth_pct)),
                smooth_high_precision_series(s, |p| p.claude_weekly_pct.or(p.claude_smooth_pct)),
            ],
            rev: h.codex_state_rev,
            ..Default::default()
        };
        data.five = s
            .iter()
            .filter_map(|p| Some((p.t, p.gemini_5h_pct?)))
            .collect();
        data.read_codex(s.iter().filter(|p| p.t <= h.end()));
        data
    }
    pub fn fresh(&self, live: Signals, credit: bool) -> bool {
        if let Some((a, b)) = live.rev.zip(self.rev)
            && a != b
        {
            return a > b;
        }
        live.anchor
            .zip(if credit {
                self.anchor
                    .into_iter()
                    .chain(self.cr_anchor)
                    .reduce(f64::max)
            } else {
                self.anchor
            })
            .is_none_or(|(a, b)| (a * 10.).round() >= (b * 10.).round())
    }
    pub fn build_codex_step_points(
        &self,
        (from, to): Domain,
        now: f64,
        live: Signals,
        cycle: bool,
    ) -> Vec<Pt> {
        let end = to.min(now);
        if end < from {
            return vec![];
        }
        let mut out = vec![];
        let steps = if cycle {
            cycle_samples(&self.steps, from)
        } else {
            &self.steps
        };
        let idx = steps.partition_point(|p| p.0 <= from);
        if idx > 0 {
            out.push((from, steps[idx - 1].1))
        }
        out.extend(steps[idx..].iter().take_while(|p| p.0 <= end).copied());
        if let Some(v) = live
            .server
            .filter(|_| end == now && self.fresh(live, false))
            .or_else(|| out.last().map(|p| p.1))
            && out.last() != Some(&(end, v))
        {
            out.push((end, v))
        }
        out
    }
}
// A server step stores (t, previous) then (t, confirmed). At the beginning
// of a cycle the former belongs to the previous week, even if t > from.
pub(super) fn cycle_samples(src: &[Pt], from: f64) -> &[Pt] {
    let first = src.partition_point(|p| p.0 < from);
    let Some(&(t, _)) = src.get(first) else {
        return &[];
    };
    let duplicates = src[first + 1..].partition_point(|p| p.0 == t);
    let visible = &src[first + duplicates..];
    // The advertised reset deadline can precede the first new-cycle poll.
    // Keep the time grid anchored to the deadline, but discard old readings
    // if a near-full reset is confirmed within the first two minutes.
    let rollover = visible
        .windows(2)
        .take_while(|pair| pair[1].0 <= from + 120.)
        .position(|pair| pair[1].1 >= 99.5 && pair[1].1 - pair[0].1 > 1.5);
    &visible[rollover.map_or(0, |i| i + 1)..]
}

pub(super) fn slice(
    src: &[Pt],
    (from, to): Domain,
    now: f64,
    live: Option<f64>,
    codex: bool,
    anchor: Option<f64>,
    fresh: bool,
) -> Vec<Pt> {
    let end = to.min(now);
    if end < from {
        return vec![];
    }
    let i = src.partition_point(|p| p.0 < from);
    let mut out = vec![];
    let window = &src[i..src.partition_point(|p| p.0 <= end)];
    let usable = live.filter(|_| fresh);
    if i > 0 {
        let prev = src[i - 1];
        if from - prev.0 <= 86400.
            && window.first().map_or_else(
                || {
                    now <= to
                        && live.is_some()
                        && from - prev.0 <= 4500.
                        && now - prev.0 <= 21600.
                        && usable.is_none_or(|v| {
                            !series_break(prev, (now, v), usize::from(!codex), false)
                        })
                },
                |&pt| pt.0 > from && !series_break(prev, pt, usize::from(!codex), false),
            )
        {
            out.push((from, prev.1));
        }
    }
    out.extend_from_slice(window);
    if now <= to {
        if let Some(&(t, last)) = out.last().filter(|p| now - p.0 <= 21600.) {
            let v = usable.unwrap_or(last);
            let rollover = ((v - last) * 10000.).round() >= 50000.
                || codex && ((v >= 99.5 && v > last + 1.5) || anchor.is_some() && v > last);
            if now == t {
                if rollover || codex && (v * 10000.).round() < (last * 10000.).round() {
                    push(&mut out, (now, v))
                }
            } else {
                out.push((now, if rollover { v } else { v.min(last) }))
            }
        } else if let Some(v) = usable {
            out.push((now, v))
        }
    }
    out
}
pub(super) fn credits_window(
    src: &[Pt],
    (a, b): Domain,
    now: f64,
    live: Option<f64>,
    fresh: bool,
) -> Vec<Pt> {
    let end = b.min(now);
    if a > end {
        return vec![];
    }
    let lo = src.partition_point(|p| p.0 < a).saturating_sub(1);
    let hi = (src.partition_point(|p| p.0 <= end) + 1).min(src.len());
    let mut pts = src[lo..hi].to_vec();
    if hi == src.len()
        && let Some(v) = live.filter(|v| *v >= 0.)
    {
        if fresh {
            push(&mut pts, (now, v))
        } else if let Some(&(t, last)) = pts.last()
            && now <= b
            && now - t <= 4500.
        {
            push(&mut pts, (now, last))
        }
    }
    let edge = |x| {
        let i = pts.partition_point(|p| p.0 < x);
        if i == 0 || i == pts.len() || pts[i].0 == x {
            return None;
        }
        let (l, r) = (pts[i - 1], pts[i]);
        (!series_break(l, r, 0, true)).then(|| (x, l.1 + (r.1 - l.1) * (x - l.0) / (r.0 - l.0)))
    };
    edge(a)
        .into_iter()
        .chain(pts.iter().copied().filter(|p| p.0 >= a && p.0 <= end))
        .chain(edge(end).filter(|_| a != end))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn newer_revision_corrects_same_tick_and_discards_stale_tail() {
        let h:History=serde_json::from_str(r#"{"codex_state_rev":1,"t":102,"series":[{"t":100,"kind":"server_step","codex_smooth_pct":11,"codex_server_pct":12},{"t":101,"codex_anchor_ts":101,"codex_smooth_pct":10,"codex_credits":80}]}"#).unwrap();
        let mut c = Clean::new(&h);
        c.reconcile(
            &h,
            Signals {
                rev: Some(2),
                anchor: Some(100.),
                rem: [Some(98.), None, None],
                server: Some(99.),
                ..Default::default()
            },
        );
        assert_eq!(c.pools[0], [(100., 98.)]);
        assert!(c.credits.is_empty());
        assert_eq!(c.steps, [(100., 99.)]);
        c.reconcile(&h, Signals::default());
        assert_eq!(c.pools[0].last(), Some(&(101., 10.)));
    }
    #[test]
    fn clipped_live_points_and_credit_topups() {
        assert_eq!(
            slice(&[(1., 99.)], (0., 10.), 10., Some(98.), false, None, true),
            [(1., 99.), (10., 98.)]
        );
        assert_eq!(
            slice(&[(1., 99.)], (0., 9.), 10., Some(98.), false, None, true),
            [(1., 99.)]
        );
        assert_eq!(
            credits_window(&[(1., 100.), (11., 90.)], (3., 9.), 15., None, true),
            [(3., 98.), (9., 92.)]
        );
        assert!(credits_window(&[(1., 100.), (11., 150.)], (3., 9.), 15., None, true).is_empty());
    }
    #[test]
    fn codex_server_step_holds_only_within_cycle() {
        let points = |prev, next| {
            let samples = [
                Sample {
                    t: 1.,
                    codex_smooth_pct: Some(prev),
                    ..Default::default()
                },
                Sample {
                    t: 2.,
                    kind: "server_step".into(),
                    codex_smooth_pct: Some(next),
                    ..Default::default()
                },
            ];
            build_continuous_codex_series(samples.iter())
        };
        assert_eq!(points(82., 100.), [(1., 82.), (2., 100.)]);
        assert_eq!(points(90., 88.), [(1., 90.), (2., 90.), (2., 88.)]);
        assert_eq!(points(90., 95.), [(1., 90.), (2., 95.)]);
        assert_eq!(points(98., 100.), [(1., 98.), (2., 100.)]);
        assert_eq!(points(90., 91.), [(1., 90.), (2., 90.), (2., 91.)]);
    }
    #[test]
    fn delayed_codex_rollover_removes_old_readings_from_both_curves() {
        let from = 1_798_500_199.;
        let src = [
            (from - 3.4, 81.6785),
            (from + 1.2, 81.6754),
            (from + 8.7, 81.6713),
            (from + 9.6, 99.9981),
            (from + 23., 99.9861),
        ];
        assert_eq!(cycle_samples(&src, from), &src[3..]);
        assert_eq!(cycle_samples(&src, from - 300.), &src);
        assert_eq!(cycle_samples(&src[..3], from), &src[1..3]);
        let clean = Clean {
            steps: vec![(from + 1.2, 82.), (from + 9.6, 100.), (from + 981., 99.)],
            ..Default::default()
        };
        let domain = (from, from + 3600.);
        let points = clean.build_codex_step_points(domain, domain.1, Signals::default(), true);
        assert_eq!(points, [(from + 9.6, 100.), (from + 981., 99.), (domain.1, 99.)]);
    }
    #[test]
    fn cycle_has_no_cross_boundary_hold_or_vertical_drop() {
        for t in [3600., 3601., 7200.] {
            let history = serde_json::from_value(serde_json::json!({
                "t": 9100,
                "series": [
                    {"t": 3599, "codex_smooth_pct": 100, "codex_server_pct": 100},
                    {"t": t, "kind": "server_step", "codex_smooth_pct": 80, "codex_server_pct": 80},
                    {"t": 8000, "kind": "server_step", "codex_smooth_pct": 79}
                ]
            })).unwrap();
            let clean = Clean::new(&history);
            let src = cycle_samples(&clean.pools[0], 3600.);
            let domain = (3600., 9000.);
            assert_eq!(
                slice(src, domain, 9100., None, true, None, true),
                [(t, 80.), (8000., 80.), (8000., 79.)]
            );
            assert_eq!(
                clean.build_codex_step_points(domain, 9100., Signals::default(), true),
                [(t, 80.), (9000., 80.)]
            );
        }
    }
    #[test]
    fn reset_breaks_smooth_series_but_preserves_server_confirmation() {
        let h:History=serde_json::from_str(r#"{"t":9000,"series":[{"t":1,"codex_smooth_pct":20,"codex_server_pct":21},{"t":9000,"kind":"server_step","codex_smooth_pct":100,"codex_server_pct":100}]}"#).unwrap();
        let c = Clean::new(&h);
        assert_eq!(c.pools[0], [(1., 20.), (9000., 100.)]);
        assert!(series_break(c.pools[0][0], c.pools[0][1], 0, false));
        assert_eq!(
            c.build_codex_step_points(
                (10., 9000.),
                9000.,
                Signals {
                    anchor: Some(1.),
                    server: Some(21.),
                    ..Default::default()
                },
                false,
            ),
            [(10., 21.), (9000., 100.)]
        );
    }
    #[test]
    fn holds_glitches_and_resets() {
        let s: Vec<_> = [90., 89., 89., 89.8, 89.7, 94.7, 96., 94.5]
            .into_iter()
            .enumerate()
            .map(|(i, v)| Sample {
                t: i as f64,
                gemini_weekly_pct: Some(v),
                kind: "agy_poll".into(),
                ..Default::default()
            })
            .collect();
        let p = smooth_high_precision_series(&s, |s| s.gemini_weekly_pct);
        assert!(p[1].1 > 89.8 && p[2].1 > 89.8);
        assert!(p[..5].windows(2).all(|w| w[0].1 >= w[1].1));
        assert_eq!(p[5].1, 94.7);
        assert!(p[6].1 <= 94.7);
    }
}
