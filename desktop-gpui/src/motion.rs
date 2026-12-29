use crate::paint::Rect;
use std::{
    collections::VecDeque,
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::CloseHandle,
    System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE,
        SetWaitableTimerEx, WaitForSingleObject,
    },
};

/// High-resolution waitable timer (~0.5 ms accuracy on Win10 1803+) without
/// raising global system timer frequency (`timeBeginPeriod`).
pub fn sleep_precise(duration: Duration) {
    if duration.is_zero() {
        return;
    }
    const TIMER_ALL_ACCESS: u32 = 0x1F0003;
    // SAFETY: null security attributes and unnamed timer; handle is closed before return.
    let handle = unsafe {
        CreateWaitableTimerExW(
            ptr::null(),
            ptr::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS,
        )
    };
    if handle.is_null() {
        std::thread::sleep(duration);
        return;
    }
    // Negative 100-ns ticks specify relative due time.
    let due_100ns = -((duration.as_nanos() / 100).max(1) as i64);
    // SAFETY: `due_100ns` lives for the call and `handle` is valid.
    let ok = unsafe {
        SetWaitableTimerEx(handle, &due_100ns, 0, None, ptr::null(), ptr::null(), 0) != 0
    };
    if ok {
        unsafe {
            WaitForSingleObject(handle, INFINITE);
        }
    } else {
        std::thread::sleep(duration);
    }
    unsafe {
        CloseHandle(handle);
    }
}

pub struct PaintMeter {
    stamps: VecDeque<Instant>,
}

impl PaintMeter {
    pub fn new() -> Self {
        Self {
            stamps: VecDeque::with_capacity(256),
        }
    }

    pub fn record(&mut self, now: Instant) {
        self.stamps.push_back(now);
        while let Some(&front) = self.stamps.front() {
            if now.duration_since(front) > Duration::from_secs(1) {
                self.stamps.pop_front();
            } else {
                break;
            }
        }
    }

    /// Returns `(observed_fps, avg_interval_ms, p95_interval_ms)` over the last 1s window.
    pub fn stats(&self, now: Instant) -> (f64, Option<f64>, Option<f64>) {
        let cutoff = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        let recent: Vec<Instant> = self
            .stamps
            .iter()
            .copied()
            .filter(|&t| t >= cutoff)
            .collect();
        if recent.len() < 2 {
            return (recent.len() as f64, None, None);
        }
        let span = recent
            .last()
            .unwrap()
            .duration_since(*recent.first().unwrap())
            .as_secs_f64();
        let mut dts: Vec<f64> = recent
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_secs_f64() * 1000.)
            .collect();
        let avg = dts.iter().sum::<f64>() / dts.len() as f64;
        dts.sort_by(|a, b| a.total_cmp(b));
        let p95 = dts[((dts.len() - 1) * 95) / 100];
        let fps = if span > 0.05 {
            (recent.len() - 1) as f64 / span
        } else {
            1000. / avg.max(0.1)
        };
        (fps, Some(avg), Some(p95))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Fluid,
    Balanced,
    Eco,
    Off,
}

impl Mode {
    pub const ALL: [Self; 4] = [Self::Fluid, Self::Balanced, Self::Eco, Self::Off];
    pub fn label(self) -> &'static str {
        match self {
            Self::Fluid => "流畅 200Hz",
            Self::Balanced => "均衡 60Hz",
            Self::Eco => "省电",
            Self::Off => "关闭",
        }
    }
    pub fn status(self) -> &'static str {
        match self {
            Self::Fluid => "流畅 · 原生同步 / 目标 200 Hz",
            Self::Balanced => "均衡 · 目标 60 Hz",
            Self::Eco => "省电 · 逐像素 / 5s",
            Self::Off => "关闭 · 仅实时数据",
        }
    }
    pub fn animated(self) -> bool {
        matches!(self, Self::Fluid | Self::Balanced)
    }
}

pub const PERIOD: Duration = Duration::from_nanos(16_666_667);

pub struct Scrub {
    pub velocity: f32,
    pub position: f32,
    pub target: f32,
    start: f32,
    since: Instant,
    last_step: Instant,
    duration: f32,
    pub dragging: bool,
}
impl Scrub {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            velocity: 0.,
            position: 1.,
            target: 1.,
            start: 0.,
            since: now,
            last_step: now,
            duration: 2.4,
            dragging: false,
        }
    }
    pub fn seek(&mut self, target: f32, mode: Mode, demo: bool) {
        let was_moving = self.moving();
        self.start = self.position;
        self.target = target.clamp(0., 1.);
        self.since = Instant::now();
        if !was_moving || demo {
            self.last_step = self.since;
        }
        self.duration = if demo { 2.4 } else { 0.32 };
        if !mode.animated() {
            self.position = self.target;
        }
    }
    pub fn moving(&self) -> bool {
        self.position != self.target
    }
    pub fn playing_demo(&self) -> bool {
        self.moving() && self.duration > 1.
    }

    pub fn tick(&mut self, mode: Mode, now: Instant) {
        self.velocity = 0.;
        if !mode.animated() || !self.moving() {
            return;
        }
        // A high-rate pointer may deliver several targets between two vsyncs.
        // Integrate elapsed frame time even if the last input just arrived.
        let t = now.duration_since(self.since).as_secs_f32() / self.duration;
        let dt = now.duration_since(self.last_step).as_secs_f32();
        self.last_step = now;
        self.position = if t >= 1. || (self.position - self.target).abs() < 0.00005 {
            self.target
        } else if self.dragging {
            self.position + (self.target - self.position) * (1. - (-38. * dt).exp())
        } else {
            let ease = if self.playing_demo() {
                t * t * (3. - 2. * t)
            } else {
                1. - (1. - t).powi(3)
            };
            let slope = if self.playing_demo() {
                6. * t * (1. - t)
            } else {
                3. * (1. - t).powi(2)
            };
            self.velocity = (self.target - self.start) * slope / self.duration;
            self.start + (self.target - self.start) * ease
        };
        if self.dragging {
            self.velocity = 38. * (self.target - self.position);
        }
    }
    pub fn release(&mut self, mode: Mode) {
        if self.dragging {
            self.dragging = false;
            self.seek(self.target, mode, false);
        }
    }
}

// Integrate position relative to the goal to preserve subpixel increments.
fn integrate(
    mut s: [f32; 3],
    dt: f32,
    derivative: impl Fn([f32; 3], f32) -> [f32; 3],
) -> ([f32; 3], f32) {
    let mut mean_jerk = 0.;
    let h = dt / 4.;
    for i in 0..4 {
        let t = i as f32 * 0.25;
        let offset = |k: [f32; 3], t: f32| std::array::from_fn(|i| s[i] + t * k[i]);
        let k1 = derivative(s, t);
        let k2 = derivative(offset(k1, h / 2.), t + 0.125);
        let k3 = derivative(offset(k2, h / 2.), t + 0.125);
        let k4 = derivative(offset(k3, h), t + 0.25);
        mean_jerk += (k1[2] + 2. * (k2[2] + k3[2]) + k4[2]) / 24.;
        for i in 0..3 {
            s[i] += h / 6. * (k1[i] + 2. * (k2[i] + k3[i]) + k4[i]);
        }
    }
    (s, mean_jerk)
}

fn smooth(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    t * t * (3. - 2. * t)
}

#[derive(Clone, Copy, Default)]
pub struct MouseKinematics {
    raw_x: f32,
    raw_y: f32,
    last_move: Option<Instant>,
    ema_interval_s: f32,
    has_sample: bool,
    // State at the last packet. Speculative frames never become measurements.
    sample: [f32; 3],
    pub x: f32,
    pub vx: f32,
    pub ax: f32,
    pub jx: f32,
    pub y: f32,
    pub vy: f32,
}

impl MouseKinematics {
    pub fn reset_motion(&mut self) {
        *self = Self {
            x: self.raw_x,
            y: self.raw_y,
            raw_x: self.raw_x,
            raw_y: self.raw_y,
            sample: [self.raw_x, 0., 0.],
            ema_interval_s: 0.008,
            ..Self::default()
        };
    }

