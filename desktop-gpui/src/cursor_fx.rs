//! A paint-only sibling of the cached dashboard. The hit point is never a spring.
use super::*;
use crate::motion::spring;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Zone {
    #[default]
    SystemFallback,
    Default,
    Interactive(Target),
    Chart,
    Fader(i64, bool),
    RangeSelect(f32, f32),
    Text,
}

type Target = (&'static str, usize);
const OTHER: Target = ("other", 0);
const GOLD: u32 = 0xffd166;

// Bubble listeners see the actual hovered control, including cached tiles.
// The overlay's capture listener invalidates only CursorFx on movement.
pub(super) fn track(
    cursor: &Entity<CursorFx>,
    key: Target,
) -> impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static {
    let cursor = cursor.clone();
    move |_, _, cx| cursor.update(cx, |s, _| s.target = key)
}

// Page controls accept arbitrary GPUI IDs. Hash once per control, never
// on the pointer hot path. The root may already be leased during render.
pub(super) fn page_target(
    cx: &Context<QuotaGpuiApp>,
    id: &ElementId,
) -> impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    let key = ("page", hasher.finish() as usize);
    let root = cx.weak_entity();
    move |_, _, cx| {
        if let Some(root) = root.upgrade() {
            let cursor = root.read(cx).cursor.clone();
            cursor.update(cx, |s, _| s.target = key);
        }
    }
}

pub(super) fn fader_zone(
    faders: &crate::knurled_fader::Faders,
    pos: Point<Pixels>,
    pressed: bool,
) -> Option<Zone> {
    if let Some(i) = faders.date_at(pos) {
        return Some(Zone::Interactive(("date", i)));
    }
    faders
        .cursor_detent(pos)
        .map(|tick| Zone::Fader(tick, pressed && faders.dragging()))
}

fn valid_point(point: Point<Pixels>) -> bool {
    f32::from(point.x).is_finite() && f32::from(point.y).is_finite()
}

fn enabled(mode: Mode, preference: bool, visible: bool, menu: bool) -> bool {
    preference && mode.animated() && visible && !menu
}

fn resolve(style: Option<CursorStyle>, hit: Option<Zone>) -> Zone {
    use Zone::*;
    match (style, hit) {
        (None, _) => SystemFallback,
        (_, Some(z @ (RangeSelect(..) | Fader(_, true)))) => z,
        (Some(CursorStyle::IBeam | CursorStyle::IBeamCursorForVerticalLayout), _) => Text,
        (_, Some(z @ Interactive(_))) => z,
        (Some(CursorStyle::PointingHand), _) => Interactive(OTHER),
        (_, Some(z @ Fader(..))) => z,
        (_, Some(Chart)) => Chart,
        _ => Default,
    }
}

#[derive(Default)]
struct Axis {
    value: f32,
    velocity: f32,
}

impl Axis {
    fn advance(&mut self, target: f32, dt: f32, tolerance: f32, omega: f32) -> bool {
        spring(&mut self.value, &mut self.velocity, target, omega, dt);
        if (self.value - target).abs() < tolerance && self.velocity.abs() < 1. {
            self.value = target;
            self.velocity = 0.;
            return false;
        }
        true
    }
}

#[derive(Default)]
struct Motion {
    zone: Zone,
    core: Point<Pixels>,
    x: Axis,
    y: Axis,
    grip: Axis,
    reveal: Axis,
    last: Option<Instant>,
    impulse: Option<Instant>,
    pulse: f32,
    pressed: bool,
}

fn span(reveal: f32, grip: f32) -> f32 {
    18. + reveal * (14. - 6. * grip)
}

