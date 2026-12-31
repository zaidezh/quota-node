#[path = "viewport.rs"]
mod viewport;
use crate::{
    ipc::History,
    motion::{HoverWand, STRING_RADIUS, WandStyle},
    paint::*,
};
use chrono::{Local, TimeZone};
use gpui_kit::*;
use std::sync::Arc;
#[path = "buckets.rs"]
mod buckets;
use buckets::Buckets;
pub use buckets::{Density as BucketDensity, Options as BucketOptions};
#[path = "chart_series.rs"]
mod series;
pub use buckets::{choose_bucket_sec, fmt_bucket_label};
pub use viewport::{AxisMode, Viewport, WEEK};
use viewport::{Domain, countdown, show_now};

use crate::lanes::{AXIS, GAP, LaneWindow, row_height};

fn hover_visible(hovered: bool, inside: bool, alpha: f32) -> bool {
    hovered && inside && alpha > 0.
}
#[derive(Clone, Default, PartialEq)]
struct ResetWindowBand {
    key: String,
    start: f64,
    end: f64,
    confidence: Option<f32>,
    verified: bool,
    title: String,
    window_label: String,
}

struct BandStyle {
    ink: u32,
    fill: f32,
    edge: f32,
    cap: f32,
}

impl ResetWindowBand {
    fn style(&self) -> BandStyle {
        let (fill, edge, cap) = match self.confidence {
            Some(v) if v >= 0.80 => (0.15, 0.65, 0.85),
            Some(v) if v < 0.45 => (0.06, 0.26, 0.35),
            _ => (0.10, 0.42, 0.55),
        };
        BandStyle {
            ink: if self.verified { COLORS[1] } else { ACCENT },
            fill,
            edge,
            cap,
        }
    }

    fn span(&self, g: LaneGeometry) -> Option<(f32, f32)> {
        let r = g.plot_bounds;
        let (a, b) = g.time_domain;
        if b <= a || r.w <= 0. || self.end < a || self.start > b || self.start > self.end {
            return None;
        }
        let x = |t: f64| r.x + r.w * ((t - a) / (b - a)).clamp(0., 1.) as f32;
        let (l, h) = (x(self.start), x(self.end));
        let w = (h - l).max(2.).min(r.w);
        Some((((l + h - w) * 0.5).clamp(r.x, r.x + (r.w - w)), w))
    }

    fn hit(&self, g: LaneGeometry, t: f64) -> bool {
        let Some((_, width)) = self.span(g) else {
            return false;
        };
        let (a, b) = g.time_domain;
        let pad = if width <= 2. { 3. } else { 0.0001 } * (b - a) / g.plot_bounds.w as f64;
        (a..=b).contains(&t) && (self.start - pad..=self.end + pad).contains(&t)
    }

    fn pct(&self) -> Option<u8> {
        self.confidence.map(|v| (v * 100.).round() as u8)
    }

    fn hint(&self) -> String {
        let state = if self.verified {
            "✅ 重置窗口已到账 ·"
        } else {
            "⚡ 重置区间"
        };
        let pct = self
            .pct()
            .map_or(String::new(), |v| format!(" · 置信度 {v}%"));
        format!("{state} {}{pct}", self.window_label)
    }

    fn paint(&self, p: &mut Painter, g: LaneGeometry) {
        let Some((x, w)) = self.span(g) else { return };
        let r = g.plot_bounds;
        let s = self.style();
        p.area_alpha(Rect::new(x, r.y, w, r.h), 0., s.ink, s.fill);
        for edge in [x, x + w - 1.] {
            let mut y = 0.;
            while y < r.h {
                p.rect_alpha(
                    Rect::new(edge, r.y + y, 1., (r.h - y).min(4.)),
                    0.,
                    s.ink,
                    s.edge,
                );
                y += 7.;
            }
        }
        p.rect_alpha(Rect::new(x, r.y, w, r.h.min(2.)), 0., s.ink, s.cap);
        if w >= 42. && r.h >= 20. {
            let text = if self.verified {
                "✅".into()
            } else {
                self.pct().map_or("⚡".into(), |v| format!("⚡ {v}%"))
            };
            let line = p.shape_size(text, s.ink, 10.);
            p.paint_line(x + 3., r.y + 2., &line);
        }
    }
}

#[derive(Default)]
pub struct Chart {
    reset_windows: [Vec<ResetWindowBand>; 3],
    forecast: [Option<crate::forecast::Lane>; 3],
    pub options: BucketOptions,
    pub custom_cursor: bool,
    prepared_options: BucketOptions,
    lanes: [LanePlot; 3],
    grids: [Option<gpui::Path>; 3],
    pixel_grid: PixelGrid,
    prepared_forecast: [Option<crate::forecast::Lane>; 3],
    clean: series::Clean,
    signals: series::Signals,
    prepared_signals: series::Signals,
    domains: [Domain; 3],
    gauges: bool,
    wide_axis: bool,
    window: LaneWindow,
    pool_name_lines: Option<([String; 3], [ShapedLine; 3])>,
    tip_time_cache: Option<(String, ShapedLine)>,
    tip_val_cache: [Option<(String, ShapedLine)>; 3],
    probe_cache: [Option<(String, ShapedLine)>; 2],
    empty_line: Option<ShapedLine>,
    samples: [Vec<(f64, f64)>; 3],

    view: Viewport,
    bucket: bool,
    bins: Buckets,
    y_labels: Vec<(f32, f32, ShapedLine)>,
    x_labels: Vec<(f32, f32, ShapedLine)>,
    bounds: Option<Bounds<Pixels>>,

    source: std::sync::Weak<History>,
}

use crate::layout_plan::{GAUGE, axis_width};
#[derive(Default, Clone, Copy)]
struct LaneGeometry {
    plot_bounds: Rect,
    gauge_bounds: Rect,
    y_domain: Domain,
    time_domain: Domain,
}
impl LaneGeometry {
    fn new(
        r: Rect,
        slot: usize,
        count: usize,
        bucket: bool,
        wide_axis: bool,
        y_domain: Domain,
        time_domain: Domain,
    ) -> Self {
        let h = row_height(r.h, count);
        let plot_bounds = if bucket {
            Rect::new(r.x, r.y + slot as f32 * (h + GAP), r.w, h)
        } else {
            r
        };
        let gauge_bounds = Rect::new(
            r.x - axis_width(wide_axis) - GAUGE,
            plot_bounds.y,
            GAUGE,
            plot_bounds.h,
        );
        Self {
            plot_bounds,
            gauge_bounds,
            y_domain,
            time_domain,
        }
    }
    fn y(&self, v: f64) -> f32 {
        let (a, b) = self.y_domain;
        sample_y(self.plot_bounds, (v - a) / (b - a).max(0.5) * 100.)
    }
    fn fill(&self, v: f64) -> Rect {
        let g = self.gauge_bounds;
        let y = self.y(v);
        Rect::new(g.x, y, g.w, (g.y + g.h - y).max(0.))
    }
}
fn plot(area: Rect, bucket: bool, credit: bool, gauges: bool) -> Rect {
    let (left, right) = crate::layout_plan::plot_insets(bucket, credit, gauges);
    Rect::new(
        area.x + left,
        area.y,
        (area.w - left - right).max(1.),
        (area.h - AXIS - GAP).max(1.),
    )
}
fn axis_label(v: f64, credit: bool) -> String {
    if credit && v >= 1_000_000. {
        format!("{:.1}M", v / 1_000_000.)
    } else if credit && v >= 10_000. {
        format!("{:.1}k", v / 1000.)
    } else if credit && v < 100. && v.fract() != 0. {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    }
}
fn now_hairline(plot: Rect, domain: Domain, now: f64) -> Option<Rect> {
    if !show_now(domain, now) {
        return None;
    }
    let f = ((now - domain.0) / (domain.1 - domain.0)) as f32;
    let left = (plot.w * f - 0.5).clamp(0., (plot.w - 1.).max(0.));
    Some(Rect::new(plot.x + left, plot.y, 1., plot.h))
}
fn tick_edges(axis: Rect, y: f32) -> [Rect; 2] {
    [axis.x, axis.x + axis.w - 3.].map(|x| {
        Rect::new(
            x,
            (y - 0.5).clamp(axis.y, axis.y + (axis.h - 1.).max(0.)),
            3.,
            1.,
        )
    })
}
fn draw_tick(p: &mut Painter, axis: Rect, y: f32, line: &ShapedLine) {
    for tick in tick_edges(axis, y) {
        p.rect(tick, 0., 0x596272);
    }
    let center = y.clamp(axis.y + 6., axis.y + (axis.h - 6.).max(6.));
    p.paint_line(
        axis.x + (axis.w - f32::from(line.width)) * 0.5,
        center - 8.5,
        line,
    );
}
pub(crate) fn pool_label(i: usize, name: &str) -> &str {
    if name == ["Codex", "Gemini", "Claude"][i] {
        ["龙娘", "哈基米", "大小姐"][i]
    } else {
        name
    }
}
fn ticks(r: Rect) -> usize {
    ((r.w / 120.) as usize).clamp(4, 8)
}
fn time(ts: f64, pattern: &str) -> String {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|d| d.format(pattern).to_string())
        .unwrap_or_default()
}

fn sample_y(r: Rect, v: f64) -> f32 {
    r.y + r.h * (1. - v.clamp(0., 100.) as f32 / 100.)
}

fn nearest(samples: &[(f64, f64)], t: f64) -> Option<(f64, f64)> {
    let idx = samples.partition_point(|s| s.0 < t);
    samples[idx.saturating_sub(1)..(idx + 1).min(samples.len())]
        .iter()
        .copied()
        .min_by(|a, b| (a.0 - t).abs().total_cmp(&(b.0 - t).abs()))
}

fn cached_line<'a>(
    p: &Painter,
    slot: &'a mut Option<(String, ShapedLine)>,
    text: String,
    color: u32,
) -> &'a ShapedLine {
    if slot.as_ref().is_none_or(|(old, _)| *old != text) {
        let line = p.shape(text.clone(), color);
        *slot = Some((text, line));
    }
    &slot.as_ref().unwrap().1
}

/// Per-pixel envelope decimation: collapses thousands of dense samples sharing a
/// single horizontal pixel column into at most `[first, min, max, last]` points so
/// GPU path tessellation stays < 1 ms at 200 Hz with zero visual spike loss.
fn decimate_segment(grid: PixelGrid, pts: &[(f32, f32)], out: &mut Vec<(f32, f32)>) {
    let mut i = 0;
    while i < pts.len() {
        let col = (pts[i].0 * grid.0).floor() as i32;
        let first = pts[i];
        let mut min_p = first;
        let mut max_p = first;
        let mut last = first;
        i += 1;
        while i < pts.len() && (pts[i].0 * grid.0).floor() as i32 == col {
            let p = pts[i];
            if p.1 < min_p.1 {
                min_p = p;
            }
            if p.1 > max_p.1 {
                max_p = p;
            }
            last = p;
            i += 1;
        }
        let push_uniq = |buf: &mut Vec<(f32, f32)>, pt_v: (f32, f32)| {
            if buf
                .last()
                .is_none_or(|&(lx, ly)| (lx - pt_v.0).abs() > 0.05 || (ly - pt_v.1).abs() > 0.05)
            {
                buf.push(pt_v);
            }
        };
        push_uniq(out, first);
        // Emit vertical extrema in chronological order (approx by x) to preserve crisp spikes.
        if min_p.0 <= max_p.0 {
            push_uniq(out, min_p);
            push_uniq(out, max_p);
        } else {
            push_uniq(out, max_p);
            push_uniq(out, min_p);
        }
        push_uniq(out, last);
    }
}

