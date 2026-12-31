use crate::{
    chart_canvas::{AxisMode, Viewport},
    ipc::History,
    paint::*,
};
use chrono::{Datelike, Local, TimeZone, Timelike};
use gpui_kit::*;
use std::{f64::consts::PI, time::Instant};

pub use crate::layout_plan::FADER as HEIGHT;
const MID: f32 = HEIGHT / 2.;
const CAPSULE: f32 = 17.;
const DRUM: f32 = 13.;
const GAP: f32 = 10.;
const DAY: f64 = 86400.;

// Reserve space for the UTC offset and neighboring calendar ticks before
// converting to a local date. Chrono's outermost instants can overflow there.
fn local_time(t: f64) -> Option<chrono::DateTime<Local>> {
    if !t.is_finite() || t.abs() > 253_402_300_799. {
        return None;
    }
    Local.timestamp_opt(t.floor() as i64, 0).single()
}
const RADIUS_R: f64 = 1.;
const CAMERA_DIST_D: f64 = 8.;
const HALF_ANGLE: f64 = 0.46 * PI;
fn project(theta: f64) -> f64 {
    RADIUS_R * theta.sin() / (CAMERA_DIST_D - RADIUS_R * theta.cos())
}
struct Projection(f64);
impl Projection {
    fn new(half: f32) -> Self {
        Self(half as f64 / project(HALF_ANGLE))
    }
    fn center_scale(&self) -> f64 {
        self.0 * HALF_ANGLE * RADIUS_R / (CAMERA_DIST_D - RADIUS_R)
    }
    fn x(&self, f: f64) -> f32 {
        (self.0 * project(HALF_ANGLE * f)) as f32
    }
    fn light(f: f64) -> f32 {
        (HALF_ANGLE * f).cos() as f32
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Track {
    Date,
    Time,
}
impl Track {
    fn span(self) -> f64 {
        match self {
            Self::Date => 15. * DAY,
            Self::Time => DAY / 2.,
        }
    }
    fn step(self) -> f64 {
        match self {
            Self::Date => DAY,
            Self::Time => 1800.,
        }
    }

    fn wheel(self, t: f64, dir: f64, fine: bool) -> f64 {
        let Some(d) = local_time(t) else { return t };
        if self == Self::Date {
            let Some(date) = d
                .naive_local()
                .with_second(0)
                .and_then(|v| v.checked_add_signed(chrono::Duration::days(dir.signum() as i64)))
            else {
                return t;
            };
            return Local
                .from_local_datetime(&date)
                .earliest()
                .map_or(t + dir * DAY, |d| d.timestamp() as f64);
        }
        let step = if fine { 60. } else { 600. };
        let offset = d.offset().local_minus_utc() as f64;
        let grid = (t + offset) / step;
        let k = if dir > 0. {
            grid.floor() + 1.
        } else if dir < 0. {
            grid.ceil() - 1.
        } else {
            grid.round()
        };
        k * step - offset
    }
    fn marks(self, t: f64, half: f32) -> Vec<Mark> {
        let mut marks = Vec::with_capacity(49);
        let proj = Projection::new(half);
        let Some(date) = local_time(t) else {
            return marks;
        };
        let offset = date.offset().local_minus_utc() as f64;
        let first = ((t - self.span() + offset) / self.step()).ceil() as i64;
        for k in first..=first + 48 {
            let unix = k as f64 * self.step() - offset;
            let f = (unix - t) / self.span();
            if f > 1. {
                break;
            }
            let minor = self == Self::Time && k % 2 != 0;
            if minor && f.abs() >= 0.55 {
                continue;
            }
            let light = if minor {
                ((0.55 - f.abs()) * 5.).min(1.) as f32
            } else {
                Projection::light(f)
            };
            let (rank, label) = if self == Self::Date {
                let Some(d) =
                    chrono::DateTime::from_timestamp((unix + offset + DAY / 2.) as i64, 0)
                else {
                    continue;
                };
                match d.day() {
                    1 if d.month() == 1 => (3, format!("{:02}年", d.year() % 100)),
                    1 => (3, format!("{}月", d.month())),
                    n if n <= 25 && n % 5 == 0 => (2, n.to_string()),
                    _ => (0, String::new()),
                }
            } else if !minor {
                match k.rem_euclid(48) / 2 {
                    0 => {
                        let Some(d) = local_time(unix) else { continue };
                        (
                            3,
                            if d.day() == 1 {
                                format!("{}月1日", d.month())
                            } else {
                                format!("{}日", d.day())
                            },
                        )
                    }
                    h if h % 3 == 0 => (if h % 6 == 0 { 2 } else { 1 }, format!("{h}时")),
                    _ => (0, String::new()),
                }
            } else {
                (0, String::new())
            };
            marks.push(Mark {
                x: proj.x(f),
                unix,
                light,
                minor,
                rank,
                label,
            });
        }
        marks
    }
    fn shadow(self, delta: f64, half: f32) -> Option<(f32, f32)> {
        let f = delta / self.span();
        (self == Self::Date || f.abs() <= 1.).then(|| {
            (
                Projection::new(half).x(f.clamp(-1., 1.)),
                if f.abs() > 1. { 0.35 } else { 0.6 },
            )
        })
    }
}
struct Mark {
    x: f32,
    unix: f64,
    light: f32,
    minor: bool,
    rank: u8,
    label: String,
}
fn labels(marks: &[Mark], half: f32, reserve: f32) -> Vec<Label<&Mark>> {
    place(
        marks
            .iter()
            .filter(|m| m.rank > 0)
            .map(|m| Label {
                x: m.x,
                rank: m.rank,
                light: m.light,
                radius: m
                    .label
                    .chars()
                    .map(|c| if c.is_ascii() { 3.2 } else { 5. })
                    .sum::<f32>()
                    + 3.,
                line: m,
            })
            .collect(),
        half + 9.,
        reserve + 4.,
    )
}
fn tick_target(track: Track, t: f64, unix: f64) -> f64 {
    if track == Track::Time {
        return unix;
    }
    let Some(d) = local_time(t) else { return t };
    let Some(target) = local_time(unix + DAY / 2.)
        .and_then(|day| day.date_naive().and_hms_opt(d.hour(), d.minute(), 0))
    else {
        return t;
    };
    Local
        .from_local_datetime(&target)
        .earliest()
        .map_or(t, |v| v.timestamp() as f64)
}
struct Layout {
    mid: f32,
    half: f32,
    time: f32,
}
impl Layout {
    fn new(r: Rect, live: bool) -> Self {
        let w = (r.w - 36.).max(120.);
        Self {
            mid: r.x + 32. + w / 2.,
            half: w / 2. - 12.,
            time: if live { 73. } else { 56. },
        }
    }
    fn reserve(&self, t: Track) -> f32 {
        if t == Track::Date { 72. } else { self.time }
    }
}
// Keep the two month/day keys stable for the cursor. The next two are
// years, then hours, minutes, seconds and the projected labels in date_rects() order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    MonthDay(usize),
    Year(usize),
    Tick(usize),
    Hour(usize),
    Minute(usize),
    Second(usize),
}
impl Button {
    fn date(key: usize) -> Self {
        match key {
            0..=1 => Self::MonthDay(key),
            2..=3 => Self::Year(key - 2),
            4..=5 => Self::Hour(key - 4),
            6..=7 => Self::Minute(key - 6),
            8..=9 => Self::Second(key - 8),
            _ => Self::Tick(key - 10),
        }
    }
}
#[derive(Default)]
struct Drum {
    visual_unix: f64,
    target_unix: f64,
    strain: f64,
    pulse: Option<(Instant, Button)>,
    glide: Option<(Instant, f64, f64)>,
    recoil: Option<(Instant, f64, bool)>,
}
impl Drum {
    fn at(t: f64) -> Self {
        Self {
            visual_unix: t,
            target_unix: t,
            ..Default::default()
        }
    }
    fn is_animating(&self) -> bool {
        self.pulse.is_some() || self.glide.is_some() || self.recoil.is_some()
    }
    fn glide_to(&mut self, raw: f64, (lo, hi): (f64, f64), now: Instant) {
        self.pulse = None;
        self.target_unix = raw.clamp(lo, hi);
        self.recoil = None;
        self.strain = 0.;
        let bump = if raw == self.target_unix {
            0.
        } else {
            3. * (raw - self.target_unix).signum()
        };
        self.glide = Some((now, self.visual_unix, bump));
        self.tick(now);
    }
    fn tick(&mut self, now: Instant) {
        if self
            .pulse
            .is_some_and(|(s, _)| now.duration_since(s).as_secs_f64() >= 0.27)
        {
            self.pulse = None;
        }
        if let Some((start, from, bump)) = self.glide {
            let t = now.duration_since(start).as_secs_f64() / 0.27;
            if t >= 1. || from == self.target_unix {
                self.visual_unix = self.target_unix;
                self.glide = None;
                if bump != 0. {
                    self.recoil = Some((now, bump, true));
                }
            } else {
                self.visual_unix = self.target_unix + (from - self.target_unix) * (1. - t).powi(3);
            }
        }
        if let Some((start, from, bump)) = self.recoil {
            let t = now.duration_since(start).as_secs_f64() / 0.18;
            if t >= 1. {
                self.strain = 0.;
                self.recoil = None;
            } else {
                self.strain = from
                    * if bump {
                        6.75 * t * (1. - t).powi(2)
                    } else {
                        (1. + 6. * t) * (-6. * t).exp() * (1. - t)
                    };
            }
        }
    }
}
#[derive(Clone, Copy)]
pub enum DateAction {
    Click { reverse: bool },
    Wheel(f32),
}

struct Grab {
    index: usize,
    track: Track,
    x: f32,
    overshoot: f64,
    moved: bool,
    tick: Option<f64>,
}
struct TickLabel {
    track: Track,
    index: usize,
    bounds: Rect,
    visual_unix: f64,
    mark_unix: f64,
    text: String,
    light: f32,
    rank: u8,
}
impl TickLabel {
    // Calendar conversion is needed only on activation. Use the painted
    // drum position even if the viewport has advanced before the click.
    fn target(&self) -> f64 {
        tick_target(self.track, self.visual_unix, self.mark_unix)
    }
}

#[derive(Default)]
pub struct Faders {
    // Paint-only state. A hover must never drive apply() or change the viewport.
    hovered: Option<usize>,
    hover_glow: [f32; 4],
    fade: Option<(Instant, [f32; 4])>,
    marks: [[Vec<Mark>; 2]; 2],
    ticks: Vec<TickLabel>,
    grid: PixelGrid,
    axis: AxisMode,
    engraving: [[Option<Engraving>; 2]; 2],
    drums: [Drum; 2],
    grab: Option<Grab>,
    area: Rect,
    end: f64,
    duration: f64,
}
impl Faders {
    pub fn hover(&mut self, pos: Option<Point<Pixels>>, now: Instant) -> bool {
        let target = pos
            .and_then(|p| self.hit(p))
            .map(|(i, track)| 2 * i + track as usize);
        if self.hovered == target {
            return false;
        }
        self.advance_glow(now, true);
        self.hovered = target;
        if let Some(i) = target {
            // Visible on the first paint even if it shares the event timestamp.
            self.hover_glow[i] = self.hover_glow[i].max(0.08);
        }
        self.fade = Some((now, self.hover_glow));
        true
    }