// Work in physical pixels so both edges of each stroke land on the grid.
// While opening, bias the pair toward the empty upper-left quadrant. The
// backplate extends 0.9 left and 1.7 above the tip; both arms clear it by 6.
fn brackets(x: f32, y: f32, width: f32, scale: f32) -> [Rect; 4] {
    let arm = (7. * scale).round();
    let weight = (1.75 * scale).round().max(1.);
    let side = (width * scale).round();
    let left = ((x - width / 2.) * scale)
        .round()
        .min(((x - 6.9) * scale).floor() - arm);
    let top = ((y - width / 2.) * scale)
        .round()
        .min(((y - 7.7) * scale).floor() - arm);
    let right = left + side;
    let bottom = top + side;
    let rect = |u, v, w, h| Rect::new(u / scale, v / scale, w / scale, h / scale);
    [
        rect(right - arm, top, arm, weight),
        rect(right - weight, top + weight, weight, arm - weight),
        rect(left, bottom - weight, arm, weight),
        rect(left, bottom - arm, weight, arm - weight),
    ]
}

// Plot cursors can emit only square-ended line rectangles. Quantize the
// stroke edges, never the underlying input coordinate or selection anchor.
fn plot_lines(zone: Zone, pos: Point<Pixels>, scale: f32, mut line: impl FnMut(Rect, u32)) {
    let x = (f32::from(pos.x) * scale).round();
    let y = (f32::from(pos.y) * scale).round();
    let arm = (8. * scale).round();
    let gap = (5. * scale).round();
    let before = (gap / 2.).floor();
    let after = gap - before;
    let mut rect =
        |u, v, w, h, color| line(Rect::new(u / scale, v / scale, w / scale, h / scale), color);
    for offset in [-before - arm, after] {
        rect(x + offset, y, arm, 1., TEXT);
        rect(x, y + offset, 1., arm, TEXT);
    }
    if let Zone::RangeSelect(start, end) = zone {
        let a = (start * scale).round();
        let b = (end * scale).round();
        let dir = (b - a).signum();
        let height = (6. * scale).round();
        let cap = (4. * scale).round();
        // Leave the moving endpoint open for the crosshair, including
        // when the selection is clamped at a plot edge.
        let stop = if dir > 0. {
            b.min(x - before - arm)
        } else {
            b.max(x + after + arm)
        };
        if (stop - a) * dir > 0. {
            rect(a.min(stop), y, (stop - a).abs(), 1., ACCENT);
        }
        for (u, sign) in [(a, dir), (b, -dir)] {
            if (x - u).abs() <= before + arm {
                continue;
            }
            rect(u, y - height, 1., 2. * height + 1., TEXT);
            for v in [y - height, y + height] {
                rect(u.min(u + sign * cap), v, cap, 1., ACCENT);
            }
        }
    }
}

impl Motion {
    fn button(&mut self, down: bool, now: Instant) {
        if self.pressed && !down {
            if matches!(self.zone, Zone::Interactive(_)) {
                // Critical release from k=1: minimum k ≈ -1/3 at 22 ms.
                // A short tap scales the kick down with the actual grip.
                self.grip.velocity = -2.66 * 74. * self.grip.value.max(0.);
            } else {
                self.impulse = Some(now);
            }
        }
        self.pressed = down;
    }

