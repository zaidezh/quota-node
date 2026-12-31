//! Logical pixels. No window, font, data or GPUI dependencies.
pub const MIN_W: f32 = 1024.;
pub const MIN_H: f32 = 540.;
pub const TITLE_HEIGHT: f32 = 36.;
pub const STATUS_HEIGHT: f32 = 24.;
pub const BANNER_HEIGHT: f32 = 44.;
pub const HUD: f32 = 196.;
pub const WIDE: f32 = 112.;
pub const SLIM: f32 = 48.;
pub const CARD_WIDTH: f32 = 224.;
pub const GAP: f32 = 4.;
pub const AXIS: f32 = 20.;
pub const GAUGE: f32 = 8.;
pub const FADER: f32 = 64.;
pub const DOCK: f32 = AXIS + FADER;
pub const PAGER: f32 = 15.;
pub const DRAWER_MAX: f32 = 132.;
pub const INSET: f32 = 10.;
pub const REORDER: f32 = 20.;
pub const PACE: f32 = 52.;
pub const PACE_HEIGHT: f32 = 20.;
pub const CORE: [f32; 5] = [22., 26., 16., 22., 18.];
// L3 adds two lines. L6 replaces the 18px legend with a heading and up to four rows.
pub const COST: [f32; 9] = [104., 18., 18., 36., 18., 52., 72., 36., 24.];

