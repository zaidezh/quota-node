use super::*;
use crate::chart_canvas::Chart;
use crate::knurled_fader::{DateAction, Faders};
use crate::motion::{HoverWand, next_frame};
use crate::motion::{Scrub, sleep_precise};

#[derive(Clone, Copy)]
enum Drag {
    Select(f32, usize),
    Cells(usize, usize),
}
pub(super) enum Change {
    AxisWidth,
    Scope(Viewport),
    Settled,
    Focus(f64, f64),
}
// The chart mask and the pointer coordinate system must end at the same
// pixel, even on the frame that changes the window size or switches views.
fn split_surface(mut area: Rect, faders: bool) -> (Rect, Option<Rect>) {
    if !faders {
        return (area, None);
    }
    let height = crate::knurled_fader::HEIGHT.min(area.h);
    area.h -= height;
    let strip = Rect::new(area.x, area.y + area.h, area.w, height);
    (area, Some(strip))
}

#[core::prelude::v1::test]
fn bottom_controls_leave_chart_origin_unchanged() {
    let bounds = Rect::new(336., 36., 904., 700.);
    let (plot, strip) = split_surface(bounds, true);
    let strip = strip.unwrap();
    assert_eq!((plot.x, plot.y, plot.h), (336., 36., 636.));
    assert_eq!(
        (strip.x, strip.y, strip.w, strip.h),
        (336., 672., 904., 64.)
    );
    let (heat, strip) = split_surface(bounds, false);
    assert_eq!(heat.h, bounds.h);
    assert!(strip.is_none());
}

fn date_press(faders: &mut Faders, e: &MouseDownEvent, v: &mut Viewport, h: &History) -> bool {
    let reverse = match e.button {
        MouseButton::Left => e.modifiers.shift,
        MouseButton::Right => true,
        _ => return false,
    };
    faders.adjust_date(e.position, DateAction::Click { reverse }, v, h)
}

#[cfg(test)]
mod date_tests {
    use super::*;
    const NOW: f64 = 1_800_000_037.25;
    fn setup(axis: AxisMode) -> (Faders, Viewport, History, Rect) {
        // Live clock is usable even while the first history poll is pending.
        let h = History::default();
        let v = Viewport {
            axis,
            clock: NOW,
            resets: [Some(NOW + 172800.); 3],
            ..Default::default()
        };
        let (plot, strip) = split_surface(Rect::new(336., 36., 904., 700.), true);
        let strip = strip.unwrap();
        assert_eq!(plot.y + plot.h - lanes::AXIS, 652.);
        let mut f = Faders::default();
        f.layout(strip, v, &h);
        f.prepare_ticks(Default::default());
        (f, v, h, strip)
    }

    fn check_drag(axis: AxisMode, i: usize, dy: f32, live_end: bool, fine: bool) {
        let (mut f, mut v, mut h, strip) = setup(axis);
        if live_end {
            v.resets = [None; 3];
            f.layout(strip, v, &h);
        }
        let x = 573.5 + 457. * i as f32;
        assert!(f.down(pt(x, strip.y + dy), fine));
        f.begin_adjustment(&mut v, &h);
        assert!(v.fixed_dates);
        assert!(v.manual && v.axis == AxisMode::Unified);
        let endpoints = |v: Viewport, h: &History| {
            let (a, b) = v.range(h);
            [a, b]
        };
        let initial = endpoints(v, &h);
        let mut last = initial;
        for frame in 1..=3 {
            f.drag(x + frame as f32 * 2., fine);
            f.apply(&mut v, &h, Instant::now(), true);
            let at = endpoints(v, &h);
            assert!(at[i] < last[i]);
            assert_eq!(at[1 - i], initial[1 - i]);
            let mut app = chart_scope(v);
            let live = Live {
                t: Some(NOW + frame as f64 * 2.),
                ..Default::default()
            };
            app.sync(&h, &live);
            let next = History {
                t: Some(live.t.unwrap() + 0.5),
                ..Default::default()
            };
            app.rebase(&h, &next);
            app.sync(&next, &live);
            h = next;
            v = app;
            f.layout(strip, v, &h);
            f.apply(&mut v, &h, Instant::now(), true);
            assert_eq!(
                endpoints(v, &h),
                at,
                "mid-drag refresh {axis:?} i={i} dy={dy}"
            );
            last = at;
        }
        f.up();
        f.apply(
            &mut v,
            &h,
            Instant::now() + std::time::Duration::from_millis(300),
            true,
        );
        assert_eq!(endpoints(v, &h), last, "release {axis:?} i={i} dy={dy}");
        v.sync(
            &h,
            &Live {
                t: Some(NOW + 15.),
                ..Default::default()
            },
        );
        let next = History {
            t: Some(NOW + 20.),
            ..Default::default()
        };
        v.rebase(&h, &next);
        v.sync(&next, &Live::default());
        f.layout(strip, v, &next);
        assert_eq!(endpoints(v, &next), last, "post-release {axis:?} i={i}");
    }