    fn update(&mut self, point: Point<Pixels>, zone: Zone, now: Instant, reduce: bool) -> bool {
        if zone == Zone::SystemFallback || !valid_point(point) {
            *self = Self::default();
            return false;
        }
        self.core = point;
        let (x, y) = (f32::from(point.x), f32::from(point.y));
        if matches!(zone, Zone::Chart | Zone::RangeSelect(..)) {
            // No shell, lock or residual animation on either plot cursor.
            *self = Self {
                zone,
                core: point,
                pressed: self.pressed,
                reveal: Axis {
                    value: 1.,
                    velocity: 0.,
                },
                ..Self::default()
            };
            return false;
        }
        let last = self.last.replace(now);
        let dt = last.map_or(0., |t| now.saturating_duration_since(t).as_secs_f32());
        let changed = std::mem::discriminant(&self.zone) != std::mem::discriminant(&zone);
        if changed {
            self.reveal = Axis::default();
            self.impulse = None;
        } else if matches!(zone, Zone::Interactive(_)) && zone != self.zone {
            self.reveal = Axis {
                value: self.reveal.value.min(0.58),
                velocity: 0.,
            };
        }
        if let (Zone::Fader(old, true), Zone::Fader(new, true)) = (self.zone, zone)
            && old != new
        {
            self.impulse = Some(now);
        }
        self.zone = zone;
        let grip = if self.pressed && !matches!(zone, Zone::Fader(_, false)) {
            1.
        } else {
            0.
        };
        let shell = matches!(zone, Zone::Fader(..));
        if reduce || last.is_none() || !shell {
            self.x = Axis {
                value: x,
                velocity: 0.,
            };
            self.y = Axis {
                value: y,
                velocity: 0.,
            };
        }
        if reduce {
            self.grip = Axis {
                value: grip,
                velocity: 0.,
            };
            self.reveal = Axis {
                value: 1.,
                velocity: 0.,
            };
            self.impulse = None;
            self.pulse = 0.;
            return false;
        }
        // Start transitions from the event, even after a long idle interval.
        let step = dt.min(0.025);
        self.pulse = self.impulse.map_or(0., |start| {
            (1. - now.saturating_duration_since(start).as_secs_f32() / 0.055)
                .max(0.)
                .powi(2)
        });
        if self.pulse == 0. {
            self.impulse = None;
        }
        let mut moving = false;
        if shell {
            self.x.value = self.x.value.clamp(x - 2., x + 2.);
            self.y.value = self.y.value.clamp(y - 2., y + 2.);
            moving |= self.x.advance(x, step, 0.05, 74.);
            moving |= self.y.advance(y, step, 0.05, 74.);
        }
        moving |= self.grip.advance(grip, step, 0.005, 74.);
        if matches!(zone, Zone::Default | Zone::Fader(..)) {
            self.reveal = Axis {
                value: 1.,
                velocity: 0.,
            };
        } else {
            moving |= self
                .reveal
                .advance(1., if changed { 0. } else { step }, 0.005, 38.);
        }
        moving || self.impulse.is_some()
    }