impl LayoutPlan {
    pub fn local_gap(self) -> f32 {
        if self.drawer_mode == DrawerMode::Local {
            self.reserved
        } else {
            0.
        }
    }
}
pub fn plot_insets(bucket: bool, wide: bool, gauges: bool) -> (f32, f32) {
    (
        axis_width(bucket && wide) + if bucket && gauges { GAUGE } else { 0. },
        if !bucket && wide {
            axis_width(true)
        } else {
            0.
        },
    )
}
pub fn axis_width(wide: bool) -> f32 {
    if wide { 38. } else { 28. }
}
pub fn row_height(height: f32, count: usize) -> f32 {
    ((height - GAP * count.saturating_sub(1) as f32) / count.max(1) as f32).max(0.)
}
pub fn fader_width(surface: f32, cards: bool) -> f32 {
    surface - if cards { 0. } else { CARD_WIDTH }
}
pub fn tile_height(pager: bool) -> f32 {
    (DOCK - 12. - if pager { PAGER + 3. } else { 0. }) / 3.
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Capacity {
    pub level: usize,
    pub content_h: f32,
}
impl Capacity {
    pub fn fit(h: f32) -> Self {
        let mut cap = Self::default();
        for (level, cost) in COST.into_iter().enumerate() {
            if cap.content_h + cost + 8. > h {
                break;
            }
            cap = Self {
                level,
                content_h: cap.content_h + cost,
            };
        }
        cap
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BoxPx {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum DrawerMode {
    #[default]
    Closed,
    Local,
    Docked,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct LayoutInput {
    pub width: f32,
    pub height: f32,
    pub collapsed: bool,
    pub animated_nav: Option<f32>,
    pub banner: bool,
    pub drawer: bool,
    pub hud: bool,
    pub wide_axis: bool,
    pub count: usize,
    pub pager: bool,
    pub popup: bool,
    pub hidden: bool,
    pub chart_off: bool,
    pub overlay: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LayoutPlan {
    pub nav_w: f32,
    pub hud_w: f32,
    pub auto_collapsed_nav: bool,
    pub card_w: f32,
    pub lane_h: f32,
    pub plot_w: f32,
    pub fader_w: f32,
    pub drawer_mode: DrawerMode,
    pub drawer_rect: BoxPx,
    pub reserved: f32,
    pub card_capacity: Capacity,
    pub popup_rect: Option<BoxPx>,
    pub tile_h: f32,
}
impl LayoutInput {
    pub fn plan(self) -> LayoutPlan {
        let n = self.count.clamp(1, 3);
        let (left, right) = plot_insets(!self.overlay, self.wide_axis, !self.hidden);
        // Overlay has two axes. Give their extra 20px priority over the HUD.
        let hud = if self.hud {
            HUD.min(self.width - SLIM - CARD_WIDTH - left - right - 510.)
        } else {
            0.
        };
        let preferred = if self.collapsed { SLIM } else { WIDE };
        // Keep the minimum-window plot width during automatic rail restoration.
        let threshold = WIDE + CARD_WIDTH + HUD + GAUGE + axis_width(true) + 480.;
        let limit = if self.hud {
            (self.width - threshold + SLIM).clamp(SLIM, WIDE)
        } else {
            WIDE
        };
        let nav_w = self.animated_nav.unwrap_or(preferred).clamp(SLIM, limit);
        let card_w = if self.hidden { 0. } else { CARD_WIDTH };
        let surface = self.width - nav_w - hud - card_w;
        let fader_w = fader_width(surface, !self.hidden);
        let plot_w = surface - left - right;
        let top = TITLE_HEIGHT + if self.banner { BANNER_HEIGHT } else { 0. };
        let bottom = self.height - STATUS_HEIGHT;
        let lanes = bottom - top - if self.chart_off { 0. } else { DOCK + GAP };
        // Each extra pixel funds at most one pixel of dock. Never subtract
        // an entire drawer at a breakpoint. Keep 112px plus rounding slack.
        let reserved = if self.drawer {
            (self.height - MIN_H).clamp(0., DRAWER_MAX)
        } else {
            0.
        };
        let lane_h = row_height(lanes - reserved, n);
        let (drawer_mode, drawer_rect) = if !self.drawer {
            (DrawerMode::Closed, BoxPx::default())
        } else if reserved < 96. {
            (
                DrawerMode::Local,
                BoxPx {
                    x: nav_w + card_w + left,
                    y: bottom - DOCK - GAP - DRAWER_MAX,
                    w: plot_w,
                    h: DRAWER_MAX,
                },
            )
        } else {
            (
                DrawerMode::Docked,
                BoxPx {
                    x: nav_w,
                    y: bottom - reserved,
                    w: self.width - nav_w,
                    h: reserved,
                },
            )
        };
        LayoutPlan {
            nav_w,
            hud_w: hud,
            auto_collapsed_nav: preferred > limit,
            card_w,
            lane_h,
            plot_w,
            fader_w,
            drawer_mode,
            drawer_rect,
            reserved,
            card_capacity: Capacity::fit(lane_h),
            popup_rect: self.popup.then_some(BoxPx {
                x: nav_w + CARD_WIDTH + left + 4.,
                y: top + 4.,
                w: 256.,
                h: 208.,
            }),
            tile_h: tile_height(self.pager),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    impl BoxPx {
        fn contains(self, b: Self) -> bool {
            b.x >= self.x
                && b.y >= self.y
                && b.x + b.w <= self.x + self.w + 0.001
                && b.y + b.h <= self.y + self.h + 0.001
        }
        fn intersects(self, b: Self) -> bool {
            b.x < self.x + self.w
                && self.x < b.x + b.w
                && b.y < self.y + self.h
                && self.y < b.y + b.h
        }
    }
    fn input(bits: u8, count: usize) -> LayoutInput {
        LayoutInput {
            width: MIN_W,
            height: MIN_H,
            collapsed: bits & 1 != 0,
            hud: bits & 2 != 0,
            wide_axis: bits & 4 != 0,
            drawer: bits & 8 != 0,
            banner: bits & 16 != 0,
            pager: bits & 32 != 0,
            popup: bits & 64 != 0,
            count,
            ..Default::default()
        }
    }
    fn verify(i: LayoutInput, p: LayoutPlan) {
        let frame = BoxPx {
            x: 0.,
            y: 0.,
            w: i.width,
            h: i.height,
        };
        let dock = BoxPx {
            x: p.nav_w,
            y: i.height - STATUS_HEIGHT - DOCK - p.reserved + p.local_gap(),
            w: p.card_w,
            h: DOCK,
        };
        let top = TITLE_HEIGHT + if i.banner { BANNER_HEIGHT } else { 0. };
        let cap = p.card_capacity;
        assert!(p.lane_h >= 112. && cap.content_h + 8. <= p.lane_h);
        assert!(cap.content_h >= 104. && cap.content_h <= 390.);
        assert!(frame.contains(dock));
        assert_eq!(
            p.tile_h * 3. + 12. + if i.pager { PAGER + 3. } else { 0. },
            dock.h
        );
        let drawer = p.drawer_rect;
        if i.drawer {
            assert!(frame.contains(drawer) && !drawer.intersects(dock));
            assert!(drawer.h >= 96.);
            if p.drawer_mode == DrawerMode::Local {
                assert!(drawer.x >= p.nav_w + CARD_WIDTH + GAUGE + axis_width(i.wide_axis));
                assert!(drawer.y + drawer.h <= dock.y);
                assert_eq!(drawer.w, p.plot_w);
            }
        }
        if let Some(menu) = p.popup_rect {
            assert!(frame.contains(menu) && !menu.intersects(dock) && !menu.intersects(drawer));
        }
        for slot in 0..i.count {
            let card = BoxPx {
                x: p.nav_w,
                y: top + slot as f32 * (p.lane_h + GAP),
                w: CARD_WIDTH,
                h: p.lane_h,
            };
            assert!(frame.contains(card) && !card.intersects(dock) && !card.intersects(drawer));
            assert!(p.popup_rect.is_none_or(|r| !card.intersects(r)));
            let x = card.x + card.w - INSET;
            let y = card.y + (card.h - cap.content_h) / 2.;
            let up = BoxPx {
                x: x - 2. * REORDER,
                y: y + (CORE[0] - REORDER) / 2.,
                w: REORDER,
                h: REORDER,
            };
            let down = BoxPx {
                x: x - REORDER,
                ..up
            };
            let pace = BoxPx {
                x: x - PACE,
                y: y + CORE[..3].iter().sum::<f32>()
                    + (if cap.level == 8 { 8. } else { 0. })
                    + (CORE[3] - PACE_HEIGHT) / 2.,
                w: PACE,
                h: PACE_HEIGHT,
            };
            assert!(card.contains(up) && card.contains(down) && card.contains(pace));
            assert!(!up.intersects(down) && !up.intersects(pace) && !down.intersects(pace));
            assert!(up.w >= 20. && up.h >= 20. && pace.w >= 36. && pace.h >= 20.);
        }
    }
    #[test]
    fn every_height_and_state_preserves_capacity_and_controls() {
        for bits in 0..128 {
            for count in 1..=3 {
                let mut i = input(bits, count);
                let mut prev = i.plan();
                for h in 540..=1440 {
                    i.height = h as f32;
                    let p = i.plan();
                    verify(i, p);
                    assert!(
                        p.lane_h >= prev.lane_h
                            && p.card_capacity.level >= prev.card_capacity.level
                    );
                    prev = p;
                }
            }
        }
    }
    #[test]
    fn width_sweep_preserves_plot_and_faders() {
        for bits in 0..16 {
            for nav in [None, Some(48.), Some(63.5), Some(96.), Some(112.)] {
                let mut i = input(bits, 3);
                i.animated_nav = nav;
                i.overlay = bits & 8 != 0;
                let mut prev = i.plan();
                for w in 1024..=2560 {
                    i.width = w as f32;
                    let p = i.plan();
                    assert_eq!(p.card_w, 224.);
                    assert!(p.plot_w >= 510. && p.fader_w >= 556.);
                    assert!(p.plot_w >= prev.plot_w && p.fader_w >= prev.fader_w);
                    prev = p;
                }
            }
        }
    }
    #[test]
    fn minimum_and_former_dock_cliffs() {
        let mut i = input(126, 3);
        let p = i.plan();
        assert_eq!((p.nav_w, p.plot_w, p.fader_w), (48., 510., 556.));
        assert!(p.auto_collapsed_nav);
        assert_eq!(p.lane_h, 340. / 3.);
        assert_eq!(p.drawer_mode, DrawerMode::Local);
        verify(i, p);
        i.width = 1057.;
        assert_eq!(i.plan().nav_w, SLIM);
        i.width = 1122.;
        assert!(!i.plan().auto_collapsed_nav);
        assert_eq!(i.plan().nav_w, 112.);
        for (banner, h) in [(false, 759.), (true, 803.), (true, 635.), (false, 671.)] {
            i.banner = banner;
            i.height = h;
            let before = i.plan();
            i.height += 1.;
            let after = i.plan();
            assert!((0.0..=0.334).contains(&(after.lane_h - before.lane_h)));
        }
    }
    #[test]
    fn exact_prefix_thresholds() {
        assert_eq!(CORE.iter().sum::<f32>(), COST[0]);
        let mut used = 0.;
        for (level, cost) in COST.into_iter().enumerate() {
            used += cost;
            let c = Capacity::fit(used + 8.);
            assert_eq!((c.level, c.content_h), (level, used));
            assert_eq!(Capacity::fit(used + 7.99).content_h, used - cost);
        }
        assert_eq!(Capacity::fit(1024.).content_h, 378.);
    }
}