    #[core::prelude::v1::test]
    fn roller_drag_no_release_snap() {
        for axis in [
            AxisMode::ResetAlign,
            AxisMode::ResetSplit,
            AxisMode::TimeAlign,
        ] {
            for i in 0..2 {
                check_drag(axis, i, 24., false, false);
            }
        }
    }
    #[core::prelude::v1::test]
    fn roller_drag_time_no_release_snap() {
        for axis in [
            AxisMode::ResetAlign,
            AxisMode::ResetSplit,
            AxisMode::TimeAlign,
        ] {
            for i in 0..2 {
                for fine in [false, true] {
                    check_drag(axis, i, 40., false, fine);
                }
            }
        }
    }
    #[core::prelude::v1::test]
    fn roller_drag_does_not_follow_live_end() {
        for axis in [
            AxisMode::ResetAlign,
            AxisMode::ResetSplit,
            AxisMode::Unified,
        ] {
            check_drag(axis, 0, 24., true, false);
        }
    }

    #[core::prelude::v1::test]
    fn painted_dates_hit_and_hover_in_window_coordinates() {
        let (f, _, _, _) = setup(AxisMode::TimeAlign);
        let rects = f.date_rects().collect::<Vec<_>>();
        assert!(rects.len() > 10);
        for (key, r) in rects.into_iter().enumerate() {
            if key < 2 {
                assert_eq!(
                    (r.x, r.y, r.w, r.h),
                    (553.5 + 457. * key as f32, 672., 92., 17.)
                );
            }
            for (x, y) in [(0., 0.), (1., 0.), (0., 1.), (1., 1.), (0.5, 0.5)] {
                let e = MouseMoveEvent {
                    position: pt(r.x + r.w * x, r.y + r.h * y),
                    ..Default::default()
                };
                assert!(f.is_hovering_date(e.position));
                assert_eq!(f.date_at(e.position), Some(key));
                assert_eq!(
                    cursor_fx::fader_zone(&f, e.position, false),
                    Some(cursor_fx::Zone::Interactive(("date", key)))
                );
                assert!(f.button_hint(key).contains("滚轮"));
                assert!(f.cursor_detent(e.position).is_none());
            }
        }
        assert!(!f.is_hovering_date(pt(573.5, 671.99)));
        assert!(matches!(
            cursor_fx::fader_zone(&f, pt(573.5, 690.), false),
            Some(cursor_fx::Zone::Fader(..))
        ));
    }
    #[core::prelude::v1::test]
    fn second_clicks_survive_clock_refresh() {
        for i in 0..2 {
            for (button, shift, delta) in [
                (MouseButton::Left, false, 1.),
                (MouseButton::Right, false, -1.),
                (MouseButton::Left, true, -1.),
            ] {
                let (mut f, mut v, h, strip) = setup(AxisMode::TimeAlign);
                let key = 8 + i;
                let r = f.date_rects().nth(key).unwrap();
                let position = pt(r.x + r.w / 2., r.y + r.h / 2.);
                assert!(f.button_hint(key).contains("秒数"));
                let mut event = MouseDownEvent {
                    button,
                    position,
                    ..Default::default()
                };
                event.modifiers.shift = shift;
                let (a, b) = v.range(&h);
                assert!(date_press(&mut f, &event, &mut v, &h));
                let expected = if i == 0 {
                    (a + delta, b)
                } else {
                    (a, b + delta)
                };
                assert_eq!(v.range(&h), expected);
                assert!(v.fixed_dates && v.manual && v.axis == AxisMode::Unified);
                v.sync(
                    &h,
                    &Live {
                        t: Some(NOW + 15.),
                        ..Default::default()
                    },
                );
                f.layout(strip, v, &h);
                f.apply(
                    &mut v,
                    &h,
                    Instant::now() + std::time::Duration::from_secs(1),
                    true,
                );
                assert_eq!(v.range(&h), expected);
            }
        }
    }

