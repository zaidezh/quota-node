use super::*;
use crate::taskbar::{
    CompressionTier,
    layout::resolve,
    render::{Geometry, RenderCache},
};

const WIDTHS: [[i32; 5]; 2] = [[510, 390, 200, 108, 48], [390, 216, 170, 88, 72]];
const HEIGHTS: [[i32; 5]; 2] = [[46, 42, 42, 42, 42], [38; 5]];

// GPUI accepts encoded images. Wrap the native top-down BGRA in a BITMAPV4HEADER
// with explicit alpha masks and convert premultiplied channels to straight alpha.
fn preview_bitmap(g: Geometry, pixels: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; 122];
    bytes[..2].copy_from_slice(b"BM");
    for (offset, value) in [
        (2, 122 + pixels.len() as u32),
        (10, 122),
        (14, 108),
        (18, g.width as u32),
        (22, (-g.height) as u32),
        (26, 1 | (32 << 16)),
        (30, 3),
        (54, 0xff0000),
        (58, 0xff00),
        (62, 0xff),
        (66, 0xff000000),
        (70, 0x73524742),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes.extend_from_slice(pixels);
    for p in bytes[122..].chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a) as u8;
            }
        }
    }
    bytes
}

fn preview_images(s: &TaskbarSnapshot, dpi: u32) -> Vec<Arc<Image>> {
    let mut cache = RenderCache::default();
    let mut images = Vec::new();
    for (i, style) in [TaskbarStyle::ClassicCard, TaskbarStyle::PureTextEco]
        .into_iter()
        .enumerate()
    {
        for (width, height) in WIDTHS[i].into_iter().zip(HEIGHTS[i]) {
            let scale = dpi as f32 / 96.;
            let width = (width as f32 * scale).round() as i32;
            let height = (height as f32 * scale).round() as i32;
            let g = Geometry {
                width,
                height,
                dpi,
                style,
                light: false,
                tier: resolve(width, scale, style, CompressionTier::Auto),
            };
            cache.render_frame(s, 1, g);
            let data = preview_bitmap(g, &cache.pixels);
            images.push(Arc::new(Image::from_bytes(ImageFormat::Bmp, data)));
        }
    }
    images
}

impl QuotaGpuiApp {
    fn preview_snapshot(&self) -> TaskbarSnapshot {
        let mut s = self.taskbar_snapshot();
        if !s.online
            || s.pools
                .iter()
                .all(|p| p.rem_pct.is_none() && p.credits.is_none())
        {
            s.online = true;
            s.online_peers = 1;
            s.total_flights = 6;
            for (i, p) in s.pools.iter_mut().enumerate() {
                *p = PoolReading {
                    label: p.label.clone(),
                    short_label: p.short_label.clone(),
                    rem_pct: Some([90.03, 89.59, 0.][i]),
                    rate_live: Some([0.29, 7.37, 0.][i]),
                    pace_ratio: Some([1.6, 1.6, 0.][i]),
                    hours_until_reset: Some([161., 111., 12.][i]),
                    active_count: [2, 4, 0][i],
                    calls_1h: [364, 163, 0][i],
                    active_model_summary: ["2 6.3-as", "4 4neon-", ""][i].into(),
                    window_5h_pct: [None, Some(89.), None][i],
                    ..Default::default()
                };
            }
        }
        if self.radar_preview {
            s.pools[0].unread_forecast = 1;
            s.pools[0].forecast_badge = None;
        }
        s
    }
    pub(super) fn components(&self, scale: f32, cx: &Context<Self>) -> Div {
        let dpi = (scale * 96.).round() as u32;
        let snapshot = self.preview_snapshot();
        let mut cached = self.strip_images.borrow_mut();
        if cached
            .as_ref()
            .is_none_or(|(s, d, _)| *s != snapshot || *d != dpi)
        {
            let images = preview_images(&snapshot, dpi);
            *cached = Some((snapshot, dpi, images));
        }
        let images = &cached.as_ref().unwrap().2;
        let empty = Telemetry::default();
        let t = self.telemetry.as_ref().unwrap_or(&empty);
        col()
            .child(
                card("任务栏与托盘").flex_none().child(
                    row()
                        .flex_wrap()
                        .children(
                            super::settings_index::ITEMS
                                .iter()
                                .filter(|item| {
                                    matches!(
                                        item.id,
                                        "engine"
                                            | "placement"
                                            | "compression_tier"
                                            | "tray_style"
                                            | "floating_bar"
                                            | "floating_click_through"
                                            | "floating_topmost"
                                    )
                                })
                                .enumerate()
                                .map(|(i, item)| {
                                    row().gap(px(5.)).child(item.title).child(self.controls(
                                        item,
                                        t,
                                        310 + i * 12,
                                        cx,
                                    ))
                                }),
                        )
                        .child(self.button(
                            395,
                            "预览预告高亮",
                            self.radar_preview,
                            Choice::RadarPreview,
                            cx,
                        )),
                ),
            )
            .child(row().flex_wrap().children([0, 1].map(|i| {
                card(if i == 0 {
                    "原版液态卡片"
                } else {
                    "纯文字极简省电风 T3"
                })
                .min_w(px((WIDTHS[i][0] + 32) as f32))
                .when(self.preview == i, |d| d.border_color(rgb(ACCENT)))
                .children(
                    ["详细", "紧凑", "堆叠", "迷你", "图标"]
                        .into_iter()
                        .zip(WIDTHS[i])
                        .enumerate()
                        .map(|(j, (name, width))| {
                            col()
                                .py(px(6.))
                                .child(
                                    div()
                                        .text_color(rgb(MUTED))
                                        .child(format!("{name}   {width} px")),
                                )
                                .child(
                                    img(images[i * WIDTHS[i].len() + j].clone())
                                        .w(px(width as f32))
                                        .h(px(HEIGHTS[i][j] as f32))
                                        .flex_none(),
                                )
                        }),
                )
            })))
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, HEIGHTS, SvgRenderer, TaskbarSnapshot, WIDTHS, preview_images};
    #[test]
    fn native_preview_roundtrips_bgra_and_alpha() {
        let s = TaskbarSnapshot::default();
        let svg = SvgRenderer::new(Arc::new(()));
        for (i, image) in preview_images(&s, 96).iter().enumerate() {
            let decoded = image.to_image_data(svg.clone()).unwrap();
            let bytes = decoded.as_bytes(0).unwrap();
            assert_eq!(
                bytes.len(),
                WIDTHS[i / 5][i % 5] as usize * HEIGHTS[i / 5][i % 5] as usize * 4
            );
            assert_eq!(&bytes[..4], &[0, 0, 0, 1]);
            if i < 4 {
                let w = WIDTHS[0][i] as usize;
                let gap = w - [26, 24, 22, 20][i] - 1;
                assert_eq!(bytes[(w * 20 + gap) * 4 + 3], 1);
            }
        }
    }

    #[test]
    fn previews_use_native_dpi_and_all_card_tiers() {
        use crate::taskbar::{
            CompressionTier, TaskbarStyle,
            layout::{ResolvedTier::*, resolve},
        };
        assert_eq!(
            WIDTHS[0].map(|w| resolve(w, 1., TaskbarStyle::ClassicCard, CompressionTier::Auto)),
            [Wide, Medium, Narrow, Mini, Minimal]
        );
        let images = preview_images(&TaskbarSnapshot::default(), 144);
        assert_eq!(images.len(), 10);
        let decoded = images[0]
            .to_image_data(SvgRenderer::new(Arc::new(())))
            .unwrap();
        assert_eq!(decoded.as_bytes(0).unwrap().len(), 765 * 69 * 4);
    }
}