    fn stop_window(&self) -> f32 {
        (2.2 * self.ema_interval_s).clamp(0.012, 0.036)
    }

    fn age(&self, now: Instant) -> f32 {
        self.last_move
            .map_or(f32::INFINITY, |t| now.duration_since(t).as_secs_f32())
    }

    // Innovation in all three equations gives (Z-P)/Z = s^3/(s+w)^3.
    fn advance(&mut self, [p, v, a]: [f32; 3], start: f32, end: f32, dt: f32, idle: f32) {
        let base = 58. + 57. * (v.abs() / 1600.).min(1.);
        let w = base + (130. - base) * idle;
        let ([e, v, a], j) = integrate([p - end, v, a], dt, |[e, v, a], t| {
            let innovation = (start - end) * (1. - t) - e;
            [
                v + 3. * w * innovation,
                a + 3. * w * w * innovation,
                w.powi(3) * innovation,
            ]
        });
        self.x = end + e;
        self.vx = v;
        self.ax = a;
        self.jx = j.clamp(-5e7, 5e7);
    }

    pub fn observe(&mut self, raw_x: f32, raw_y: f32, now: Instant) {
        if !raw_x.is_finite() || !raw_y.is_finite() {
            return;
        }
        let interval = self.age(now);
        self.raw_y = raw_y;
        if !self.has_sample || interval > 0.080 {
            self.raw_x = raw_x;
            self.reset_motion();
            self.has_sample = true;
        } else if self.raw_x == raw_x {
            return;
        } else {
            if (0.0005..=0.035).contains(&interval) {
                self.ema_interval_s += 0.15 * (interval.max(0.001) - self.ema_interval_s);
            }
            // Interpolate in packet time, including multiple reports per frame.
            self.advance(self.sample, self.raw_x, raw_x, interval, 0.);
            self.sample = [self.x, self.vx, self.ax];
            self.raw_x = raw_x;
        }
        self.last_move = Some(now);
    }