    #[core::prelude::v1::test]
    fn locked_date_click_commits_once_and_survives_live_and_history_refresh() {
        for axis in [
            AxisMode::ResetAlign,
            AxisMode::ResetSplit,
            AxisMode::TimeAlign,
        ] {
            for i in 0..2 {
                for (button, shift) in [
                    (MouseButton::Left, false),
                    (MouseButton::Left, true),
                    (MouseButton::Right, false),
                ] {
                    let (mut f, mut v, h, strip) = setup(axis);
                    let r = f.date_bounds(i);
                    let p = pt(r.x + r.w / 2., r.y + r.h / 2.);
                    let mut down = MouseDownEvent {
                        button,
                        position: p,
                        ..Default::default()
                    };
                    down.modifiers.shift = shift;
                    let (a, b) = v.range(&h);
                    let dir = if shift || button == MouseButton::Right {
                        -1.
                    } else {
                        1.
                    };
                    let expected = if i == 0 {
                        (a - dir * 86400., b)
                    } else {
                        (a, b + dir * 86400.)
                    };
                    assert!(date_press(&mut f, &down, &mut v, &h));
                    assert!(!f.dragging());
                    assert_eq!(v.axis, AxisMode::Unified);
                    assert!(v.manual && v.preset().is_none());
                    assert_eq!(v.range(&h), expected);
                    let up = MouseUpEvent {
                        button,
                        position: p,
                        ..Default::default()
                    };
                    f.drag(up.position.x.into(), shift);
                    f.up();
                    // A refresh can also land mid-pulse, before the next paint.
                    v.sync(
                        &h,
                        &Live {
                            t: Some(NOW + 1.),
                            ..Default::default()
                        },
                    );
                    f.layout(strip, v, &h);
                    f.apply(
                        &mut v,
                        &h,
                        Instant::now() + std::time::Duration::from_secs(1),
                        true,
                    );
                    assert_eq!(v.range(&h), expected);
                    v = chart_scope(v);
                    v.sync(
                        &h,
                        &Live {
                            t: Some(NOW + 10.),
                            ..Default::default()
                        },
                    );
                    let next = History {
                        t: Some(NOW + 15.),
                        ..Default::default()
                    };
                    v.rebase(&h, &next);
                    v.sync(&next, &Live::default());
                    f.layout(strip, v, &next);
                    assert_eq!(
                        v.range(&next),
                        expected,
                        "{axis:?} {i} {button:?} shift={shift}"
                    );
                }
            }
        }
    }
    #[core::prelude::v1::test]
    fn date_wheel_and_rapid_clicks_accumulate_without_animation_frames() {
        let (mut f, mut v, h, _) = setup(AxisMode::TimeAlign);
        let (a, b) = v.range(&h);
        let p = pt(573.5, 680.);
        for _ in 0..2 {
            assert!(date_press(
                &mut f,
                &MouseDownEvent {
                    button: MouseButton::Left,
                    position: p,
                    ..Default::default()
                },
                &mut v,
                &h
            ));
        }
        assert_eq!(v.range(&h), (a - 172800., b));
        for delta in [1., -1.] {
            let before = v.range(&h);
            assert!(f.adjust_date(p, DateAction::Wheel(delta), &mut v, &h));
            assert_eq!(v.range(&h), (before.0 + delta as f64 * 86400., b));
        }
    }
}
impl EventEmitter<Change> for ChartSurface {}
pub(super) struct ChartSurface {
    vp: Viewport,
    default_hours: u16,
    show_faders: bool,
    local_gap: f32,
    fader_width: f32,
    faders: crate::knurled_fader::Faders,
    drag: Option<Drag>,
    labels: heatmap_canvas::Labels,

    visible: bool,
    view: QuotaView,
    mode: Mode,
    show_probe: bool,
    names: [String; 3],
    pool: usize,
    history: Arc<History>,
    wand: HoverWand,
    follow_scrub: bool,
    requested_at: Option<Instant>,
    next: Instant,
    pending: bool,
    heatmap: Heatmap,
    chart: Chart,
    area: Rect,
    cursor_hit: Option<Hitbox>,
    hints: Entity<Hints>,
    cursor: Entity<cursor_fx::CursorFx>,
    date_hover: Option<usize>,
    pointer: Option<Point<Pixels>>,
    scrub: Scrub,
    bench_loop: bool,
    balanced_gen: u64,
    wand_metrics: Rc<Cell<WandMetrics>>,
    paint_meter: Rc<RefCell<PaintMeter>>,
}

impl ChartSurface {
    pub(super) fn new(
        hints: Entity<Hints>,
        cursor: Entity<cursor_fx::CursorFx>,
        visible: bool,
        names: [String; 3],
        paint_meter: Rc<RefCell<PaintMeter>>,
        wand_metrics: Rc<Cell<WandMetrics>>,
    ) -> Self {
        Self {
            vp: Viewport::default(),
            default_hours: 24,
            show_faders: true,
            local_gap: 0.,
            fader_width: 0.,
            faders: Default::default(),
            drag: None,
            labels: Default::default(),
            visible,
            view: QuotaView::Buckets,
            mode: Mode::Fluid,
            show_probe: false,
            names,
            pool: heatmap_canvas::ALL,
            history: Arc::default(),
            wand: HoverWand::default(),
            follow_scrub: false,
            requested_at: None,
            next: Instant::now(),
            pending: false,
            heatmap: Heatmap::aggregate(&[], Local::now().date_naive(), 7),
            chart: Chart::default(),
            area: Rect::default(),
            cursor_hit: None,
            hints,
            cursor,
            date_hover: None,
            pointer: None,
            scrub: Scrub::new(),
            bench_loop: false,
            balanced_gen: 0,
            wand_metrics,
            paint_meter,
        }
    }

