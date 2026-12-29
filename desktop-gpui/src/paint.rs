use gpui_kit::*;

pub const COLORS: [u32; 3] = [0x4ea8de, 0x3dd598, 0xe58e52];
pub const BG: u32 = 0x111215;
pub const PANEL: u32 = 0x16181c;
pub const CONTROL: u32 = 0x1d2026;
pub const HOVER: u32 = 0x242830;
pub const ACTIVE_BG: u32 = 0x2a2e37;
pub const LINE: u32 = 0x262930;
pub const LINE_STRONG: u32 = 0x373c46;
pub const TEXT: u32 = 0xedf0f5;
pub const MUTED: u32 = 0x8c929e;
pub const DIM: u32 = 0x646a76;
pub const ACCENT: u32 = 0xe6b84c;
pub const TROUGH: u32 = 0x121418;
pub const CANVAS: u32 = 0x0e1014;
pub const MONO: &str = "Cascadia Mono";
pub const UI: &str = "Segoe UI Variable Text";

pub fn pt(x: f32, y: f32) -> Point<Pixels> {
    point(px(x), px(y))
}

#[derive(Copy, Clone, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn contains(self, p: Point<Pixels>) -> bool {
        (px(self.x)..=px(self.x + self.w)).contains(&p.x)
            && (px(self.y)..=px(self.y + self.h)).contains(&p.y)
    }
}
impl From<Bounds<Pixels>> for Rect {
    fn from(b: Bounds<Pixels>) -> Self {
        Self::new(
            b.origin.x.into(),
            b.origin.y.into(),
            b.size.width.into(),
            b.size.height.into(),
        )
    }
}

/// All Painter coordinates already include the canvas origin. Quantize only
/// here, in window space, never the local offset or the input/physics state.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PixelGrid(pub f32);

impl Default for PixelGrid {
    fn default() -> Self {
        Self(1.)
    }
}

impl PixelGrid {
    #[inline]
    pub fn edge(self, x: f32) -> f32 {
        (x * self.0).round() / self.0
    }

    #[inline]
    pub fn thickness(self, width: f32) -> f32 {
        (width * self.0).round().max(1.) / self.0
    }

    /// GPUI paint_quad rounds opposite edges independently. Fix the extent
    /// first so translating a stroke cannot add or remove a pixel.
    #[inline]
    pub fn snap_rect_px(self, r: Rect) -> Rect {
        Rect::new(
            self.edge(r.x),
            self.edge(r.y),
            self.thickness(r.w),
            self.thickness(r.h),
        )
    }

    /// Odd device widths need a half-pixel center, even widths an integer.
    #[inline]
    pub fn center(self, x: f32, width: f32) -> f32 {
        let half = self.thickness(width) * 0.5;
        self.edge(x - half) + half
    }

    /// Only constrain the normals of horizontal/vertical runs. An elbow
    /// shares one vertex; free diagonal samples retain analytic antialiasing.
    pub fn stroke_point(self, points: &[(f32, f32)], i: usize, width: f32) -> Point<Pixels> {
        let (x, y) = points[i];
        let mut vertical = false;
        let mut horizontal = false;
        for &(u, v) in &points[i.saturating_sub(1)..(i + 2).min(points.len())] {
            vertical |= x == u && y != v;
            horizontal |= y == v && x != u;
        }
        let end = i == 0 || i + 1 == points.len();
        let coord = |v, normal, along| {
            if normal {
                self.center(v, width)
            } else if along && end {
                self.edge(v)
            } else {
                v
            }
        };
        pt(
            coord(x, vertical, horizontal),
            coord(y, horizontal, vertical),
        )
    }
}

