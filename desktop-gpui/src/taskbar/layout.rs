use super::*;
use std::{collections::VecDeque, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedTier {
    Wide,
    Medium,
    Narrow,
    Mini,
    Minimal,
    Hidden,
}
use ResolvedTier::*;

pub fn resolve(
    width: i32,
    scale: f32,
    style: TaskbarStyle,
    limit: CompressionTier,
) -> ResolvedTier {
    let logical = width as f32 / scale;
    let card = style == TaskbarStyle::ClassicCard;
    let (wide, medium, narrow, minimum) = if card {
        (464., 304., 144., 44.)
    } else {
        (390., 210., 144., 48.)
    };
    match limit {
        _ if logical < minimum => Hidden,
        CompressionTier::Minimal => Minimal,
        CompressionTier::Auto | CompressionTier::Wide if logical >= wide => Wide,
        CompressionTier::Auto | CompressionTier::Wide | CompressionTier::Medium
            if logical >= medium =>
        {
            Medium
        }
        _ if logical >= narrow && limit != CompressionTier::Mini => Narrow,
        _ if card && logical >= 68. => Mini,
        _ => Minimal,
    }
}

pub fn preferred_width(style: TaskbarStyle, limit: CompressionTier) -> i32 {
    match (style, limit) {
        (TaskbarStyle::ClassicCard, tier) => match tier {
            CompressionTier::Auto => 410,
            CompressionTier::Wide => 510,
            CompressionTier::Medium => 390,
            CompressionTier::Narrow => 200,
            CompressionTier::Mini => 108,
            CompressionTier::Minimal => 48,
        },
        (_, CompressionTier::Minimal) => 72,
        (_, CompressionTier::Mini) => 88,
        (_, CompressionTier::Narrow) => 170,
        (TaskbarStyle::PureTextEco, CompressionTier::Wide) => 390,
        (TaskbarStyle::PureTextEco, _) => 216,
    }
}

#[derive(Default)]
pub struct StickyWidth {
    basis: Option<(TaskbarStyle, u32)>,
    peaks: VecDeque<(Duration, i32)>,
    current: i32,
    last: Duration,
}
impl StickyWidth {
    pub fn update(
        &mut self,
        now: Duration,
        style: TaskbarStyle,
        dpi: u32,
        template: i32,
        sample: i32,
    ) -> i32 {
        if self.basis != Some((style, dpi)) {
            *self = Self {
                basis: Some((style, dpi)),
                ..Default::default()
            };
        }
        while self.peaks.back().is_some_and(|p| p.1 <= sample) {
            self.peaks.pop_back();
        }
        self.peaks.push_back((now, sample));
        let mut since = self.last;
        while let Some(&(t, _)) = self.peaks.front() {
            let expiry = t + Duration::from_secs(60);
            if expiry > now {
                break;
            }
            since = since.max(expiry);
            self.peaks.pop_front();
        }
        let target = template.max(self.peaks.front().unwrap().1);
        let step = ((now.saturating_sub(since).as_secs_f64() * 12.) as i32).max(0);
        if step > 0 || self.current <= target {
            self.last = now;
        }
        self.current = target.max(self.current.saturating_sub(step));
        self.current
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}
impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
}
// Physical screen coordinates, including negative monitor origins. A missing
// snapshot means the provider could not establish task-button occupancy.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Occupancy {
    pub start: Option<Rect>,
    pub tray: Option<Rect>,
    pub controls: Vec<Rect>,
}

impl Occupancy {
    pub fn valid_start(&self, bar: Rect) -> Option<Rect> {
        self.start.filter(|r| {
            r.w > 0
                && r.h > 0
                && r.x < bar.x + bar.w
                && r.y < bar.y + bar.h
                && r.x + r.w > bar.x
                && r.y + r.h > bar.y
        })
    }
}

impl TaskbarPlacement {
    pub fn needs_start(self, bar: Rect) -> bool {
        self != Self::Right && bar.w >= bar.h
    }
}