    pub(super) fn visibility(&mut self, visible: bool) {
        self.requested_at = None;
        self.visible = visible;
        self.cancel_timer();
        if !visible {
            self.faders.cancel();
            self.wand.leave(Instant::now());
            self.scrub.release(self.mode);
        }
    }

    pub(super) fn history(
        &mut self,
        v: Viewport,
        data: Arc<History>,
        series: Option<PreparedSeries>,
        map: Option<Heatmap>,
    ) {
        if let Some(series) = series {
            self.chart.install(series);
        }
        if self.drag.is_none() {
            self.vp = v;
        }
        self.history = data;
        if let Some(map) = map {
            self.labels = Default::default();
            self.heatmap = map;
        }
    }

    pub(super) fn needs_layout(&self, plan: LayoutPlan) -> bool {
        self.local_gap != plan.local_gap() || self.fader_width != plan.fader_w
    }
    pub(super) fn set_layout(&mut self, plan: LayoutPlan) {
        self.local_gap = plan.local_gap();
        self.fader_width = plan.fader_w;
    }
    pub(super) fn wide_axis(&self) -> bool {
        self.chart.wide_axis()
    }
    pub(super) fn configure(&mut self, app: &QuotaGpuiApp, choice: Choice, reset: bool) {
        self.show_faders = app.show_faders;
        self.default_hours = app.prefs.appearance.default_hours;
        if !self.show_faders
            || app.page != Page::Quota
            || reset
            || self.view != app.view
            || matches!(
                choice,
                Choice::Axis(_) | Choice::Hours(_) | Choice::Focus(..)
            )
            || app.mode == Mode::Off
        {
            self.faders.cancel();
            self.date_hover = None;
        }
        if self.mode != app.mode || self.view != app.view || self.wand.style != app.wand_style {
            self.cancel_timer();
        }
        if reset || self.view != app.view || app.page != Page::Quota {
            self.drag = None;
            self.wand.leave(Instant::now());
        }
        if reset
            || self.view != app.view
            || matches!(
                choice,
                Choice::Axis(_) | Choice::Hours(_) | Choice::Focus(..)
            )
        {
            self.vp = app.viewport;
        }
        self.names.clone_from(&app.names);
        if app.page != Page::Quota || self.mode != app.mode || self.view != app.view {
            self.requested_at = None;
        }
        self.mode = if app.prefs.performance.reduce_motion && app.mode.animated() {
            Mode::Eco
        } else {
            app.mode
        };
        self.view = app.view;
        self.pool = app.pool;
        self.wand.set_style(app.wand_style);
        self.show_probe = app.show_probe;
        self.bench_loop = app.bench_loop;
        if reset {
            self.pointer = None;
            self.scrub.release(self.mode);
            self.wand.leave(Instant::now());
            self.history = Arc::default();
            self.chart = Chart::default();
            self.forecast(&app.live);
            self.labels = Default::default();
            self.heatmap = Heatmap::aggregate(
                &[],
                Local::now().date_naive(),
                usize::from(app.heat_hours) / 24,
            );
        }
        self.chart.options = app.bucket_options;
        self.chart.custom_cursor = app.mode.animated() && app.prefs.performance.custom_cursor;
        self.chart.set_gauges(app.cards_visible());
        self.chart.set_window(&app.lanes);
        if !self.mode.animated() {
            self.scrub.seek(self.scrub.target, self.mode, false);
        }
        if matches!(choice, Choice::Replay)
            || (matches!(choice, Choice::BenchLoop) && self.bench_loop)
        {
            self.demo();
        } else if matches!(choice, Choice::BenchLoop) {
            self.scrub.seek(self.scrub.position, self.mode, false);
        }
    }

    pub(super) fn forecast(&mut self, live: &Live) {
        self.chart.signal(live);

        if live.t.is_some() || self.history.end() == 0. {
            self.vp.sync(&self.history, live);
        }
    }
    fn plot(&self) -> Rect {
        self.chart.area(self.area, self.view == QuotaView::Buckets)
    }
    pub(super) fn adjusting(&self) -> bool {
        self.faders.active()
    }
    fn over_plot(&self, r: Rect, p: Point<Pixels>) -> bool {
        r.contains(p) && self.chart.contains_plot(p)
    }