fn stroke(grid: PixelGrid, points: &[(f32, f32)], width: f32) -> Option<gpui::Path> {
    let mut reduced = Vec::new();
    decimate_segment(grid, points, &mut reduced);
    // A subpixel run can collapse to a single point at a cycle boundary.
    // Extending it by one logical pixel draws a fictitious horizontal step.
    if reduced.len() < 2 {
        return None;
    }
    let width = grid.thickness(width);
    let mut pen = PathBuilder::default().with_style(gpui::PathStyle::Stroke(gpui::StrokeOptions {
        line_width: width,
        line_cap: gpui::LineCap::Round,
        line_join: gpui::LineJoin::Round,
        ..Default::default()
    }));
    append_run(&mut pen, grid, &reduced, width);
    pen.build().ok()
}

#[derive(Default)]
struct LanePlot {
    prediction: Option<crate::forecast::Lane>,
    geometry: LaneGeometry,
    credit: bool,
    color: u32,
    paths: Vec<(gpui::Path, u32)>,
    dots: Vec<(f32, f32)>,
}
fn domain(values: impl Iterator<Item = f64>, credit: bool, zoom: bool) -> (f64, f64) {
    let (lo, hi) = values.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| {
        (a.min(v), b.max(v))
    });
    if !lo.is_finite() || (!credit && !zoom) {
        return (0., 100.);
    }
    if credit {
        let pad = if lo >= hi {
            25f64.max(hi * 0.05)
        } else {
            10f64.max((hi - lo) * 0.16)
        };
        return (
            if !zoom && lo < hi * 0.55 {
                0.
            } else {
                (lo - pad).floor().max(0.)
            },
            (hi + pad).ceil(),
        );
    }
    if lo >= hi {
        return ((lo - 6.).floor().max(0.), (hi + 6.).ceil().min(100.));
    }
    let pad = 2f64.max((hi - lo) * 0.16);
    (
        ((lo - pad) / 2.).floor().max(0.) * 2.,
        ((hi + pad) / 2.).ceil().min(50.) * 2.,
    )
}
fn series_break(a: (f64, f64), b: (f64, f64), i: usize, credit: bool) -> bool {
    let (dt, dv) = (b.0 - a.0, b.1 - a.1);
    if credit {
        return dt > 4500. || (dv * 100.).round() >= 5000.;
    }
    if (i == 0 && b.1 >= 99.5 && dv > 1.5) || (dv * 10000.).round() >= 50000. {
        return true;
    }
    if i == 0 && (dt == 0. || dv == 0.) {
        return false;
    }
    dt > 4500. || (dt < 120. && dv < -4.)
}
fn value_at(pts: &[(f64, f64)], t: f64, i: usize, credit: bool) -> Option<f64> {
    let k = pts.partition_point(|v| v.0 <= t);
    if k > 0 && k < pts.len() {
        let (a, b) = (pts[k - 1], pts[k]);
        if a.0 == t {
            return Some(a.1);
        }
        if !series_break(a, b, i, credit) {
            return Some(a.1 + (b.1 - a.1) * (t - a.0) / (b.0 - a.0));
        }
    }
    nearest(pts, t)
        .filter(|p| (p.0 - t).abs() <= 60.)
        .map(|p| p.1)
}
fn append_run(pen: &mut PathBuilder, grid: PixelGrid, points: &[(f32, f32)], width: f32) {
    pen.move_to(grid.stroke_point(points, 0, width));
    for i in 1..points.len() {
        pen.line_to(grid.stroke_point(points, i, width));
    }
}

fn dashed(
    grid: PixelGrid,
    points: &[(f32, f32)],
    width: f32,
    dash: f32,
    gap: f32,
) -> Option<gpui::Path> {
    if points.len() < 2 {
        return None;
    }
    let width = grid.thickness(width);
    let mut pen = PathBuilder::stroke(px(width))
        .dash_array(&[px(grid.thickness(dash)), px(grid.thickness(gap))]);
    append_run(&mut pen, grid, points, width);
    pen.build().ok()
}
impl LanePlot {
    fn curves(
        &mut self,
        grid: PixelGrid,
        i: usize,
        bins: Option<&Buckets>,
        samples: &[(f64, f64)],
        x: impl Fn(f64) -> f32,
    ) {
        let point = |(t, v)| (x(t), self.geometry.y(v));
        let mut run = Vec::new();
        let mut color = self.color;
        let mut paths = Vec::new();
        let mut dots = Vec::new();
        let mut flush = |run: &mut Vec<_>, color: u32| {
            if run.len() > 1
                && let Some(path) = stroke(grid, run, if bins.is_some() { 2.2 } else { 2.1 })
            {
                paths.push((path, (color << 8) | 255))
            }
            run.clear()
        };

        let mut connected = false;
        for (j, &pt) in samples.iter().enumerate() {
            if let Some(&next) = samples.get(j + 1)
                && !series_break(pt, next, i, self.credit)
            {
                let ink = bins.map_or(self.color, |b| b.segment_color(i, pt.0, next.0, self.color));
                if ink != color {
                    flush(&mut run, color);
                    color = ink
                }
                if run.is_empty() {
                    run.push(point(pt))
                }
                run.push(point(next));
                connected = true;
            } else {
                flush(&mut run, color);
                if !connected {
                    dots.push(point(pt))
                }
                connected = false;
            }
        }
        self.paths.extend(paths);
        self.dots = dots;
    }
}
struct BucketSpan {
    left: f32,
    width: f32,
    shade: f32,
}

// Project the epoch grid once per lane. Rounding a normalized f32 fraction
// before scaling can move nominal half-pixel edges to opposite sides of a tie.
fn bucket_spans(
    row: Rect,
    (start, end): Domain,
    first: f64,
    step: f64,
    now: f64,
    scale: f32,
) -> impl Fn(usize) -> Option<BucketSpan> {
    let scale = f64::from(scale.max(1.));
    let left = f64::from(row.x) * scale;
    let rate = f64::from(row.w) * scale / (end - start);
    let origin = left + (first - start) * rate;
    let pitch = step * rate;
    let right = left + (now.clamp(start, end) - start) * rate;
    let edge = move |k: usize| (origin + k as f64 * pitch).clamp(left, right).round();
    // React reserves 0.6 logical px above 2.4 px. Decide once for the
    // whole grid so alternating 2/3-pixel spans never lose every other seam.
    let gap = if pitch > 2.4 * scale {
        (0.6 * scale).round()
    } else {
        0.
    };
    move |k| {
        let x = edge(k);
        let width = edge(k + 1) - x;
        (width > 0.).then(|| BucketSpan {
            left: (x / scale) as f32,
            width: ((width - gap).max(1.) / scale) as f32,
            // A one-pixel gap can disappear under downsampling. Darken the
            // last filled pixel as well, without shrinking the colored bar.
            shade: if gap == 1. && pitch >= 5. && width >= 3. {
                (1. / scale) as f32
            } else {
                0.
            },
        })
    }
}

const PINK: u32 = 0xf472b6;
fn hatch(p: &mut Painter, r: Rect) {
    p.area_alpha(r, 0., PINK, 0.13);
    let mut pen = PathBuilder::stroke(px(p.grid().thickness(1.5)));
    let mut dx = 0.;
    while dx < r.w + 0.7 * r.h {
        let y0 = ((dx - r.w) / 0.7).max(0.);
        let y1 = (dx / 0.7).min(r.h);
        if y1 > y0 {
            pen.move_to(pt(r.x + dx - 0.7 * y0, r.y + y0));
            pen.line_to(pt(r.x + dx - 0.7 * y1, r.y + y1))
        }
        dx += 7.32;
    }
    if let Ok(path) = pen.build() {
        p.window.paint_path(path, rgba((PINK << 8) | 87))
    }
}
// Prepare from the same immutable history used by the chart. Live corrections
// still use the latest signals on the UI thread at paint time.
pub(crate) struct PreparedSeries {
    source: std::sync::Weak<History>,
    clean: series::Clean,
}

impl PreparedSeries {
    pub(crate) fn new(history: &Arc<History>) -> Self {
        Self {
            source: Arc::downgrade(history),
            clean: series::Clean::new(history),
        }
    }
}

impl Chart {
    pub(crate) fn install(&mut self, data: PreparedSeries) {
        self.source = data.source;
        self.clean = data.clean;
        self.bounds = None;
    }

    pub fn set_window(&mut self, window: &LaneWindow) {
        if &self.window != window {
            self.bounds = None;
            self.window = window.clone();
        }
    }
    pub fn contains_plot(&self, p: Point<Pixels>) -> bool {
        self.window.bound().any(|i| {
            let r = self.lanes[i].geometry.plot_bounds;
            r.w > 0. && r.contains(p) && p.y < px(r.y + r.h)
        })
    }
    // Bridge only internal dividers between two populated lanes. Clicks and
    // zoom still use contains_plot, and unbound slots remain outside the chart.
    pub fn contains_hover(&self, p: Point<Pixels>, style: WandStyle) -> bool {
        if self.contains_plot(p) {
            return true;
        }
        if style != WandStyle::BuoyantFloat || !self.bucket {
            return false;
        }
        let slots = self.window.slots();
        slots.clone().zip(slots.skip(1)).any(|(a, b)| {
            let (Some(i), Some(j)) = (a.2, b.2) else {
                return false;
            };
            let upper = self.lanes[i].geometry.plot_bounds;
            let lower = self.lanes[j].geometry.plot_bounds;
            upper.w > 0.
                && (px(upper.x)..=px(upper.x + upper.w)).contains(&p.x)
                && (px(upper.y + upper.h)..px(lower.y)).contains(&p.y)
        })
    }

    fn hover_readout(
        &self,
        r: Rect,
        wand: &HoverWand,
        axis: AxisMode,
        hit: usize,
    ) -> ([f64; 3], [f32; 3], String) {
        let x = wand.vis_x;
        let fraction = ((x - r.x) / r.w).clamp(0., 1.) as f64;
        let mut times = self.domains.map(|(a, b)| a + fraction * (b - a));
        let t = times[hit];
        let mut positions = [x; 3];
        if axis == AxisMode::ResetSplit {
            times = [t; 3];
            // Only other lanes need the shared timestamp projected back to X.
            for (i, (a, b)) in self.domains.iter().copied().enumerate() {
                if i != hit {
                    positions[i] = r.x + r.w * ((t - a) / (b - a)) as f32;
                }
            }
        }
        let label = if axis == AxisMode::ResetAlign {
            countdown(viewport::WEEK * (1. - fraction))
        } else {
            time(t, "%m/%d  %H:%M:%S")
        };
        (times, positions, label)
    }