pub fn solve_slot(
    bar: Rect,
    occupied: Option<&Occupancy>,
    (centered, widgets): (bool, bool),
    scale: f32,
    desired: i32,
    placement: TaskbarPlacement,
    style: TaskbarStyle,
) -> (i32, i32, i32, i32, bool) {
    let hidden = (0, 0, 0, 0, false);
    let Some(items) = occupied.filter(|o| !o.controls.is_empty()) else {
        return hidden;
    };
    let px = |n: f32| (n * scale).round() as i32;
    let gap = px(4.);
    let vertical = bar.h > bar.w;
    let axis = |r: Rect| {
        if vertical {
            (r.y - bar.y, r.h)
        } else {
            (r.x - bar.x, r.w)
        }
    };
    let len = if vertical { bar.h } else { bar.w };
    let minimum = if vertical {
        px(72.)
    } else {
        let dp = if style == TaskbarStyle::ClassicCard {
            44.
        } else {
            48.
        };
        (dp * scale).ceil() as i32
    };
    let target = if vertical { px(108.) } else { desired };
    let anchor = items.valid_start(bar);
    if placement.needs_start(bar) && anchor.is_none() {
        return hidden;
    }
    let start = anchor.map(axis);
    let allow_left = !vertical && (centered || placement == TaskbarPlacement::LeftEdge);
    let mut cursor = if allow_left && start.is_some() {
        gap + if widgets { px(190.) } else { 0 }
    } else {
        start.map_or(gap, |(x, w)| x + w + gap)
    };
    let mut limit = items.tray.map_or(len, |t| axis(t).0.min(len)) - gap;
    let mut blocked = Vec::new();
    for &r in items.controls.iter().chain(items.start.iter()) {
        if r.w <= 0
            || r.h <= 0
            || r.x >= bar.x + bar.w
            || r.y >= bar.y + bar.h
            || r.x + r.w <= bar.x
            || r.y + r.h <= bar.y
        {
            continue;
        }
        let (x, w) = axis(r);
        blocked.push((x - gap, x + w + gap));
    }
    if blocked.is_empty() {
        return hidden;
    }
    blocked.sort_unstable();
    // Without a native or UIA anchor the unobserved outer edge is
    // ambiguous. Only consider gaps bounded by measured controls there.
    if start.is_none() {
        cursor = cursor.max(blocked[0].1);
    }
    if items.tray.is_none() {
        limit = limit.min(blocked.last().unwrap().0);
    }
    // Prefer the requested side even when compressed. Search other gaps
    // only if it cannot fit the smallest tier.
    let prefer_left = allow_left && placement != TaskbarPlacement::Right;
    let mut best = None;
    for (lo, hi) in blocked.into_iter().chain([(limit, limit)]) {
        let end = lo.min(limit);
        let width = target.min(end - cursor);
        if width >= minimum {
            let left = start.is_some_and(|(x, _)| end <= x);
            let edge = left && (placement == TaskbarPlacement::LeftEdge || !prefer_left);
            let x = if edge { cursor } else { end - width };
            let rank = (left == prefer_left, width, if edge { -x } else { x });
            best = best.max(Some((rank, x, width)));
        }
        cursor = cursor.max(hi);
        if cursor >= limit {
            break;
        }
    }
    let Some((_, x, w)) = best else {
        return hidden;
    };
    if vertical {
        return (0, x, bar.w, w, bar.w >= px(44.));
    }
    let band = items
        .start
        .filter(|s| s.h > 0)
        .map_or(bar.h, |s| s.h.min(bar.h));
    let h = if desired >= px(464.) && band >= px(48.) {
        px(44.)
    } else {
        px(42.)
    }
    .min((band - px(4.)).max(0));
    (x, bar.h - (band + h) / 2, w, h, h >= px(12.))
}
pub fn health(s: &TaskbarSnapshot) -> bool {
    s.radar_mode != "off" && (!s.radar_healthy || s.radar_stale)
}
pub fn marker(p: &PoolReading) -> &'static str {
    if p.unread_forecast == 0 {
        return "";
    }
    match p.forecast_badge.unwrap_or(ForecastBadge::Forecast) {
        ForecastBadge::Forecast => "⚡",
        ForecastBadge::ResetConfirmed => "↻",
        ForecastBadge::BankedCredit => "🎁",
        ForecastBadge::VerifiedLanded => "✓",
    }
}
pub fn value(p: &PoolReading) -> String {
    if p.credits_mode {
        p.credits.filter(|v| v.is_finite()).map(|v| {
            if v.abs() >= 10000. {
                format!("{v:.1e}cr")
            } else {
                format!("{v:.0}cr")
            }
        })
    } else {
        p.rem_pct
            .filter(|v| v.is_finite())
            .map(|v| format!("{:.0}%", v.clamp(0., 100.)))
    }
    .unwrap_or_else(|| "—".into())
}
pub fn worst(s: &TaskbarSnapshot) -> usize {
    (0..3)
        .min_by_key(|&i| s.pools[i].rem_pct.map_or(101, |v| v.round() as i32))
        .unwrap()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tiers() {
        assert_eq!(
            [464, 463, 304, 303, 144, 143, 68, 67, 44, 43].map(|w| resolve(
                w,
                1.,
                TaskbarStyle::ClassicCard,
                CompressionTier::Auto
            )),
            [
                Wide, Medium, Medium, Narrow, Narrow, Mini, Mini, Minimal, Minimal, Hidden
            ]
        );
        assert_eq!(
            resolve(420, 2., TaskbarStyle::PureTextEco, CompressionTier::Wide),
            Medium
        );
        assert_eq!(
            resolve(800, 1., TaskbarStyle::ClassicCard, CompressionTier::Narrow),
            Narrow
        );
    }
    #[test]
    fn classic_widths_and_dpi_boundaries() {
        let style = TaskbarStyle::ClassicCard;
        use CompressionTier as T;
        assert_eq!(
            [T::Auto, T::Wide, T::Medium, T::Narrow, T::Mini, T::Minimal]
                .map(|t| preferred_width(style, t)),
            [410, 510, 390, 200, 108, 48]
        );
        for scale in [1f32, 1.25, 1.5, 2.] {
            for (w, tier, below) in [
                (464, Wide, Medium),
                (304, Medium, Narrow),
                (144, Narrow, Mini),
                (68, Mini, Minimal),
                (44, Minimal, Hidden),
            ] {
                let physical = (w as f32 * scale).ceil() as i32;
                assert_eq!(resolve(physical, scale, style, T::Auto), tier);
                assert_eq!(resolve(physical - 1, scale, style, T::Auto), below);
            }
        }
    }
    #[test]
    fn stable() {
        let mut s = StickyWidth::default();
        let mut at = |t, dpi, n| {
            s.update(
                Duration::from_secs(t),
                TaskbarStyle::ClassicCard,
                dpi,
                100,
                n,
            )
        };
        assert_eq!(
            [
                at(0, 96, 99),
                at(1, 96, 150),
                at(60, 96, 100),
                at(62, 96, 100),
                at(66, 96, 100),
                at(67, 96, 180),
                at(68, 144, 110)
            ],
            [100, 150, 150, 138, 100, 180, 110]
        );
    }
    #[test]
    fn slots() {
        use TaskbarPlacement::*;
        let b = Rect::new(-1600, 0, 1600, 64);
        let mut o = Occupancy {
            start: Some(Rect::new(-1000, 16, 44, 48)),
            tray: Some(Rect::new(-160, 0, 160, 64)),
            controls: vec![Rect::new(-956, 16, 356, 48)],
        };
        let slot = |o: &Occupancy, side, desired| {
            solve_slot(
                b,
                Some(o),
                (true, true),
                1.,
                desired,
                side,
                TaskbarStyle::ClassicCard,
            )
        };
        assert_eq!(slot(&o, Right, 300), (1136, 19, 300, 42, true));
        assert_eq!(slot(&o, LeftStart, 300).0, 296);
        assert_eq!(slot(&o, LeftEdge, 300).0, 194);
        assert_eq!(slot(&o, Right, 440).0, 1004);
        // The last app extends beyond the mirrored Start boundary.
        o.controls.insert(0, Rect::new(-620, 10, 360, 50));
        assert_eq!(slot(&o, Right, 410), (1344, 19, 92, 42, true));
        o.controls.push(Rect::new(-260, 0, 90, 64));
        assert_eq!(slot(&o, Right, 300).0, 194);
        o.controls.push(Rect::new(-1600, 0, 600, 64));
        assert!(!slot(&o, Right, 300).4);
    }

    #[test]
    fn measured_gaps_without_start_or_tray_handles() {
        for scale in [1., 1.25, 1.5, 2.] {
            let px = |v: i32| (v as f32 * scale).round() as i32;
            let b = Rect::new(-px(1200), -px(48), px(1200), px(48));
            let r = |x, w| Rect::new(b.x + px(x), b.y, px(x + w) - px(x), b.h);
            let solve = |o: Option<&Occupancy>| {
                solve_slot(
                    b,
                    o,
                    (false, false),
                    scale,
                    px(410),
                    TaskbarPlacement::Right,
                    TaskbarStyle::ClassicCard,
                )
            };
            assert!(!solve(None).4);
            assert!(!solve(Some(&Occupancy::default())).4);
            let partial = Occupancy {
                controls: vec![r(500, 60)],
                ..Default::default()
            };
            assert!(!solve(Some(&partial)).4);
            let o = Occupancy {
                controls: vec![r(1080, 120), r(0, 800), r(790, 90), r(990, 60), r(1200, 80)],
                ..Default::default()
            };
            let (x, _, w, _, shown) = solve(Some(&o));
            assert!(shown);
            assert_eq!(x, px(880) + px(4));
            assert_eq!(x + w, px(990) - px(4));
            assert!(
                o.controls
                    .iter()
                    .all(|r| b.x + x + w <= r.x || b.x + x >= r.x + r.w)
            );
        }
    }

    #[test]
    fn vertical_and_left_aligned_crowding() {
        let mut o = Occupancy {
            start: Some(Rect::new(0, 0, 52, 48)),
            tray: Some(Rect::new(0, 828, 52, 72)),
            controls: vec![Rect::new(0, 48, 52, 500)],
        };
        assert_eq!(
            solve_slot(
                Rect::new(0, 0, 52, 900),
                Some(&o),
                (false, false),
                1.,
                390,
                TaskbarPlacement::Right,
                TaskbarStyle::ClassicCard
            ),
            (0, 716, 52, 108, true)
        );
        o.tray = Some(Rect::new(900, 0, 100, 48));
        o.controls = vec![Rect::new(52, 0, 795, 48)];
        let solve = |style| {
            solve_slot(
                Rect::new(0, 0, 1000, 48),
                Some(&o),
                (false, false),
                1.,
                390,
                TaskbarPlacement::Right,
                style,
            )
        };
        assert_eq!(solve(TaskbarStyle::ClassicCard).2, 45);
        assert!(!solve(TaskbarStyle::PureTextEco).4);
    }
    #[test]
    fn fragmented_taskbars_never_cover_a_control() {
        use TaskbarPlacement::*;
        let bar = Rect::new(-1920, 980, 1920, 60);
        for centered in [false, true] {
            for side in [Right, LeftEdge, LeftStart] {
                for n in 0..=25 {
                    let start = Rect::new(if centered { -1300 } else { -1920 }, 980, 60, 60);
                    let tray = Rect::new(-220, 980, 220, 60);
                    let mut controls =
                        vec![Rect::new(-480, 1038, 60, 2), Rect::new(-1910, 980, 180, 60)];
                    controls.extend(
                        (0..n)
                            .rev()
                            .map(|i| Rect::new(start.x + 60 + 55 * i, 980, 56, 60)),
                    );
                    let items = Occupancy {
                        start: Some(start),
                        tray: Some(tray),
                        controls,
                    };
                    let (x, _, w, _, visible) = solve_slot(
                        bar,
                        Some(&items),
                        (centered, true),
                        1.25,
                        512,
                        side,
                        TaskbarStyle::ClassicCard,
                    );
                    if visible {
                        assert!(x >= 0 && x + w <= bar.w && w >= 55);
                        for r in items.controls.iter().chain([&start, &tray]) {
                            assert!(bar.x + x + w + 5 <= r.x || bar.x + x >= r.x + r.w + 5);
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn legacy_settings_default_to_tray_side() {
        let prefs: TaskbarTray = serde_json::from_str(r#"{"style":"card"}"#).unwrap();
        assert_eq!(prefs.placement, "right");
        let config = TaskbarConfig::from(&prefs);
        assert_eq!(config.placement, TaskbarPlacement::Right);
        assert_eq!(preferred_width(config.style, config.compression_tier), 410);
        assert_eq!(
            preferred_width(TaskbarStyle::PureTextEco, CompressionTier::Auto),
            216
        );
    }
    #[test]
    fn radar() {
        let mut s = TaskbarSnapshot::default();
        assert!(!health(&s));
        s.radar_mode = "on".into();
        assert!(health(&s));
        s.radar_healthy = true;
        assert!(!health(&s));
        s.radar_stale = true;
        assert!(health(&s));
        for (badge, symbol) in [
            (ForecastBadge::Forecast, "⚡"),
            (ForecastBadge::ResetConfirmed, "↻"),
            (ForecastBadge::BankedCredit, "🎁"),
            (ForecastBadge::VerifiedLanded, "✓"),
        ] {
            s.pools[1].unread_forecast = 1;
            s.pools[1].forecast_badge = Some(badge);
            assert_eq!(s.pools.each_ref().map(marker), ["", symbol, ""]);
        }
    }
}