    fn over_hover_area(&self, r: Rect, p: Point<Pixels>) -> bool {
        r.contains(p) && self.chart.contains_hover(p, self.wand.style)
    }

    fn dates_enabled(&self) -> bool {
        self.visible && self.show_faders && self.view != QuotaView::Heatmap && self.drag.is_none()
    }

    pub(super) fn is_hovering_date(&self, p: Point<Pixels>) -> bool {
        self.dates_enabled() && self.faders.is_hovering_date(p)
    }

    pub(super) fn cursor_zone(
        &self,
        window: &Window,
        p: Point<Pixels>,
        pressed: bool,
    ) -> Option<cursor_fx::Zone> {
        use cursor_fx::Zone;
        if self.view == QuotaView::Heatmap || !self.visible {
            return None;
        }
        let r = self.plot();
        if pressed && let Some(Drag::Select(start, _)) = self.drag {
            let end = (f32::from(p.x) - r.x).clamp(0., r.w.max(0.));
            if (end - start).abs() >= 14. {
                return Some(Zone::RangeSelect(r.x + start, r.x + end));
            }
            return Some(Zone::Chart);
        }
        // Floating drawers occlude the underlying geometry. Captured drags
        // retain the grip even when the pointer crosses a sibling.
        if !(pressed && self.faders.dragging())
            && !self
                .cursor_hit
                .as_ref()
                .is_some_and(|hit| hit.is_hovered(window))
        {
            return None;
        }
        if self.show_faders
            && let Some(zone) = cursor_fx::fader_zone(&self.faders, p, pressed)
        {
            return Some(zone);
        }
        self.over_hover_area(r, p).then_some(Zone::Chart)
    }

    fn start_fader(&mut self, cx: &mut Context<Self>) {
        self.wand.leave(Instant::now());
        self.faders.begin_adjustment(&mut self.vp, &self.history);
        self.commit(cx);
    }
    fn demo(&mut self) {
        self.follow_scrub = true;
        self.scrub.seek(
            if self.scrub.position > 0.5 { 0. } else { 1. },
            self.mode,
            true,
        );
    }