    fn draw(&self, p: &mut Painter, fine: bool) {
        let (x, y) = (f32::from(self.core.x), f32::from(self.core.y));
        let (sx, sy) = (self.x.value, self.y.value);
        let a = self.reveal.value.clamp(0., 1.);
        let k = self.grip.value;
        let pulse = self.pulse;
        let ink = if pulse > 0.35 { TEXT } else { GOLD };
        let grid = p.grid();
        let scale = grid.0;
        let hair = 1. / scale;
        match self.zone {
            Zone::SystemFallback => (),
            Zone::Default | Zone::Interactive(_) => {
                let s = 1. - 0.11 * k.max(0.) + 0.04 * pulse;
                // Translate both filled silhouettes together, keeping the
                // diagonals antialiased and recoil anchored at the tip.
                let (x, y) = (grid.edge(x), grid.edge(y));
                for (dx, dy, scale, color) in [(-0.9, -1.7, 1.17, BG), (0., 0., 1., TEXT)] {
                    let mut pen = PathBuilder::fill();
                    pen.move_to(pt(x + dx, y + dy));
                    for (u, v) in [
                        (14., 11.),
                        (8., 11.),
                        (11.5, 18.),
                        (8.5, 19.),
                        (5., 12.),
                        (0., 16.),
                    ] {
                        pen.line_to(pt(x + dx + u * s * scale, y + dy + v * s * scale));
                    }
                    pen.close();
                    if let Ok(path) = pen.build() {
                        p.window.paint_path(path, rgb(color));
                    }
                }
                if matches!(self.zone, Zone::Interactive(_)) {
                    for rect in brackets(x, y, span(a, k), scale) {
                        p.rect_alpha(rect, 0., GOLD, 0.65 + 0.35 * a);
                    }
                }
            }
            Zone::Chart | Zone::RangeSelect(..) => {
                plot_lines(self.zone, self.core, scale, |r, color| p.rect(r, 0., color));
            }
            Zone::Fader(_, _) => {
                let r = 15. - 3.5 * k + 2. * pulse;
                let weight = grid.thickness(1.75);
                let span = grid.thickness(2. * r);
                let left = grid.edge(sx - (span + weight) / 2.);
                let height = grid.thickness(14.);
                let top = grid.edge(sy - height / 2.);
                let sy = top + height / 2.;
                let tick = grid.thickness(3.);
                for (sign, edge) in [(-1., left), (1., left + span)] {
                    let u = edge + weight / 2.;
                    p.rect(Rect::new(edge, top, weight, height), 0., ink);
                    for v in [top, top + height - hair] {
                        p.rect(
                            Rect::new(
                                if sign > 0. {
                                    edge - tick
                                } else {
                                    edge + weight
                                },
                                v,
                                tick,
                                hair,
                            ),
                            0.,
                            ink,
                        );
                    }
                    let mut arrow = PathBuilder::fill();
                    arrow.move_to(pt(u + sign * 6., sy));
                    arrow.line_to(pt(u + sign * 2., sy - 3.));
                    arrow.line_to(pt(u + sign * 2., sy + 3.));
                    arrow.close();
                    if let Ok(path) = arrow.build() {
                        p.window.paint_path(path, rgb(TEXT));
                    }
                    if fine {
                        for n in 1..=3 {
                            p.rect(
                                Rect::new(
                                    x + sign * n as f32 * 2.5,
                                    y + 5.,
                                    hair,
                                    if n == 3 { 4. } else { 2. },
                                ),
                                0.,
                                TEXT,
                            );
                        }
                    }
                }
                p.dot_alpha(x, y, 2.25, BG, 1.);
                p.dot_alpha(x, y, 1.2, TEXT, 1.);
            }
            Zone::Text => {
                let cap = grid.thickness(4. + 8. * a);
                let height = grid.thickness(16.);
                let top = grid.edge(y - height / 2.);
                for (w, color) in [(3., BG), (1.2, TEXT)] {
                    let w = grid.thickness(w);
                    p.rect(Rect::new(x - w / 2., top, w, height), 0., color);
                }
                let h = grid.thickness(1.5);
                let start = grid.edge(y - (height + h) / 2.);
                for v in [start, start + height] {
                    p.rect(Rect::new(x - cap / 2., v, cap, h), 0., TEXT);
                }
            }
        }
    }
}

pub(super) struct CursorFx {
    root: WeakEntity<QuotaGpuiApp>,
    motion: Motion,
    target: Target,
}

impl CursorFx {
    pub(super) fn new(root: WeakEntity<QuotaGpuiApp>) -> Self {
        Self {
            root,
            motion: Motion::default(),
            target: OTHER,
        }
    }

    pub(super) fn uses_fine_scale(&self) -> bool {
        matches!(self.motion.zone, Zone::Fader(..))
    }