    pub fn wide_axis(&self) -> bool {
        self.wide_axis
    }
    pub fn gauges_visible(&self) -> bool {
        self.gauges
    }
    pub fn set_gauges(&mut self, enabled: bool) {
        if enabled != self.gauges {
            self.bounds = None;
            self.gauges = enabled;
        }
    }
    pub fn signal(&mut self, live: &crate::ipc::Live) {
        let c = &live.codex;
        let s = series::Signals {
            server: c.server_rem_int,
            anchor: c.last_anchor_ts,
            rev: c.state_rev,
            credits: c.credits,
            mode: c.credits_mode,
            rem: [c.rem_pct, live.gemini.rem_pct, live.claude_agy.rem_pct],
        };

        let radar = &live.reset_radar;
        let notices = if radar.active_windows.is_empty() {
            &radar.active_notices
        } else {
            &radar.active_windows
        };
        let mut windows: [Vec<ResetWindowBand>; 3] = Default::default();
        for n in notices {
            let Some((start, end)) = n.window() else {
                continue;
            };
            let Some(label) = n.format_window_local() else {
                continue;
            };
            for (i, lane) in windows.iter_mut().enumerate() {
                if n.matches_pool(i) && (n.key.is_empty() || !lane.iter().any(|b| b.key == n.key)) {
                    lane.push(ResetWindowBand {
                        key: n.key.clone(),
                        start: start as f64,
                        end: end as f64,
                        confidence: n
                            .confidence
                            .filter(|v| v.is_finite())
                            .map(|v| v.clamp(0., 1.)),
                        verified: n.is_verified_for_pool(i),
                        title: n.title.clone(),
                        window_label: label.clone(),
                    });
                }
            }
        }
        if windows != self.reset_windows {
            self.reset_windows = windows;
            self.bounds = None;
        }
        self.signals = s;
        self.forecast = std::array::from_fn(|i| {
            let pool = [&live.codex, &live.gemini, &live.claude_agy][i];
            let cr = i == 0 && crate::kpi::credits_mode(pool);
            crate::forecast::Lane::new(
                pool,
                cr,
                live.pace_window_sec.unwrap_or(300),
                live.t.unwrap_or_default(),
            )
        });
    }
    pub fn area(&self, area: Rect, bucket: bool) -> Rect {
        plot(area, bucket, self.wide_axis, self.gauges)
    }
    pub fn hit_lane(&self, y: f32) -> usize {
        self.window
            .bound()
            .find(|&i| {
                let r = self.lanes[i].geometry.plot_bounds;
                y <= r.y + r.h
            })
            .unwrap_or_else(|| self.window.bound().next_back().unwrap_or(0))
    }
    fn prepare_lanes(&mut self, r: Rect, now: f64, credit: bool) {
        let mut steps = if credit || !self.window.bound().any(|i| i == 0) {
            vec![]
        } else {
            self.clean.build_codex_step_points(
                self.domains[0],
                now,
                self.signals,
                self.view.axis.is_reset(),
            )
        };
        let shared = domain(
            self.window
                .bound()
                .filter(|&i| i != 0 || !credit)
                .flat_map(|i| &self.samples[i])
                .chain(&steps)
                .map(|p| p.1),
            false,
            self.options.auto_zoom,
        );
        for (slot, _, source) in self.window.slots() {
            let Some(i) = source else {
                continue;
            };
            let base = COLORS[i];
            let (start, end) = self.domains[i];
            let x = |t: f64| r.x + r.w * ((t - start) / (end - start)) as f32;
            let cr = i == 0 && credit;
            let color = if cr { 0xf59e0b } else { base };
            let samples = &self.samples[i];
            let reference = if i == 0 && !cr {
                std::mem::take(&mut steps)
            } else if i == 1 && self.options.show_5h {
                series::slice(&self.clean.five, (start, end), now, None, false, None, true)
            } else {
                vec![]
            };
            let forecast = self.forecast[i]
                .filter(|f| f.credit() == cr && show_now((start, end), now))
                .and_then(|f| {
                    if i == 0 && !self.clean.fresh(self.signals, cr) {
                        Some(f.with_balance(samples.last()?.1, now))
                    } else {
                        Some(f)
                    }
                });
            let extra = forecast.filter(|_| cr).into_iter().flat_map(|f| {
                let dt = f.reset.unwrap_or(end).min(end) - now;
                [
                    Some(f.current),
                    f.window.value(f.current, dt),
                    f.trend.value(f.current, dt),
                ]
                .into_iter()
                .flatten()
            });
            let dom = domain(
                samples
                    .iter()
                    .chain(reference.iter().filter(|_| i == 0))
                    .map(|p| p.1)
                    .chain(extra),
                cr,
                self.options.auto_zoom,
            );
            let mut plot = LanePlot {
                geometry: LaneGeometry::new(
                    r,
                    slot,
                    self.window.visible().len(),
                    self.bucket,
                    self.wide_axis,
                    if !self.bucket && !cr { shared } else { dom },
                    (start, end),
                ),
                color,
                credit: cr,
                ..Default::default()
            };
            let y = |v| plot.geometry.y(v);
            let mut refs = Vec::new();
            let mut pts = Vec::new();
            let mut prev = None;
            let (dash, gap, five_width) = if self.bucket {
                (3.5, 2.5, 1.25)
            } else {
                (4., 3., 1.3)
            };
            for (t, v) in reference {
                if let Some((last_t, last_v)) = prev {
                    if i == 0 {
                        pts.push((x(t), y(last_v)))
                    } else if series_break((last_t, last_v), (t, v), i, false) {
                        if let Some(path) = dashed(self.pixel_grid, &pts, five_width, dash, gap) {
                            refs.push((path, 0x7ce5ba8c))
                        }
                        pts.clear()
                    }
                }
                pts.push((x(t), y(v)));
                prev = Some((t, v));
            }
            if pts.len() > 1
                && let Some(path) = dashed(
                    self.pixel_grid,
                    &pts,
                    if i == 0 { 1.15 } else { five_width },
                    dash,
                    gap,
                )
            {
                refs.push((path, if i == 0 { 0x7fc3ec52 } else { 0x7ce5ba8c }))
            }

            plot.prediction = forecast;
            if let Some(f) = forecast {
                let span = f.reset.unwrap_or(end).min(end) - now;
                for (projection, trend) in [(f.window, false), (f.trend, true)] {
                    let Some(points) = projection.segment(f.current, span, plot.geometry.y_domain)
                    else {
                        continue;
                    };
                    let pts = points.map(|(dt, v)| (x(now + dt), y(v)));
                    let path = if trend {
                        dashed(self.pixel_grid, &pts, 1.5, 7., 4.)
                    } else {
                        stroke(self.pixel_grid, &pts, 1.5)
                    };
                    if let Some(path) = path {
                        refs.push((path, (color << 8) | if trend { 164 } else { 191 }));
                    }
                }
            }
            plot.paths = refs;
            plot.curves(
                self.pixel_grid,
                i,
                self.bucket.then_some(&self.bins),
                samples,
                x,
            );
            self.lanes[i] = plot;
        }
    }

    fn geometry(&mut self, history: &History, area: Rect) -> Rect {
        let v = self.view;
        let domains = self.domains;
        let bucket = self.bucket;
        let now = v.now(history);
        let live = self.signals;
        self.samples = std::array::from_fn(|i| {
            let mut src = self.clean.pools[i].as_slice();
            if i == 0 && v.axis.is_reset() {
                src = series::cycle_samples(src, domains[i].0);
            }
            series::slice(
                src,
                domains[i],
                now,
                live.rem[i],
                i == 0,
                live.anchor,
                i != 0 || self.clean.fresh(live, false),
            )
        });
        let crs = series::credits_window(
            &self.clean.credits,
            domains[0],
            now,
            live.credits.or(history.codex_credits),
            self.clean.fresh(live, true),
        );
        let mode = live
            .mode
            .filter(|_| self.clean.fresh(live, false))
            .or(history.codex_credits_mode)
            .filter(|_| domains[0].0 <= now && now <= domains[0].1);
        let credit = mode.map_or_else(
            || {
                !self.samples[0].is_empty()
                    && self.samples[0].iter().all(|p| crate::kpi::exhausted(p.1))
                    && crs.iter().any(|p| p.1 > 0.)
            },
            |on| on && !crs.is_empty(),
        );
        if credit {
            self.samples[0] = crs
        }
        let credit = credit && self.window.bound().any(|i| i == 0);
        if !credit {
            self.lanes[0].credit = false;
        }
        // Reserve a wider column only if the padded credit scale can reach four digits.
        self.wide_axis = credit
            && (!bucket
                || self.samples[0].iter().any(|(_, v)| *v >= 850.)
                || self.forecast[0].is_some_and(|f| f.credit() && f.current >= 850.));
        let r = self.area(area, bucket);
        if bucket {
            self.bins = Buckets::aggregate(history, domains, self.options.density);
        }
        self.prepare_lanes(r, now, credit);
        r
    }
    fn prepare(
        &mut self,
        p: &Painter,
        b: Bounds<Pixels>,
        history: &Arc<History>,
        v: Viewport,
        bucket: bool,
    ) -> Rect {
        let changed = self.source.as_ptr() != Arc::as_ptr(history);
        let domains = v.domains(history);
        if !changed
            && self.pixel_grid == p.grid()
            && self.options == self.prepared_options
            && self.forecast == self.prepared_forecast
            && self.signals == self.prepared_signals
            && self.bounds == Some(b)
            && self.domains == domains
            && self.view.axis == v.axis
            && self.view.clock == v.clock
            && self.bucket == bucket
        {
            return self.area(b.into(), bucket);
        }
        if changed {
            self.install(PreparedSeries::new(history));
        }
        if self.bounds.is_none() || self.signals != self.prepared_signals {
            self.clean.reconcile(history, self.signals);
        }
        self.pixel_grid = p.grid();
        self.bounds = Some(b);
        self.prepared_options = self.options;
        self.prepared_signals = self.signals;
        self.prepared_forecast = self.forecast;
        self.view = v;
        self.bucket = bucket;
        self.domains = domains;
        let r = self.geometry(history, b.into());
        let credit = self.lanes[0].credit;
        self.y_labels.clear();
        self.x_labels.clear();
        if !bucket {
            for i in 0..=4 {
                let f = i as f64 / 4.;
                let y = r.y + r.h * (1. - f as f32);
                for cr in [false, true] {
                    if cr && !credit {
                        continue;
                    }
                    let (lo, hi) = if cr {
                        self.lanes[0].geometry.y_domain
                    } else {
                        self.window
                            .bound()
                            .find(|&i| !self.lanes[i].credit)
                            .map_or((0., 100.), |i| self.lanes[i].geometry.y_domain)
                    };
                    let label = p.shape_size(
                        axis_label(lo + (hi - lo) * f, cr),
                        if cr { ACCENT } else { MUTED },
                        10.,
                    );
                    self.y_labels.push((
                        if cr {
                            r.x + r.w
                        } else {
                            r.x - axis_width(false)
                        },
                        y,
                        label,
                    ));
                }
            }
        }
        // Both reset modes span one week. The card supplies each absolute interval.
        let count = ticks(r);
        let (start, end) = domains[self.window.bound().next().unwrap_or(0)];
        for k in 0..=count {
            let f = k as f64 / count as f64;
            let label = if v.axis.is_reset() {
                countdown(viewport::WEEK * (1. - f))
            } else {
                time(
                    start + (end - start) * f,
                    if end - start > 108000. {
                        "%-m/%-d %H:%M"
                    } else {
                        "%H:%M"
                    },
                )
            };
            let line = p.shape_size(label, 0x8c96a8, 10.);
            let w = f32::from(line.width);
            let x = r.x + r.w * f as f32
                - if k == 0 {
                    0.
                } else if k == count {
                    w
                } else {
                    w / 2.
                };
            if self.gauges || x >= f32::from(b.origin.x) + crate::lanes::CARD_WIDTH {
                self.x_labels
                    .push((x, r.y + r.h + GAP + (AXIS - 17.) / 2., line));
            }
        }
        if bucket {
            self.grids = self.lanes.each_ref().map(|lane| {
                let row = lane.geometry.plot_bounds;
                let pixels = self.pixel_grid;
                let width = pixels.thickness(1.);
                let mut grid = PathBuilder::stroke(px(width))
                    .dash_array(&[px(pixels.thickness(2.)), px(pixels.thickness(3.))]);
                let left = pixels.edge(row.x);
                let right = pixels.edge(row.x + row.w);
                if right - width / 2. < left + width / 2. {
                    return None;
                }
                for k in 0..=count {
                    let x = r.x + r.w * k as f32 / count as f32;
                    let x = pixels
                        .center(x, width)
                        .clamp(left + width / 2., right - width / 2.);
                    grid.move_to(pt(x, pixels.edge(row.y)));
                    grid.line_to(pt(x, pixels.edge(row.y + row.h)));
                }
                grid.build().ok()
            });
        }
        r
    }
    fn overlay_region(
        &self,
        i: usize,
        band: &ResetWindowBand,
        mut g: LaneGeometry,
    ) -> Option<LaneGeometry> {
        if band.key.is_empty() {
            return Some(g);
        }
        let mut partial = false;
        for j in self.window.bound() {
            if j == i || self.domains[j] != g.time_domain {
                continue;
            }
            if let Some(other) = self.reset_windows[j].iter().find(|b| b.key == band.key) {
                if band.verified != other.verified {
                    partial = true;
                } else if j < i {
                    return None;
                }
            }
        }
        if partial {
            g.plot_bounds.h *= 0.5;
            if band.verified {
                g.plot_bounds.y += g.plot_bounds.h;
            }
        }
        Some(g)
    }