    pub fn advance_glow(&mut self, now: Instant, animated: bool) -> bool {
        let Some((start, from)) = self.fade else {
            return false;
        };
        let elapsed = now.saturating_duration_since(start);
        let mut moving = false;
        for (i, level) in self.hover_glow.iter_mut().enumerate() {
            let lit = self.hovered == Some(i);
            let target = if lit { 0.5 } else { 0. };
            let duration = std::time::Duration::from_millis(if lit { 80 } else { 140 });
            if !animated || elapsed >= duration || from[i] == target {
                *level = target;
            } else {
                let remaining = 1. - elapsed.as_secs_f32() / duration.as_secs_f32();
                *level = target + (from[i] - target) * remaining * remaining;
                moving = true;
            }
        }
        if !moving {
            self.fade = None;
        }
        moving
    }
    fn drum_light(&self, i: usize, track: Track) -> f32 {
        match &self.grab {
            Some(g) if g.index == i && g.track == track => 1.,
            Some(_) => 0.,
            None => self.hover_glow[2 * i + track as usize],
        }
    }
    pub fn clear_glow(&mut self) {
        self.hovered = None;
        self.hover_glow = [0.; 4];
        self.fade = None;
    }
    pub fn active(&self) -> bool {
        self.dragging() || self.animating()
    }
    pub fn animating(&self) -> bool {
        self.drums.iter().any(Drum::is_animating)
    }
    fn year_bounds(&self, i: usize) -> Rect {
        let l = self.geometry(i);
        Rect::new(l.mid - l.reserve(Track::Date), self.area.y, 50., CAPSULE)
    }
    pub fn date_bounds(&self, i: usize) -> Rect {
        let year = self.year_bounds(i);
        let x = year.x + year.w + 2.;
        Rect::new(
            x,
            year.y,
            2. * self.geometry(i).reserve(Track::Date) - year.w - 2.,
            year.h,
        )
    }
    // Keep the readout stationary as the reset/now annotation appears or disappears.
    fn time_bounds(&self, i: usize, part: usize) -> Rect {
        Rect::new(
            self.geometry(i).mid - 56. + part as f32 * 30.,
            self.area.y + HEIGHT - CAPSULE,
            28.,
            CAPSULE,
        )
    }
    // Window-space logical pixels, shared by GPUI, the painter and all input paths.
    pub fn dates_visible(&self) -> bool {
        self.end != 0.
            && self.area.w >= 300.
            && self
                .drums
                .iter()
                .all(|drum| local_time(drum.visual_unix).is_some())
    }
    // Compute projected labels after animation, before registering GPUI hitboxes.
    pub fn prepare_ticks(&mut self, grid: PixelGrid) {
        self.grid = grid;
        self.ticks.clear();
        if !self.dates_visible() {
            return;
        }
        for i in 0..2 {
            let l = self.geometry(i);
            let d = &self.drums[i];
            for track in [Track::Date, Track::Time] {
                let marks = track.marks(d.visual_unix, l.half);
                for label in labels(&marks, l.half, l.reserve(track)) {
                    let x = l.mid - d.strain as f32 + label.x;
                    let y = self.area.y
                        + if track == Track::Date {
                            0.
                        } else {
                            HEIGHT - CAPSULE
                        };
                    self.ticks.push(TickLabel {
                        track,
                        index: i,
                        bounds: Rect::new(x - label.radius, y, 2. * label.radius, CAPSULE),
                        visual_unix: d.visual_unix,
                        mark_unix: label.line.unix,
                        text: label.line.label.clone(),
                        light: label.light,
                        rank: label.rank,
                    });
                }
                self.marks[i][track as usize] = marks;
            }
        }
    }
    pub fn date_rects(&self) -> impl Iterator<Item = Rect> + '_ {
        (0..2)
            .map(|i| self.date_bounds(i))
            .chain((0..2).map(|i| self.year_bounds(i)))
            .chain((0..2).map(|i| self.time_bounds(i, 0)))
            .chain((0..2).map(|i| self.time_bounds(i, 1)))
            .chain((0..2).map(|i| self.time_bounds(i, 2)))
            .chain(self.ticks.iter().map(|label| label.bounds))
    }
    pub fn date_at(&self, p: Point<Pixels>) -> Option<usize> {
        if !self.dates_visible() || self.dragging() || !self.area.contains(p) {
            return None;
        }
        self.date_rects().position(|r| r.contains(p))
    }
    pub fn is_hovering_date(&self, p: Point<Pixels>) -> bool {
        self.date_at(p).is_some()
    }
    pub fn button_hint(&self, key: usize) -> SharedString {
        match Button::date(key) {
            Button::Year(0) => "起始年份 · 左键 −1 年 · 右键或 Shift+左键 +1 年 · 滚轮上增下减",
            Button::Year(_) => "结束年份 · 左键 +1 年 · 右键或 Shift+左键 −1 年 · 滚轮上增下减",
            Button::MonthDay(0) => "起始日期 · 左键 −1 天 · 右键或 Shift+左键 +1 天 · 滚轮上增下减",
            Button::MonthDay(_) => "结束日期 · 左键 +1 天 · 右键或 Shift+左键 −1 天 · 滚轮上增下减",
            Button::Hour(_) => "小时 · 左键 +1 小时 · 右键或 Shift+左键 −1 小时 · 滚轮上增下减",
            Button::Minute(_) => "分钟 · 左键 +1 分钟 · 右键或 Shift+左键 −1 分钟 · 滚轮上增下减",
            Button::Second(_) => "秒数 · 左键 +1 秒 · 右键或 Shift+左键 −1 秒 · 滚轮上增下减",
            Button::Tick(n) => {
                let tick = &self.ticks[n];
                if tick.track == Track::Time
                    && let Some(t) = local_time(tick.target())
                {
                    return format!(
                        "点击跳转到 {:02}:{:02} · 右键或 Shift+左键 −1 分钟 · 滚轮调分钟",
                        t.hour(),
                        t.minute()
                    )
                    .into();
                }
                "左键跳转到该日期 · 右键或 Shift+左键 −1 天 · 滚轮调天"
            }
        }
        .into()
    }