    fn paint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.root.upgrade() else {
            return;
        };
        let app = root.read(cx);
        let prefs = &app.prefs.performance;
        let active = enabled(
            app.mode,
            prefs.custom_cursor,
            app.visible,
            app.menu.is_some() || window.has_active_prompt(),
        );
        let pos = window.mouse_position();
        let size = window.viewport_size();
        let (w, h) = (f32::from(size.width), f32::from(size.height));
        let scale = window.scale_factor();
        let valid = valid_point(pos)
            && w.is_finite()
            && h.is_finite()
            && w > 0.
            && h > 0.
            && scale.is_finite()
            && scale > 0.;
        let style = app.client_cursor.prepare(active && valid);
        if style.is_some() && self.motion.zone == Zone::SystemFallback {
            self.motion.pressed = app.client_cursor.left_captured();
        }
        let hit = if style.is_some() && app.page == Page::Quota && !app.onboarding_open {
            app.surface
                .read(cx)
                .cursor_zone(window, pos, self.motion.pressed)
        } else {
            None
        };
        let zone = match resolve(style, hit) {
            Zone::Interactive(OTHER) => Zone::Interactive(self.target),
            zone => zone,
        };
        let animate = self
            .motion
            .update(pos, zone, Instant::now(), prefs.reduce_motion);
        if animate {
            window.request_animation_frame();
        }
        if style.is_some() {
            let entity = cx.entity();
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                if phase.capture() {
                    entity.update(cx, |s, cx| {
                        s.target = OTHER;
                        let pressed = e.pressed_button == Some(MouseButton::Left);
                        if s.motion.core != e.position || s.motion.pressed != pressed {
                            s.motion.pressed = pressed;
                            cx.notify();
                        }
                    });
                }
            });
            let entity = cx.entity();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, _, cx| {
                if phase.capture() && e.button == MouseButton::Left {
                    entity.update(cx, |s, cx| {
                        s.motion.button(true, Instant::now());
                        cx.notify();
                    });
                }
            });
            let entity = cx.entity();
            window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                if phase.capture() && e.button == MouseButton::Left {
                    entity.update(cx, |s, cx| {
                        s.motion.button(false, Instant::now());
                        cx.notify();
                    });
                }
            });
        }
        let fine = window.modifiers().shift;
        self.motion.draw(&mut Painter { window, cx }, fine);
    }
}

impl Render for CursorFx {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        canvas(
            |_, _, _| (),
            move |_, _, window, cx| {
                entity.update(cx, |cursor, cx| cursor.paint(window, cx));
            },
        )
        .absolute()
        .inset_0()
    }
}

#[cfg(test)]
mod tests {
    use super::{Motion, Zone::*, enabled, resolve};
    use crate::{motion::Mode, paint::pt};
    use gpui::CursorStyle::*;
    use std::time::{Duration, Instant};