    fn pointer(&mut self, position: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        if self.view == QuotaView::Heatmap {
            self.pointer = position;
            cx.notify();
            return;
        }
        let changed = self
            .faders
            .hover(position.filter(|_| self.dates_enabled()), Instant::now());
        let date = position
            .filter(|_| self.dates_enabled())
            .and_then(|p| self.faders.date_at(p));
        if let (Some(i), Some(p)) = (date, position) {
            let text = self.faders.button_hint(i);
            self.hints.update(cx, |h, cx| h.show(text, p, cx));
        } else if self.date_hover.is_some() {
            self.hints.update(cx, |h, cx| {
                h.clear_if(|_, pos| self.is_hovering_date(pos), cx);
            });
        }
        if changed || date != self.date_hover {
            self.date_hover = date;
            cx.notify();
        }
        let r = self.plot();
        let now = Instant::now();
        if let Some(p) = position.filter(|p| self.over_hover_area(r, *p)) {
            if self.bench_loop || self.scrub.dragging || self.scrub.playing_demo() {
                return;
            }
            self.follow_scrub = false;
            self.wand.set_pointer(p.x.into(), p.y.into(), now, r);
            // The cursor is an uncached sibling. Don't reuse a stale chart frame
            // while Balanced waits for the next card animation tick.
            if self.mode == Mode::Balanced && self.wand.style == WandStyle::BuoyantFloat {
                cx.notify();
                return;
            }
        } else if self.wand.hovered {
            self.wand.leave(now);
            cx.notify();
            return;
        } else {
            return;
        }
        self.invalidate(cx);
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        cx.emit(Change::Scope(self.vp));
        self.invalidate(cx);
    }
    fn down(&mut self, e: &MouseDownEvent, cx: &mut Context<Self>) {
        if self.view == QuotaView::Heatmap {
            if e.button != MouseButton::Left || self.history.end() == 0. {
                return;
            }
            self.drag = self
                .heatmap
                .cell(self.area, e.position)
                .map(|i| Drag::Cells(i, i));
            cx.notify();
            return;
        }
        if self.is_hovering_date(e.position)
            && date_press(&mut self.faders, e, &mut self.vp, &self.history)
        {
            cx.stop_propagation();
            self.wand.leave(Instant::now());
            self.commit(cx);
            return;
        }
        if e.button != MouseButton::Left {
            return;
        }
        if self.show_faders && self.faders.down(e.position, e.modifiers.shift) {
            self.start_fader(cx);
            return;
        }
        let r = self.plot();
        let x = f32::from(e.position.x) - r.x;
        if !self.over_plot(r, e.position) {
            return;
        }
        self.faders.cancel();
        if e.click_count >= 2 {
            self.drag = None;
            if self.vp.axis == AxisMode::Unified && self.vp.custom() {
                self.vp.hours = self.default_hours;
            }
            self.vp.set(0., 1.);
            self.vp.manual = false;
            self.vp.selection = None;
            self.vp.exact_selection = None;
            self.vp.pinned_frac = None;
            self.commit(cx);
            return;
        }
        self.drag = Some(Drag::Select(x, self.chart.hit_lane(e.position.y.into())));
        self.invalidate(cx);
    }
    fn drag_to(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let r = self.plot();
        let f = ((f32::from(pos.x) - r.x) / r.w).clamp(0., 1.);
        match self.drag {
            Some(Drag::Cells(a, _)) => {
                if let Some(b) = self.heatmap.cell(self.area, pos) {
                    self.drag = Some(Drag::Cells(a, b));
                    self.pointer = Some(pos);
                    cx.notify();
                }
                return;
            }
            Some(Drag::Select(x, _)) => {
                if (f * r.w - x).abs() >= 14. {
                    let a = self.vp.at((x / r.w) as f64);
                    let b = self.vp.at(f as f64);
                    self.vp.exact_selection = None;
                    self.vp.selection = Some((a.min(b), a.max(b)));
                    self.vp.pinned_frac = None;
                }
                self.pointer(Some(pos), cx);
            }
            None => return,
        }
        self.invalidate(cx);
    }
    fn release(&mut self, pos: Point<Pixels>, fine: bool, cx: &mut Context<Self>) {
        if self.faders.dragging() {
            self.faders.drag(pos.x.into(), fine);
            self.faders.up();
            self.faders.apply(
                &mut self.vp,
                &self.history,
                Instant::now(),
                self.mode.animated(),
            );
            self.commit(cx);
            return;
        }
        if self.drag.is_none() {
            return;
        }
        self.drag_to(pos, cx);
        match self.drag.take() {
            Some(Drag::Cells(a, b)) => {
                let (from, to) = self.heatmap.span(a, b);
                cx.emit(Change::Focus(from, to));
                cx.notify();
                return;
            }
            Some(Drag::Select(x, lane)) => {
                let r = self.plot();
                let f = (f32::from(pos.x) - r.x).clamp(0., r.w);
                if (f - x).abs() < 14. {
                    let t = self.vp.at((f / r.w) as f64);
                    self.vp.selection = None;
                    self.vp.exact_selection = None;
                    self.vp.pinned_frac = if self
                        .vp
                        .pinned_frac
                        .is_some_and(|old| (old - t).abs() * r.w as f64 <= 6. * self.vp.span())
                    {
                        None
                    } else {
                        Some(t)
                    };
                } else if let Some((a, b)) = self.vp.selection.take()
                    && (b - a) * self.vp.duration() >= 300.
                {
                    if self.vp.axis != AxisMode::Unified {
                        self.vp.unify(&self.history, Some(lane));
                        self.vp.set(self.vp.at(a), self.vp.at(b));
                    } else {
                        self.vp.set(a, b);
                    }
                }
            }
            _ => {}
        }
        self.commit(cx);
    }
    fn cancel_timer(&mut self) {
        self.balanced_gen = self.balanced_gen.wrapping_add(1);
        self.pending = false;
        self.next = Instant::now();
    }