    // Date buttons are discrete controls. Commit once, without a roller capture
    // or a frame-dependent glide that can be interrupted by a second click.
    pub fn adjust_date(
        &mut self,
        p: Point<Pixels>,
        action: DateAction,
        v: &mut Viewport,
        h: &History,
    ) -> bool {
        let Some(key) = self.date_at(p) else {
            return false;
        };
        let button = Button::date(key);
        let (i, tick) = match button {
            Button::MonthDay(i)
            | Button::Year(i)
            | Button::Hour(i)
            | Button::Minute(i)
            | Button::Second(i) => (i, None),
            Button::Tick(n) => (self.ticks[n].index, Some(&self.ticks[n])),
        };
        let direction = match action {
            DateAction::Click { reverse } => {
                let outward = matches!(button, Button::MonthDay(0) | Button::Year(0));
                if outward != reverse { -1 } else { 1 }
            }
            DateAction::Wheel(delta) if delta != 0. => delta.signum() as i32,
            DateAction::Wheel(_) => return false,
        };
        let t = self.drums[i].visual_unix;
        let Some(d) = local_time(t) else {
            return false;
        };
        let seconds = |step: f64| t + direction as f64 * step;
        let timestamp = |date: chrono::DateTime<Local>| date.timestamp() as f64 + (t - t.floor());
        let raw = match button {
            Button::Tick(n) if matches!(action, DateAction::Click { reverse: false }) => {
                self.ticks[n].target()
            }
            Button::Hour(_) => seconds(3600.),
            Button::Minute(_) => seconds(60.),
            Button::Second(_) => seconds(1.),
            Button::Tick(n) if self.ticks[n].track == Track::Time => seconds(60.),
            Button::Year(_) => {
                let year = (d.year() + direction).clamp(2020, 2035);
                d.with_year(year)
                    .or_else(|| d.with_day(28)?.with_year(year))
                    .map_or(t, timestamp)
            }
            Button::MonthDay(_) | Button::Tick(_) => Local
                .from_local_datetime(&(d.naive_local() + chrono::Duration::days(direction.into())))
                .earliest()
                .map_or(seconds(DAY), timestamp),
        };
        let (lo, hi) = self.limits(i);
        let at = raw.clamp(lo, hi);
        self.drums[i] = Drum::at(at);
        let now = Instant::now();
        if tick.is_none() {
            self.drums[i].pulse = Some((now, button));
        }
        self.apply(v, h, now, true);
        v.fixed_dates = true;
        true
    }
    pub fn cursor_detent(&self, p: Point<Pixels>) -> Option<i64> {
        let (index, track) = self
            .grab
            .as_ref()
            .map(|g| (g.index, g.track))
            .or_else(|| self.hit(p))?;
        let t = self.drums[index].visual_unix;
        // Match the local calendar/time marks drawn by Track::marks.
        let offset = Local
            .timestamp_opt(t as i64, 0)
            .single()?
            .offset()
            .local_minus_utc();
        Some(((t + offset as f64) / track.step()).floor() as i64)
    }
    pub fn dragging(&self) -> bool {
        self.grab.is_some()
    }
    pub fn cancel(&mut self) {
        self.clear_glow();
        self.grab = None;
        self.drums = Default::default();
        self.ticks.clear();
        self.area = Rect::default();
    }
    pub fn layout(&mut self, area: Rect, v: Viewport, h: &History) {
        self.axis = v.axis;
        self.area = area;
        if !self.active() {
            self.end = v.now(h);
            self.duration = v.duration();
            let (a, b) = v.range(h);

            self.drums = [Drum::at(a), Drum::at(b)];
        } else if self.end != v.now(h) {
            // A fixed interval keeps its timestamps across a refresh. A live interval follows now.
            if !self.dragging() && !v.fixed_dates && self.drums[1].target_unix == self.end {
                let delta = v.now(h) - self.end;
                for drum in &mut self.drums {
                    drum.visual_unix += delta;
                    drum.target_unix += delta;
                    if let Some((_, from, _)) = &mut drum.glide {
                        *from += delta
                    }
                }
            }
            self.end = v.now(h);
        }
    }
    fn rect(&self, i: usize) -> Rect {
        let w = (self.area.w - GAP) / 2.;
        Rect::new(self.area.x + i as f32 * (w + GAP), self.area.y, w, HEIGHT)
    }
    fn drum_rect(&self, i: usize, track: Track) -> Rect {
        let l = self.geometry(i);
        let y = self.area.y
            + MID
            + if track == Track::Date {
                -DRUM - 1.
            } else {
                0.5
            };
        self.grid.snap_rect_px(Rect::new(
            l.mid - self.drums[i].strain as f32 - l.half,
            y,
            2. * l.half,
            DRUM,
        ))
    }
    fn hit(&self, p: Point<Pixels>) -> Option<(usize, Track)> {
        if !self.area.contains(p) || !self.dates_visible() || self.is_hovering_date(p) {
            return None;
        }
        let i = (0..2).find(|&i| self.rect(i).contains(p))?;
        [Track::Date, Track::Time]
            .into_iter()
            .find(|&track| {
                let r = self.drum_rect(i, track);
                p.x >= px(r.x) && p.x < px(r.x + r.w) && p.y >= px(r.y) && p.y < px(r.y + r.h)
            })
            .map(|track| (i, track))
    }
    fn limits(&self, i: usize) -> (f64, f64) {
        // Match the calendar adjuster's years while retaining the chart's minimum zoom span.
        let gap = 300.;
        let other = &self.drums[1 - i];
        let boundary = |year, utc| {
            Local
                .with_ymd_and_hms(year, 1, 1, 0, 0, 0)
                .earliest()
                .map_or(utc, |v| v.timestamp() as f64)
        };
        let start = boundary(2020, 1_577_836_800.).min(self.end - self.duration);
        let end = (boundary(2036, 2_082_758_400.) - 1.).max(self.end);
        if i == 0 {
            (
                start,
                (other.target_unix.min(other.visual_unix) - gap).max(start),
            )
        } else {
            (
                (other.target_unix.max(other.visual_unix) + gap).min(end),
                end,
            )
        }
    }
    fn anchor(&self, i: usize) -> Option<&'static str> {
        if self.axis.is_reset() {
            return Some(["· 周期起", "· 重置止"][i]);
        }
        (i == 1 && self.drums[i].visual_unix == self.end && self.end > 0.).then_some("· 现在")
    }
    fn geometry(&self, i: usize) -> Layout {
        Layout::new(self.rect(i), self.anchor(i).is_some())
    }
    pub fn down(&mut self, p: Point<Pixels>, _fine: bool) -> bool {
        let Some((i, track)) = self.hit(p) else {
            return false;
        };
        let l = self.geometry(i);
        let d = &self.drums[i];
        let start = d.visual_unix;
        let x = f32::from(p.x) - l.mid;
        let dx = x + d.strain as f32;
        let tick = track
            .marks(start, l.half)
            .iter()
            .min_by(|a, b| (a.x - dx).abs().total_cmp(&(b.x - dx).abs()))
            .filter(|m| (m.x - dx).abs() <= 6.)
            .map(|m| tick_target(track, start, m.unix));
        self.drums[i] = Drum::at(start);
        self.grab = Some(Grab {
            index: i,
            track,
            x: p.x.into(),
            overshoot: 0.,
            moved: false,
            tick,
        });
        true
    }
    pub fn drag(&mut self, x: f32, fine: bool) {
        let Some(mut g) = self.grab.take() else {
            return;
        };
        if x != g.x && (g.moved || (x - g.x).abs() >= 2.) {
            g.moved = true;
            let i = g.index;
            let scale = g.track.span()
                / Projection::new(self.geometry(i).half).center_scale()
                / if g.track == Track::Time && fine {
                    10.
                } else {
                    1.
                };
            let (lo, hi) = self.limits(i);
            let d = &mut self.drums[i];
            let raw = d.visual_unix - (x - g.x) as f64 * scale;
            g.x = x;
            d.visual_unix = raw.clamp(lo, hi);
            d.target_unix = d.visual_unix;
            if raw != d.visual_unix {
                g.overshoot += (raw - d.visual_unix) / scale;
                d.strain = 3. * (g.overshoot / 28.).tanh();
                d.recoil = None;
            } else if g.overshoot != 0. {
                g.overshoot = 0.;
                d.recoil = Some((Instant::now(), d.strain, false));
            }
        }
        self.grab = Some(g);
    }
    pub fn up(&mut self) {
        let Some(g) = self.grab.take() else { return };
        let now = Instant::now();
        // Drag already set both the visible and target timestamps. Only the
        // bezel recoils at a wall. Detents belong to clicks and wheel steps.
        if g.moved {
            if g.overshoot != 0. {
                let d = &mut self.drums[g.index];
                d.recoil = Some((now, d.strain, false));
            }
            return;
        }
        let Some(tick) = g.tick else {
            return;
        };
        let bounds = self.limits(g.index);
        let d = &mut self.drums[g.index];
        d.glide_to(tick, bounds, now);
    }
    pub fn begin_adjustment(&self, v: &mut Viewport, h: &History) {
        v.unify(h, None);
        // Freeze both endpoints before a live poll can advance a captured roller.
        if self.dragging() {
            v.fixed_dates = true;
        }
    }
    pub fn scroll(&mut self, p: Point<Pixels>, delta: f32, fine: bool) -> bool {
        let Some((i, track)) = self.hit(p) else {
            return false;
        };
        if self.dragging() || delta == 0. {
            return false;
        }
        let raw = track.wheel(self.drums[i].target_unix, delta.signum() as f64, fine);
        let limits = self.limits(i);
        self.drums[i].glide_to(raw, limits, Instant::now());
        true
    }
    pub fn apply(&mut self, v: &mut Viewport, h: &History, now: Instant, animate: bool) {
        for d in &mut self.drums {
            if animate {
                d.tick(now);
            } else {
                *d = Drum::at(d.target_unix);
            }
        }

        let [a, b] = self
            .drums
            .each_ref()
            .map(|d| 1. + (d.visual_unix - v.now(h)) / self.duration);
        self.begin_adjustment(v, h);
        v.selection = None;
        v.exact_selection = None;
        v.pinned_frac = None;
        self.axis = v.axis;
        v.view_start = a;
        v.view_end = b;
    }
    pub fn paint(&mut self, p: &mut Painter, date_hover: Option<usize>) {
        let date_hover = date_hover.map(Button::date);
        if !self.dates_visible() {
            return;
        }
        for i in 0..2 {
            let r = self.rect(i);
            let y = r.y;
            let l = self.geometry(i);
            let grid = p.grid();
            let mid = grid.center(l.mid, 1.5);
            let half = l.half;
            let d = &self.drums[i];
            let center = l.mid - d.strain as f32;
            let Some(local) = local_time(d.visual_unix) else {
                continue;
            };
            let badge = Rect::new(r.x + 1., y + MID - 13., 26., 26.);
            if i == 0 {
                p.rect(badge, 4., 0x12151b)
            } else {
                p.rect_alpha(badge, 4., ACCENT, 0.14)
            }
            p.frame(badge, 4., if i == 0 { AXIS } else { ACCENT });
            let role = p.styled(
                if i == 0 { "起" } else { "止" },
                if i == 0 { TEXT } else { ACCENT },
                10.5,
                800.,
                1.,
            );
            centered(p, r.x + 14., y + MID, &role);
            let bezel = Rect::new(
                center - half - 12.,
                y + MID - DRUM - 1.5,
                half * 2. + 24.,
                DRUM * 2. + 3.,
            );
            p.rect(bezel, 5., 0x12151b);
            p.frame(bezel, 5., AXIS);
            for track in [Track::Date, Track::Time] {
                let upper = track == Track::Date;
                let surface = self.drum_rect(i, track);
                let top = surface.y;
                let glow = self.drum_light(i, track);
                drum(
                    p,
                    center,
                    surface,
                    half,
                    d.visual_unix / track.span(),
                    glow,
                    &mut self.engraving[i][track as usize],
                );
                let marks = &self.marks[i][track as usize];
                for m in marks {
                    let prominent = m.rank >= 2;
                    let len = if m.minor {
                        3.
                    } else if m.rank == 3 {
                        12.
                    } else if prominent {
                        9.
                    } else {
                        6.
                    };
                    let protrude = if prominent { 2. } else { 0. };
                    let w = grid.thickness(if prominent { 1.25 } else { 0.9 });
                    let alpha = if m.minor {
                        0.45 * m.light
                    } else {
                        (0.23 + 0.77 * m.light) * if prominent { 1. } else { 0.75 }
                    };
                    p.rect_alpha(
                        Rect::new(
                            grid.center(center + m.x, w) - w / 2.,
                            if upper {
                                top - protrude
                            } else {
                                top + DRUM - len
                            },
                            w,
                            len + protrude,
                        ),
                        0.,
                        if prominent { TEXT } else { 0xb6c0d0 },
                        alpha,
                    );
                }
                if let Some((x, a)) =
                    track.shadow(self.drums[1 - i].visual_unix - d.visual_unix, half)
                {
                    let w = grid.thickness(1.25);
                    let left = grid.center(center + x, w) - w / 2.;
                    for dy in [0., 5., 10.] {
                        p.rect_alpha(Rect::new(left, top + dy, w, 2.), 0., TEXT, a)
                    }
                }
            }
            let year = self.year_bounds(i);
            let day = self.date_bounds(i);
            for (button, capsule) in [
                (Button::Year(i), year),
                (Button::MonthDay(i), day),
                (Button::Hour(i), self.time_bounds(i, 0)),
                (Button::Minute(i), self.time_bounds(i, 1)),
                (Button::Second(i), self.time_bounds(i, 2)),
            ] {
                let hover = date_hover == Some(button);
                let pulse = d
                    .pulse
                    .filter(|(_, target)| *target == button && (date_hover.is_none() || hover))
                    .map_or(0., |(s, _)| {
                        let t = (s.elapsed().as_secs_f32() / 0.27).min(1.);
                        4. * t * (1. - t)
                    });
                p.rect(capsule, 3., if hover { 0x594528 } else { CALLOUT });
                p.rect_alpha(capsule, 3., ACCENT, 0.25 * pulse);
                p.frame(
                    capsule,
                    3.,
                    if hover {
                        0xffda81
                    } else if pulse > 0. {
                        ACCENT
                    } else {
                        AXIS
                    },
                );
            }
            p.rect(
                Rect::new(bezel.x + 1., y + MID - 0.5, bezel.w - 2., 1.),
                0.,
                CANVAS,
            );
            for side in [-1., 1.] {
                let blocked = d.strain * side as f64 > 0.;
                let x = center + side * (half + 6.);
                let cap = Rect::new(x - 3.5, y + MID - DRUM, 7., DRUM * 2.);
                p.rect(cap, 2., CALLOUT);
                p.frame(cap, 2., if blocked { BLOCK } else { 0x252b37 });
                for dy in [21., 25., 29., 35., 39., 43.] {
                    p.rect(
                        Rect::new(x - 2., y + dy - 0.5, 4., 1.),
                        0.,
                        if blocked { BLOCK } else { AXIS },
                    )
                }
            }
            let hair = if d.strain == 0. { ACCENT } else { BLOCK };
            p.rect(
                Rect::new(
                    mid - grid.thickness(1.5) / 2.,
                    y + CAPSULE,
                    1.5,
                    HEIGHT - 2. * CAPSULE,
                ),
                0.,
                hair,
            );
            let mut tri = PathBuilder::fill();
            for (base, tip) in [(17., 21.), (47., 43.)] {
                tri.move_to(pt(mid - 3., grid.edge(y + base)));
                tri.line_to(pt(mid + 3., grid.edge(y + base)));
                tri.line_to(pt(mid, grid.edge(y + tip)));
                tri.close();
            }
            if let Ok(path) = tri.build() {
                p.window.paint_path(path, rgb(hair))
            }
            for (n, label) in self.ticks.iter().enumerate().filter(|(_, l)| l.index == i) {
                let r = label.bounds;
                let hover = date_hover == Some(Button::Tick(n));
                if hover {
                    p.rect(r, 3., 0x594528);
                    p.frame(r, 3., 0xffda81);
                }
                let line = p.styled(
                    label.text.clone(),
                    if hover {
                        0xffffff
                    } else if label.track == Track::Time {
                        0xd0d9e6
                    } else if label.rank == 3 {
                        TEXT
                    } else {
                        0xb6c0d0
                    },
                    9.5,
                    if label.rank >= 2 { 700. } else { 500. },
                    if hover {
                        1.
                    } else if label.track == Track::Time {
                        0.84 + 0.16 * label.light
                    } else {
                        0.6 + 0.4 * label.light
                    },
                );
                centered(p, r.x + r.w / 2., r.y + r.h / 2., &line);
            }
            let weekday = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"]
                [local.weekday().num_days_from_monday() as usize];
            let date = p.styled(
                format!("{}月{}日 {weekday}", local.month(), local.day()),
                if date_hover == Some(Button::MonthDay(i)) {
                    0xffffff
                } else {
                    TEXT
                },
                10.,
                700.,
                1.,
            );
            centered(p, day.x + day.w / 2. - 6., day.y + day.h / 2., &date);
            let arrow = p.styled(if i == 0 { "‹" } else { "›" }, ACCENT, 13., 700., 1.);
            centered(p, day.x + day.w - 7., day.y + day.h / 2., &arrow);
            for (button, r, text) in [
                (Button::Year(i), year, year_label(local.year())),
                (
                    Button::Hour(i),
                    self.time_bounds(i, 0),
                    format!("{:02}时", local.hour()),
                ),
                (
                    Button::Minute(i),
                    self.time_bounds(i, 1),
                    format!("{:02}分", local.minute()),
                ),
                (
                    Button::Second(i),
                    self.time_bounds(i, 2),
                    format!("{:02}秒", local.second()),
                ),
            ] {
                let line = p.styled(
                    text,
                    if date_hover == Some(button) {
                        0xffffff
                    } else {
                        ACCENT
                    },
                    10.,
                    700.,
                    1.,
                );
                centered(p, r.x + r.w / 2., r.y + r.h / 2., &line);
            }
            if let Some(anchor) = self.anchor(i) {
                let line = p.styled(anchor, ACCENT, 9., 700., 1.);
                centered(p, mid + l.time - 19., y + HEIGHT - CAPSULE / 2., &line)
            }
        }
    }
}
fn year_label(year: i32) -> String {
    format!("{year:04}")
}
const AXIS: u32 = 0x384152;
const BLOCK: u32 = 0xe58e52;
const CALLOUT: u32 = 0x171b23;
fn centered(p: &mut Painter, x: f32, y: f32, line: &ShapedLine) {
    p.paint_line(x - f32::from(line.width) / 2., y - 8.5, line)
}
struct Engraving {
    geometry: (f32, f32, f32, f64, PixelGrid),
    path: gpui::Path,
}
fn mix(a: u32, b: u32, t: f32) -> u32 {
    [0, 8, 16].into_iter().fold(0, |v, shift| {
        let x = ((a >> shift) & 255u32) as f32;
        let y = ((b >> shift) & 255u32) as f32;
        v | (((x + (y - x) * t).round() as u32) << shift)
    })
}
fn drum(
    p: &mut Painter,
    center: f32,
    surface: Rect,
    half: f32,
    turns: f64,
    glow: f32,
    cache: &mut Option<Engraving>,
) {
    let stops = [
        (0., mix(0x252d3b, 0x394354, glow)),
        (0.18, mix(0x394354, 0x897453, glow)),
        (0.55, mix(0x222a36, 0x343f50, glow)),
        (1., CANVAS),
    ];
    let grid = p.grid();
    let Rect {
        x: left,
        y,
        w: width,
        h: height,
    } = surface;
    let rows = (height * grid.0).round();
    for n in 0..rows as usize {
        let f = (n as f32 + 0.5) / rows;
        let j = stops.partition_point(|s| s.0 < f);
        let (a, c) = stops[j - 1];
        let (b, d) = stops[j];
        let color = mix(c, d, (f - a) / (b - a));
        p.rect(
            Rect::new(left, y + n as f32 / grid.0, width, 1. / grid.0),
            0.,
            color,
        );
    }
    // Hover-only frames and the opposite handle reuse the tessellated diamonds.
    let geometry = (center, y, half, turns, grid);
    if cache.as_ref().is_none_or(|g| g.geometry != geometry) {
        let proj = Projection::new(half);
        let pitch = 6. / proj.center_scale();
        let mut u = -(1. / pitch).ceil() * pitch - turns.rem_euclid(pitch);
        let mut pen = PathBuilder::stroke(px(grid.thickness(0.75)));
        while u < 1. {
            let a = center + proj.x(u.max(-1.));
            let b = center + proj.x((u + pitch).clamp(-1., 1.));
            if b > a {
                pen.move_to(pt(a, y));
                pen.line_to(pt(b, y + height));
                pen.move_to(pt(b, y));
                pen.line_to(pt(a, y + height));
            }
            u += pitch;
        }
        *cache = pen.build().ok().map(|path| Engraving { geometry, path });
    }
    if let Some(g) = cache {
        p.window.paint_path(
            g.path.clone(),
            rgba((mix(0x7d8799, 0xffcf73, glow) << 8) | (97. + 75. * glow).round() as u32),
        )
    }
    p.area_alpha(
        Rect::new(left + width * 0.3, y, width * 0.4, height),
        0.,
        CANVAS,
        0.08,
    );
    let w = width * 0.3 / 32.;
    for i in 0..32 {
        let dx = i as f32 * w;
        for x in [left + dx, left + width - dx - w] {
            p.area_alpha(
                Rect::new(x, y, w, height),
                0.,
                CANVAS,
                0.92 - 0.84 * (i as f32 + 0.5) / 32.,
            );
        }
    }
}
struct Label<T> {
    x: f32,
    radius: f32,
    rank: u8,
    light: f32,
    line: T,
}
fn place<T>(mut labels: Vec<Label<T>>, half: f32, reserve: f32) -> Vec<Label<T>> {
    labels.sort_unstable_by(|a, b| b.rank.cmp(&a.rank).then(b.light.total_cmp(&a.light)));
    let mut placed: Vec<Label<T>> = Vec::with_capacity(labels.len());
    for mut l in labels {
        let limit = (half - l.radius).max(0.);
        l.x = l.x.clamp(-limit, limit);
        if l.x.abs() >= reserve + l.radius
            && placed
                .iter()
                .all(|p| (p.x - l.x).abs() >= p.radius + l.radius)
        {
            placed.push(l);
        }
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::{
        Drum, Faders, HEIGHT, History, Instant, Label, Projection, Rect, Viewport, place, pt,
    };
    use std::time::Duration;
    #[test]
    fn invalid_clock_skips_calendar() {
        use super::{Track, local_time, tick_target};
        for t in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30] {
            assert!(local_time(t).is_none());
            assert!(Track::Date.marks(t, 120.).is_empty());
            assert_eq!(tick_target(Track::Date, 123., t), 123.);
        }
    }
    fn hover_pair() -> Faders {
        let mut f = Faders::default();
        f.layout(
            Rect::new(336., 672., 904., HEIGHT),
            Viewport::default(),
            &History {
                t: Some(1800000037.),
                ..Default::default()
            },
        );
        f.prepare_ticks(Default::default());
        f
    }

    #[test]
    fn roller_hover_switches_and_sleeps_at_200_hz() {
        let mut f = hover_pair();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!f.hover(None, start));
        assert!(f.hover(Some(pt(574., 696.)), start));
        assert!(f.hover_glow[0] > 0.);
        assert!(!f.hover(Some(pt(590., 696.)), at(2)));
        for frame in 1..=16 {
            let before = f.hover_glow;
            assert_eq!(f.advance_glow(at(frame * 5), true), frame < 16);
            assert!(f.hover_glow[0] > before[0]);
            assert_eq!(f.hover_glow[1], 0.);
            assert!(!f.active());
        }
        assert_eq!(f.hover_glow, [0.5, 0., 0., 0.]);
        assert!(f.fade.is_none());
        assert!(!f.advance_glow(at(500), true));
        assert!(f.hover(Some(pt(1030., 712.)), at(500)));
        for frame in 1..=28 {
            let before = f.hover_glow;
            assert_eq!(f.advance_glow(at(500 + frame * 5), true), frame < 28);
            assert!(f.hover_glow[0] < before[0] && f.hover_glow[3] >= before[3]);
        }
        assert_eq!(f.hover_glow, [0., 0., 0., 0.5]);
        assert!(f.hover(Some(pt(788., 704.)), at(650))); // gap
        assert!(!f.hover(None, at(655)));
        assert!(!f.advance_glow(at(790), true));
        assert_eq!(f.hover_glow, [0.; 4]);
        assert!(f.fade.is_none());
        assert!(!f.advance_glow(at(60000), true));
    }

    #[test]
    fn drum_light_preserves_date_priority_and_reduced_motion() {
        let mut f = hover_pair();
        let now = Instant::now();
        let mut v = Viewport::default();
        let h = History {
            t: Some(1800000037.),
            ..Default::default()
        };
        for i in 0..2 {
            let r = f.date_bounds(i);
            let p = pt(r.x + r.w / 2., r.y + r.h / 2.);
            assert!(!f.hover(Some(p), now));
            assert!(!f.advance_glow(now, false));
            assert_eq!(f.hover_glow, [0.; 4]);
            assert_eq!(f.date_at(p), Some(i));
            assert!(f.hit(p).is_none() && f.cursor_detent(p).is_none());
            let before = v.range(&h);
            assert!(f.adjust_date(p, super::DateAction::Click { reverse: false }, &mut v, &h));
            assert_ne!(v.range(&h), before);
            assert!(!f.dragging());
            let roller = pt(r.x + r.w / 2., r.y + 24.);
            assert!(f.hover(Some(roller), now));
            assert!(!f.advance_glow(now, false));
            assert_eq!(f.drum_light(i, super::Track::Date), 0.5);
            assert_eq!(f.drum_light(i, super::Track::Time), 0.);
            assert!(f.down(roller, false));
            assert_eq!(f.drum_light(i, super::Track::Date), 1.);
            assert_eq!(f.drum_light(i, super::Track::Time), 0.);
            f.up();
            f.clear_glow();
            assert_eq!(f.hover_glow, [0.; 4]);
            assert!(!f.advance_glow(now, true));
        }
    }

    #[test]
    fn cylindrical_projection() {
        let p = Projection::new(298.);
        assert_eq!(p.x(0.), 0.);
        assert_eq!(Projection::light(0.), 1.);
        assert!(Projection::light(1.) > 0.);
        for i in 1..=1000 {
            let f = i as f64 / 1000.;
            assert_eq!(p.x(-f), -p.x(f));
            assert!(p.x(f) > p.x(f - 0.001));
        }
        assert!((p.x(0.0001) as f64 * 10000. - p.center_scale()).abs() < 0.001);
    }
    #[test]
    fn reserve_center_then_rank() {
        let make = |x, rank| Label {
            x,
            rank,
            radius: 12.,
            light: 1.,
            line: (),
        };
        let result = place(
            vec![
                make(0., 3),
                make(59., 3),
                make(80., 1),
                make(81., 2),
                make(82., 3),
                make(-90., 1),
                make(149., 2),
            ],
            150.,
            50.,
        );
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].rank, 3);
        for (i, a) in result.iter().enumerate() {
            assert!(a.x.abs() >= 50. + a.radius && a.x.abs() + a.radius <= 150.);
            assert!(
                result[..i]
                    .iter()
                    .all(|b| (b.x - a.x).abs() >= a.radius + b.radius)
            );
        }
    }
    #[test]
    fn glide_and_stop_at_200_hz() {
        let start = Instant::now();
        let mut d = Drum::at(100.);
        d.glide_to(1300., (100., 1000.), start);
        for n in 1..=90 {
            let prev = d.visual_unix;
            d.tick(start + Duration::from_millis(n * 5));
            assert!((prev..=1000.).contains(&d.visual_unix));
            if n == 27 {
                assert_eq!(d.visual_unix, 887.5);
            }
            if n >= 54 {
                assert_eq!(d.visual_unix, 1000.);
            }
            if n == 66 {
                assert!((d.strain - 3.).abs() < 1e-8);
            }
            assert_eq!(d.is_animating(), n < 90);
        }
        assert_eq!(d.strain, 0.);
        assert_eq!(d.visual_unix, d.target_unix);
    }
    #[test]
    fn strict_gap_and_reverse_at_wall() {
        let h = History {
            t: Some(1700000000.),
            ..Default::default()
        };
        let mut v = Viewport::default();
        let mut pair = Faders::default();
        for i in 0..2 {
            pair.layout(Rect::new(0., 0., 1200., HEIGHT), v, &h);
            let x = 300. + 600. * i as f32;
            assert!(pair.down(pt(x, super::MID - 3.), false));
            pair.drag(x + if i == 0 { -1000. } else { 1000. }, false);
            pair.apply(&mut v, &h, Instant::now(), true);
            let (a, b) = v.range(&h);
            assert!(b - a >= 299.999);
            assert!(a >= h.end() - v.duration() && b <= h.end());
            pair.drag(x + if i == 0 { -999. } else { 999. }, false);
            assert!(pair.drums[i].recoil.is_some());
            pair.up();
            pair.apply(
                &mut v,
                &h,
                Instant::now() + Duration::from_millis(300),
                true,
            );
            assert!(!pair.active());
            v = Viewport::default();
        }
    }
    #[test]
    fn bottom_strip_hit_geometry() {
        use super::Track;
        let mut pair = Faders::default();
        let h = History {
            t: Some(1700000100.),
            ..Default::default()
        };
        assert_eq!(HEIGHT, 64.);
        pair.layout(Rect::new(100., 500., 810., HEIGHT), Viewport::default(), &h);
        assert!(pair.hit(pt(300., 499.9)).is_none());
        assert!(pair.hit(pt(505., 520.)).is_none());
        assert!(matches!(pair.hit(pt(300., 530.9)), Some((0, Track::Date))));
        assert!(matches!(pair.hit(pt(710., 533.)), Some((1, Track::Time))));
        assert!(pair.hit(pt(700., 564.1)).is_none());
        assert!(pair.hit(pt(710., 532.)).is_none());
        assert!(!pair.down(pt(pair.geometry(1).mid - 16., 555.), true));
    }

    #[test]
    fn year_is_plain_and_drum_input_matches_painted_pixels() {
        use super::{PixelGrid, Track};
        assert_eq!(super::year_label(2026), "2026");
        for scale in [1., 1.25, 1.5, 2.] {
            let mut f = hover_pair();
            f.prepare_ticks(PixelGrid(scale));
            for i in 0..2 {
                let area = f.rect(i);
                for p in [
                    pt(area.x + 14., area.y + 24.),
                    pt(area.x + area.w - 1., area.y + 40.),
                    pt(area.x + 1., area.y + 1.),
                ] {
                    assert!(!f.hover(Some(p), Instant::now()));
                    assert!(f.cursor_detent(p).is_none());
                    assert!(!f.down(p, false) && !f.scroll(p, 1., false));
                }
                for track in [Track::Date, Track::Time] {
                    let r = f.drum_rect(i, track);
                    for (x, y, inside) in [
                        (r.x, r.y, true),
                        (r.x + r.w - 0.01, r.y + r.h - 0.01, true),
                        (r.x - 0.01, r.y, false),
                        (r.x + r.w, r.y, false),
                        (r.x, r.y - 0.01, false),
                        (r.x, r.y + r.h, false),
                    ] {
                        let p = pt(x, y);
                        assert_eq!(f.hit(p) == Some((i, track)), inside);
                        assert_eq!(f.cursor_detent(p).is_some(), inside);
                        f.clear_glow();
                        assert_eq!(f.hover(Some(p), Instant::now()), inside);
                        if !inside {
                            assert!(!f.down(p, false) && !f.scroll(p, 1., false));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn hour_minute_second_step_independently() {
        use super::{AxisMode, Button, DateAction};
        let h = History {
            t: Some(1800000037.),
            ..Default::default()
        };
        for i in 0..2 {
            let mut f = hover_pair();
            let mut v = Viewport::default();
            let center = |r: Rect| pt(r.x + r.w / 2., r.y + r.h / 2.);
            let [hour, minute, second] = [0, 1, 2].map(|n| f.time_bounds(i, n));
            assert!(hour.x + hour.w < minute.x && minute.x + minute.w < second.x);
            for (r, button, unit, step) in [
                (hour, Button::Hour(i), "小时", 3600.),
                (minute, Button::Minute(i), "分钟", 60.),
                (second, Button::Second(i), "秒数", 1.),
            ] {
                let p = center(r);
                let key = f.date_at(p).unwrap();
                assert_eq!(Button::date(key), button);
                assert!(f.button_hint(key).contains(unit) && f.is_hovering_date(p));
                assert!(!f.down(p, false) && f.cursor_detent(p).is_none());
                for (action, dir) in [
                    (DateAction::Click { reverse: false }, 1.),
                    (DateAction::Click { reverse: true }, -1.),
                    (DateAction::Wheel(1.), 1.),
                    (DateAction::Wheel(-1.), -1.),
                ] {
                    let old = f.drums[i].visual_unix;
                    assert!(f.adjust_date(p, action, &mut v, &h));
                    assert_eq!(f.drums[i].visual_unix, old + dir * step);
                    assert_eq!(f.drums[i].pulse.unwrap().1, button);
                    assert!(v.manual && v.fixed_dates && v.axis == AxisMode::Unified);
                    f.layout(f.area, v, &h);
                    assert_eq!(f.date_at(p), Some(key));
                }
            }
        }
    }

    #[test]
    fn seconds_are_disjoint_and_respect_the_minimum_window() {
        use super::{DateAction, Track};
        let h = History {
            t: Some(1800000037.),
            ..Default::default()
        };
        for i in 0..2 {
            let mut f = hover_pair();
            let mut v = Viewport::default();
            let ss = f.time_bounds(i, 2);
            let disjoint = |r: Rect| {
                r.x + r.w < ss.x || ss.x + ss.w < r.x || r.y + r.h < ss.y || ss.y + ss.h < r.y
            };
            for (key, r) in f.date_rects().enumerate() {
                if key != 8 + i {
                    assert!(disjoint(r));
                }
            }
            for track in [Track::Date, Track::Time] {
                assert!(disjoint(f.drum_rect(i, track)));
            }
            let p = pt(ss.x + ss.w / 2., ss.y + ss.h / 2.);
            f.drums[0] = super::Drum::at(h.end() - 301.);
            for _ in 0..2 {
                assert!(f.adjust_date(p, DateAction::Click { reverse: i == 1 }, &mut v, &h));
                let (a, b) = v.range(&h);
                assert_eq!(b - a, 300.);
            }
        }
    }

    #[test]
    fn lower_time_label_jumps_to_hint_timestamp() {
        let h = History {
            t: Some(1800000037.),
            ..Default::default()
        };
        let mut v = Viewport::default();
        let mut f = hover_pair();
        let (n, tick) = f
            .ticks
            .iter()
            .enumerate()
            .find(|(_, l)| l.track == super::Track::Time && l.rank != 3 && l.index == 0)
            .unwrap();
        let r = tick.bounds;
        let p = pt(r.x + r.w / 2., r.y + r.h / 2.);
        let key = f.date_at(p).unwrap();
        assert_eq!(super::Button::date(key), super::Button::Tick(n));
        let t = tick.target();
        let stamp = super::local_time(t).unwrap().format("%H:%M").to_string();
        assert!(f.button_hint(key).contains(&stamp));
        assert!(f.is_hovering_date(p) && f.cursor_detent(p).is_none());
        assert!(f.adjust_date(p, super::DateAction::Click { reverse: false }, &mut v, &h));
        assert_eq!(v.range(&h).0, t);
    }

    #[test]
    fn year_and_day_have_exclusive_paint_and_hit_targets() {
        use super::Button;
        let f = hover_pair();
        for i in 0..2 {
            let year = f.year_bounds(i);
            let day = f.date_bounds(i);
            assert!(year.x + year.w < day.x);
            let gap = pt((year.x + year.w + day.x) / 2., year.y + 8.);
            assert!(!f.is_hovering_date(gap));
            assert!(f.hit(gap).is_none());
            for (r, expected, other, unit, excluded) in [
                (year, Button::Year(i), Button::MonthDay(i), "年份", "天"),
                (day, Button::MonthDay(i), Button::Year(i), "日期", "年"),
            ] {
                let pos = pt(r.x + r.w / 2., r.y + r.h / 2.);
                assert!(f.is_hovering_date(pos));
                let key = f.date_at(pos).unwrap();
                let highlight = Button::date(key);
                assert_eq!(highlight, expected);
                assert_ne!(highlight, other);
                let tip = f.button_hint(key);
                assert!(tip.contains(unit) && !tip.contains(excluded));
                assert!(f.cursor_detent(pos).is_none());
            }
        }
        for (n, tick) in f.ticks.iter().enumerate() {
            let r = tick.bounds;
            let key = f.date_at(pt(r.x + r.w / 2., r.y + r.h / 2.)).unwrap();
            assert_eq!(Button::date(key), Button::Tick(n));
            assert!(f.button_hint(key).contains("跳转到"));
        }
    }

    #[test]
    fn year_click_and_wheel_do_not_step_days() {
        use super::{Button, DateAction, local_time};
        use chrono::Datelike;
        let h = History {
            t: Some(1800000037.),
            ..Default::default()
        };
        for i in 0..2 {
            for wheel in [true, false] {
                let mut f = hover_pair();
                let mut v = Viewport::default();
                let r = f.year_bounds(i);
                let pos = pt(r.x + r.w / 2., r.y + r.h / 2.);
                let before = local_time(f.drums[i].visual_unix).unwrap();
                let delta = if i == 0 { -1 } else { 1 };
                for reverse in [false, true] {
                    let action = if wheel {
                        DateAction::Wheel(if reverse { -delta as f32 } else { delta as f32 })
                    } else {
                        DateAction::Click { reverse }
                    };
                    assert!(f.adjust_date(pos, action, &mut v, &h));
                    let after = local_time(f.drums[i].visual_unix).unwrap();
                    assert_eq!(
                        after,
                        before
                            .with_year(before.year() + if reverse { 0 } else { delta })
                            .unwrap()
                    );
                    assert_eq!(f.drums[i].pulse.unwrap().1, Button::Year(i));
                }
            }
        }
    }
    #[test]
    fn capsule_precedes_roller_and_never_scrubs() {
        let h = History {
            t: Some(1700000100.),
            ..Default::default()
        };
        for i in 0..2 {
            let mut pair = Faders::default();
            pair.layout(Rect::new(336., 672., 904., HEIGHT), Viewport::default(), &h);
            let x = pair.geometry(i).mid;
            let pos = pt(x, 680.);
            assert_eq!(pair.date_at(pos), Some(i));
            assert!(pair.button_hint(i).contains("日期"));
            assert!(
                pair.button_hint(pair.date_at(pt(x - 45., 680.)).unwrap())
                    .contains("年份")
            );
            assert!(pair.cursor_detent(pos).is_none());
            assert!(!pair.scroll(pos, 1., false));
            let roller = pt(x, 690.);
            assert!(pair.date_at(roller).is_none());
            assert!(pair.cursor_detent(roller).is_some());
            assert!(!pair.down(pos, false));
            assert!(pair.adjust_date(
                pos,
                super::DateAction::Click { reverse: false },
                &mut Viewport::default(),
                &h
            ));
            assert!(!pair.dragging());
            pair.up();
            assert!(pair.down(roller, false));
            assert!(pair.dragging());
            assert!(pair.cursor_detent(pos).is_some());
        }
    }
    #[test]
    fn deferred_ticks_use_painted_time_even_after_motion() {
        let mut f = hover_pair();
        let painted = f.drums.each_ref().map(|d| d.visual_unix);
        for d in &mut f.drums {
            d.visual_unix += 3600.;
        }
        assert!(f.ticks.iter().any(|t| t.track == super::Track::Date));
        for t in &f.ticks {
            assert_eq!(
                t.target(),
                super::tick_target(t.track, painted[t.index], t.mark_unix)
            );
        }
    }

    #[test]
    #[ignore = "compare calendar work over one second of Fluid animation"]
    fn profile_fader_ticks() {
        let mut f = hover_pair();
        for eager in [true, false, true, false] {
            let start = Instant::now();
            for _ in 0..200 {
                f.prepare_ticks(Default::default());
                if eager {
                    for t in &f.ticks {
                        std::hint::black_box(t.target());
                    }
                }
                std::hint::black_box(&f.ticks);
            }
            eprintln!(
                "eager={eager} labels={} elapsed={:?}",
                f.ticks.len(),
                start.elapsed()
            );
        }
    }

    #[test]
    fn projected_dates_select_the_painted_tick() {
        let h = History {
            t: Some(1800000037.),
            ..Default::default()
        };
        let mut v = Viewport::default();
        let mut pair = Faders::default();
        pair.layout(Rect::new(336., 672., 904., HEIGHT), v, &h);
        pair.prepare_ticks(Default::default());
        let label = pair
            .ticks
            .iter()
            .find(|l| l.index == 0 && l.target() < v.range(&h).0)
            .unwrap();
        let r = label.bounds;
        let target = label.target();
        let p = pt(r.x + r.w / 2., r.y + r.h / 2.);
        assert!(pair.adjust_date(p, super::DateAction::Click { reverse: false }, &mut v, &h));
        assert_eq!(v.range(&h).0, target);
        assert!(!pair.dragging());
    }
    #[test]
    fn date_capsule_click_and_shift_reverse() {
        let h = History {
            t: Some(1700000100.),
            ..Default::default()
        };
        for fine in [false, true] {
            let mut pair = Faders::default();
            pair.layout(Rect::new(0., 500., 900., HEIGHT), Viewport::default(), &h);
            let pos = pt(pair.geometry(0).mid + 20., 508.);
            assert_eq!(pair.date_at(pos), Some(0));
            assert_eq!(pair.date_at(pt(pair.geometry(0).mid, 520.)), None);
            let old = pair.drums[0].visual_unix;
            assert!(pair.adjust_date(
                pos,
                super::DateAction::Click { reverse: fine },
                &mut Viewport::default(),
                &h
            ));
            pair.up();
            assert_eq!(
                pair.drums[0].target_unix,
                super::Track::Date.wheel(old, if fine { 1. } else { -1. }, false)
            );
        }
    }
    #[test]
    fn cursor_tick_survives_capture_and_stationary_grab_sleeps() {
        let mut pair = Faders::default();
        let h = History {
            t: Some(1700000100.),
            ..Default::default()
        };
        pair.layout(Rect::new(100., 500., 810., HEIGHT), Viewport::default(), &h);
        let p = pt(300., 542.);
        let outside = pt(10., 100.);
        let tick = pair.cursor_detent(p).unwrap();
        assert_eq!(pair.cursor_detent(outside), None);
        assert!(pair.down(p, false));
        assert!(pair.active() && !pair.animating());
        assert_eq!(pair.cursor_detent(outside), Some(tick));
        pair.drag(390., false);
        assert_ne!(pair.cursor_detent(outside), Some(tick));
        pair.up();
        assert_eq!(pair.cursor_detent(outside), None);
    }

    #[test]
    fn wheel_and_drag_release() {
        let mut pair = Faders::default();
        let h = History {
            t: Some(1700000100.),
            ..Default::default()
        };
        let mut v = Viewport::default();
        pair.layout(Rect::new(0., 0., 1200., HEIGHT), v, &h);
        let mut unified = v;
        unified.unify(&h, None);
        pair.layout(pair.area, unified, &h);
        assert_eq!(pair.anchor(1), Some("· 现在"));
        assert_eq!(pair.anchor(0), None);
        assert!(!pair.down(pt(600., 10.), false));
        assert!(pair.scroll(pt(900., 42.), -1., false));
        assert_eq!(pair.drums[1].target_unix, h.end() - 300.);
        pair.apply(
            &mut v,
            &h,
            Instant::now() + Duration::from_millis(270),
            true,
        );
        assert!(!pair.active());
        assert!((v.range(&h).1 - (h.end() - 300.)).abs() < 0.01);
        assert!(pair.down(pt(300., 42.), false));
        pair.drag(5_000_000., false);
        pair.drag(5_000_000., false);
        pair.up();
        assert!(pair.active());
        pair.apply(
            &mut v,
            &h,
            Instant::now() + Duration::from_millis(180),
            true,
        );
        assert!(!pair.active());
    }

    #[test]
    fn capsules_shadow_and_tick_hit() {
        use super::{DAY, Layout, Track};
        let h = History {
            t: Some(1700000100.),
            ..Default::default()
        };
        let mut pair = Faders::default();
        pair.layout(Rect::new(0., 0., 1200., HEIGHT), Viewport::default(), &h);
        for i in 0..2 {
            let l = pair.geometry(i);
            assert_eq!(l.reserve(Track::Date), 72.);
            assert_eq!(l.time, 73.);
            assert_eq!(pair.anchor(i), Some(["· 周期起", "· 重置止"][i]));
            let delta = pair.drums[1 - i].visual_unix - pair.drums[i].visual_unix;
            assert_eq!(
                Track::Date.shadow(delta, l.half).unwrap().0.signum(),
                delta.signum() as f32
            );
            assert!(Track::Time.shadow(delta, l.half).is_none());
            let marks = Track::Time.marks(pair.drums[i].visual_unix, l.half);
            for m in super::labels(&marks, l.half, l.time) {
                assert!(m.x.abs() >= l.time + 4. + m.radius)
            }
        }
        let Layout { mid, half, .. } = pair.geometry(1);
        let t = h.end() - DAY / 4.;
        let mark = Track::Time
            .marks(h.end(), half)
            .into_iter()
            .find(|m| m.unix <= t)
            .unwrap();
        assert!(pair.down(pt(mid + mark.x, 39.), false));
        pair.up();
        assert_eq!(pair.drums[1].target_unix, mark.unix);
        assert_eq!(Track::Time.wheel(1200., 1., true), 1260.);
    }

    #[test]
    fn year_step_and_future_survive_refresh() {
        use chrono::{Datelike, Local, TimeZone};
        let h = History {
            t: Some(1700000100.),
            ..Default::default()
        };
        let mut pair = Faders::default();
        let mut v = Viewport::default();
        let area = Rect::new(0., 0., 1200., HEIGHT);
        for i in 0..2 {
            pair.layout(area, v, &h);
            let year = Local
                .timestamp_opt(pair.drums[i].visual_unix as i64, 0)
                .unwrap()
                .year();
            assert!(pair.adjust_date(
                pt(pair.geometry(i).mid - 45., 8.),
                super::DateAction::Click { reverse: false },
                &mut v,
                &h
            ));
            pair.up();
            pair.apply(
                &mut v,
                &h,
                Instant::now() + Duration::from_millis(275),
                true,
            );
            assert_eq!(
                Local
                    .timestamp_opt(pair.drums[i].visual_unix as i64, 0)
                    .unwrap()
                    .year(),
                year + if i == 0 { -1 } else { 1 }
            );
        }
        let (a, b) = v.range(&h);
        assert!(b > h.end());
        let new = History {
            t: Some(h.end() + 10.),
            ..Default::default()
        };
        v.rebase(&h, &new);
        assert_eq!(v.range(&new), (a, b));
    }
}