    #[test]
    fn nonfinite_drag_cancels_motion() {
        let mut m = Motion::default();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for point in [pt(bad, 2.), pt(2., bad)] {
                assert!(!m.update(point, Fader(1, true), Instant::now(), false));
                assert_eq!(m.zone, SystemFallback);
            }
        }
    }

    #[test]
    fn priorities_and_occluding_controls() {
        assert_eq!(resolve(None, Some(Fader(7, true))), SystemFallback);
        assert_eq!(
            resolve(Some(IBeam), Some(RangeSelect(20., 55.))),
            RangeSelect(20., 55.)
        );
        assert_eq!(resolve(Some(IBeam), Some(Fader(7, true))), Fader(7, true));
        assert_eq!(resolve(Some(IBeam), Some(Fader(7, false))), Text);
        assert_eq!(
            resolve(Some(PointingHand), Some(Fader(7, false))),
            Interactive(super::OTHER)
        );
        assert_eq!(resolve(Some(Arrow), Some(Chart)), Chart);
        assert_eq!(
            resolve(Some(PointingHand), Some(Chart)),
            Interactive(super::OTHER)
        );
        assert_eq!(resolve(Some(PointingHand), None), Interactive(super::OTHER));
        assert_eq!(resolve(Some(Arrow), None), Default);
    }

    #[test]
    fn plot_primitives_are_only_pixel_aligned_straight_lines() {
        for i in 0..100 {
            let t = i as f32 / 100.;
            let p = pt(100.375 + t, 70.625 - t);
            for scale in [1., 1.25, 1.5, 2.] {
                for r in super::brackets(p.x.into(), p.y.into(), 18. + 14. * t, scale) {
                    for v in [r.x, r.y, r.w, r.h] {
                        assert!((v * scale - (v * scale).round()).abs() < 1e-4);
                    }
                    assert!((r.w.min(r.h) * scale - (1.75 * scale).round()).abs() < 1e-4);
                }
                for zone in [Chart, RangeSelect(20., 100.), RangeSelect(150., 100.)] {
                    let mut marks = Vec::new();
                    super::plot_lines(zone, p, scale, |rect, _| marks.push(rect));
                    if zone == Chart {
                        assert_eq!(marks.len(), 4);
                    }
                    for r in &marks {
                        assert!(r.w > 0. && r.h > 0.);
                        assert!((r.w.min(r.h) * scale - 1.).abs() < 0.001);
                        for n in [r.x, r.y, r.w, r.h] {
                            assert!((n * scale - (n * scale).round()).abs() < 1e-4);
                        }
                        assert!(!r.contains(p));
                    }
                    for r in &marks[..4] {
                        assert!((r.w.max(r.h) * scale - 8. * scale).abs() < 0.001);
                    }
                    let gap = marks[2].x - (marks[0].x + marks[0].w);
                    assert!((gap * scale - (5. * scale).round()).abs() < 0.001);
                    let mut m = Motion::default();
                    let now = Instant::now();
                    m.update(pt(4., 3.), Interactive(("nav", 1)), now, false);
                    assert!(!m.update(p, zone, now, false));
                    assert_eq!(m.core, p);
                }
            }
        }
    }

    #[test]
    fn both_date_capsules_override_roller_except_during_grab() {
        use crate::{
            chart_canvas::Viewport,
            ipc::History,
            knurled_fader::{Faders, HEIGHT},
            paint::Rect,
        };
        let h = History {
            t: Some(1700000100.),
            ..History::default()
        };
        for i in 0..2 {
            let mut pair = Faders::default();
            pair.layout(Rect::new(336., 672., 904., HEIGHT), Viewport::default(), &h);
            let d = pair.date_bounds(i);
            let date = pt(d.x + d.w * 0.5, d.y + 8.);
            let roller = pt(d.x + d.w * 0.5, d.y + d.h + 1.);
            let date_hit = super::fader_zone(&pair, date, false);
            assert_eq!(resolve(Some(Arrow), date_hit), Interactive(("date", i)));
            assert_eq!(resolve(Some(IBeam), date_hit), Text);
            let body = super::fader_zone(&pair, roller, false);
            assert!(matches!(resolve(Some(Arrow), body), Fader(_, false)));
            assert!(pair.down(roller, false));
            let captured = super::fader_zone(&pair, date, true);
            assert!(matches!(
                resolve(Some(PointingHand), captured),
                Fader(_, true)
            ));
            assert_eq!(resolve(None, captured), SystemFallback);
        }
    }

    #[test]
    fn opening_press_release_retrigger_and_sleep() {
        let mut m = Motion::default();
        let p = pt(100., 75.);
        let mut now = Instant::now();
        let tile = Interactive(("tile", 1));
        let width = |m: &Motion| super::span(m.reveal.value, m.grip.value);
        assert!(m.update(p, tile, now, false));
        assert_eq!(width(&m), 18.);
        let mut prior = width(&m);
        for frame in 1..=60 {
            now += Duration::from_millis(5);
            let moving = m.update(p, tile, now, false);
            assert!(width(&m) >= prior);
            prior = width(&m);
            if frame == 25 {
                assert!((m.reveal.value - 0.95).abs() < 0.01);
            }
            if frame == 60 {
                assert!(!moving);
            }
        }
        assert_eq!(width(&m), 32.);
        m.button(true, now);
        for _ in 0..40 {
            now += Duration::from_millis(5);
            m.update(p, tile, now, false);
        }
        assert_eq!(width(&m), 26.);
        m.button(false, now);
        let mut peak = 0.0_f32;
        for _ in 0..60 {
            now += Duration::from_millis(5);
            m.update(p, tile, now, false);
            peak = peak.max(width(&m));
            assert_eq!(m.core, p);
        }
        assert!((peak - 34.).abs() < 0.1);
        assert_eq!(width(&m), 32.);
        assert!(!m.update(p, tile, now, false));
        assert!(m.update(p, Interactive(("tile", 2)), now, false));
        assert!((25. ..28.).contains(&width(&m)));
        assert!(!m.update(p, Interactive(("nav", 2)), now, true));
        assert_eq!(width(&m), 32.);
    }

    #[test]
    fn corners_always_clear_the_dart_backplate() {
        for scale in [1., 1.25, 1.5, 2.] {
            for width in [18., 22., 26., 32., 34.] {
                let (x, y) = (63.75, 108.25);
                for r in super::brackets(x, y, width, scale) {
                    assert!(r.x + r.w <= x - 6.9 + 0.001 || r.y + r.h <= y - 7.7 + 0.001);
                    assert!((r.w.min(r.h) * scale - (1.75 * scale).round()).abs() < 0.001);
                }
            }
        }
    }

    #[test]
    fn preference_and_native_guards() {
        for mode in [Mode::Fluid, Mode::Balanced, Mode::Eco, Mode::Off] {
            assert_eq!(
                enabled(mode, true, true, false),
                matches!(mode, Mode::Fluid | Mode::Balanced)
            );
            assert!(!enabled(mode, false, true, false));
            assert!(!enabled(mode, true, false, false));
            assert!(!enabled(mode, true, true, true));
        }
    }

    #[test]
    fn precise_even_on_reversal_press_and_skipped_frames() {
        let mut m = Motion::default();
        let mut now = Instant::now();
        for zone in [
            Default,
            Interactive(("tile", 1)),
            Chart,
            Text,
            Fader(1, true),
            RangeSelect(80., 55.),
        ] {
            for i in 0..200 {
                now += Duration::from_micros(if i % 7 == 0 { 36000 } else { 500 });
                let p = pt(if i % 2 == 0 { 0.25 } else { 1750.75 }, i as f32 * 0.8);
                m.button(i % 3 == 0, now);
                m.update(p, zone, now, false);
                assert_eq!(m.core, p);
            }
        }
    }

    #[test]
    fn finite_rest_at_native_and_balanced_cadences() {
        for ms in [4, 5, 17] {
            for zone in [
                Default,
                Interactive(("tile", 1)),
                Chart,
                Fader(7, true),
                Text,
                RangeSelect(5., 50.),
            ] {
                let mut m = Motion::default();
                let mut now = Instant::now();
                let p = pt(88.25, 61.);
                m.update(pt(0., 0.), Chart, now, false);
                m.button(true, now);
                for i in 0..250 {
                    now += Duration::from_millis(ms);
                    if i == 10 {
                        m.button(false, now);
                    }
                    let redraw = m.update(p, zone, now, false);
                    if i > 120 {
                        assert!(!redraw);
                    }
                }
                assert_eq!(
                    (m.grip.value, m.grip.velocity, m.reveal.value, m.pulse),
                    (0., 0., 1., 0.)
                );
                if matches!(zone, Fader(..)) {
                    assert_eq!(
                        (m.x.value, m.y.value, m.x.velocity, m.y.velocity),
                        (88.25, 61., 0., 0.)
                    );
                }
                assert!(!m.update(p, zone, now + Duration::from_secs(600), false));
            }
        }
    }

    #[test]
    fn detent_pulse_and_immediate_cancellation() {
        let mut m = Motion::default();
        let now = Instant::now();
        let p = pt(8., 4.);
        m.button(true, now);
        m.update(p, Fader(1, true), now, false);
        m.update(p, Fader(2, true), now, false);
        assert_eq!(m.pulse, 1.);
        m.update(p, Fader(2, true), now + Duration::from_millis(45), false);
        assert!(m.pulse > 0.);
        m.update(p, Fader(2, true), now + Duration::from_millis(56), false);
        assert_eq!(m.pulse, 0.);
        assert!(!m.update(p, SystemFallback, now, false));
        assert!(!m.pressed && m.last.is_none() && m.impulse.is_none());
        assert!(!m.update(p, Text, now, true));
        assert_eq!(m.core, p);
        assert_eq!(m.reveal.value, 1.);
    }
}