pub struct Painter<'a> {
    pub window: &'a mut Window,
    pub cx: &'a mut App,
}
impl Painter<'_> {
    pub fn grid(&self) -> PixelGrid {
        PixelGrid(self.window.scale_factor())
    }

    pub fn rect(&mut self, r: Rect, rad: f32, color: u32) {
        self.rect_alpha(r, rad, color, 1.);
    }
    pub fn dot_alpha(&mut self, x: f32, y: f32, r: f32, color: u32, alpha: f32) {
        self.rect_alpha(Rect::new(x - r, y - r, 2. * r, 2. * r), r, color, alpha);
    }
    pub fn rect_alpha(&mut self, r: Rect, rad: f32, color: u32, alpha: f32) {
        if r.w <= 0. || r.h <= 0. {
            return;
        }
        let r = self.grid().snap_rect_px(r);
        self.area_alpha(r, rad, color, alpha);
    }
    /// Contiguous fills share edges. Rounding their sizes independently
    /// would introduce cracks or overlaps between adjacent partitions.
    pub fn area_alpha(&mut self, r: Rect, rad: f32, color: u32, alpha: f32) {
        let a = (alpha.clamp(0., 1.) * 255.).round() as u8;
        if a == 0 || r.w <= 0. || r.h <= 0. {
            return;
        }
        let bounds = Bounds::new(pt(r.x, r.y), size(px(r.w), px(r.h)));
        self.window.paint_quad(
            fill(bounds, gpui::rgba((color << 8) | u32::from(a))).corner_radii(px(rad)),
        );
    }
    pub fn shape(&self, value: impl Into<SharedString>, color: u32) -> ShapedLine {
        self.shape_size(value, color, 12.)
    }
    pub fn shape_size(&self, value: impl Into<SharedString>, color: u32, size: f32) -> ShapedLine {
        self.styled(value, color, size, 400., 1.)
    }
    pub fn styled(
        &self,
        value: impl Into<SharedString>,
        color: u32,
        size: f32,
        weight: f32,
        alpha: f32,
    ) -> ShapedLine {
        let text = value.into();
        let mut style = self.window.text_style();
        style.font_family = if text.is_ascii() { MONO } else { UI }.into();
        static FALLBACK: std::sync::OnceLock<gpui::FontFallbacks> = std::sync::OnceLock::new();
        style.font_fallbacks = Some(
            FALLBACK
                .get_or_init(|| {
                    gpui::FontFallbacks(std::sync::Arc::new(vec![
                        "Consolas".into(),
                        "Microsoft YaHei UI".into(),
                    ]))
                })
                .clone(),
        );
        style.font_weight = FontWeight(weight);
        style.color = rgba((color << 8) | (255. * alpha).round() as u32).into();
        let run = style.to_run(text.len());
        self.window
            .text_system()
            .shape_line(text, px(size), &[run], None)
    }
    pub fn frame(&mut self, r: Rect, rad: f32, color: u32) {
        if r.w <= 0. || r.h <= 0. {
            return;
        }
        let r = self.grid().snap_rect_px(r);
        let bounds = Bounds::new(pt(r.x, r.y), size(px(r.w), px(r.h)));
        self.window.paint_quad(
            gpui::outline(bounds, rgb(color), gpui::BorderStyle::Solid).corner_radii(px(rad)),
        );
    }
    pub fn paint_line(&mut self, x: f32, y: f32, line: &ShapedLine) {
        let _ = line.paint(
            pt(x, y),
            px(17.),
            TextAlign::Left,
            None,
            self.window,
            self.cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{PixelGrid, Rect};

    fn check_edge(dip: f32, scale: f32) {
        let v = dip * scale;
        assert!((v - v.round()).abs() < 1e-4, "off-grid {v} at {scale}x");
    }

    #[test]
    fn absolute_strokes_keep_device_width_across_fractional_layout_and_motion() {
        for scale in [1_f32, 1.25, 1.5, 2.] {
            let grid = PixelGrid(scale);
            for (ox, oy) in [(0.37, 0.61), (113.375, 211.625), (-13.125, -25.875)] {
                for i in 0..100 {
                    let t = i as f32 / 100.;
                    let (x, y) = (ox + 10. + t, oy + 20. - t);
                    for w in [
                        1. / scale,
                        0.75,
                        0.9,
                        1.,
                        1.15,
                        1.2,
                        1.25,
                        1.5,
                        1.75,
                        1.8,
                        2.2,
                        2.25,
                    ] {
                        let expected = (w * scale).round().max(1.);
                        for r in [Rect::new(x, y, w, 40.7), Rect::new(x, y, 40.7, w)] {
                            let r = grid.snap_rect_px(r);
                            for v in [r.x, r.y, r.w, r.h, r.x + r.w, r.y + r.h] {
                                check_edge(v, scale);
                            }
                            assert_eq!((r.x * scale).round(), (x * scale).round());
                            assert_eq!((r.y * scale).round(), (y * scale).round());
                            // GPUI snaps both ends, so compare the final rasterized extents.
                            let extent =
                                |a: f32, b: f32| ((a + b) * scale).round() - (a * scale).round();
                            assert_eq!(extent(r.x, r.w).min(extent(r.y, r.h)), expected);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn path_steps_align_both_normals_and_preserve_diagonal_samples() {
        for scale in [1_f32, 1.25, 1.5, 2.] {
            let grid = PixelGrid(scale);
            for i in 0..100 {
                let x = 103.37 + i as f32 / 100.;
                let y = 57.23 - i as f32 / 100.;
                let points = [(x - 10., y), (x, y), (x, y + 10.)];
                for w in [1., 1.2, 1.5, 2.2] {
                    let [a, b, c] = [0, 1, 2].map(|i| grid.stroke_point(&points, i, w));
                    assert_eq!(a.y, b.y);
                    assert_eq!(b.x, c.x);
                    check_edge(a.x.into(), scale);
                    check_edge(c.y.into(), scale);
                    let half = grid.thickness(w) / 2.;
                    for center in [f32::from(b.x), f32::from(b.y)] {
                        check_edge(center - half, scale);
                        check_edge(center + half, scale);
                    }
                    assert_eq!(
                        grid.stroke_point(&[points[0], points[2]], 0, w),
                        super::pt(x - 10., y)
                    );
                }
            }
        }
    }
}