    // Balanced mode coalesces input at 60 Hz. Fluid mode follows native VSync.
    fn invalidate(&mut self, cx: &mut Context<Self>) {
        if !self.visible || self.view == QuotaView::Heatmap {
            return;
        }
        if self.pending {
            return;
        }
        if self.mode != Mode::Balanced || Instant::now() >= self.next {
            cx.notify();
            return;
        }
        self.pending = true;
        let epoch = self.balanced_gen;
        let deadline = self.next;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move {
                    sleep_precise(deadline.saturating_duration_since(Instant::now()));
                })
                .await;
            let _ = this.update(cx, |surface, cx| {
                if surface.balanced_gen == epoch {
                    surface.pending = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn animate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        // GPUI can also update the cursor on scroll, button or window bounds
        // changes without dispatching a move. Reconcile an existing hover before
        // the Balanced animation gate, without reviving a hidden or scrubbed wand.
        let r = self.plot();
        if self.wand.style == WandStyle::BuoyantFloat && self.wand.hovered && !self.follow_scrub {
            let p = window.mouse_position();
            let point = (f32::from(p.x), f32::from(p.y));
            if point != self.wand.raw_target() && self.over_hover_area(r, p) {
                self.wand.set_pointer(point.0, point.1, now, r);
            }
        }
        // Only measure intervals for which we requested another animation frame.
        if let Some(previous) = self.requested_at.take() {
            crate::observe::frame(now.duration_since(previous), self.mode);
        }
        let fading = self.faders.advance_glow(now, self.mode.animated());
        if self.mode == Mode::Balanced {
            if now < self.next {
                if fading || self.faders.active() || self.scrub.moving() || self.wand.moving() {
                    self.requested_at = Some(now);
                    self.invalidate(cx);
                }
                return;
            }
            self.next = next_frame(self.next, now);
        }
        if self.faders.active() {
            let old = self.vp;
            self.faders
                .apply(&mut self.vp, &self.history, now, self.mode.animated());
            if old != self.vp {
                cx.emit(Change::Scope(self.vp));
            } else if !self.faders.active() {
                cx.emit(Change::Settled);
            }
        }
        self.scrub.tick(self.mode, now);
        if self.bench_loop && !self.scrub.moving() && !self.scrub.dragging {
            self.demo();
        }
        if self.follow_scrub {
            self.wand
                .scrub(self.scrub.position, self.scrub.velocity * r.w, now, r);
        }
        self.wand.tick(self.mode, now, r);
        self.wand_metrics.set(self.wand.metrics());
        if fading || self.faders.animating() || self.scrub.moving() || self.wand.moving() {
            self.requested_at = self.mode.animated().then_some(now);
            match self.mode {
                Mode::Fluid => window.request_animation_frame(),
                Mode::Balanced => self.invalidate(cx),
                _ => {}
            }
        }
    }
}

impl Render for ChartSurface {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let surface = cx.entity();
        let drawing = canvas(
            // Use this frame's layout for both physics and paint, including
            // the first frame after resizing or toggling the sidebar.
            move |b, window, cx| {
                let dates = surface.update(cx, |s, cx| {
                    let (area, strip) =
                        split_surface(b.into(), s.show_faders && s.view != QuotaView::Heatmap);
                    s.area = area;
                    s.area.h -= s.local_gap;
                    if s.view == QuotaView::Heatmap && !s.chart.gauges_visible() {
                        s.area.h -= DOCK + GAP;
                    }
                    s.cursor_hit = Some(window.insert_hitbox(b, HitboxBehavior::Normal));
                    let mut dates = None;
                    if s.visible && s.view != QuotaView::Heatmap {
                        let _frame = crate::ui_stall::enter(crate::ui_stall::Stage::Frame);
                        if let Some(mut strip) = strip {
                            if !s.chart.gauges_visible() {
                                strip.x += CARD_WIDTH;
                            }
                            // The canvas origin is pixel-snapped by GPUI.
                            strip.w = s.fader_width.min(area.x + area.w - strip.x);
                            s.faders.layout(strip, s.vp, &s.history);
                        }
                        s.animate(window, cx);
                        if strip.is_some() && s.faders.dates_visible() {
                            s.faders.prepare_ticks(PixelGrid(window.scale_factor()));
                            if !s.faders.dragging() {
                                dates = Some(
                                    s.faders
                                        .date_rects()
                                        .map(|d| {
                                            window.insert_hitbox(
                                                Bounds::new(pt(d.x, d.y), size(px(d.w), px(d.h))),
                                                HitboxBehavior::Normal,
                                            )
                                        })
                                        .collect::<Vec<_>>(),
                                );
                            }
                        }
                    }
                    dates
                });
                (surface, dates)
            },
            move |b, (surface, dates), window, cx| {
                if let Some(dates) = dates {
                    for hit in dates {
                        window.set_cursor_style(CursorStyle::PointingHand, &hit);
                    }
                }
                surface.update(cx, |s, cx| {
                    let _paint = crate::ui_stall::enter(crate::ui_stall::Stage::Paint);
                    s.paint_meter.borrow_mut().record(Instant::now());
                    let mut b = b;
                    b.size.height = px(s.area.h);
                    match s.view {
                        QuotaView::Overlay | QuotaView::Buckets => {
                            let inside = window.is_window_hovered()
                                && s.cursor_hit.as_ref().is_some_and(|h| h.is_hovered(window))
                                && s.over_hover_area(s.plot(), window.mouse_position());
                            let wide = s.wide_axis();
                            window.with_content_mask(Some(ContentMask { bounds: b }), |window| {
                                s.chart.paint(
                                    &mut Painter { window, cx },
                                    b,
                                    &s.history,
                                    &s.names,
                                    &s.wand,
                                    s.vp,
                                    s.view == QuotaView::Buckets,
                                    s.show_probe,
                                    inside,
                                )
                            });
                            if wide != s.wide_axis() {
                                cx.emit(Change::AxisWidth);
                            }
                            if s.show_faders {
                                let hover = (window.is_window_hovered()
                                    && s.dates_enabled()
                                    && s.cursor_hit.as_ref().is_some_and(|h| h.is_hovered(window)))
                                .then(|| s.faders.date_at(window.mouse_position()))
                                .flatten();
                                s.faders.paint(&mut Painter { window, cx }, hover);
                            }
                        }
                        QuotaView::Heatmap => s.heatmap.paint(
                            &mut Painter { window, cx },
                            b,
                            s.pool,
                            s.pointer,
                            match s.drag {
                                Some(Drag::Cells(a, b)) => Some((a, b)),
                                _ => None,
                            },
                            &mut s.labels,
                        ),
                    }
                });
            },
        )
        .size_full();
        div()
            .id("chart-surface")
            .on_hover(cx.listener(|s, inside: &bool, _, cx| {
                if !*inside {
                    s.pointer(None, cx);
                }
            }))
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .relative()
            .on_scroll(cx.listener(|app, e: &ScrollEvent, _, cx| {
                let dy = f32::from(e.delta.pixel_delta(px(20.)).y);
                if app.dates_enabled()
                    && app.faders.adjust_date(
                        e.position,
                        DateAction::Wheel(dy),
                        &mut app.vp,
                        &app.history,
                    )
                {
                    app.wand.leave(Instant::now());
                    app.commit(cx);
                    cx.stop_propagation();
                    return;
                }
                if app.show_faders
                    && app.view != QuotaView::Heatmap
                    && app.drag.is_none()
                    && app.faders.scroll(e.position, dy, e.modifiers.shift)
                {
                    app.start_fader(cx);
                    return;
                }
                let r = app.plot();
                if app.view != QuotaView::Heatmap
                    && app.drag.is_none()
                    && app.over_plot(r, e.position)
                {
                    if dy != 0. {
                        app.faders.cancel();
                        app.vp
                            .unify(&app.history, Some(app.chart.hit_lane(e.position.y.into())));
                        app.vp.zoom(
                            ((f32::from(e.position.x) - r.x) / r.w) as f64,
                            if dy > 0. { 0.82 } else { 1.22 },
                        );
                        app.commit(cx);
                    }
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, e: &MouseDownEvent, _, cx| s.down(e, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|s, e: &MouseDownEvent, _, cx| s.down(e, cx)),
            )
            .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, _, cx| {
                if e.pressed_button != Some(MouseButton::Left) {
                    s.release(e.position, e.modifiers.shift, cx);
                }
                if s.faders.dragging() {
                    s.faders.drag(e.position.x.into(), e.modifiers.shift);
                    s.invalidate(cx);
                } else if s.drag.is_some() {
                    s.drag_to(e.position, cx);
                } else {
                    s.pointer(Some(e.position), cx);
                }
            }))
            .on_mouse_exit(cx.listener(|s, _, _, cx| {
                s.pointer(None, cx);
                s.faders.clear_glow();
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|s, e: &MouseUpEvent, _, cx| {
                    let roller = s.faders.dragging();
                    s.release(e.position, e.modifiers.shift, cx);
                    if roller {
                        s.pointer(Some(e.position), cx);
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|s, e: &MouseUpEvent, _, cx| {
                    s.release(e.position, e.modifiers.shift, cx)
                }),
            )
            .child(drawing)
            .when(
                self.drag.is_none()
                    && self.vp.selection.is_some()
                    && self.view != QuotaView::Heatmap,
                |d| {
                    d.child(
                        div()
                            .absolute()
                            .right(px(80.))
                            .top(px(16.))
                            .flex()
                            .gap(px(4.))
                            .children(["放大到选区", "清除选区"].into_iter().enumerate().map(
                                |(i, label)| {
                                    div()
                                        .id(("selection", i))
                                        .on_mouse_move(cursor_fx::track(
                                            &self.cursor,
                                            ("selection", i),
                                        ))
                                        .occlude()
                                        .rounded(px(6.))
                                        .px(px(9.))
                                        .py(px(4.))
                                        .bg(rgb(ACTIVE_BG))
                                        .cursor_pointer()
                                        .child(label)
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(move |s, _, _, cx| {
                                            s.vp.exact_selection = None;
                                            if let Some((a, b)) = s.vp.selection.take()
                                                && i == 0
                                            {
                                                s.faders.cancel();
                                                if s.vp.axis == AxisMode::Unified {
                                                    s.vp.set(a, b);
                                                } else {
                                                    s.vp.unify(&s.history, None);
                                                    s.vp.set(s.vp.at(a), s.vp.at(b));
                                                }
                                            }
                                            s.commit(cx);
                                        }))
                                },
                            )),
                    )
                },
            )
    }
}