    fn paint_lanes(&self, p: &mut Painter, r: Rect, now: f64) {
        let right = r.x + r.w;
        for i in self.window.bound() {
            let plot = &self.lanes[i];
            let geometry = plot.geometry;
            let row = geometry.plot_bounds;
            let (start, end) = geometry.time_domain;
            if self.gauges {
                let g = geometry.gauge_bounds;
                p.rect(g, 2., CONTROL);
                // Never put a live credit balance on a historical percentage axis.
                if let Some(v) = self.forecast[i]
                    .filter(|f| f.credit() == plot.credit)
                    .map(|f| f.current)
                {
                    let fill = geometry.fill(v);
                    if fill.h > 0. {
                        p.rect(fill, 1., plot.color);
                    }
                    if v < geometry.y_domain.0 || v > geometry.y_domain.1 {
                        let marker = p.shape_size(
                            if v < geometry.y_domain.0 {
                                "▼"
                            } else {
                                "▲"
                            },
                            ACCENT,
                            9.,
                        );
                        p.paint_line(g.x, fill.y - 8., &marker);
                    }
                }
            }
            let x = |t: f64| r.x + r.w * ((t - start) / (end - start)).clamp(0., 1.) as f32;
            let xn = x(now);
            let data = &self.bins.lanes[i];
            p.area_alpha(row, 0., 0x0f1218, 1.);
            if end > now + 60. {
                p.area_alpha(Rect::new(xn, row.y, right - xn, row.h), 0., 0xffffff, 0.025)
            }
            let span = bucket_spans(
                row,
                (start, end),
                data.start,
                self.bins.step,
                now,
                p.window.scale_factor(),
            );
            for (k, b) in data.bars.iter().enumerate() {
                if b.calls == 0 && b.unlinked_bp <= 0. {
                    continue;
                }
                let Some(BucketSpan {
                    left,
                    width: w,
                    shade,
                }) = span(k)
                else {
                    continue;
                };
                let unlinked = row.h * b.unlinked_fraction() as f32;
                if unlinked > 0. {
                    hatch(p, Rect::new(left, row.y, w, unlinked))
                }
                let mut bottom = row.y + row.h;
                for (id, f) in b.partitions() {
                    let h = row.h * f as f32;
                    bottom -= h;
                    p.area_alpha(Rect::new(left, bottom, w, h), 0., data.families[id].1, 0.30);
                }
                if shade > 0. {
                    p.rect_alpha(
                        Rect::new(left + w - shade, row.y, shade, row.h),
                        0.,
                        0x0f1218,
                        0.5,
                    );
                }
            }
            for f in [0., 0.5, 1.] {
                let v = plot.geometry.y_domain.0
                    + (plot.geometry.y_domain.1 - plot.geometry.y_domain.0) * f;
                let y = plot.geometry.y(v);
                // Two offset hairlines alternated between overlap and separation.
                // Combine their opacity into one stable axis stroke.
                let alpha = if f == 0.5 {
                    0.05
                } else {
                    1. - (1. - 0.08) * (1. - 0.05)
                };
                p.rect_alpha(Rect::new(r.x, y - 0.5, r.w, 1.), 0., 0xffffff, alpha);
                let text = axis_label(v, plot.credit);
                let size = if text.len() > 3 && !self.wide_axis {
                    9.
                } else {
                    10.
                };
                let line = p.shape_size(text, if plot.credit { ACCENT } else { 0x8c96a8 }, size);
                let width = axis_width(self.wide_axis);
                draw_tick(p, Rect::new(row.x - width, row.y, width, row.h), y, &line);
            }
            let mask = gpui::ContentMask {
                bounds: Bounds::new(pt(r.x, row.y), size(px(row.w), px(row.h))),
            };
            p.window.with_content_mask(Some(mask), |window| {
                if let Some(grid) = &self.grids[i] {
                    window.paint_path(grid.clone(), rgba(0xffffff0a))
                }
            });
            for band in &self.reset_windows[i] {
                band.paint(p, geometry);
            }
            p.window.with_content_mask(Some(mask), |window| {
                for (path, c) in &plot.paths {
                    window.paint_path(path.clone(), rgba(*c))
                }
            });
            for &(x, y) in &plot.dots {
                let y = y.clamp(row.y + 3., row.y + row.h.max(6.) - 3.);
                p.rect(Rect::new(x - 1.5, y - 1., 3., 2.), 0., plot.color)
            }
            if let Some(line) = now_hairline(row, geometry.time_domain, now) {
                p.rect_alpha(line, 0., 0xea580c, 0.85);
            }
        }
    }
    pub fn paint(
        &mut self,
        p: &mut Painter,
        b: Bounds<Pixels>,
        history: &Arc<History>,
        names: &[String; 3],
        wand: &HoverWand,
        v: Viewport,
        bucket: bool,
        show_probe: bool,
        inside: bool,
    ) {
        let r = self.prepare(p, b, history, v, bucket);
        if bucket {
            self.paint_lanes(p, r, v.now(history))
        } else {
            if v.axis == AxisMode::TimeAlign
                && let Some(line) = now_hairline(r, v.range(history), v.now(history))
            {
                p.rect_alpha(
                    Rect::new(line.x, r.y, r.x + r.w - line.x, r.h),
                    0.,
                    ACCENT,
                    0.04,
                );
            }
            let divisions = 4;
            for i in 0..=divisions {
                let y = r.y + r.h * i as f32 / divisions as f32;
                p.rect_alpha(Rect::new(r.x, y, r.w, 1.), 0., 0xffffff, 0.055);
            }
            for (lx, ly, line) in &self.y_labels {
                draw_tick(
                    p,
                    Rect::new(*lx, r.y, axis_width(*lx > r.x), r.h),
                    *ly,
                    line,
                );
            }
            for i in 0..=ticks(r) {
                let x = r.x + r.w * i as f32 / ticks(r) as f32;
                p.rect_alpha(Rect::new(x, r.y, 1., r.h), 0., 0xffffff, 0.035);
            }
            // Identical axes share a tint. Split partial landings vertically so
            // neither state obscures the other or doubles the fill opacity.
            for i in self.window.bound() {
                let g = self.lanes[i].geometry;
                for band in &self.reset_windows[i] {
                    if let Some(region) = self.overlay_region(i, band, g) {
                        band.paint(p, region);
                    }
                }
            }
            for i in self.window.bound().rev() {
                let lane = &self.lanes[i];
                for (path, c) in &lane.paths {
                    p.window.paint_path(path.clone(), rgba(*c));
                }
                for &(x, y) in &lane.dots {
                    p.rect(Rect::new(x - 1.5, y - 1., 3., 2.), 0., lane.color)
                }
            }
            // A shared time axis has a single now marker. Reset-aligned pools
            // can have distinct now positions, so paint each visible one once.
            let mut seen = [f32::NAN; 3];
            for i in self.window.bound() {
                if let Some(line) = now_hairline(r, self.domains[i], v.now(history)) {
                    let edge = p.grid().edge(line.x);
                    if !seen.contains(&edge) {
                        p.rect_alpha(line, 0., 0xea580c, 0.85);
                        seen[i] = edge;
                    }
                }
            }
        }
        for (lx, ly, line) in &self.x_labels {
            p.paint_line(*lx, *ly, line)
        }
        let slots = self.window.bound().take(if bucket {
            self.window.visible().len()
        } else {
            1
        });
        for i in slots.clone() {
            let r = self.lanes[i].geometry.plot_bounds;
            let xpos = |f: f64| r.x + r.w * ((f - v.view_start) / v.span()).clamp(0., 1.) as f32;
            if let Some((a, b)) = v.selection {
                let l = xpos(a);
                let right = xpos(b);
                p.rect_alpha(Rect::new(l, r.y, right - l, r.h), 0., ACCENT, 0.16);
                for x in [l, right] {
                    p.rect(Rect::new(x, r.y, 1., r.h), 0., ACCENT);
                }
            }
        }
        if self.window.bound().all(|i| {
            self.samples[i].is_empty()
                && (!bucket || {
                    let l = &self.bins.lanes[i];
                    l.calls == 0 && !l.unlinked
                })
        }) {
            p.rect(
                Rect::new(r.x + r.w / 2. - 86., r.y + r.h / 2. - 17., 172., 34.),
                7.,
                PANEL,
            );
            let line = self
                .empty_line
                .get_or_insert_with(|| p.shape("暂无可绘制的配额记录", MUTED));
            p.paint_line(r.x + r.w / 2. - 66., r.y + r.h / 2. - 9., line);
        }
        if !hover_visible(wand.hovered, inside, wand.appear_alpha) || !wand.activated {
            return;
        }
        if wand.style == WandStyle::MagneticDetent {
            for k in 0..=24 {
                let notch = r.x + r.w * (k as f32 / 24.);
                if wand.detent_x == Some(notch) {
                    p.rect(Rect::new(notch - 1., r.y, 2., 9.), 1., TEXT);
                } else {
                    p.rect(Rect::new(notch - 0.5, r.y, 1., 5.), 0., LINE_STRONG);
                }
            }
        }
        let x = wand.vis_x;
        let alpha = wand.appear_alpha * wand.presence_alpha;
        let color = ACCENT;
        let glow = wand.speed_glow();
        let y = wand.vis_y;
        let (raw, _) = wand.raw_target();
        let dist = (raw - x).abs();
        let flash = wand.impact_flash * alpha;
        let juicy = wand.style == WandStyle::JuicyTrail;
        let hit = self.hit_lane(y);
        let (times, positions, tip_time) = self.hover_readout(r, wand, v.axis, hit);
        for i in slots {
            let r = self.lanes[i].geometry.plot_bounds;
            let x = positions[i];
            if x < r.x || x > r.x + r.w {
                continue;
            }
            if y >= r.y && y <= r.y + r.h {
                p.rect_alpha(
                    Rect::new(r.x, y - 0.5, r.w, 1.),
                    0.,
                    DIM,
                    wand.hline_alpha * wand.appear_alpha,
                );
            }
            if juicy {
                for (i, &(tx, weight)) in wand.trail[..wand.trail_len].iter().enumerate().rev() {
                    let taper = 1. - i as f32 / 6.;
                    let w = 1. + 3. * taper;
                    p.rect_alpha(
                        Rect::new(tx - w / 2., r.y, w, r.h),
                        1.,
                        color,
                        alpha * 0.34 * weight * taper.powi(2),
                    );
                }
            }
            let core = match wand.style {
                WandStyle::DualReticle => 2.25,
                _ => 1.5,
            };
            // Speed changes the halo and flash, never the solid hairline.
            let grid = p.grid();
            let width = core + 2. + 4. * glow;
            let core = grid.thickness(core);
            let x = grid.center(x, core);
            p.rect_alpha(
                Rect::new(x - width / 2., r.y, width, r.h),
                1.,
                color,
                alpha * (0.08 + 0.16 * glow),
            );
            p.rect_alpha(Rect::new(x - core / 2., r.y, core, r.h), 0., color, alpha);
            p.rect_alpha(
                Rect::new(x - 0.75, r.y, 1.5, r.h),
                0.,
                TEXT,
                flash.max(if juicy { alpha * glow * 0.8 } else { 0. }),
            );
            for edge in [r.y, r.y + r.h] {
                if wand.detent_x.is_some() {
                    p.rect_alpha(
                        Rect::new(x - 8., edge - 3., 16., 6.),
                        3.,
                        TEXT,
                        alpha * 0.25,
                    );
                    p.rect_alpha(Rect::new(x - 5., edge - 1.5, 10., 3.), 1.5, TEXT, alpha);
                } else {
                    p.rect_alpha(Rect::new(x - 3., edge - 1., 6., 2.), 1., color, alpha);
                }
            }
        }
        // The window overlay owns the pointer reticle. Keep data guides.
        if wand.hovered && !self.custom_cursor {
            match wand.style {
                WandStyle::DirectPrecision => {
                    for sign in [-1., 1.] {
                        p.rect_alpha(
                            Rect::new(x + sign * 6. - 3., y - 0.5, 6., 1.),
                            0.,
                            TEXT,
                            alpha,
                        );
                        p.rect_alpha(
                            Rect::new(x - 0.5, y + sign * 6. - 3., 1., 6.),
                            0.,
                            TEXT,
                            alpha,
                        );
                    }
                }
                WandStyle::DualReticle => {
                    let ink = if wand.locked { TEXT } else { ACCENT };
                    if dist > 2.5 {
                        p.rect_alpha(
                            Rect::new(raw.min(x), y - 0.5, dist, 1.),
                            0.,
                            ink,
                            alpha * 0.5,
                        );
                    }

                    for edge in [r.y, r.y + r.h - 6.] {
                        p.rect_alpha(Rect::new(raw - 1., edge, 2., 6.), 1., ink, alpha);
                    }
                }
                WandStyle::PulledString if dist > 2. => {
                    let tension = if dist >= STRING_RADIUS - 1.5 {
                        0.9
                    } else {
                        0.4
                    };
                    p.rect_alpha(
                        Rect::new(x.min(raw), y - 0.75, dist, 1.5),
                        0.,
                        color,
                        alpha * tension,
                    );
                }
                _ => {}
            }
        }

        let now = v.now(history);
        let future = crate::forecast::future(times, now);
        let mut matches: Vec<(&ResetWindowBand, String)> = Vec::new();
        for i in self.window.bound().filter(|i| !bucket || *i == hit) {
            let g = self.lanes[i].geometry;
            if bucket && !(g.plot_bounds.y..=g.plot_bounds.y + g.plot_bounds.h).contains(&y) {
                continue;
            }
            if let Some(band) = self.reset_windows[i].iter().find(|b| b.hit(g, times[i])) {
                let name: String = names[i].chars().take(8).collect();
                if let Some((_, pools)) = matches.iter_mut().find(|(other, _)| *other == band) {
                    pools.push('、');
                    pools.push_str(&name);
                } else {
                    matches.push((band, name));
                }
            }
        }
        let mut hints = Vec::new();
        for (band, name) in matches {
            let title = band.title.replace(['\n', '\r', '\t'], " ");
            let heading = format!("{name}  {title}")
                .chars()
                .take(28)
                .collect::<String>();
            let ink = band.style().ink;
            hints.push((heading, ink));
            hints.push((band.hint(), ink));
        }
        // Reserve the same anchor footprint on either side of now. The buoyant
        // spring keeps tracking the cursor even when the card changes content.
        let card_position = |w: f32, h: f32| {
            let reserve_w = if bucket { 286_f32 } else { 324_f32 };
            let reserve_h = if bucket { 108_f32 } else { 220_f32 };
            wand.card_position(r, w.max(reserve_w.min(r.w)), h.max(reserve_h.min(r.h)))
        };
        if bucket && future[hit] || !bucket && self.window.bound().any(|j| future[j]) {
            let mut rows = vec![(tip_time, TEXT)];
            for j in self.window.bound().filter(|j| !bucket || *j == hit) {
                if positions[j] < r.x || positions[j] > r.x + r.w {
                    continue;
                }
                let lane = &self.lanes[j];
                let at = times[j];
                let name = names[j].chars().take(12).collect::<String>();
                if !future[j] {
                    let value = value_at(&self.samples[j], at, j, lane.credit)
                        .map_or("—".into(), |n| {
                            format!("{n:.2}{}", if lane.credit { " cr" } else { "%" })
                        });
                    rows.push((format!("{name}   历史  {value}"), lane.color));
                    continue;
                }
                let Some(f) = lane.prediction else {
                    rows.push((format!("{name}   预测不可用"), lane.color));
                    continue;
                };
                let titles = f.titles();
                let projections = [f.window, f.trend];
                if bucket {
                    rows.push((format!("{name}   {}", time(at, "%m/%d %H:%M")), lane.color));
                    for (title, pr) in titles.iter().zip(projections) {
                        let warning = if pr.low { " · 低置信度" } else { "" };
                        rows.push((
                            format!("{title}   {}{warning}", f.readout(pr, now, at)),
                            lane.color,
                        ));
                        rows.push((pr.eta_text(now), MUTED));
                    }
                } else {
                    rows.push((name, lane.color));
                    for kind in 0..3 {
                        let cells = std::array::from_fn::<_, 2, _>(|k| {
                            let pr = projections[k];
                            match kind {
                                0 => format!(
                                    "{}{}",
                                    titles[k],
                                    if pr.low { " · 低置信度" } else { "" }
                                ),
                                1 => f.readout(pr, now, at),
                                _ if pr.rate.is_some_and(|v| v > 0.)
                                    && pr.before == Some(false) =>
                                {
                                    "重置前不耗尽".into()
                                }
                                _ => pr.eta.map_or_else(
                                    || pr.eta_text(now),
                                    |h| format!("ETA {}", time(now + h * 3600., "%m/%d %H:%M")),
                                ),
                            }
                        });
                        rows.push((cells.join("\t"), if kind == 1 { lane.color } else { TEXT }));
                    }
                }
            }
            let w = (if !hints.is_empty() {
                350_f32
            } else if bucket {
                286.
            } else {
                324.
            })
            .min(r.w);
            rows.extend(hints);
            let lh = ((r.h - 12.) / rows.len() as f32).clamp(11., 16.);
            let h = lh * rows.len() as f32 + 12.;
            let (tx, ty) = card_position(w, h);
            p.rect_alpha(Rect::new(tx, ty, w, h), 8., PANEL, wand.appear_alpha);
            for (idx, (line, color)) in rows.iter().enumerate() {
                for (col, cell) in line.split('\t').enumerate() {
                    let text = p.shape_size(cell.to_string(), *color, 11.);
                    p.paint_line(
                        tx + 10. + col as f32 * w * 0.5,
                        ty + 5. + idx as f32 * lh,
                        &text,
                    );
                }
            }
            return;
        }
        if !bucket && history.series.is_empty() && hints.is_empty() {
            return;
        }
        if bucket {
            let mut lines = vec![p.shape_size(tip_time, TEXT, 11.)];
            for j in self.window.bound() {
                let plot = &self.lanes[j];
                let x = positions[j];
                if x < r.x || x > r.x + r.w {
                    continue;
                }
                let t = times[j];
                if t > now {
                    continue;
                }
                let idx = self.bins.index(j, t);
                let data = &self.bins.lanes[j];
                let bar = &data.bars[idx];
                let val = value_at(&self.samples[j], t, j, plot.credit);
                let value = val.map_or("—".into(), |v| {
                    format!("{v:.2}{}", if plot.credit { " cr" } else { "%" })
                });
                lines.push(p.styled(
                    format!(
                        "{}  {value}  · {}次  {}",
                        names[j].as_str(),
                        bar.calls,
                        if !v.axis.is_reset() {
                            String::new()
                        } else {
                            time(t, "%-m/%-d %H:%M")
                        }
                    ),
                    plot.color,
                    11.,
                    600.,
                    1.,
                ));
                for chunk in bar.counts.chunks(3) {
                    let detail = chunk
                        .iter()
                        .map(|&(k, n)| format!("{} {n}", data.families[k].0))
                        .collect::<Vec<_>>()
                        .join("  ·  ");
                    lines.push(p.shape_size(detail, 0xb6c0d0, 10.));
                }
                if bar.unlinked_bp > 0. {
                    lines.push(p.shape_size(format!("未关联 {:.2} bp", bar.unlinked_bp), PINK, 10.))
                }
            }
            lines.extend(
                hints
                    .into_iter()
                    .map(|(text, ink)| p.shape_size(text, ink, 11.)),
            );
            let w = lines
                .iter()
                .map(|l| f32::from(l.width))
                .fold(170., f32::max)
                + 20.;
            let line_height = ((r.h - 12.) / lines.len() as f32).clamp(12., 16.);
            let h = lines.len() as f32 * line_height + 12.;
            let (tx, ty) = card_position(w, h);
            p.rect_alpha(Rect::new(tx, ty, w, h), 8., PANEL, wand.appear_alpha);
            for (k, l) in lines.iter().enumerate() {
                p.paint_line(tx + 10., ty + 5. + line_height * k as f32, l)
            }
            return;
        }
        let values: [Option<f64>; 3] =
            std::array::from_fn(|i| value_at(&self.samples[i], times[i], i, self.lanes[i].credit));
        let credit = values[0]
            .filter(|_| self.lanes[0].credit)
            .map(|v| (times[hit], v));
        let w = if hints.is_empty() {
            190.
        } else {
            r.w.min(350.)
        };
        let h = 106. + 16. * hints.len() as f32;
        let (tx, ty) = card_position(w, h);
        let a = wand.appear_alpha;
        p.rect_alpha(Rect::new(tx, ty, w, h), 8., LINE_STRONG, a);
        p.rect_alpha(Rect::new(tx + 1., ty + 1., w - 2., h - 2.), 7., PANEL, a);
        for (idx, (text, ink)) in hints.into_iter().enumerate() {
            let line = p.shape_size(text, ink, 11.);
            p.paint_line(tx + 10., ty + 100. + idx as f32 * 16., &line);
        }
        if self
            .pool_name_lines
            .as_ref()
            .is_none_or(|(old, _)| old != names)
        {
            let lines = std::array::from_fn(|i| {
                p.shape(names[i].as_str().chars().take(8).collect::<String>(), TEXT)
            });
            self.pool_name_lines = Some((names.clone(), lines));
        }
        let labels = &self.pool_name_lines.as_ref().unwrap().1;
        let line = cached_line(p, &mut self.tip_time_cache, tip_time, TEXT);
        p.paint_line(tx + 12., ty + 7., line);
        for (slot, _, source) in self.window.slots() {
            let Some(i) = source else {
                continue;
            };
            let v = values[i];
            let row = ty + 30. + slot as f32 * 23.;
            p.rect_alpha(
                Rect::new(tx + 12., row + 5., 6., 6.),
                1.,
                self.lanes[i].color,
                a,
            );
            p.paint_line(tx + 26., row, &labels[i]);
            let readout = if i == 0
                && let Some((_, credits)) = credit
            {
                format!("{credits:.1} cr")
            } else {
                v.map_or("—".to_owned(), |n| format!("{n:.2}%"))
            };
            let line = cached_line(p, &mut self.tip_val_cache[i], readout, self.lanes[i].color);
            p.paint_line(tx + 114., row, line);
        }
        if show_probe && wand.hovered {
            let (raw_x, raw_y) = wand.raw_target();
            let win_pos = p.window.mouse_position();
            let win_x: f32 = win_pos.x.into();

            let (obs_x, obs_vx, ema_ms) = wand.observer_state();
            // Yellow hairline: GPUI window.mouse_position() at exact paint time
            if (r.x..=r.x + r.w).contains(&win_x) {
                p.rect_alpha(Rect::new(win_x - 0.5, r.y, 1., r.h), 0., ACCENT, 0.75);
            }
            // Red hairline: raw target_x received by HoverWand (zero smoothing)
            p.rect_alpha(Rect::new(raw_x - 0.75, r.y, 1.5, r.h), 0., 0xff4d6d, 0.92);
            p.rect_alpha(
                Rect::new(raw_x - 6., raw_y - 0.75, 12., 1.5),
                0.,
                0xff4d6d,
                0.92,
            );

            // Green top/bottom tick: Type-3 observer mouse.x
            let ox = obs_x.clamp(r.x, r.x + r.w);
            p.rect_alpha(Rect::new(ox - 1., r.y, 2., 12.), 0., 0x3dd598, 0.95);
            p.rect_alpha(
                Rect::new(ox - 1., r.y + r.h - 12., 2., 12.),
                0.,
                0x3dd598,
                0.95,
            );
            // Compact test-only live readout at top-left of plot
            let bx = r.x + 10.;
            let by = r.y + 8.;
            p.rect_alpha(Rect::new(bx, by, 420., 44.), 6., BG, 0.86);
            p.rect_alpha(Rect::new(bx, by, 420., 1.), 0., LINE_STRONG, 0.9);
            let l1 = format!(
                "TEST  红RAW:{raw_x:6.1}  黄WIN:{win_x:6.1}  蓝WAND:{:6.1}  Δ(蓝-红):{:+6.1}px",
                wand.vis_x,
                wand.vis_x - raw_x,
            );
            let l2 = format!(
                "      Δ(红-黄):{:+5.1}px   绿OBS:{obs_x:6.1}   v:{obs_vx:+7.0}px/s   dt_in:{ema_ms:4.1}ms",
                raw_x - win_x,
            );
            let s1 = cached_line(p, &mut self.probe_cache[0], l1, TEXT);
            p.paint_line(bx + 10., by + 4., s1);
            let s2 = cached_line(p, &mut self.probe_cache[1], l2, MUTED);
            p.paint_line(bx + 10., by + 22., s2);
        }
    }
}