    pub fn step(&mut self, dt: f32, now: Instant) {
        if !self.has_sample {
            return;
        }
        let dt = dt.clamp(0.0005, 0.05);
        let age = self.age(now);
        let window = self.stop_window();
        if age >= window {
            let idle = smooth((age - window) / 0.012);
            self.advance([self.x, self.vx, self.ax], self.raw_x, self.raw_x, dt, idle);
            if (self.x - self.raw_x).abs() < 0.02
                && self.vx.abs() < 1.
                && self.ax.abs() < 20.
                && self.jx.abs() < 500.
            {
                self.x = self.raw_x;
                self.vx = 0.;
                self.ax = 0.;
                self.jx = 0.;
            }
        }
        spring(&mut self.y, &mut self.vy, self.raw_y, 65., dt);
        settle(&mut self.y, &mut self.vy, self.raw_y);
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct WandMetrics {
    pub velocity: f32,
    pub acceleration: f32,
    pub jerk: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum WandStyle {
    #[default]
    BuoyantFloat,
    DirectPrecision,
    SecondOrderOverdamped,
    DualReticle,
    PulledString,
    OneEuro,
    JuicyTrail,
    MagneticDetent,
}

impl WandStyle {
    pub const ALL: [Self; 8] = [
        Self::BuoyantFloat,
        Self::DirectPrecision,
        Self::SecondOrderOverdamped,
        Self::DualReticle,
        Self::PulledString,
        Self::OneEuro,
        Self::JuicyTrail,
        Self::MagneticDetent,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::BuoyantFloat => "0 水面浮窗",
            Self::DirectPrecision => "1 零滞后",
            Self::SecondOrderOverdamped => "2 二阶阻尼",
            Self::DualReticle => "3 双准星",
            Self::PulledString => "4 拉绳碰撞",
            Self::OneEuro => "5 一欧滤波",
            Self::JuicyTrail => "6 拖尾弹感",
            Self::MagneticDetent => "7 磁吸卡位",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::BuoyantFloat => "静水浮窗 · 远距高次追赶触停，稳态主线 1:1，浮窗二次水阻缓漂",
            Self::DirectPrecision => "TradingView × Apple Fluid · 主线同步，浮窗与圆点弹簧跟随",
            Self::SecondOrderOverdamped => "t3ssel8r · 二阶过阻尼，反向过线即停",
            Self::DualReticle => "War Thunder · 准星指向目标，炮塔加速追踪并锁定",
            Self::PulledString => "ZBrush LazyMouse · 拉紧跟随，松弛回收，过线碰撞",
            Self::OneEuro => "Casiez 1€ · 低速抑制抖动，高速提升响应",
            Self::JuicyTrail => "Game Feel · 惯性拖尾与欠阻尼回弹",
            Self::MagneticDetent => "iPadOS × Figma · 慢移吸附整点，快移脱离",
        }
    }
}

pub const STRING_RADIUS: f32 = 26.;

fn smoothing_factor(dt: f32, cutoff: f32) -> f32 {
    1. / (1. + 1. / (std::f32::consts::TAU * cutoff * dt))
}

// Exact underdamped response, with the same constant goal assumption as spring().
fn elastic(x: &mut f32, v: &mut f32, goal: f32, omega: f32, dt: f32) {
    let a = 0.8 * omega;
    let b = 0.6 * omega;
    let (sin, cos) = (b * dt).sin_cos();
    let decay = (-a * dt).exp();
    let error = *x - goal;
    *x = goal + decay * (error * cos + (*v + a * error) * sin / b);
    *v = decay * (*v * cos - (a * *v + omega * omega * error) * sin / b);
}

#[derive(Clone, Copy)]
pub struct HoverWand {
    pub style: WandStyle,
    pub impact_flash: f32,
    pub trail: [(f32, f32); 6],
    pub trail_len: usize,
    pub locked: bool,
    pub detent_x: Option<f32>,
    pub dot_scale: f32,
    dot_velocity: f32,
    trail_time: f32,
    move_dir: i8,
    dx_hat: f32,
    input_vx: f32,
    following_scrub: bool,
    pub activated: bool,
    pub hovered: bool,
    pub line_latched: bool,
    pub vis_x: f32,
    pub vis_y: f32,
    pub tip_x: f32,
    pub tip_y: f32,
    pub appear_alpha: f32,
    pub presence_alpha: f32,
    pub hline_alpha: f32,
    previous_target: f32,
    target_x: f32,
    target_y: f32,
    mouse: MouseKinematics,
    scrub_vx: f32,
    acc_x: f32,
    jerk_x: f32,
    vel_x: f32,
    tip_vx: f32,
    tip_vy: f32,
    tip_on_left: bool,
    last_step: Option<Instant>,
    moving: bool,
}

impl Default for HoverWand {
    fn default() -> Self {
        Self {
            style: WandStyle::default(),
            impact_flash: 0.,
            trail: [(0., 0.); 6],
            trail_len: 0,
            locked: false,
            detent_x: None,
            dot_scale: 1.,
            dot_velocity: 0.,
            trail_time: 0.,
            move_dir: 0,
            dx_hat: 0.,
            input_vx: 0.,
            following_scrub: false,
            activated: false,
            hovered: false,
            line_latched: false,
            vis_x: 0.,
            vis_y: 0.,
            tip_x: 0.,
            tip_y: 0.,
            appear_alpha: 0.,
            presence_alpha: 0.,
            hline_alpha: 0.,
            previous_target: 0.,
            target_x: 0.,
            target_y: 0.,
            mouse: MouseKinematics::default(),
            scrub_vx: 0.,
            acc_x: 0.,
            jerk_x: 0.,
            vel_x: 0.,
            tip_vx: 0.,
            tip_vy: 0.,
            tip_on_left: false,
            last_step: None,
            moving: false,
        }
    }
}

// Exact solution with constant goal over one frame.
pub(crate) fn spring(x: &mut f32, v: &mut f32, goal: f32, omega: f32, dt: f32) {
    let e = *x - goal;
    let decay = (-omega * dt).exp();
    let c2 = *v + omega * e;
    *x = goal + (e + c2 * dt) * decay;
    *v = (c2 - omega * (e + c2 * dt)) * decay;
    if !x.is_finite() || !v.is_finite() {
        *x = goal;
        *v = 0.;
    }
}

fn settle(x: &mut f32, v: &mut f32, goal: f32) {
    settle_within(x, v, goal, 0.05, 2.);
}

fn settle_within(x: &mut f32, v: &mut f32, goal: f32, distance: f32, speed: f32) {
    if (*x - goal).abs() < distance && v.abs() < speed {
        *x = goal;
        *v = 0.;
    }
}

fn fade(value: &mut f32, goal: f32, step: f32) {
    *value += (goal - *value).clamp(-step, step);
    if (*value - goal).abs() < 0.004 {
        *value = goal;
    }
}

impl HoverWand {
    pub fn moving(&self) -> bool {
        self.moving
    }

    pub fn metrics(&self) -> WandMetrics {
        WandMetrics {
            velocity: self.vel_x,
            acceleration: self.acc_x,
            jerk: self.jerk_x,
        }
    }

    pub fn speed_glow(&self) -> f32 {
        (self.vel_x.abs() / 2200.).clamp(0., 1.)
    }

    pub fn raw_target(&self) -> (f32, f32) {
        (self.target_x, self.target_y)
    }

    pub fn observer_state(&self) -> (f32, f32, f32) {
        (
            self.mouse.x,
            self.mouse.vx,
            self.mouse.ema_interval_s * 1000.,
        )
    }

    fn tooltip(&mut self, r: Rect) -> (f32, f32) {
        let right = r.x + r.w;
        if self.vis_x > right - 216. {
            self.tip_on_left = true;
        } else if self.vis_x < right - 246. {
            self.tip_on_left = false;
        }
        let x = self.vis_x + if self.tip_on_left { -204. } else { 14. };
        (
            x.clamp(r.x + 6., (right - 196.).max(r.x + 6.)),
            (self.vis_y + 8.).clamp(r.y + 8., (r.y + r.h - 114.).max(r.y + 8.)),
        )
    }

    // The spring tracks the 190px base card. Keep its pointer-facing edge
    // fixed when a bucket's model breakdown makes the card wider.
    pub fn card_position(&self, r: Rect, width: f32, height: f32) -> (f32, f32) {
        let extra = if self.tip_on_left { width - 190. } else { 0. };
        (
            (self.tip_x - extra).clamp(r.x, (r.x + r.w - width).max(r.x)),
            self.tip_y.clamp(r.y, (r.y + r.h - height).max(r.y)),
        )
    }

    pub fn set_style(&mut self, style: WandStyle) {
        if self.style == style {
            return;
        }
        self.style = style;
        self.line_latched = (self.target_x - self.vis_x).abs() <= 2.;
        self.reset_dynamics();
        self.moving = self.activated;
    }

    fn reset_dynamics(&mut self) {
        self.previous_target = self.target_x;
        self.move_dir = 0;
        self.input_vx = 0.;
        self.dx_hat = 0.;
        self.locked = false;
        self.detent_x = None;
        self.impact_flash = 0.;
        self.trail_len = 0;
        self.trail_time = 0.;
        self.dot_scale = 1.;
        self.dot_velocity = 0.;
        self.vel_x = 0.;
        self.acc_x = 0.;
        self.jerk_x = 0.;
        self.tip_vx = 0.;
        self.tip_vy = 0.;
    }

    fn snap(&mut self, r: Rect) {
        self.reset_dynamics();
        self.vis_x = self.target_x;
        self.vis_y = self.target_y;
        (self.tip_x, self.tip_y) = self.tooltip(r);
    }

    fn aim(&mut self, x: f32, y: f32, now: Instant, r: Rect) {
        self.target_x = x;
        self.target_y = y;
        if !self.moving {
            self.dx_hat = 0.;
            self.input_vx = 0.;
            self.last_step = Some(now);
        }
        if !self.activated {
            self.activated = true;
            self.line_latched = true;
            self.presence_alpha = 1.;
            self.hline_alpha = if self.hovered { 1. } else { 0. };
            self.snap(r);
        }
        self.moving = true;
    }

    pub fn set_pointer(&mut self, x: f32, y: f32, now: Instant, r: Rect) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let x = x.clamp(r.x, r.x + r.w);
        let y = y.clamp(r.y, r.y + r.h);
        let delta = x - self.target_x;
        let before = self.target_x - self.vis_x;
        let after = x - self.vis_x;
        let active = self.hovered;
        self.mouse.observe(x, y, now);
        self.scrub_vx = 0.;
        self.following_scrub = false;
        self.hovered = true;
        self.aim(x, y, now, r);
        self.move_dir = if !active || delta == 0. {
            0
        } else if delta > 0. {
            1
        } else {
            -1
        };
        let crossing = before != 0. && before * after <= 0.;
        if self.style == WandStyle::BuoyantFloat {
            if !active {
                // aim() may have snapped the line on first activation.
                if (x - self.vis_x).abs() <= 2. {
                    self.latch_line();
                } else {
                    self.line_latched = false;
                }
            } else if self.line_latched {
                (self.vis_x, self.vis_y) = (x, y);
            } else if crossing || after.abs() <= 0.5 {
                self.latch_line();
                self.impact_flash = 0.35;
            }
            return;
        }
        if self.style == WandStyle::DirectPrecision {
            (self.vis_x, self.vis_y) = (x, y);
        }
        if self.move_dir == 0 {
            return;
        }
        let against = after * (self.move_dir as f32) < 0.;
        let flash = match self.style {
            WandStyle::SecondOrderOverdamped if crossing || (against && after.abs() > 0.5) => 1.,
            WandStyle::PulledString if crossing && delta.abs() > 0.25 && before.abs() > 0.5 => 1.,
            WandStyle::DualReticle if crossing => {
                self.locked = true;
                1.
            }
            WandStyle::OneEuro if crossing || against => 0.7,
            WandStyle::JuicyTrail if crossing => 0.85,
            _ => return,
        };
        self.vis_x = x;
        self.previous_target = x;
        self.vel_x = 0.;
        self.acc_x = 0.;
        self.jerk_x = 0.;
        self.input_vx = 0.;
        self.dx_hat = 0.;
        self.impact_flash = flash;
    }

    pub fn leave(&mut self, now: Instant) {
        self.line_latched = false;
        if self.hovered {
            self.hovered = false;
            self.trail_len = 0;
            self.locked = false;
            self.detent_x = None;
            self.input_vx = 0.;
            self.dx_hat = 0.;
            self.mouse.reset_motion();
            self.scrub_vx = 0.;
            if !self.moving {
                self.last_step = Some(now);
            }
            self.moving = true;
        }
    }

    pub fn scrub(&mut self, position: f32, velocity: f32, now: Instant, r: Rect) {
        if !position.is_finite() || !velocity.is_finite() {
            return;
        }
        self.leave(now);
        self.following_scrub = true;
        self.scrub_vx = velocity;
        let y = if self.activated {
            self.target_y
        } else {
            r.y + 63.
        };
        self.aim(r.x + r.w * position, y, now, r);
    }

    fn second_order(&mut self, dt: f32, age: f32, juicy: bool) {
        let (f, zeta, response) = if juicy {
            (5.4, 0.84, 0.55)
        } else {
            (3.8, 1.15, 0.85)
        };
        let omega = std::f32::consts::TAU * f;
        let k1 = 2. * zeta / omega;
        let k2 = 1. / omega.powi(2);
        let k3 = response * zeta / omega;
        let raw = ((self.target_x - self.previous_target) / dt).clamp(-6000., 6000.);
        self.input_vx += (raw - self.input_vx) * (1. - (-dt / 0.018).exp());
        if age > 0.024 {
            self.input_vx = 0.;
        }
        let steps = (dt / 0.008).ceil() as usize;
        let h = dt / steps as f32;
        let stable = k2.max((h * h + h * k1) / 2.).max(h * k1);
        for _ in 0..steps {
            let old = self.vis_x;
            self.vis_x += h * self.vel_x;
            self.vel_x +=
                h * (self.target_x + k3 * self.input_vx - self.vis_x - k1 * self.vel_x) / stable;
            if !juicy {
                self.vis_x = self
                    .vis_x
                    .clamp(old.min(self.target_x), old.max(self.target_x));
                if self.vis_x == self.target_x {
                    self.vel_x = 0.;
                }
            }
        }
        if (self.target_x - self.vis_x).abs() < 0.15 && self.vel_x.abs() < 4. {
            self.vis_x = self.target_x;
            self.vel_x = 0.;
        }
    }

    fn turret(&mut self, dt: f32) {
        const A: f32 = 18000.;
        let steps = (dt / 0.005).ceil() as usize;
        let h = dt / steps as f32;
        if (self.target_x - self.vis_x).abs() > 6. {
            self.locked = false;
        }
        for _ in 0..steps {
            let e = self.target_x - self.vis_x;
            let stop = self.vel_x.powi(2) / (2. * A);
            let a = if e.abs() <= stop + 2. * A / 24_f32.powi(2) {
                24. * (24. * e - 2. * self.vel_x)
            } else {
                A * e.signum()
            };
            self.vel_x = (self.vel_x + h * a.clamp(-A, A)).clamp(-2400., 2400.);
            let step = h * self.vel_x;
            if e == 0. || (e - step) * e <= 0. {
                self.vis_x = self.target_x;
                self.vel_x = 0.;
                break;
            }
            self.vis_x += step;
        }
        settle(&mut self.vis_x, &mut self.vel_x, self.target_x);
        if !self.locked && (self.target_x - self.vis_x).abs() <= 1.2 {
            self.locked = true;
            self.impact_flash = 0.9;
        }
    }

    fn magnetic_goal(&mut self, r: Rect) -> f32 {
        let x = self.target_x;
        let k = ((x - r.x) / r.w * 24.).round().clamp(0., 24.);
        let notch = r.x + r.w * (k / 24.);
        let d = (x - notch).abs();
        let speed = self.mouse.vx.abs();
        let pull = (1. - d / 10.).max(0.).powi(2) * (1. - (speed / 420.).min(1.));
        if pull > 0.65 || (d < 4.5 && speed < 90.) {
            if self.detent_x != Some(notch) {
                self.impact_flash = 0.75;
            }
            self.detent_x = Some(notch);
            notch
        } else {
            self.detent_x = None;
            x + (notch - x) * pull
        }
    }

    fn latch_line(&mut self) {
        self.line_latched = true;
        self.vis_x = self.target_x;
        self.vis_y = self.target_y;
        self.previous_target = self.target_x;
        self.vel_x = 0.;
        self.acc_x = 0.;
        self.jerk_x = 0.;
    }

    fn pursue_line(&mut self, dt: f32) {
        const L: f32 = 250.;
        let steps = (dt / 0.001).ceil().max(1.) as usize;
        let h = dt / steps as f32;
        for _ in 0..steps {
            let e = self.target_x - self.vis_x;
            let u = e.abs() / L;
            let restore = e.signum() * (220. * e.abs() + L * u * u * (160. + 110. * u));
            let a = restore.clamp(-900_000., 900_000.) - 16. * self.vel_x;
            self.vel_x = (self.vel_x + h * a).clamp(-11_000., 11_000.);
            let next = self.vis_x + h * self.vel_x;
            let after = self.target_x - next;
            if e == 0. || e * after <= 0. || after.abs() < 0.35 {
                if self.vel_x.abs() > 140. {
                    self.impact_flash = 0.35;
                }
                self.latch_line();
                break;
            }
            self.vis_x = next;
        }
    }

    fn water_float_tooltip(&mut self, dt: f32, tx: f32, ty: f32) {
        use std::f32::consts::TAU;
        let (wx, wy) = (TAU * 2.85, TAU * 1.95);
        let (kx, ky) = (wx * wx, wy * wy);
        let (c1x, c1y) = (2. * 0.92 * wx, 2. * 0.82 * wy);
        let steps = (dt / 0.002).ceil().max(1.) as usize;
        let h = dt / steps as f32;
        for _ in 0..steps {
            let speed = (self.tip_vx * self.tip_vx + self.tip_vy * self.tip_vy).sqrt();
            let drag = (0.0045 * speed).min(60.);
            let ax = kx * (tx - self.tip_x) - (c1x + drag) * self.tip_vx;
            let ay = ky * (ty - self.tip_y) - (c1y + drag) * self.tip_vy;
            self.tip_vx = (self.tip_vx + h * ax).clamp(-6000., 6000.);
            self.tip_vy = (self.tip_vy + h * ay).clamp(-6000., 6000.);
            self.tip_x += h * self.tip_vx;
            self.tip_y += h * self.tip_vy;
        }
        if ![self.tip_x, self.tip_y, self.tip_vx, self.tip_vy]
            .into_iter()
            .all(f32::is_finite)
        {
            (self.tip_x, self.tip_y, self.tip_vx, self.tip_vy) = (tx, ty, 0., 0.);
        }
    }

    fn chase(&mut self, dt: f32, age: f32, r: Rect) -> f32 {
        let old = self.vis_x;
        let v = self.vel_x;
        let a = self.acc_x;
        let mut goal = self.target_x;
        let e = goal - old;
        if self.following_scrub {
            self.vis_x = goal;
            self.vel_x = self.scrub_vx;
        } else if !self.hovered {
            spring(&mut self.vis_x, &mut self.vel_x, goal, 52., dt);
            self.vis_x = self.vis_x.clamp(old.min(goal), old.max(goal));
            settle(&mut self.vis_x, &mut self.vel_x, goal);
        } else {
            match self.style {
                WandStyle::BuoyantFloat if !self.line_latched => {
                    self.pursue_line(dt);
                    // Contact resets derivatives. Skip the frame difference at the stop.
                    if self.line_latched {
                        return goal;
                    }
                }
                WandStyle::BuoyantFloat | WandStyle::DirectPrecision => {
                    self.vis_x = goal;
                    self.vel_x = self.mouse.vx;
                    self.acc_x = self.mouse.ax;
                    self.jerk_x = self.mouse.jx;
                    return goal;
                }
                WandStyle::SecondOrderOverdamped => self.second_order(dt, age, false),
                WandStyle::JuicyTrail => {
                    self.second_order(dt, age, true);
                    if e != 0. && e * (goal - self.vis_x) <= 0. && self.impact_flash < 0.1 {
                        self.impact_flash = 0.85;
                    }
                }
                WandStyle::DualReticle => self.turret(dt),
                WandStyle::PulledString => {
                    let tau = if age < 0.025 { 0.140 } else { 0.042 };
                    self.vis_x = if e.abs() > STRING_RADIUS {
                        goal - e.signum() * STRING_RADIUS
                    } else if e.abs() < 0.15 {
                        goal
                    } else {
                        old + e * (1. - (-dt / tau).exp())
                    };
                }
                WandStyle::OneEuro => {
                    let dx = if age > 0.020 {
                        0.
                    } else {
                        (goal - self.previous_target) / dt
                    };
                    self.dx_hat += smoothing_factor(dt, 1.) * (dx - self.dx_hat);
                    let cutoff = (2. + 0.012 * self.dx_hat.abs()).min(80.);
                    self.vis_x += smoothing_factor(dt, cutoff) * e;
                    if (goal - self.vis_x).abs() < 0.12 && age > 0.025 {
                        self.vis_x = goal;
                    }
                }
                WandStyle::MagneticDetent => {
                    goal = self.magnetic_goal(r);
                    spring(&mut self.vis_x, &mut self.vel_x, goal, 52., dt);
                    self.vis_x = self.vis_x.clamp(old.min(goal), old.max(goal));
                    settle(&mut self.vis_x, &mut self.vel_x, goal);
                }
            }
            if matches!(self.style, WandStyle::PulledString | WandStyle::OneEuro) {
                self.vel_x += ((self.vis_x - old) / dt - v) * (1. - (-dt / 0.012).exp());
                if self.vis_x == goal && self.vel_x.abs() < 1. {
                    self.vel_x = 0.;
                }
            }
        }
        self.acc_x = (self.vel_x - v) / dt;
        self.jerk_x = (self.acc_x - a) / dt;
        goal
    }

    fn effects(&mut self, old: f32, dt: f32, r: Rect) {
        let juicy = self.style == WandStyle::JuicyTrail && self.hovered;
        if juicy {
            self.trail_time += dt;
            for (x, weight) in &mut self.trail[..self.trail_len] {
                *x = x.clamp(r.x, r.x + r.w);
                *weight *= (-dt * 30.).exp();
            }
            while self.trail_len > 0 && self.trail[self.trail_len - 1].1 < 0.01 {
                self.trail_len -= 1;
            }
            if self.trail_time >= 0.005 && (self.vis_x - old).abs() > 0.01 {
                self.trail.rotate_right(1);
                self.trail[0] = (old, 1.);
                self.trail_len = (self.trail_len + 1).min(self.trail.len());
                self.trail_time = 0.;
            }
        }
        let motion = self.speed_glow();
        let scale = 1.
            + if juicy {
                0.42 * motion.max(self.impact_flash)
            } else if self.style == WandStyle::DirectPrecision {
                0.35 * motion
            } else if self.style == WandStyle::BuoyantFloat {
                0.14 * motion + 0.12 * self.impact_flash
            } else {
                0.13 * motion + 0.24 * self.impact_flash
            };
        let animate = if juicy { elastic } else { spring };
        animate(&mut self.dot_scale, &mut self.dot_velocity, scale, 42., dt);
        self.dot_scale = self.dot_scale.clamp(1., 1.45);
        if scale == 1. && self.dot_scale < 1.001 && self.dot_velocity.abs() < 0.04 {
            self.dot_scale = 1.;
            self.dot_velocity = 0.;
        }
    }

    pub fn tick(&mut self, mode: Mode, now: Instant, r: Rect) {
        if !self.activated {
            return;
        }
        let last = self.last_step.replace(now).unwrap_or(now);
        let dt = now.duration_since(last).as_secs_f32().clamp(0.0005, 0.05);
        let x = self.target_x.clamp(r.x, r.x + r.w);
        let y = self.target_y.clamp(r.y, r.y + r.h);
        if (x, y) != self.raw_target() {
            // Rebase the observer too, so expanding after a shrink cannot restore
            // an obsolete pointer sample or turn layout movement into input speed.
            (self.target_x, self.target_y) = (x, y);
            self.previous_target = x;
            self.input_vx = 0.;
            self.dx_hat = 0.;
            self.mouse.raw_x = x;
            self.mouse.raw_y = y;
            self.mouse.reset_motion();
        }
        self.mouse.step(dt, now);
        let presence = if self.hovered { 1. } else { 0.62 };
        let hline = if self.hovered { 1. } else { 0. };
        if !mode.animated() {
            self.snap(r);
            self.line_latched = self.hovered;
            self.appear_alpha = 1.;
            self.presence_alpha = presence;
            self.hline_alpha = hline;
            self.moving = false;
            return;
        }

        self.impact_flash *= (-14. * dt).exp();
        if self.impact_flash <= 0.01 {
            self.impact_flash = 0.;
        }
        self.vis_x = self.vis_x.clamp(r.x, r.x + r.w);
        let old = self.vis_x;
        let goal = self.chase(dt, self.mouse.age(now), r);
        self.previous_target = self.target_x;
        self.vis_x = self.vis_x.clamp(r.x, r.x + r.w);
        self.effects(old, dt, r);
        // The turret's beam and the raw reticle share one scan line.
        self.vis_y = if self.hovered
            && !matches!(
                self.style,
                WandStyle::BuoyantFloat | WandStyle::DirectPrecision | WandStyle::DualReticle
            ) {
            self.mouse.y.clamp(r.y, r.y + r.h)
        } else {
            self.target_y
        };
        let (tx, ty) = self.tooltip(r);
        if self.style == WandStyle::BuoyantFloat {
            self.water_float_tooltip(dt, tx, ty);
        } else {
            let animate = if self.style == WandStyle::JuicyTrail {
                elastic
            } else {
                spring
            };
            let omega = match self.style {
                WandStyle::JuicyTrail => 28.,
                WandStyle::DirectPrecision => 34.,
                _ => 36.,
            };
            animate(&mut self.tip_x, &mut self.tip_vx, tx, omega, dt);
            animate(&mut self.tip_y, &mut self.tip_vy, ty, omega, dt);
        }
        // A resize can move the old tooltip outside the new plot.
        self.tip_x = self.tip_x.clamp(r.x + 6., (r.x + r.w - 196.).max(r.x + 6.));
        self.tip_y = self.tip_y.clamp(r.y + 8., (r.y + r.h - 114.).max(r.y + 8.));
        if self.style == WandStyle::BuoyantFloat {
            settle_within(&mut self.tip_x, &mut self.tip_vx, tx, 0.08, 1.5);
            settle_within(&mut self.tip_y, &mut self.tip_vy, ty, 0.08, 1.5);
        } else {
            settle(&mut self.tip_x, &mut self.tip_vx, tx);
            settle(&mut self.tip_y, &mut self.tip_vy, ty);
        }
        fade(&mut self.appear_alpha, 1., dt / 0.090);
        fade(&mut self.presence_alpha, presence, 0.38 * dt / 0.110);
        fade(&mut self.hline_alpha, hline, dt / 0.110);
        self.moving = self.vis_x != goal
            || self.impact_flash > 0.01
            || self.trail_len > 0
            || self.dot_scale != 1.
            || self.dot_velocity != 0.
            || self.jerk_x != 0.
            || self.vis_y != self.target_y
            || self.acc_x != 0.
            || self.vel_x != 0.
            || self.mouse.vx != 0.
            || self.mouse.ax != 0.
            || self.tip_x != tx
            || self.tip_y != ty
            || self.tip_vx != 0.
            || self.tip_vy != 0.
            || self.appear_alpha != 1.
            || self.presence_alpha != presence
            || self.hline_alpha != hline;
    }
}

pub fn next_frame(next: Instant, now: Instant) -> Instant {
    if now.duration_since(next) >= PERIOD {
        now + PERIOD
    } else {
        next + PERIOD
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_and_balanced_cadence() {
        for (mode, expected) in [
            (Mode::Fluid, 200),
            (Mode::Balanced, 60),
            (Mode::Eco, 0),
            (Mode::Off, 0),
        ] {
            let mut scrub = Scrub::new();
            assert!(!scrub.moving());
            scrub.seek(0., mode, true);
            let start = scrub.since;
            let mut next = start;
            let mut frames = 0;
            for i in 0..200 {
                let t = start + Duration::from_millis(i * 5);
                if mode == Mode::Fluid || (mode == Mode::Balanced && t >= next) {
                    next = next_frame(next, t);
                    frames += 1;
                    scrub.tick(mode, t);
                }
            }
            assert_eq!(frames, expected);
            scrub.seek(0.37, mode, false);
            if !mode.animated() {
                assert_eq!(scrub.position, 0.37);
            }
        }
    }

    fn plot() -> Rect {
        Rect::new(50., 10., 1000., 400.)
    }

    fn second_order_wand() -> HoverWand {
        HoverWand {
            style: WandStyle::SecondOrderOverdamped,
            ..HoverWand::default()
        }
    }

    #[test]
    fn enter_park_and_return() {
        let mut w = second_order_wand();
        let mut now = Instant::now();
        let r = plot();
        assert!(!w.activated && !w.moving());
        w.set_pointer(900., 200., now, r);
        assert_eq!(
            (w.vis_x, w.vis_y, w.tip_x, w.tip_y),
            (900., 200., 696., 208.)
        );
        assert_eq!(
            (w.vel_x, w.tip_vx, w.tip_vy, w.appear_alpha),
            (0., 0., 0., 0.)
        );
        for _ in 0..18 {
            now += Duration::from_millis(5);
            w.tick(Mode::Fluid, now, r);
        }
        assert_eq!(w.appear_alpha, 1.);
        w.leave(now);
        for _ in 0..22 {
            now += Duration::from_millis(5);
            w.tick(Mode::Fluid, now, r);
        }
        assert!(w.activated && !w.hovered && !w.moving());
        assert_eq!((w.vis_x, w.hline_alpha, w.presence_alpha), (900., 0., 0.62));
        w.set_pointer(100., 90., now, r);
        w.tick(Mode::Fluid, now + Duration::from_millis(5), r);
        assert!(w.vel_x < 0.);
        w.tick(Mode::Fluid, now + Duration::from_millis(10), r);
        assert!(w.vis_x > 100. && w.vis_x < 900.);
        w.tick(Mode::Eco, now + PERIOD, r);
        assert_eq!((w.vis_x, w.tip_x), (100., 114.));
        assert!(!w.moving());
    }

    #[test]
    fn reentry_teleport_no_spike_and_farther_is_faster() {
        let peak = |distance: f32| {
            let mut w = second_order_wand();
            let mut now = Instant::now();
            w.set_pointer(100., 80., now, plot());
            w.leave(now);
            now += Duration::from_secs(1);
            w.tick(Mode::Fluid, now, plot());
            w.set_pointer(100. + distance, 300., now, plot());
            assert_eq!(w.mouse.vx, 0.);
            let mut speed = 0_f32;
            for _ in 0..150 {
                now += Duration::from_millis(5);
                w.tick(Mode::Fluid, now, plot());
                speed = speed.max(w.vel_x);
                assert!(w.vis_x <= 100. + distance);
            }
            assert!(!w.moving());
            speed
        };
        assert!(peak(600.) > 4. * peak(60.));
    }

    #[test]
    fn observer_polynomials_and_idle() {
        for degree in 1..=3 {
            let mut m = MouseKinematics::default();
            let mut now = Instant::now();
            m.observe(f32::NAN, 0., now);
            assert!(!m.has_sample);
            for i in 0..=200 {
                let t = i as f32 / 200.;
                now += Duration::from_millis(5);
                m.observe(1000. * t.powi(degree), 100. * t, now);
                m.step(0.005, now);
            }
            if degree <= 2 {
                assert!((m.x - 1000.).abs() < 0.01);
                assert!((m.vx - 1000. * degree as f32).abs() < 1.);
            }
            let estimate = [m.vx, m.ax, m.jx][degree as usize - 1];
            let expected = [1000., 2000., 6000.][degree as usize - 1];
            assert!(
                (estimate - expected).abs() < expected * 0.05,
                "{degree}: {estimate}"
            );
            for _ in 0..180 {
                now += Duration::from_millis(5);
                m.step(0.005, now);
                assert!(
                    [m.x, m.vx, m.ax, m.jx, m.y, m.vy]
                        .iter()
                        .all(|x| x.is_finite())
                );
            }
            assert_eq!(
                (m.x, m.vx, m.ax, m.jx, m.y, m.vy),
                (1000., 0., 0., 0., 100., 0.)
            );
        }
    }

    #[test]
    fn observer_resets_after_idle_and_ignores_duplicate_bursts() {
        let mut m = MouseKinematics::default();
        let start = Instant::now();
        m.observe(100., 10., start);
        m.observe(108., 20., start + Duration::from_millis(8));
        assert!(m.vx > 0.);
        m.observe(109., 20., start + Duration::from_micros(8100));
        assert_eq!(m.ema_interval_s, 0.008);
        m.observe(700., 90., start + Duration::from_millis(90));
        assert_eq!(
            (m.x, m.y, m.vx, m.ax, m.jx, m.vy),
            (700., 90., 0., 0., 0., 0.)
        );
    }

    #[test]
    fn quantized_input_between_frames() {
        let mut w = second_order_wand();
        let start = Instant::now();
        let mut sample = 0;
        for frame in 0..=150 {
            let ms = frame * 5;
            while sample <= ms {
                w.set_pointer(
                    100. + sample as f32,
                    110.,
                    start + Duration::from_millis(sample),
                    plot(),
                );
                sample += 8;
            }
            w.tick(Mode::Fluid, start + Duration::from_millis(ms), plot());
            if frame > 80 {
                assert!((w.mouse.vx - 1000.).abs() < 100., "observer {}", w.mouse.vx);
                assert!((w.vel_x - 1000.).abs() < 150., "wand {}", w.vel_x);
            }
        }
    }

    #[test]
    fn coalesced_64hz_input_stays_smooth_200hz_no_staircase() {
        let mut w = second_order_wand();
        let start = Instant::now();
        let r = Rect::new(0., 0., 1600., 400.);
        let mut steps = (f32::MAX, f32::MIN);
        let mut leads = (f32::MAX, f32::MIN);
        for ms in (0..=1000).step_by(5) {
            let now = start + Duration::from_millis(ms);
            let true_x = 100. + 1.2 * ms as f32;
            let previous = w.vis_x;
            if ms % 15 == 0 {
                w.set_pointer(true_x, 110., now, r);
            }
            w.tick(Mode::Fluid, now, r);
            if ms > 300 {
                let delta = w.vis_x - previous;
                let lead = w.vis_x - true_x;
                steps = (steps.0.min(delta), steps.1.max(delta));
                leads = (leads.0.min(lead), leads.1.max(lead));
                assert!((4.0..8.0).contains(&delta), "{ms} ms: delta {delta}");
                assert!(
                    (-90.0..-45.0).contains(&lead) && w.vis_x <= w.target_x,
                    "{ms} ms: lead {lead}"
                );
            }
        }
        eprintln!("coalesced steps {steps:?} lead {leads:?}");
    }

    #[test]
    fn constant_velocity_weighted_chase_all_speeds_and_cadences() {
        let r = Rect::new(0., 0., 3000., 400.);
        let start = Instant::now();
        for speed in [400., 1000., 2500.] {
            for gaps in [[5, 5], [8, 8], [1, 14]] {
                let mut w = second_order_wand();
                let (mut next, mut index) = (0, 0);
                let (mut lo, mut hi, mut err) = (f32::MAX, f32::MIN, 0_f32);
                for ms in (0..=1000).step_by(5) {
                    while next <= ms {
                        w.set_pointer(
                            100. + speed * next as f32 / 1000.,
                            110.,
                            start + Duration::from_millis(next),
                            r,
                        );
                        next += gaps[index];
                        index ^= 1;
                    }
                    w.tick(Mode::Fluid, start + Duration::from_millis(ms), r);
                    if ms >= 350 {
                        let delta = w.vis_x - (100. + speed * ms as f32 / 1000.);
                        lo = lo.min(delta);
                        hi = hi.max(delta);
                        err = err.max((w.vel_x - speed).abs() / speed);
                    }
                }
                eprintln!("{speed} {gaps:?} delta {lo}..{hi} err {err}");
                assert!(lo >= -speed * 0.075 && hi <= -speed * 0.04 && err < 0.12);
            }
        }
    }

    #[test]
    fn catch_up_from_600px_behind_moving_mouse() {
        let r = Rect::new(0., 0., 2000., 400.);
        let mut w = second_order_wand();
        let start = Instant::now();
        w.set_pointer(100., 110., start, r);
        w.leave(start);
        let mut peak = 0_f32;
        let mut caught = 0;
        for i in 0..=100 {
            let now = start + Duration::from_millis(5 * i);
            let x = 700. + 6. * i as f32;
            w.set_pointer(x, 110., now, r);
            w.tick(Mode::Fluid, now, r);
            peak = peak.max(w.vel_x);
            if !((-76.0..=-56.0).contains(&(w.vis_x - x)) && (w.vel_x - 1200.).abs() < 36.) {
                caught = (i + 1) * 5;
            }
        }
        eprintln!("caught {caught} ms peak {peak}");
        assert!(caught <= 500 && peak > 3000.);
    }

    #[test]
    fn constant_acceleration_matching() {
        let mut w = second_order_wand();
        let start = Instant::now();
        for i in 0..=180 {
            let now = start + Duration::from_millis(i * 5);
            let x = 100. + 1000. * (i as f32 / 200.).powi(2);
            w.set_pointer(x, 110., now, plot());
            w.tick(Mode::Fluid, now, plot());
            if i >= 70 {
                assert!(
                    (w.mouse.ax - 2000.).abs() < 160.
                        && (w.acc_x - 2000.).abs() < 160.
                        && w.vis_x <= x
                        && w.vis_x >= x - 120.,
                    "{} {} {}",
                    w.mouse.ax,
                    w.acc_x,
                    w.vis_x - x
                );
            }
        }
        eprintln!("accel {} {}", w.mouse.ax, w.acc_x);
    }

    #[test]
    fn human_decel_stop_and_brick_wall_stop() {
        for human in [true, false] {
            let mut w = second_order_wand();
            let start = Instant::now();
            let speed = if human { 1200. } else { 1000. };
            let end = 100. + speed * 0.5 + if human { 36. } else { 0. };
            let mut overshoot = 0_f32;
            for i in 0..=300 {
                let now = start + Duration::from_millis(i * 5);
                if i <= 100 {
                    w.set_pointer(100. + speed * i as f32 / 200., 110., now, plot());
                } else if human && i <= 112 {
                    let t = (i - 100) as f32 / 200.;
                    w.set_pointer(700. + 1200. * t - 10000. * t * t, 110., now, plot());
                }
                w.tick(Mode::Fluid, now, plot());
                assert!(
                    [w.vis_x, w.vel_x, w.acc_x, w.jerk_x]
                        .iter()
                        .all(|v| v.is_finite())
                );
                if !human && i >= 140 {
                    assert!((w.vis_x - end).abs() < 7.5);
                }
                overshoot = overshoot.max(w.vis_x - end);
            }
            eprintln!("human {human} overshoot {overshoot}");
            assert_eq!(w.vis_x, end);
            assert!(!w.moving());
            assert_eq!(overshoot, 0.);
        }
    }

    #[test]
    fn long_frames_and_walls_settle() {
        let mut w = second_order_wand();
        let mut now = Instant::now();
        w.set_pointer(50., 20., now, plot());
        for x in [1050., 50., 650.] {
            w.set_pointer(x, 240., now, plot());
            for _ in 0..60 {
                now += Duration::from_millis(50);
                w.tick(Mode::Balanced, now, plot());
                assert!((50. ..=1050.).contains(&w.vis_x));
                assert!([w.vel_x, w.acc_x, w.jerk_x].iter().all(|v| v.is_finite()));
            }
            assert_eq!(w.vis_x, x);
            assert!(!w.moving());
        }
    }

    #[test]
    fn resize_during_sweep_keeps_wand_in_bounds() {
        let mut w = second_order_wand();
        let now = Instant::now();
        w.set_pointer(950., 350., now, plot());
        w.set_pointer(f32::NAN, 150., now, plot());
        let small = Rect::new(20., 10., 150., 80.);
        w.tick(Mode::Balanced, now + PERIOD, small);
        assert_eq!((w.vis_x, w.vis_y), (170., 90.));
        assert_eq!((w.tip_x, w.tip_y), (26., 18.));
    }

    #[test]
    fn scrub_activation_and_flip_deadband() {
        let mut w = second_order_wand();
        let now = Instant::now();
        w.scrub(0.8, 0., now, plot());
        assert_eq!(w.vis_x, 850.);
        for (x, left) in [(820., true), (800., false), (820., false), (840., true)] {
            w.set_pointer(x, 100., now, plot());
            w.tick(Mode::Off, now, plot());
            assert_eq!(w.tip_on_left, left);
            assert!(!w.moving());
        }
    }

    fn start_wand(style: WandStyle) -> (HoverWand, Instant) {
        let mut w = HoverWand::default();
        w.set_style(style);
        let now = Instant::now();
        w.set_pointer(100., 120., now, plot());
        (w, now)
    }

    fn frames(w: &mut HoverWand, now: &mut Instant, count: usize) {
        for _ in 0..count {
            *now += Duration::from_millis(5);
            w.tick(Mode::Fluid, *now, plot());
        }
    }

    #[test]
    fn buoyant_high_order_acceleration_and_touch_stop_latch() {
        assert_eq!(WandStyle::default(), WandStyle::BuoyantFloat);
        let measure = |distance: f32, us: u64| {
            let (mut w, mut now) = start_wand(WandStyle::BuoyantFloat);
            assert!(w.line_latched);
            w.leave(now);
            let goal = 100. + distance;
            w.set_pointer(goal, 180., now, plot());
            assert!(!w.line_latched);
            assert_eq!(w.vis_x, 100.);
            let (mut speed, mut accel) = (0_f32, 0_f32);
            for frame in 1..=200_000 / us {
                let old = w.vis_x;
                now += Duration::from_micros(us);
                w.tick(Mode::Fluid, now, plot());
                assert!((old..=goal).contains(&w.vis_x));
                speed = speed.max(w.vel_x);
                accel = accel.max(w.acc_x);
                if w.line_latched {
                    assert!(frame > 1);
                    assert_eq!(w.vis_x, goal);
                    assert_eq!((w.vel_x, w.acc_x, w.jerk_x), (0., 0., 0.));
                    eprintln!(
                        "{distance}px at {us}us: {}us, peak {speed}px/s, {accel}px/s²",
                        frame * us
                    );
                    return (speed, accel);
                }
            }
            panic!("failed to catch {distance}px within 200ms");
        };
        for us in [500, 5000, 50_000] {
            let near = measure(70., us);
            let far = measure(700., us);
            assert!(far.0 > 10. * near.0 && far.1 > 10. * near.1);
        }

        let (mut w, mut now) = start_wand(WandStyle::BuoyantFloat);
        w.leave(now);
        w.set_pointer(800., 180., now, plot());
        frames(&mut w, &mut now, 40);
        assert!(w.line_latched);
        w.set_pointer(200., 250., now, plot());
        assert_eq!((w.vis_x, w.vis_y), w.raw_target());
        w.leave(now);
        w.set_pointer(900., 100., now, plot());
        frames(&mut w, &mut now, 3);
        assert!(!w.line_latched && w.vis_x > 200.);
        w.set_pointer(100., 90., now, plot());
        assert!(w.line_latched);
        assert_eq!((w.vis_x, w.vis_y), (100., 90.));
        assert_eq!((w.vel_x, w.acc_x, w.jerk_x), (0., 0., 0.));
        assert_eq!(w.impact_flash, 0.35);
        w.leave(now);
        w.set_pointer(102., 170., now, plot());
        assert!(w.line_latched);
        assert_eq!((w.vis_x, w.vis_y), (102., 170.));
    }

    #[test]
    fn buoyant_card_starts_below_pointer_and_pushes_inside_plot() {
        let (mut w, now) = start_wand(WandStyle::BuoyantFloat);
        assert_eq!((w.tip_x, w.tip_y), (114., 128.));
        assert_eq!(w.card_position(plot(), 320., 160.), (114., 128.));
        w.set_pointer(1040., 400., now, plot());
        w.tick(Mode::Off, now, plot());
        assert_eq!((w.tip_x, w.tip_y), (836., 296.));
        assert_eq!(w.card_position(plot(), 320., 160.), (706., 250.));
    }

    #[test]
    fn buoyant_water_tooltip_decoupled_drag_and_settle() {
        let (mut w, mut now) = start_wand(WandStyle::BuoyantFloat);
        let (x, y) = (w.tip_x, w.tip_y);
        w.set_pointer(500., 280., now, plot());
        let (tx, ty) = w.tooltip(plot());
        assert_eq!((tx - x, ty - y), (400., 160.));
        let mut overshoot = 0_f32;
        for frame in 1..300 {
            frames(&mut w, &mut now, 1);
            assert!(w.line_latched);
            assert_eq!((w.vis_x, w.vis_y), w.raw_target());
            if frame == 20 {
                let dx = (w.tip_x - x) / 400.;
                let dy = (w.tip_y - y) / 160.;
                assert!(0. < dy && dy < dx && dx < 1.);
                eprintln!("100ms progress: X {dx}, Y {dy}");
            }
            overshoot = overshoot.max(w.tip_x - tx);
            if !w.moving() {
                assert!(frame > 20);
                eprintln!("settled in {}ms, overshoot {overshoot}px", frame * 5);
                break;
            }
        }
        assert!(!w.moving() && overshoot < 2.);
        assert_eq!((w.tip_x, w.tip_y, w.tip_vx, w.tip_vy), (tx, ty, 0., 0.));

        for x in [1050., 50., 1050., 50.] {
            w.set_pointer(x, 100., now, plot());
            let old = w.tip_x;
            now += Duration::from_millis(50);
            w.tick(Mode::Balanced, now, plot());
            assert_eq!(w.tip_on_left, x > 800.);
            assert!((w.tip_x - old).abs() <= 300.);
            assert!((56. ..=854.).contains(&w.tip_x) && (18. ..=296.).contains(&w.tip_y));
            assert!(w.tip_vx.abs() <= 6000. && w.tip_vy.abs() <= 6000.);
        }
        frames(&mut w, &mut now, 299);
        assert!(!w.moving());
    }

    #[test]
    fn precision_moves_immediately_with_sprung_card() {
        let (mut w, mut now) = start_wand(WandStyle::DirectPrecision);
        w.set_pointer(500., 220., now, plot());
        assert_eq!((w.vis_x, w.vis_y), w.raw_target());
        frames(&mut w, &mut now, 1);
        assert_eq!(w.vis_x, 500.);
        assert!((114. ..514.).contains(&w.tip_x) && w.tip_vx > 0.);
    }

    #[test]
    fn weighted_chase_and_crossing_impacts() {
        for style in [
            WandStyle::SecondOrderOverdamped,
            WandStyle::PulledString,
            WandStyle::DualReticle,
            WandStyle::JuicyTrail,
            WandStyle::OneEuro,
        ] {
            let (mut w, mut now) = start_wand(style);
            w.set_pointer(650., 120., now, plot());
            frames(&mut w, &mut now, 6);
            assert!(w.vis_x > 100. && w.vis_x < 650., "{style:?}");
            w.set_pointer(90., 120., now, plot());
            assert_eq!((w.vis_x, w.vel_x, w.acc_x), (90., 0., 0.));
            assert!(w.impact_flash > 0.5);
            assert_eq!(w.locked, style == WandStyle::DualReticle);
        }
    }

    #[test]
    fn turret_speed_and_lock() {
        let (mut w, mut now) = start_wand(WandStyle::DualReticle);
        w.set_pointer(950., 120., now, plot());
        for _ in 0..200 {
            let old = w.vis_x;
            frames(&mut w, &mut now, 1);
            assert!(w.vel_x.abs() <= 2400. && (w.vis_x - old).abs() <= 12.001);
            assert!(w.vis_x <= 950.);
            if w.locked {
                break;
            }
        }
        assert!(w.locked && w.impact_flash >= 0.89 && w.vis_x >= 948.8);
    }

    #[test]
    fn pulled_string_limits_distance_then_reels_in() {
        let (mut w, mut now) = start_wand(WandStyle::PulledString);
        for i in 1..=20 {
            w.set_pointer(100. + 35. * i as f32, 120., now, plot());
            frames(&mut w, &mut now, 1);
            assert!((w.target_x - w.vis_x).abs() <= STRING_RADIUS + 0.001);
        }
        assert_eq!(w.vis_x, 774.);
        frames(&mut w, &mut now, 100);
        assert_eq!(w.vis_x, 800.);
    }

    #[test]
    fn euro_speed_increases_fraction_tracked() {
        let fraction = |step| {
            let (mut w, mut now) = start_wand(WandStyle::OneEuro);
            w.set_pointer(100. + step, 120., now, plot());
            frames(&mut w, &mut now, 1);
            let gain = (w.vis_x - 100.) / step;
            frames(&mut w, &mut now, 300);
            assert_eq!(w.vis_x, w.target_x);
            assert!(!w.moving());
            gain
        };
        assert!(fraction(100.) > fraction(1.));
    }

    #[test]
    fn trail_fades_and_switch_preserves_geometry() {
        let (mut w, mut now) = start_wand(WandStyle::JuicyTrail);
        w.set_pointer(620., 180., now, plot());
        frames(&mut w, &mut now, 12);
        assert_eq!(w.trail_len, 6);
        let mut switched = w;
        switched.set_style(WandStyle::MagneticDetent);
        assert_eq!(
            (
                switched.vis_x,
                switched.vis_y,
                switched.tip_x,
                switched.tip_y
            ),
            (w.vis_x, w.vis_y, w.tip_x, w.tip_y)
        );
        assert!(
            switched.moving()
                && switched.trail_len == 0
                && !switched.locked
                && switched.detent_x.is_none()
        );
        frames(&mut w, &mut now, 300);
        assert_eq!(w.trail_len, 0);
        assert!(!w.moving());
    }

    #[test]
    fn slow_detent_capture_and_fast_breakaway() {
        let (mut w, mut now) = start_wand(WandStyle::MagneticDetent);
        w.set_pointer(553., 120., now, plot());
        frames(&mut w, &mut now, 240);
        assert_eq!((w.detent_x, w.vis_x), (Some(550.), 550.));
        assert!(!w.moving());
        for i in 0..=50 {
            now += Duration::from_millis(5);
            w.set_pointer(553. + 5. * i as f32, 120., now, plot());
            w.tick(Mode::Fluid, now, plot());
        }
        assert!(w.mouse.vx > 500. && w.detent_x.is_none() && w.vis_x > 730.);
    }

    #[test]
    fn every_style_finishes_effects_after_a_sweep() {
        for style in WandStyle::ALL {
            let (mut w, mut now) = start_wand(style);
            for i in 1..=50 {
                now += Duration::from_millis(5);
                w.set_pointer(100. + i as f32 * 9., 180., now, plot());
                w.tick(Mode::Fluid, now, plot());
            }
            for _ in 0..400 {
                if !w.moving() {
                    break;
                }
                frames(&mut w, &mut now, 1);
            }
            assert!(!w.moving(), "{style:?}");
            assert_eq!((w.vis_x, w.vis_y), (550., 180.), "{style:?}");
            assert_eq!((w.impact_flash, w.trail_len, w.dot_scale), (0., 0, 1.));
            assert_eq!((w.vel_x, w.acc_x, w.jerk_x), (0., 0., 0.));
        }
    }

    #[test]
    fn every_style_resizes_rejects_nonfinite_input_and_sleeps() {
        for style in WandStyle::ALL {
            let (mut w, mut now) = start_wand(style);
            w.set_pointer(920., 340., now, plot());
            frames(&mut w, &mut now, 20);
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                w.set_pointer(bad, 100., now, plot());
                w.set_pointer(90., bad, now, plot());
                w.scrub(bad, 0., now, plot());
                assert_eq!(w.raw_target(), (920., 340.));
            }
            let small = Rect::new(20., 10., 400., 200.);
            for _ in 0..400 {
                now += Duration::from_millis(5);
                w.tick(Mode::Fluid, now, small);
                assert!((20. ..=420.).contains(&w.vis_x) && (10. ..=210.).contains(&w.vis_y));
                assert!((26. ..=224.).contains(&w.tip_x) && (18. ..=96.).contains(&w.tip_y));
                assert!((1. ..=1.45).contains(&w.dot_scale));
                assert!([w.vel_x, w.acc_x, w.jerk_x].iter().all(|v| v.is_finite()));
            }
            assert_eq!((w.vis_x, w.vis_y), (420., 210.), "{style:?}");
            assert!(!w.moving(), "{style:?}");
            frames(&mut w, &mut now, 300);
            assert_eq!(w.vis_y, 210., "{style:?}");
            assert!(!w.moving(), "{style:?}");
            w.scrub(0.25, 350., now, small);
            w.tick(Mode::Fluid, now, small);
            assert_eq!(w.vis_x, 120.);
            w.set_pointer(250., 90., now, small);
            w.tick(Mode::Eco, now, small);
            assert_eq!(w.vis_x, 250.);
            assert!(!w.moving());
        }
    }
}