#[cfg(test)]
mod tests {

    use super::{LaneGeometry, Rect, bucket_spans, domain, nearest, plot, value_at};

    #[test]
    fn window_span_clips_and_hits_on_each_lane_axis() {
        let mut g = LaneGeometry {
            plot_bounds: Rect::new(10., 0., 100., 80.),
            time_domain: (100., 200.),
            ..Default::default()
        };
        let band = |start, end| super::ResetWindowBand {
            start,
            end,
            ..Default::default()
        };
        assert_eq!(band(90., 99.).span(g), None);
        assert_eq!(band(201., 202.).span(g), None);
        assert_eq!(band(90., 125.).span(g), Some((10., 25.)));
        assert_eq!(band(175., 205.).span(g), Some((85., 25.)));
        assert_eq!(band(200., 200.).span(g), Some((108., 2.)));
        assert_eq!(band(100., 100.).span(g), Some((10., 2.)));
        assert_eq!(band(150., 151.).span(g), Some((59.5, 2.)));
        assert!(band(150., 150.).hit(g, 152.));
        assert!(!band(150., 150.).hit(g, 154.));
        let b = band(150., 175.);
        assert!(b.hit(g, 150.) && b.hit(g, 175.) && !b.hit(g, 176.));
        assert_eq!(b.span(g), Some((60., 25.)));
        g.time_domain = (125., 225.);
        assert_eq!(b.span(g), Some((35., 25.)));
    }

    #[test]
    fn band_tiers_and_landing_are_independent() {
        let mut b = super::ResetWindowBand::default();
        let medium = b.style();
        b.confidence = Some(0.45);
        assert_eq!(b.style().fill, medium.fill);
        b.confidence = Some(0.449);
        let low = b.style();
        b.confidence = Some(0.80);
        let high = b.style();
        assert!(low.fill < medium.fill && medium.fill < high.fill);
        assert!(low.edge < medium.edge && medium.edge < high.edge);
        assert!(low.cap < medium.cap && medium.cap < high.cap);
        assert!(b.hint().contains("置信度 80%"));
        b.verified = true;
        assert_ne!(high.ink, b.style().ink);
        assert!(b.hint().contains("已到账"));
    }

    #[test]
    fn manual_windows_invalidate_cache_without_moving_either_projection() {
        let mut live: crate::ipc::Live = serde_json::from_str(
            r#"{
            "t":900,"gemini":{"rem_pct":80,"rate_window":15,"rate_trend":8}
        }"#,
        )
        .unwrap();
        let mut c = super::Chart {
            domains: [(0., 1800.); 3],
            ..Default::default()
        };
        let r = Rect::new(10., 10., 900., 400.);
        c.signal(&live);
        c.prepare_lanes(r, 900., false);
        let paths = |c: &super::Chart| format!("{:?}", c.lanes[1].paths);
        assert_eq!(c.lanes[1].paths.len(), 2);
        let before = paths(&c);
        c.bounds = Some(Default::default());
        live.reset_radar.active_notices.push(
            serde_json::from_str(
                r#"{
            "key":"test","pool":"all","origin":"manual","window_start":1000,"window_end":1400,
            "verified_claude_at":1100,"title":"测试"
        }"#,
            )
            .unwrap(),
        );
        c.signal(&live);
        assert!(c.bounds.is_none());
        assert!(!c.reset_windows[1][0].verified && c.reset_windows[2][0].verified);
        live.reset_radar.active_windows = live.reset_radar.active_notices.clone();
        live.reset_radar.take_unread();
        c.signal(&live);
        assert_eq!(c.reset_windows[1].len(), 1);
        c.prepare_lanes(r, 900., false);
        let g = c.lanes[0].geometry;
        let pending = c.overlay_region(0, &c.reset_windows[0][0], g).unwrap();
        assert!(c.overlay_region(1, &c.reset_windows[1][0], g).is_none());
        let landed = c.overlay_region(2, &c.reset_windows[2][0], g).unwrap();
        assert_eq!(pending.plot_bounds.h, r.h * 0.5);
        assert_eq!(landed.plot_bounds.y, r.y + r.h * 0.5);
        // GPUI's Path debug representation includes all logical curve coordinates.
        assert_eq!(before, paths(&c));
    }

    #[test]
    fn bucket_pixel_snapping_never_fuses_adjacent_bars() {
        for count in [168, 144, 210] {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                let span = bucket_spans(
                    Rect::new(46., 0., 1150., 100.),
                    (0., count as f64),
                    0.,
                    1.,
                    count as f64,
                    scale,
                );
                let mut previous_end = None;
                let mut min_width = f32::INFINITY;
                let mut max_width = 0.0_f32;
                for i in 0..count {
                    let bar = span(i).unwrap();
                    let (left, w) = (bar.left, bar.width);
                    let px0 = (left * scale).round();
                    let draw_pw = (w * scale).round();
                    if let Some(end) = previous_end {
                        assert_eq!(px0 - end, 1.0, "count={count} scale={scale} i={i}");
                    }
                    previous_end = Some(px0 + draw_pw);
                    min_width = min_width.min(draw_pw);
                    max_width = max_width.max(draw_pw);
                }
                assert!(max_width - min_width <= 1.0, "count={count} scale={scale}");
            }
        }
    }

    #[test]
    fn reset_align_ultra_uses_uniform_device_grid_with_partial_edges() {
        for (scale, offset) in [(1., 450.), (1.25, 0.), (1.5, 300.), (2., 225.)] {
            let start = 1_800_000_000. + offset;
            let domain = (start, start + super::viewport::WEEK);
            let events: Vec<_> = (1..168)
                .map(|i| {
                    serde_json::json!({
                        "pool": "codex", "model": "gpt-5",
                        "t": start + i as f64 * 3600. + (i % 3) as f64 * 600.
                    })
                })
                .collect();
            let history =
                serde_json::from_value(serde_json::json!({"bucket_events": events})).unwrap();
            let bins =
                super::Buckets::aggregate(&history, [domain; 3], super::BucketDensity::Ultra);
            let lane = &bins.lanes[0];
            assert_eq!(bins.step, 3600.);
            assert_eq!(lane.start, start - offset);
            for width in [420., 672., 1150.] {
                let span = bucket_spans(
                    Rect::new(46., 0., width, 100.),
                    domain,
                    lane.start,
                    bins.step,
                    domain.1,
                    scale,
                );
                let mut prev = None;
                let mut widths = Vec::new();
                for k in 1..168 {
                    assert_eq!(lane.bars[k].calls, 1);
                    let bar = span(k).unwrap();
                    let l = (bar.left * scale).round() as i32;
                    let r = ((bar.left + bar.width) * scale).round() as i32;
                    if let Some(p) = prev {
                        assert_eq!(l - p, 1);
                    }
                    prev = Some(r);
                    widths.push(r - l);
                }
                assert!(widths.iter().max().unwrap() - widths.iter().min().unwrap() <= 1);
            }
        }
    }

    #[test]
    fn fractional_origin_and_resampling_keep_hour_boundaries_visible() {
        // Live cycle start 07:23:19. Use a fractional canvas origin and
        // 5/8 nearest-neighbor preview to exercise loss of isolated pixels.
        let start = 1_798_500_199.;
        let span = bucket_spans(
            Rect::new(77.75, 0., 1313., 100.),
            (start, start + super::viewport::WEEK),
            start - 1399.,
            3600.,
            start + 35501.,
            1.25,
        );
        // GPUI snaps both bounds half toward zero, after adding the width.
        let snap = |x: f32| (x * 1.25 - 0.5).ceil() as i32;
        let visible = |lo, hi| {
            (0..160).any(|i| {
                let source = (2 * i + 1) * 4 / 5;
                lo <= source && source < hi
            })
        };
        let mut gaps_only = Vec::new();
        for k in 0..10 {
            let bar = span(k).unwrap();
            let right = snap(bar.left + bar.width);
            let next = snap(span(k + 1).unwrap().left);
            assert_eq!(next - right, 1);
            gaps_only.push(visible(right, next));
            assert!(visible(snap(bar.left + bar.width - bar.shade), next));
        }
        assert_eq!(
            gaps_only,
            [
                false, true, true, false, true, true, false, false, true, false
            ]
        );
    }

    #[test]
    fn collapsed_run_does_not_draw_a_horizontal_sliver() {
        assert!(
            super::stroke(
                super::PixelGrid::default(),
                &[(46., 0.), (46.01, 0.01)],
                2.2
            )
            .is_none()
        );
        assert!(super::stroke(super::PixelGrid::default(), &[(46., 0.), (47., 0.)], 2.2).is_some());
    }

    #[test]
    fn lanes_reclaim_brush_and_stop_at_axis() {
        let r = plot(Rect::new(0., 0., 630., 406.), true, false, false);
        assert_eq!(r.x, 28.);
        let lane = |i| LaneGeometry::new(r, i, 3, true, false, (0., 100.), (0., 1.)).plot_bounds;
        assert_eq!(lane(0).y, 0.);
        let last = lane(2);
        assert!((last.y + last.h - 382.).abs() < 0.001);
        assert_eq!(domain([40., 50.].into_iter(), false, true), (38., 52.));
        assert_eq!(
            value_at(&[(10., 50.), (20., 49.)], 15., 1, false),
            Some(49.5)
        );
        assert_eq!(value_at(&[(10., 20.), (5000., 50.)], 200., 0, false), None);
    }
    #[test]
    fn continuous_values_respect_gaps_and_resets() {
        assert!(super::series_break((0., 80.), (0., 100.), 0, false));
        assert!(super::series_break((0., 20.), (10., 25.), 1, false));
        assert!(super::series_break((0., 90.), (10., 20.), 0, false));
        assert!(!super::series_break((0., 90.), (9000., 90.), 0, false));
    }
    #[test]
    fn planned_card_and_painted_lane_edges_match_across_docking() {
        use crate::layout_plan::*;
        for height in [540., 589., 635., 636., 672., 759., 760., 803., 804., 1440.] {
            for wide_axis in [false, true] {
                let p = LayoutInput {
                    width: MIN_W,
                    height,
                    wide_axis,
                    count: 3,
                    drawer: true,
                    hud: true,
                    banner: true,
                    ..Default::default()
                }
                .plan();
                let y = TITLE_HEIGHT + BANNER_HEIGHT;
                let docked = if p.drawer_mode == DrawerMode::Docked {
                    p.drawer_rect.h
                } else {
                    0.
                };
                let x = p.nav_w + p.card_w;
                let area = Rect::new(
                    x,
                    y,
                    MIN_W - x - p.hud_w,
                    height - y - STATUS_HEIGHT - docked - p.local_gap() - FADER,
                );
                let r = plot(area, true, wide_axis, true);
                assert_eq!(r.w, p.plot_w);
                if p.drawer_mode == DrawerMode::Local {
                    assert_eq!(r.x, p.drawer_rect.x);
                }
                for slot in 0..3 {
                    let lane = LaneGeometry::new(r, slot, 3, true, wide_axis, (0., 100.), (1., 2.));
                    assert_eq!(lane.gauge_bounds.x, x);
                    assert_eq!(lane.plot_bounds.h, p.lane_h);
                    assert_eq!(lane.plot_bounds.y, y + slot as f32 * (p.lane_h + GAP));
                }
            }
        }
    }
    #[test]
    fn equal_lanes_and_gauges_share_domains() {
        for height in [480., 700., 800.] {
            for (credit, domain) in [
                (false, (0., 100.)),
                (false, (70., 90.)),
                (true, (110., 450.)),
            ] {
                let r = plot(
                    Rect::new(0., 0., 800., height - crate::knurled_fader::HEIGHT),
                    true,
                    credit,
                    true,
                );
                let expected = (height - crate::lanes::DOCK - 3. * crate::lanes::GAP) / 3.;
                for i in 0..3 {
                    let lane = LaneGeometry::new(r, i, 3, true, credit, domain, (1., 2.));
                    let g = lane.gauge_bounds;
                    assert_eq!((g.x, g.w), (0., 8.));
                    assert_eq!(g.h, expected);
                    assert_eq!(g.y, lane.plot_bounds.y);
                    assert_eq!(g.y, i as f32 * (expected + 4.));
                    assert_eq!(lane.fill(domain.1).y, g.y);
                    assert_eq!(lane.fill(domain.0).h, 0.);
                    assert!((lane.fill((domain.0 + domain.1) / 2.).h - g.h / 2.).abs() < 0.001);
                }
            }
        }
    }
    #[test]
    fn now_marker_is_a_single_hairline() {
        let row = Rect::new(36., 0., 800., 200.);
        let line = super::now_hairline(row, (0., 1000.), 500.).unwrap();
        assert_eq!((line.x, line.y, line.w, line.h), (435.5, 0., 1., 200.));
        assert!(super::now_hairline(row, (0., 1000.), 1000.).is_none());
        assert!(super::now_hairline(row, (0., 1000.), -1.).is_none());
    }
    #[test]
    fn slim_axis_and_hover_gate() {
        for v in [0., 50., 100.] {
            assert_eq!(super::axis_label(v, false), format!("{v}"));
        }
        let [l, r] = super::tick_edges(Rect::new(8., 0., 28., 200.), 100.);
        assert_eq!((l.x, r.x + r.w), (8., 36.));
        assert!(!super::hover_visible(false, true, 1.));
        assert!(!super::hover_visible(true, false, 1.));
        assert!(super::hover_visible(true, true, 1.));
    }
    #[test]
    fn buoyant_divider_crossing_and_far_reentry_keep_live_readout() {
        use super::{AxisMode, Chart, HoverWand, WEEK, WandStyle, pt};
        use crate::motion::Mode;
        use std::time::{Duration, Instant};

        let mut chart = Chart::default();
        chart.bucket = true;
        chart.domains = [(0., WEEK), (3600., WEEK + 3600.), (7200., WEEK + 7200.)];
        let r = Rect::new(373., 36., 868., 612.);
        chart.prepare_lanes(r, 0., false);
        let mut w = HoverWand::default();
        let mut now = Instant::now();
        let gap = pt(1100., 238.);
        assert!(!chart.contains_plot(gap));
        assert!(!chart.contains_hover(gap, WandStyle::DirectPrecision));
        for p in [
            pt(372., 238.),
            pt(1242., 238.),
            pt(500., 35.),
            pt(500., 649.),
        ] {
            assert!(!chart.contains_hover(p, w.style));
        }

        // At 200 Hz move one pixel per frame along the divider, then back
        // into the top lane at the reported cursor position.
        for i in 0..=53 {
            let x = 1093. + i as f32;
            let y = match i {
                0 => 242.,
                1..=52 => 238. + (i % 4) as f32,
                _ => 228.,
            };
            let inside = chart.contains_hover(pt(x, y), w.style);
            assert!(inside);
            w.set_pointer(x, y, now, r);
            assert_eq!((w.vis_x, w.vis_y), (x, y));
            assert!(super::hover_visible(w.hovered, inside, w.appear_alpha));
            now += Duration::from_millis(5);
            w.tick(Mode::Fluid, now, r);
            assert!(super::hover_visible(w.hovered, inside, w.appear_alpha));
            let hit = chart.hit_lane(y);
            let (times, bars, label) = chart.hover_readout(r, &w, AxisMode::ResetAlign, hit);
            assert_eq!(bars, [x; 3]);
            assert!((times[0] - WEEK * f64::from(x - r.x) / f64::from(r.w)).abs() < 0.05);
            if i == 0 {
                assert_eq!(label, "-1d5h");
            } else if i == 53 {
                assert_eq!(label, "-18h");
                assert!(w.tip_x < x - 204.);
            }
        }

        w.leave(now);
        assert!(!super::hover_visible(w.hovered, false, w.appear_alpha));
        let old_card = w.tip_x;
        w.set_pointer(590., 300., now, r);
        let hit = chart.hit_lane(300.);
        let (times, bars, label) = chart.hover_readout(r, &w, AxisMode::ResetAlign, hit);
        assert_eq!(bars, [590.; 3]);
        assert_eq!(label, "-5d6h");
        assert_eq!(w.tip_x, old_card);
        let (split, bars, label) = chart.hover_readout(r, &w, AxisMode::ResetSplit, hit);
        assert_eq!(split, [times[hit]; 3]);
        assert_eq!(bars[hit], 590.);
        assert_ne!(bars[0], bars[hit]);
        assert_eq!(label, super::time(times[hit], "%m/%d  %H:%M:%S"));
    }

    #[test]
    fn reordered_slots_hit_source_not_row() {
        let mut c = super::Chart::default();
        c.window.order.rotate_right(1);
        c.bucket = true;
        c.prepare_lanes(Rect::new(36., 0., 800., 308.), 0., false);
        assert_eq!(c.hit_lane(50.), 2);
        assert_eq!(c.hit_lane(154.), 0);
        assert_eq!(c.hit_lane(258.), 1);
        assert!(!c.contains_plot(super::pt(40., 102.)));
        assert!(!c.contains_plot(super::pt(35., 50.)));
        assert!(c.contains_plot(super::pt(40., 50.)));
    }
    #[test]
    fn custom_slots_preserve_core_geometry_when_paging() {
        let mut catalog = crate::lanes::sources();
        for n in 4..=6 {
            catalog.push(crate::lanes::LaneId(format!("custom-{n}")));
            let mut chart = super::Chart::default();
            chart.bucket = true;
            let mut order = catalog.clone();
            order.swap(1, n - 1);
            chart.set_window(&super::LaneWindow::new(&catalog, &order, 1));
            chart.prepare_lanes(Rect::new(36., 0., 800., 308.), 0., false);
            assert!(!chart.contains_plot(super::pt(40., 50.)));
            assert!(!chart.contains_hover(super::pt(40., 102.), super::WandStyle::BuoyantFloat));
            assert!(chart.contains_plot(super::pt(40., 154.)));
            assert_eq!(chart.hit_lane(154.), 2);
            assert_eq!(chart.lanes[2].geometry.plot_bounds.h, 100.);
        }
    }
    #[test]
    fn sparse_pool_lookup() {
        let points = [(10., 99.), (20., 80.)];
        assert_eq!(nearest(&[], 15.), None);
        assert_eq!(nearest(&points, 17.), Some(points[1]));
        assert_eq!(nearest(&points, 1.), Some(points[0]));
        assert_eq!(nearest(&points, 24.), Some(points[1]));
    }

    #[test]
    fn bucket_paths_include_references_and_respect_toggle() {
        let h:super::History=serde_json::from_str(r#"{"t":900,"series":[{"t":0,"codex_smooth_pct":70,"codex_server_pct":71,"gemini_smooth_pct":90,"gemini_5h_pct":46},{"t":900,"codex_smooth_pct":69,"codex_server_pct":69,"gemini_smooth_pct":85,"gemini_5h_pct":40}]}"#).unwrap();
        let mut c = super::Chart {
            domains: [(0., 1800.); 3],
            bucket: true,
            clean: super::series::Clean::new(&h),
            bins: super::Buckets::aggregate(&h, [(0., 1800.); 3], super::BucketDensity::Fine),
            ..Default::default()
        };
        c.forecast[0] = crate::forecast::Lane::new(
            &serde_json::from_str(r#"{"rem_pct":10,"rate_window":60,"rate_trend":3}"#).unwrap(),
            false,
            300,
            900.,
        );
        c.forecast[1] = crate::forecast::Lane::new(
            &serde_json::from_str(r#"{"rem_pct":85,"rate_window":1,"rate_trend":6}"#).unwrap(),
            false,
            300,
            900.,
        );
        let r = Rect::new(48., 4., 900., 390.);
        c.samples = c.clean.pools.clone();
        c.prepare_lanes(r, h.end(), false);
        assert_eq!(
            c.lanes[0].paths.iter().map(|p| p.1).collect::<Vec<_>>(),
            vec![0x7fc3ec52, 0x4ea8debf, 0x4ea8dea4, 0x4ea8deff]
        );
        let colors = |c: &super::Chart| c.lanes[1].paths.iter().map(|p| p.1).collect::<Vec<_>>();
        assert_eq!(colors(&c), [0x3dd598bf, 0x3dd598a4, 0x3dd598ff]);
        c.options.show_5h = true;
        c.samples = c.clean.pools.clone();
        c.prepare_lanes(r, h.end(), false);
        assert_eq!(c.lanes[1].paths[0].1, 0x7ce5ba8c);
        assert_eq!(colors(&c), [0x7ce5ba8c, 0x3dd598bf, 0x3dd598a4, 0x3dd598ff]);
    }
}

#[cfg(test)]
pub(crate) fn check_geometry(h: &History, live: &crate::ipc::Live) {
    let mut c = Chart {
        clean: series::Clean::new(h),
        ..Default::default()
    };
    c.signal(live);
    c.clean.reconcile(h, c.signals);
    for (axis, bucket) in [
        (AxisMode::ResetAlign, true),
        (AxisMode::ResetSplit, true),
        (AxisMode::TimeAlign, true),
        (AxisMode::TimeAlign, false),
        (AxisMode::Unified, true),
        (AxisMode::ResetAlign, false),
    ] {
        c.view = Viewport {
            axis,
            hours: if axis == AxisMode::Unified { 24 } else { 168 },
            ..Default::default()
        };
        c.view.sync(h, live);
        c.domains = c.view.domains(h);
        c.bucket = bucket;
        let area = Rect::new(0., 0., 1190., 335.);
        let r = c.geometry(h, area);
        let now = c.view.now(h);
        if axis == AxisMode::TimeAlign {
            for lane in &c.lanes {
                let plot = lane.geometry.plot_bounds;
                let line = now_hairline(plot, lane.geometry.time_domain, now).unwrap();
                assert!((line.x + 0.5 - (plot.x + plot.w * 6. / 7.)).abs() < 0.001);
            }
        }
        assert!(
            c.samples
                .iter()
                .zip(c.domains)
                .all(|(pts, (a, b))| pts.iter().all(|p| p.0 >= a && p.0 <= b.min(now)))
        );
        assert!(c.lanes.iter().all(|l| {
            let row = l.geometry.plot_bounds;
            row.y + row.h <= r.y + r.h + 0.01
        }));
        if bucket {
            assert_eq!(
                c.bins.step,
                if axis == AxisMode::Unified {
                    600.
                } else {
                    3600.
                }
            );
            for (i, (a, b)) in c.domains.iter().copied().enumerate() {
                let calls = h
                    .bucket_events
                    .iter()
                    .filter(|e| {
                        crate::ipc::pool_index(&e.pool) == Some(i)
                            && !e.cloud()
                            && e.t >= a
                            && e.t <= b
                    })
                    .count();
                assert_eq!(calls, c.bins.lanes[i].calls);
            }
            println!(
                "{axis:?}: {} · {:?} calls",
                fmt_bucket_label(c.bins.step),
                c.bins.lanes.each_ref().map(|l| l.calls)
            );
        } else {
            assert!(c.lanes.iter().all(|l| l.geometry.plot_bounds.h == r.h));
        }
    }
}
#[core::prelude::v1::test]
fn overlay_and_split_geometry() {
    let h:History=serde_json::from_str(r#"{"t":1000000,"series":[{"t":999990,"codex_smooth_pct":80,"gemini_weekly_pct":75,"claude_weekly_pct":50}]}"#).unwrap();
    let live=serde_json::from_str(r#"{"t":1000001,"codex":{"hours_until_reset":24,"rate_sustained":1,"rem_pct":79},"gemini":{"hours_until_reset":48,"rem_pct":74,"rate_sustained":2},"claude_agy":{"hours_until_reset":72,"rem_pct":49,"rate_sustained":3}}"#).unwrap();
    check_geometry(&h, &live);
    let mut c = Chart {
        clean: series::Clean::new(&h),
        ..Default::default()
    };
    c.signal(&live);
    c.view.sync(&h, &live);
    c.domains = c.view.domains(&h);
    c.geometry(&h, Rect::new(0., 0., 1190., 335.));
    assert!(
        c.lanes
            .iter()
            .all(|l| l.paths.iter().any(|p| p.1 & 255 == 191))
    );
}

#[cfg(test)]
fn refresh_fixture(n: usize) -> Arc<History> {
    let mut h = History::default();
    for i in 0..n {
        let t = i as f64 * 10.;
        let value = Some(100. - (i % 5000) as f64 / 50.);
        h.series.push(crate::ipc::Sample {
            t,
            kind: "agy_poll".into(),
            gemini_weekly_pct: value,
            claude_weekly_pct: value,
            codex_smooth_pct: value,
            ..Default::default()
        });
    }
    Arc::new(h)
}

#[core::prelude::v1::test]
fn staged_series_keeps_geometry_inputs_without_retaining_history() {
    let h = refresh_fixture(1024);
    let mut chart = Chart {
        bounds: Some(Default::default()),
        ..Default::default()
    };
    let data = std::thread::scope(|s| s.spawn(|| PreparedSeries::new(&h)).join().unwrap());
    chart.install(data);
    assert_eq!(chart.clean.pools, series::Clean::new(&h).pools);
    assert!(chart.bounds.is_none());
    assert_eq!(chart.source.as_ptr(), Arc::as_ptr(&h));
    drop(h);
    assert!(chart.source.upgrade().is_none());
    assert_ne!(chart.source.as_ptr(), Arc::as_ptr(&refresh_fixture(1024)));
}

#[core::prelude::v1::test]
#[ignore = "time history refresh work on the chart thread without opening a window"]
fn profile_series_handoff() {
    let h = refresh_fixture(47_000);
    let mut chart = Chart::default();
    chart.view.axis = AxisMode::Unified;
    chart.domains = chart.view.domains(&h);
    for staged in [false, true].into_iter().cycle().take(10) {
        let prepared = staged.then(|| PreparedSeries::new(&h));
        let start = std::time::Instant::now();
        chart.install(prepared.unwrap_or_else(|| PreparedSeries::new(&h)));
        chart.clean.reconcile(&h, chart.signals);
        let setup = start.elapsed();
        chart.geometry(&h, Rect::new(0., 0., 1190., 335.));
        let elapsed = start.elapsed();
        assert!(chart.samples.iter().all(|s| s.len() >= 47_000));
        std::hint::black_box(&chart);
        eprintln!("staged={staged} setup={setup:?} through_geometry={elapsed:?}");
    }
}
