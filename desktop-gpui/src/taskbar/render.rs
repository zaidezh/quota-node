use super::{layout::*, *};
use std::{collections::HashMap, ffi::c_void, ptr::null_mut};
use windows::{
    Win32::Graphics::DirectWrite::*,
    core::{BOOL, IUnknown, Interface, PCWSTR, Ref, Result, implement, w},
};
use windows_sys::Win32::Graphics::Gdi::*;

#[derive(Default)]
struct Mask {
    w: usize,
    h: usize,
    alpha: Vec<u8>,
}
#[implement(IDWriteTextRenderer)]
struct Rasterizer {
    factory: IDWriteFactory3,
    lut: [u8; 256],
}
impl IDWritePixelSnapping_Impl for Rasterizer_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const c_void) -> Result<BOOL> {
        Ok(false.into())
    }
    fn GetCurrentTransform(&self, _: *const c_void, out: *mut DWRITE_MATRIX) -> Result<()> {
        unsafe {
            *out = DWRITE_MATRIX {
                m11: 1.,
                m22: 1.,
                ..Default::default()
            }
        };
        Ok(())
    }
    fn GetPixelsPerDip(&self, _: *const c_void) -> Result<f32> {
        Ok(1.)
    }
}
impl IDWriteTextRenderer_Impl for Rasterizer_Impl {
    fn DrawGlyphRun(
        &self,
        ctx: *const c_void,
        x: f32,
        y: f32,
        mode: DWRITE_MEASURING_MODE,
        run: *const DWRITE_GLYPH_RUN,
        _: *const DWRITE_GLYPH_RUN_DESCRIPTION,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        // Draw is synchronous. The context belongs exclusively to this layout invocation.
        unsafe {
            let mask = &mut *ctx.cast_mut().cast::<Mask>();
            let analysis = self.factory.CreateGlyphRunAnalysis(
                run,
                None,
                DWRITE_RENDERING_MODE1_NATURAL_SYMMETRIC,
                mode,
                DWRITE_GRID_FIT_MODE_DEFAULT,
                DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                x,
                y,
            )?;
            let texture = DWRITE_TEXTURE_ALIASED_1x1;
            let bounds = analysis.GetAlphaTextureBounds(texture)?;
            let width = (bounds.right - bounds.left) as usize;
            let mut bytes = vec![0; width * (bounds.bottom - bounds.top) as usize];
            if bytes.is_empty() {
                return Ok(());
            }
            analysis.CreateAlphaTexture(texture, &bounds, &mut bytes)?;
            for (i, a) in bytes.into_iter().enumerate() {
                let x = (bounds.left + (i % width) as i32) as usize;
                let y = (bounds.top + (i / width) as i32) as usize;
                if x < mask.w && y < mask.h {
                    let dst = &mut mask.alpha[y * mask.w + x];
                    *dst = (*dst).max(self.lut[a as usize]);
                }
            }
            Ok(())
        }
    }
    fn DrawUnderline(
        &self,
        _: *const c_void,
        _: f32,
        _: f32,
        _: *const DWRITE_UNDERLINE,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }
    fn DrawStrikethrough(
        &self,
        _: *const c_void,
        _: f32,
        _: f32,
        _: *const DWRITE_STRIKETHROUGH,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }
    fn DrawInlineObject(
        &self,
        _: *const c_void,
        _: f32,
        _: f32,
        _: Ref<IDWriteInlineObject>,
        _: BOOL,
        _: BOOL,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }
}
struct TextEngine {
    factory: IDWriteFactory,
    renderer: IDWriteTextRenderer,
    font: PCWSTR,
    typography: IDWriteTypography,
}
impl TextEngine {
    fn new() -> Result<Self> {
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let params: IDWriteRenderingParams1 = factory.CreateRenderingParams()?.cast()?;
            let gamma = params.GetGamma().clamp(1., 2.4);
            let contrast = params.GetGrayscaleEnhancedContrast().min(1.);
            let lut = std::array::from_fn(|i| {
                let a = (i as f32 / 255.).powf(1. / gamma.sqrt());
                (255. * a * (1. + contrast * (1. - a))).round() as u8
            });
            let renderer = Rasterizer {
                factory: factory.cast()?,
                lut,
            }
            .into();
            let mut fonts = None;
            factory.GetSystemFontCollection(&mut fonts, false)?;
            let mut found = BOOL(0);
            let variable = w!("Segoe UI Variable Text");
            if let Some(fonts) = fonts {
                fonts.FindFamilyName(variable, &mut 0, &mut found)?;
            }
            let typography = factory.CreateTypography()?;
            typography.AddFontFeature(DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                parameter: 1,
            })?;
            Ok(Self {
                factory,
                renderer,
                font: if found.as_bool() {
                    variable
                } else {
                    w!("Segoe UI")
                },
                typography,
            })
        }
    }
    fn mask(&self, s: &str, size: f32, weight: i32) -> Result<Mask> {
        unsafe {
            let fmt = self.factory.CreateTextFormat(
                self.font,
                None,
                DWRITE_FONT_WEIGHT(weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("zh-CN"),
            )?;
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let text: Vec<_> = s.encode_utf16().collect();
            let layout = self.factory.CreateTextLayout(&text, &fmt, 8192., 512.)?;
            layout.SetTypography(
                &self.typography,
                DWRITE_TEXT_RANGE {
                    startPosition: 0,
                    length: text.len() as u32,
                },
            )?;
            // Tailwind tracking-tight on the quota hero and local burn rate.
            if (weight == 700 && (s.ends_with('%') || s.ends_with("cr")))
                || (weight == 600 && (s.starts_with('-') || s.starts_with("0.")))
            {
                let spaced: IDWriteTextLayout1 = layout.cast()?;
                spaced.SetCharacterSpacing(
                    0.,
                    -0.025 * size,
                    0.,
                    DWRITE_TEXT_RANGE {
                        startPosition: 0,
                        length: text.len() as u32,
                    },
                )?;
            }
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            let w = metrics.width.ceil() as usize + 2;
            let h = metrics.height.ceil() as usize + 2;
            let mut mask = Mask {
                w,
                h,
                alpha: vec![0; w * h],
            };
            layout.Draw(Some((&raw mut mask).cast()), &self.renderer, 1., 1.)?;
            Ok(mask)
        }
    }
}

// Fallback uses a monochrome intensity mask, never ClearType on transparent pixels.
fn gdi_mask(s: &str, size: i32, weight: i32) -> Mask {
    unsafe {
        let text: Vec<_> = s.encode_utf16().collect();
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return Mask::default();
        }
        let font = CreateFontW(
            -size,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET.into(),
            0,
            0,
            ANTIALIASED_QUALITY.into(),
            0,
            windows_sys::w!("Segoe UI"),
        );
        let prev = SelectObject(dc, font);
        let mut extent = std::mem::zeroed();
        GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut extent);
        let mut mask = Mask::default();
        if let Some(dib) = super::win32_bar::LayeredSurface::new(extent.cx + 2, extent.cy + 2) {
            SelectObject(dc, prev);
            let old = SelectObject(dib.dc, font);
            SetTextColor(dib.dc, 0xffffff);
            SetBkColor(dib.dc, 0);
            TextOutW(dib.dc, 1, 1, text.as_ptr(), text.len() as i32);
            GdiFlush();
            mask = Mask {
                w: dib.w as usize,
                h: dib.h as usize,
                alpha: dib.bytes().chunks_exact(4).map(|p| p[0]).collect(),
            };
            SelectObject(dib.dc, old);
        }
        DeleteDC(dc);
        DeleteObject(font);
        mask
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub width: i32,
    pub height: i32,
    pub dpi: u32,
    pub light: bool,
    pub style: TaskbarStyle,
    pub tier: ResolvedTier,
}
#[derive(PartialEq, Eq)]
struct Cell {
    label: String,
    value: String,
    rate: String,
    marker: &'static str,
    pct: Option<u8>,
    liquid: Option<Liquid>,
}
#[derive(PartialEq, Eq)]
struct DisplayKey {
    geo: Geometry,
    cells: Vec<Cell>,
    flights: usize,
    peers: bool,
    health: bool,
    online: bool,
}
fn short_title(title: &str, mini: bool) -> String {
    let title = title.trim();
    match title.to_ascii_lowercase().as_str() {
        "openai pro" | "openai" => if mini { "G" } else { "GPT" }.into(),
        "google ultra" | "google" => if mini { "M" } else { "Gemini" }.into(),
        "claude" => if mini { "C" } else { "Claude" }.into(),
        _ => title
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .chars()
            .take(if mini { 2 } else { 7 })
            .collect(),
    }
}
impl DisplayKey {
    fn new(s: &TaskbarSnapshot, geo: Geometry) -> Self {
        use ResolvedTier::*;
        let card = geo.style == TaskbarStyle::ClassicCard;
        let mut cells = vec![];
        for (i, p) in s.pools.iter().enumerate() {
            if geo.tier == Hidden || (!card && geo.tier == Minimal && i != worst(s)) {
                continue;
            }
            let label = match geo.tier {
                Wide => p
                    .label
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(24)
                    .collect(),
                Medium | Narrow if card => short_title(&p.label, false),
                Mini if card && geo.width * 96 >= 98 * geo.dpi as i32 => {
                    short_title(&p.label, true)
                }
                Medium => p.short_label.chars().take(1).collect(),
                _ => String::new(),
            };
            let mut liquid = card.then(|| Liquid::new(p, i, geo.tier));
            let rate = if let Some(l) = &mut liquid {
                // Keep fields absent from compressed rows out of the display key.
                if matches!(geo.tier, Mini | Minimal)
                    || geo.tier == Narrow && geo.width < geo.px(194.)
                {
                    l.burn = IDLE;
                    l.reset.clear();
                    l.remote.clear();
                    if geo.tier == Minimal {
                        l.active = false;
                    }
                    String::new()
                } else {
                    let result = l.rate(p, geo.tier);
                    if geo.tier != Wide {
                        l.remote.clear();
                    }
                    if geo.tier == Narrow {
                        l.reset.clear();
                    }
                    result
                }
            } else if geo.tier == Wide {
                p.rate_live.map(|v| format!("{v:.1}/h")).unwrap_or_default()
            } else if geo.tier == Minimal {
                "+2".into()
            } else {
                String::new()
            };
            cells.push(Cell {
                label,
                liquid,
                rate,
                value: if card { hero(p, geo.tier) } else { value(p) },
                marker: marker(p),
                pct: p.rem_pct.map(|v| v.round().clamp(0., 100.) as u8),
            });
        }
        Self {
            geo,
            cells,
            flights: if card { s.total_flights } else { 0 },
            peers: card && s.online_peers > 0,
            health: health(s),
            online: s.online,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum RenderOutcome {
    InvalidSize,
    Changed,
    Unchanged,
}
pub(super) fn bgra_len(w: i32, h: i32) -> Option<usize> {
    if w <= 0 || h <= 0 {
        return None;
    }
    Some(w.checked_mul(h)?.checked_mul(4)? as usize)
}

pub struct RenderCache {
    fast: Option<(u64, Geometry)>,
    key: Option<DisplayKey>,
    pub pixels: Vec<u8>,
    scratch: Vec<u8>,
    text: Option<TextEngine>,
    masks: HashMap<(String, i32, i32), Mask>,
    pub redraw_count: u64,
    #[cfg(test)]
    fallback_count: usize,
}
impl Default for RenderCache {
    fn default() -> Self {
        Self {
            fast: None,
            key: None,
            pixels: vec![],
            scratch: vec![],
            text: TextEngine::new().ok(),
            masks: HashMap::new(),
            redraw_count: 0,
            #[cfg(test)]
            fallback_count: 0,
        }
    }
}
pub fn semantic(pct: Option<u8>, light: bool) -> u32 {
    match (pct, light) {
        (Some(0..=15), true) => 0xc42b1c,
        (Some(0..=15), false) => 0xff6b6b,
        (Some(16..=40), true) => 0xa05c00,
        (Some(16..=40), false) => 0xf4b446,
        (Some(41..=70), true) => 0x007953,
        (Some(41..=70), false) => 0x60e0ab,
        (_, true) => 0x1268be,
        (_, false) => 0x79c1ff,
    }
}
fn blend(p: &mut [u8], rgb: u32, a: u8) {
    for (v, c) in p
        .iter_mut()
        .zip([rgb as u8, (rgb >> 8) as u8, (rgb >> 16) as u8, 255])
    {
        *v = ((c as u32 * a as u32 + *v as u32 * (255 - a as u32) + 127) / 255) as u8;
    }
}
fn rounded(x: i32, y: i32, w: i32, h: i32, r: i32) -> bool {
    if x < 0 || y < 0 || x >= w || y >= h {
        return false;
    }
    let dx = (r - x.min(w - 1 - x)).max(0);
    let dy = (r - y.min(h - 1 - y)).max(0);
    dx * dx + dy * dy <= r * r
}
impl RenderCache {
    pub(super) fn hover(&mut self, tip: &[u16], dpi: u32, light: bool) -> (i32, i32) {
        let size = (14 * dpi / 96) as i32;
        let pad = size as usize;
        let text = String::from_utf16_lossy(tip);
        let masks: Vec<_> = text
            .lines()
            .take(6)
            .map(|line| {
                self.text
                    .as_ref()
                    .and_then(|t| t.mask(line, size as f32, 500).ok())
                    .unwrap_or_else(|| gdi_mask(line, size, 500))
            })
            .collect();
        let w = masks.iter().map(|m| m.w).max().unwrap_or(0).min(24 * pad) + 2 * pad;
        let h = masks.iter().map(|m| m.h + 4).sum::<usize>() + 2 * pad;
        let Some(len) = i32::try_from(w)
            .ok()
            .zip(i32::try_from(h).ok())
            .and_then(|(w, h)| bgra_len(w, h))
        else {
            return (0, 0);
        };
        self.pixels.clear();
        self.pixels.resize(len, 0);
        for (i, p) in self.pixels.chunks_exact_mut(4).enumerate() {
            if rounded((i % w) as i32, (i / w) as i32, w as i32, h as i32, 10) {
                blend(p, if light { 0xf7f8fa } else { 0x19202a }, 248);
            }
        }
        let mut y = pad;
        for mask in masks {
            let width = mask.w.min(w - 2 * pad);
            for row in 0..mask.h {
                for col in 0..width {
                    let offset = ((y + row) * w + pad + col) * 4;
                    blend(
                        &mut self.pixels[offset..offset + 4],
                        if light { 0x151a20 } else { 0xffffff },
                        mask.coverage(col, row, width, mask.h),
                    );
                }
            }
            y += mask.h + 4;
        }
        (w as i32, h as i32)
    }
    pub fn render_frame(
        &mut self,
        s: &TaskbarSnapshot,
        revision: u64,
        g: Geometry,
    ) -> RenderOutcome {
        if self.fast == Some((revision, g)) {
            return RenderOutcome::Unchanged;
        }
        let Some(len) = bgra_len(g.width, g.height) else {
            return RenderOutcome::InvalidSize;
        };
        self.fast = Some((revision, g));
        let key = DisplayKey::new(s, g);
        if self.key.as_ref() == Some(&key) {
            return RenderOutcome::Unchanged;
        }
        self.render_to_bgra(&key, len);
        self.key = Some(key);
        if self.scratch == self.pixels {
            return RenderOutcome::Unchanged;
        }
        std::mem::swap(&mut self.pixels, &mut self.scratch);
        self.redraw_count += 1;
        RenderOutcome::Changed
    }
    fn render_to_bgra(&mut self, key: &DisplayKey, len: usize) {
        let g = key.geo;
        self.scratch.resize(len, 0);
        for p in self.scratch.chunks_exact_mut(4) {
            p.copy_from_slice(&[0, 0, 0, 1])
        }
        if self.masks.len() > 250 {
            self.masks.clear();
        }
        if !key.cells.is_empty() {
            if g.style == TaskbarStyle::ClassicCard {
                self.paint_card(key);
            } else {
                self.paint_eco(key);
            }
        }
        if key.health {
            for y in 0..4.min(g.height) {
                for x in g.width.saturating_sub(4).max(0)..g.width {
                    if (x == g.width - 4 || x == g.width - 1) && (y == 0 || y == 3) {
                        continue;
                    }
                    let p = ((y * g.width + x) * 4) as usize;
                    blend(&mut self.scratch[p..p + 4], 0xff9800, 255);
                }
            }
        }
    }
    fn ensure_mask(&mut self, k: &(String, i32, i32)) {
        if !self.masks.contains_key(k) {
            let mask = self
                .text
                .as_ref()
                .and_then(|t| t.mask(&k.0, k.1 as f32 / 64., k.2).ok())
                .unwrap_or_else(|| {
                    #[cfg(test)]
                    {
                        self.fallback_count += 1;
                    }
                    gdi_mask(&k.0, (k.1 + 32) / 64, k.2)
                });
            self.masks.insert(k.clone(), mask);
        }
    }
    fn paint_eco(&mut self, key: &DisplayKey) {
        let g = key.geo;
        let n = key.cells.len() as i32;
        let scale = g.dpi as f32 / 96.;
        let size = (13. * scale).round().min(g.height as f32 * 0.68) as i32;
        let ink = if g.light { 0x191c21 } else { 0xf2f5fa };
        let vertical = g.height > g.width;
        for (i, c) in key.cells.iter().enumerate() {
            let (x0, y0, w, h) = if vertical {
                let top = g.height * i as i32 / n;
                (0, top, g.width, g.height * (i as i32 + 1) / n - top)
            } else {
                let left = g.width * i as i32 / n;
                (left, 0, g.width * (i as i32 + 1) / n - left, g.height)
            };
            let color = semantic(c.pct, g.light);
            let accent = if c.marker == "✓" {
                if g.light { 0x007553 } else { 0x6ee7b7 }
            } else if c.marker == "↻" {
                if g.light { 0x006a88 } else { 0x46ebff }
            } else if g.light {
                0xa35400
            } else {
                0xffbf37
            };
            let marker = if c.marker == "⚡" && g.tier == ResolvedTier::Wide {
                "⚡预告"
            } else {
                c.marker
            };
            let val = if !key.online {
                0x909398
            } else if c.pct.is_some_and(|v| v <= 40) {
                color
            } else {
                ink
            };
            let parts = [
                (marker, accent, 255, 400),
                (&*c.label, ink, 192, 400),
                (&*c.value, val, 255, 500),
                (&*c.rate, ink, 205, 400),
            ];

            let mut runs = vec![];
            for (s, color, a, weight) in parts {
                if s.is_empty() {
                    continue;
                }
                let k = (
                    s.into(),
                    64 * if s == c.rate && g.tier == ResolvedTier::Wide {
                        size * 4 / 5
                    } else {
                        size
                    },
                    weight,
                );
                self.ensure_mask(&k);
                runs.push((k, color, a));
            }
            // Fit complete runs, including fallback glyphs. Never crop a trailing digit.
            let total: usize = runs.iter().map(|(k, _, _)| self.masks[k].w + 1).sum();
            let pad = 2;
            let available = (w - 2 * pad).max(1) as usize;
            let mut x = x0 + w - pad - total.min(available) as i32;
            for (k, color, a) in runs {
                let m = &self.masks[&k];
                let width = if total > available {
                    (m.w * available / total).max(1)
                } else {
                    m.w
                };
                let height = m.h.min(h as usize);
                for row in 0..height {
                    for col in 0..width {
                        let coverage = m.coverage(col, row, width, height);
                        let y = y0 + (h - height as i32) / 2 + row as i32;
                        let offset = ((y * g.width + x + col as i32) * 4) as usize;
                        blend(
                            &mut self.scratch[offset..offset + 4],
                            color,
                            (coverage as u32 * a / 255) as u8,
                        )
                    }
                }
                x += width as i32 + i32::from(total <= available);
            }
        }
    }
}

const AMBER: u32 = 0xfde68a;
const GREEN: u32 = 0x34d399;
const WHITE: u32 = 0xffffff;
const RESET: u32 = 0xb4c2d8;
const IDLE: u32 = 0x9aa7bf;
const VIOLET: u32 = 0xc4b5fd;

fn countdown(hours: Option<f64>) -> String {
    let Some(t) = hours.filter(|v| v.is_finite() && *v > 0.) else {
        return "—".into();
    };
    let h = t as u64;
    if h >= 24 {
        format!("{}d{}h", h / 24, h % 24)
    } else if h > 0 {
        format!("{h}h")
    } else {
        format!("{:.0}m", (60. * t).round().max(1.))
    }
}

#[derive(PartialEq, Eq)]
struct Liquid {
    colors: (u32, u32, u32, u32),
    credits: bool,
    reset: String,
    burn: u32,
    active: bool,
    level: u16,
    remote: String,
    hint: String,
    urgent: bool,
    models: String,
    window: String,
    low_window: bool,
    peers: String,
}
fn rate_num(v: f64) -> String {
    if v < 0.005 {
        "0.00".into()
    } else if v >= 100. {
        format!("-{v:.0}")
    } else if v >= 10. {
        format!("-{v:.1}")
    } else {
        format!("-{v:.2}")
    }
}
fn hero(p: &PoolReading, tier: ResolvedTier) -> String {
    use ResolvedTier::*;
    if tier == Minimal {
        return String::new();
    }
    if p.credits_mode {
        let Some(v) = p.credits.filter(|v| v.is_finite()) else {
            return "--cr".into();
        };
        let v = v.max(0.);
        if v >= 100. {
            return format!("{}cr", v.round());
        }
        if v >= 10. {
            return format!("{:.1}cr", (v * 10.).round() / 10.);
        }
        return format!("{:.2}cr", (v * 100.).round() / 100.);
    }
    let Some(v) = p.rem_pct.filter(|v| v.is_finite()) else {
        return match tier {
            Mini => "--%",
            Narrow => "--.-%",
            _ => "--.--%",
        }
        .into();
    };
    let v = v.clamp(0., 100.);
    match tier {
        Mini => format!("{}%", v.round()),
        Narrow => format!("{v:.1}%"),
        _ => format!("{v:.2}%"),
    }
}
impl Liquid {
    fn new(p: &PoolReading, i: usize, tier: ResolvedTier) -> Self {
        use ResolvedTier::*;
        let colors = match (p.credits_mode, i) {
            (true, _) => (0x2c2214, 0x7a5218, 0xf59e0b, 0xf59e0b),
            (_, 0) => (0x1e304f, 0x254d8a, 0x60a5fa, 0x3b82f6),
            (_, 1) => (0x183834, 0x1a5c4d, GREEN, 0x10b981),
            _ => (0x342922, 0x6b4a20, 0xfbbf24, 0xf59e0b),
        };
        let credits = p.credits_mode;
        let level = if credits {
            match p.credits.filter(|v| v.is_finite() && *v > 0.) {
                Some(v) if tier == Minimal => {
                    (((v + 1.).log10() / 5001f64.log10() * 100.)
                        .round()
                        .clamp(12., 100.) as u16)
                        * 100
                }
                Some(_) => 10000,
                None => 0,
            }
        } else {
            let pct = p.rem_pct.unwrap_or_default().clamp(0., 100.);
            ((pct * 100.).round() as u16).max(u16::from(tier == Minimal && pct > 0.))
        };
        let pace = p.pace_ratio.unwrap_or_default();
        let burn = if !p
            .rate_live
            .is_some_and(|v| v.is_finite() && v >= if credits { 0.05 } else { 0.005 })
        {
            IDLE
        } else if pace >= 1.55 {
            0xfda4af
        } else if pace >= 1.15 {
            AMBER
        } else {
            0xa5f3fc
        };
        let detailed = tier == Wide;
        let urgent = p
            .alert_tag
            .as_deref()
            .filter(|s| detailed && !s.is_empty() && !s.starts_with("5h "));
        let hint = if let Some(t) = urgent {
            t.chars().take(16).collect()
        } else if detailed && p.calls_1h > 0 {
            format!("{}次", p.calls_1h)
        } else {
            String::new()
        };
        let window = p.window_5h_pct.filter(|v| detailed && *v < 99.9);
        let total = p.active_count.saturating_add(p.peer_active_count);
        let remote = if credits {
            String::new()
        } else if let Some(v) = p.rate_remote.filter(|v| v.is_finite() && *v >= 0.005) {
            if detailed {
                format!("☁{}", rate_num(v))
            } else {
                format!("☁-{v:.1}")
            }
        } else if p.peer_in_flight {
            "☁···".into()
        } else {
            String::new()
        };
        Self {
            colors,
            credits,
            level,
            reset: countdown(p.hours_until_reset),
            burn,
            active: total > 0,
            remote,
            hint,
            urgent: urgent.is_some(),
            models: if !detailed {
                String::new()
            } else if total == 0 {
                "空闲".into()
            } else if p.active_model_summary.is_empty() {
                total.to_string()
            } else {
                p.active_model_summary
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(48)
                    .collect()
            },
            window: window
                .map(|v| format!("5h {}%", v.round()))
                .unwrap_or_default(),
            low_window: window.is_some_and(|v| v < 75.),
            peers: if detailed && p.peer_active_count > 0 {
                format!("☁{}", p.peer_active_count)
            } else {
                String::new()
            },
        }
    }
    fn rate(&mut self, p: &PoolReading, tier: ResolvedTier) -> String {
        use ResolvedTier::*;
        let v = p.rate_live.filter(|v| v.is_finite()).unwrap_or_default();
        if self.burn == IDLE {
            if p.in_flight > 0 || self.credits && p.peer_in_flight {
                self.burn = 0x67e8f9;
                return "···".into();
            }
            if tier != Wide && !self.remote.is_empty() {
                self.burn = VIOLET;
                return self.remote.clone();
            }
            if tier == Narrow {
                self.burn = RESET;
                return self.reset.clone();
            }
        }
        if self.credits {
            let n = if v < 0.05 {
                "0".into()
            } else if v >= 10000. {
                format!("-{:.1}k", (v / 100.).round() / 10.)
            } else if v >= 10. {
                format!("-{}", v.round())
            } else {
                format!("-{:.1}", (v * 10.).round() / 10.)
            };
            return format!("{n}cr{}", if tier == Wide { "/h" } else { "" });
        }
        match tier {
            Wide if self.remote.is_empty() => format!("{}/h", rate_num(v)),
            Medium if v >= 0.005 => format!("-{v:.2}"),
            Narrow => format!("-{v:.1}"),
            _ => rate_num(v),
        }
    }

    // Distances are in logical pixels. Interpolate the gradient in premultiplied color.
    fn shade(&self, p: &mut [u8], x: f32, w: f32, y: f32, h: f32) {
        let (base, fill, edge, _) = self.colors;
        blend(p, base, 204);
        let pct = self.level as f32 / 10000.;
        let distance = w * (pct + 0.04).min(1.) - x;
        if pct >= 0.98 {
            if self.credits {
                let t = x / w;
                if t < 0.75 {
                    blend(p, fill, (216. - 64. * t) as u8);
                } else {
                    gradient(p, fill, 168., edge, 85., (t - 0.75) * 4.);
                }
            } else {
                blend(p, fill, 255);
            }
        } else if distance >= 22. {
            blend(p, fill, 255);
        } else if distance > 8. {
            gradient(p, edge, 68., fill, 255., (distance - 8.) / 14.);
        } else if distance > 0. {
            blend(p, edge, (68. * distance / 8.).round() as u8);
        }
        let dx = x - w * pct;
        let t = y / h;
        if pct > 0.02 && pct < 0.98 && dx.abs() < 13.5 {
            let radius = (dx / 13.).hypot(2. * t - 1.);
            blend(
                p,
                edge,
                (74. * (1. - radius / (0.72 * 2f32.sqrt()))).round() as u8,
            );
        }
        if t < 0.45 {
            blend(p, WHITE, (255. * (0.11 - 0.2 * t)).round() as u8);
        } else {
            gradient(p, WHITE, 5.1, 0, 25.5, (t - 0.45) / 0.55);
        }
        blend(p, WHITE, (35.7 * (1.5 - y).clamp(0., 1.)).round() as u8);
    }
}
fn gradient(p: &mut [u8], a: u32, aa: f32, b: u32, ba: f32, t: f32) {
    let left = aa * (1. - t);
    let right = ba * t;
    for (i, c) in p.iter_mut().enumerate() {
        let channel = |rgb: u32| {
            if i == 3 {
                255.
            } else {
                ((rgb >> (8 * i)) & 255) as f32
            }
        };
        *c = ((channel(a) * left + channel(b) * right + *c as f32 * (255. - left - right)) / 255.)
            .round() as u8;
    }
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
}

impl Geometry {
    fn scale(self) -> f32 {
        self.dpi as f32 / 96.
    }
    fn px(self, v: f32) -> i32 {
        (v * self.scale()).round() as i32
    }
}
impl RenderCache {
    fn ink(
        &mut self,
        g: Geometry,
        r: Rect,
        text: &str,
        size: f32,
        weight: i32,
        color: u32,
        align: Align,
    ) {
        if text.is_empty() || r.w <= 0 || r.h <= 0 {
            return;
        }
        let k = (
            text.to_owned(),
            (size * g.scale() * 64.).round() as i32,
            weight,
        );
        self.ensure_mask(&k);
        let m = &self.masks[&k];
        let w = m.w.min(r.w as usize);
        // DirectWrite includes line leading. Center the ink itself so a stacked
        // 10px lane can display a 9px glyph without scaling the entire line.
        let rows = m.alpha.chunks_exact(m.w.max(1));
        let visible = |row: &[u8]| row.iter().any(|a| *a > 0);
        let Some(first) = rows.clone().position(visible) else {
            return;
        };
        let last = rows.clone().rposition(visible).unwrap();
        let available = r.h;
        let h = (last + 1 - first).min(available as usize);
        let ink_height = last + 1 - first;
        let top = first;
        let spare = r.w - w as i32;
        let x = r.x
            + match align {
                Align::Left => 0,
                Align::Center => spare / 2,
            };
        let y = r.y + (r.h - h as i32) / 2;
        for shadow in [true, false] {
            for row in 0..h {
                for col in 0..w {
                    let sy = y + row as i32 + if shadow { g.px(1.) } else { 0 };
                    let sx = x + col as i32;
                    if !(0..g.height).contains(&sy) || !(0..g.width).contains(&sx) {
                        continue;
                    }
                    let offset = ((sy * g.width + sx) * 4) as usize;
                    let alpha = (row * ink_height / h..(row + 1) * ink_height / h)
                        .map(|sy| m.coverage(col, top + sy, w, m.h))
                        .max()
                        .unwrap_or(0);
                    if shadow {
                        blend(
                            &mut self.scratch[offset..offset + 4],
                            0,
                            ((alpha as u32 * 199 + 127) / 255) as u8,
                        );
                    } else {
                        blend(&mut self.scratch[offset..offset + 4], color, alpha);
                    }
                }
            }
        }
    }

    // Clip to a rounded rectangle once, after compositing its internal layers.
    fn shape(
        &mut self,
        g: Geometry,
        r: Rect,
        radius: f32,
        paint: impl Fn(&mut [u8], f32, f32, f32),
    ) {
        let scale = g.scale();
        let rad = (radius * scale).min(r.w.min(r.h) as f32 * 0.5);
        for y in r.y.max(0)..(r.y + r.h).min(g.height) {
            for x in r.x.max(0)..(r.x + r.w).min(g.width) {
                let u = (x - r.x) as f32 + 0.5;
                let v = (y - r.y) as f32 + 0.5;
                let dx = rad - u.min(r.w as f32 - u);
                let dy = rad - v.min(r.h as f32 - v);
                let d = rad
                    - if dx > 0. && dy > 0. {
                        dx.hypot(dy)
                    } else {
                        dx.max(dy)
                    };
                if d <= -0.5 {
                    continue;
                }
                let index = ((y * g.width + x) * 4) as usize;
                let p = &mut self.scratch[index..index + 4];
                let before = [p[0], p[1], p[2], p[3]];
                paint(p, u / scale, v / scale, d);
                if d < 0.5 {
                    for (c, old) in p.iter_mut().zip(before) {
                        *c = (old as f32 + (*c as f32 - old as f32) * (d + 0.5)).round() as u8;
                    }
                }
            }
        }
    }
    fn shell(&mut self, g: Geometry, r: Rect) {
        let h = r.h as f32 / g.scale();
        self.shape(g, r, 7., |p, _, y, d| {
            // CSS backgrounds tile from the padding box underneath the border.
            let t = ((y - 1.) / (h - 2.).max(1.)).rem_euclid(1.);
            if t < 0.55 {
                gradient(p, 0x303e58, 229.5, 0x222c42, 234.6, t / 0.55);
            } else {
                gradient(p, 0x222c42, 234.6, 0x1a2336, 239.7, (t - 0.55) / 0.45);
            }
            let border = (g.scale() + 0.5 - d).clamp(0., 1.);
            blend(p, 0xbfd4fa, (51. * border).round() as u8);
            if y < 2. {
                blend(p, 0xe2eeff, (56. * (1. - border)).round() as u8);
            }
            if h - y < 2. {
                blend(p, 0, (71. * (1. - border)).round() as u8);
            }
        });
    }
    fn dot(&mut self, g: Geometry, x: i32, y: i32, size: f32, color: u32) {
        let n = g.px(size);
        self.shape(
            g,
            Rect::new(x - n / 2, y - n / 2, n, n),
            size,
            |p, _, _, _| blend(p, color, 255),
        );
    }
    fn chevron(&mut self, g: Geometry, x: i32, y: i32, small: bool) {
        let a = if small { 2.5 } else { 3.5 };
        let b = g.px(5.);
        self.shape(
            g,
            Rect::new(x - b, y - b, 2 * b, 2 * b),
            0.,
            |p, u, v, _| {
                let x = (u - b as f32 / g.scale()).abs();
                let y = v - b as f32 / g.scale() + a * 0.5;
                let t = ((x + y) * 0.5).clamp(0., a);
                let d = (x - t).hypot(y - t);
                blend(
                    p,
                    0x9ca6bc,
                    (255. * (0.5 + (a / 6. - d) * g.scale()).clamp(0., 1.)).round() as u8,
                );
            },
        );
    }
    fn badge(&mut self, g: Geometry, r: Rect, radius: f32, mark: &str) {
        if mark.is_empty() {
            return;
        }
        let color = match mark {
            "⚡" => 0xfcd34d,
            "✓" => 0x6ee7b7,
            _ => 0x67e8f9,
        };
        self.shape(g, r, radius, |p, _, _, d| {
            blend(
                p,
                color,
                (255. * (1.5 * g.scale() + 0.5 - d).clamp(0., 1.)) as u8,
            )
        });
        let n = g.px(11.).min(r.h).min(r.w);
        let badge = Rect::new(r.x, r.y, n, n);
        self.shape(g, badge, 2., |p, _, _, _| blend(p, 0x020617, 255));
        self.ink(g, badge, mark, 9., 700, color, Align::Center);
    }
    fn chamber(&mut self, g: Geometry, r: Rect, c: &Cell, stack: bool) {
        let l = c.liquid.as_ref().unwrap();
        let w = r.w as f32 / g.scale();
        let h = r.h as f32 / g.scale();
        self.shape(g, r, 4., |p, x, y, _| {
            l.shade(p, x, w, y, h);
            if stack {
                blend(
                    p,
                    l.colors.3,
                    (255. * (0.5 + (2.5 - x) * g.scale()).clamp(0., 1.)) as u8,
                );
            }
        });
    }
    // Runs before the split are left aligned, the remainder hug the right edge.
    // Measure with the same DirectWrite masks used for drawing.
    fn line<const N: usize>(
        &mut self,
        g: Geometry,
        r: Rect,
        split: usize,
        runs: &[(&str, f32, i32, u32, f32); N],
    ) {
        let mut widths = [0; N];
        let mut total = 0;
        for (i, &(text, size, weight, _, _)) in runs.iter().enumerate() {
            if text.is_empty() {
                continue;
            }
            let k = (
                text.to_owned(),
                (size * g.scale() * 64.).round() as i32,
                weight,
            );
            self.ensure_mask(&k);
            let gap = if g.tier == ResolvedTier::Narrow
                && i == 1
                && runs.get(2).is_some_and(|run| !run.0.is_empty())
            {
                3.
            } else {
                1.
            };
            widths[i] = self.masks[&k].w as i32 + g.px(gap);
            total += widths[i];
        }
        if total <= 0 || r.w <= 0 {
            return;
        }
        let mut x = r.x;
        for (i, &(text, size, weight, color, baseline)) in runs.iter().enumerate() {
            if i == split {
                x += (r.w - total).max(0);
            }
            let w = widths[i] * r.w.min(total) / total;
            // Masks include a one-pixel margin. Position ink at the CSS content edges.
            let right = i >= split;
            let dx = if right {
                2 + i32::from(matches!(g.tier, ResolvedTier::Medium | ResolvedTier::Wide))
            } else {
                -1
            };
            let dy = g.px(baseline);
            self.ink(
                g,
                Rect::new(x + dx, r.y + dy, w, r.h),
                text,
                size,
                weight,
                color,
                Align::Left,
            );
            x += w;
        }
    }
    fn telemetry(&mut self, g: Geometry, r: Rect, c: &Cell) {
        let l = c.liquid.as_ref().unwrap();
        let wide = g.tier == ResolvedTier::Wide;
        let px = |v| g.px(v);
        let hero_color = if l.credits { AMBER } else { WHITE };
        let lane =
            |center: i32, h: i32, dot: i32| Rect::new(r.x + dot, center - h / 2, r.w - dot, h);
        if wide {
            let third = g.height / 3;
            self.line(
                g,
                lane(third / 2 + px(1.), third, 0),
                1,
                &[
                    (&c.label, 10.5, 600, 0xe6eefc, 1.),
                    (
                        &l.hint,
                        10.,
                        if l.urgent { 600 } else { 500 },
                        if l.urgent { 0xfcd34d } else { 0xa9b7cf },
                        0.,
                    ),
                    (&l.reset, 10., 500, RESET, 0.),
                ],
            );
            self.line(
                g,
                lane(g.height / 2 - px(1.), third, 0),
                2,
                &[
                    (&c.value, 13., 700, hero_color, 0.),
                    (&c.rate, 11.5, 600, l.burn, 1.),
                    (&l.remote, 10.5, 600, VIOLET, 0.),
                ],
            );
            let y = g.height - third / 2 - px(1.);
            if l.active {
                self.dot(g, r.x + px(2.5), y, 5., GREEN);
            }
            let (count, model) = if l.active {
                l.models.split_once(' ').unwrap_or((&l.models, ""))
            } else {
                ("", l.models.as_str())
            };
            self.line(
                g,
                lane(y, third, if l.active { px(7.) } else { 0 }),
                2,
                &[
                    (count, 10.5, 600, 0x6ee7b7, 0.),
                    (
                        model,
                        10.5,
                        500,
                        if l.active { 0xc9d6eb } else { 0x8694ac },
                        0.,
                    ),
                    (
                        &l.window,
                        9.5,
                        600,
                        if l.low_window { 0xfcd34d } else { 0x9ab0ce },
                        -2.,
                    ),
                    (&l.peers, 10., 600, VIOLET, -2.),
                ],
            );
        } else {
            let y = g.height / 2 - px(7.5);
            if l.active {
                self.dot(g, r.x + px(2.), y, 4.5, GREEN);
            }
            self.line(
                g,
                lane(y, px(13.), if l.active { px(7.5) } else { 0 }),
                1,
                &[
                    (&c.label, 10., 600, 0xe6eefc, 1.),
                    (&l.reset, 9.5, 500, RESET, 0.),
                ],
            );
            self.line(
                g,
                lane(g.height / 2 + px(7.), px(14.), 0),
                1,
                &[
                    (&c.value, 12.5, 700, hero_color, 1.),
                    (&c.rate, 10.5, 600, l.burn, 1.),
                ],
            );
        }
    }
    fn stack(&mut self, key: &DisplayKey, r: Rect, mini: bool) {
        let g = key.geo;
        let pad = g.px(if mini { 3. } else { 4. });
        let gap = g.px(if mini { 1.5 } else { 2. });
        let height = r.h - 2 * pad + gap;
        for (i, c) in key.cells.iter().enumerate() {
            let i = i as i32;
            let y = (height * i + 1) / 3;
            let h = (height * (i + 1) + 1) / 3 - y - gap;
            let row = Rect::new(r.x + pad, r.y + pad + y, r.w - pad * 2, h);
            self.chamber(g, row, c, true);
            let l = c.liquid.as_ref().unwrap();
            let inset = g.px(if mini { 4. } else { 6. });
            let dot = if l.active {
                self.dot(
                    g,
                    row.x + inset + g.px(2.),
                    row.y + h / 2,
                    if mini { 3.5 } else { 4. },
                    GREEN,
                );
                g.px(if mini { 5.5 } else { 7. })
            } else {
                0
            };
            let bounds = Rect::new(row.x + inset + dot, row.y, row.w - 2 * inset - dot, h);
            let show_rate = !mini && g.width >= g.px(194.);
            self.line(
                g,
                bounds,
                1,
                &[
                    (
                        &c.label,
                        if mini { 8.5 } else { 9.5 },
                        600,
                        if mini { 0xd6e2f6 } else { 0xe8f0fe },
                        0.,
                    ),
                    (
                        &c.value,
                        if mini { 9.5 } else { 10. },
                        700,
                        if l.credits { AMBER } else { WHITE },
                        if mini { 0. } else { 1. },
                    ),
                    (if show_rate { &c.rate } else { "" }, 9., 600, l.burn, 1.),
                ],
            );
            self.badge(g, row, 3., c.marker);
        }
    }
    fn icon(&mut self, key: &DisplayKey) {
        let g = key.geo;
        let px = |v| g.px(v);
        self.shell(g, Rect::new(0, 0, g.width, g.height));
        let w = g.width - 2 * px(6.);
        let top = (g.height - px(30.)) / 2;
        for (i, c) in key.cells.iter().enumerate() {
            let l = c.liquid.as_ref().unwrap();
            let r = Rect::new(px(6.), top + px(i as f32 * 7.), w, px(4.));
            self.shape(g, r, 2., |p, _, _, _| blend(p, 0, 115));
            if l.level > 0 {
                let width = (w as f32 * l.level.max(800) as f32 / 10000.).round() as i32;
                self.shape(g, Rect::new(r.x, r.y, width, r.h), 2., |p, x, _, _| {
                    gradient(
                        p,
                        l.colors.3,
                        255.,
                        if l.credits { AMBER } else { l.colors.2 },
                        255.,
                        x * g.scale() / width as f32,
                    )
                });
            }
            self.badge(g, r, 2., c.marker);
        }
        let y = g.height - px(10.);
        let count = key.flights.to_string();
        let width = px(6. * count.len() as f32 + 2.).min(w - px(14.));
        self.ink(
            g,
            Rect::new(px(5.), y - px(5.), width, px(10.)),
            &count,
            9.5,
            700,
            if key.flights > 0 { GREEN } else { IDLE },
            Align::Left,
        );
        if key.peers {
            self.dot(g, px(8.) + width, y, 3.5, 0xa78bfa);
        }
        self.chevron(g, g.width - px(11.), y, true);
    }
    fn paint_card(&mut self, key: &DisplayKey) {
        use ResolvedTier::*;
        let g = key.geo;
        let px = |v| g.px(v);
        if g.tier == Minimal {
            return self.icon(key);
        }
        let mini = g.tier == Mini;
        let gap = px(if mini { 3. } else { 4. });
        let pill = px(match g.tier {
            Wide => 26.,
            Medium => 24.,
            Narrow => 22.,
            _ => 20.,
        });
        let end = g.width - pill - gap;
        if matches!(g.tier, Wide | Medium) {
            let left = ((end - gap - 4 * px(1.)) as f32 / 2.98).round() as i32 + 2 * px(1.);
            for (start, w, first, n) in [(0, left, 0, 1), (left + gap, end - left - gap, 1, 2)] {
                self.shell(g, Rect::new(start, 0, w, g.height));
                let pad = px(5.);
                let step = w - 2 * pad + gap;
                let inset = px(if g.tier == Wide { 7. } else { 6. });
                let content = w - 2 * px(1.) + gap;
                for j in 0..n {
                    let c = &key.cells[(first + j) as usize];
                    let chamber = Rect::new(
                        start + pad + step * j / n,
                        pad,
                        step * (j + 1) / n - step * j / n - gap,
                        g.height - 2 * pad,
                    );
                    self.chamber(g, chamber, c, false);
                    let bounds = Rect::new(
                        start + inset + content * j / n,
                        0,
                        content * (j + 1) / n - content * j / n - gap - 2 * (inset - px(1.)),
                        g.height,
                    );
                    self.telemetry(g, bounds, c);
                    self.badge(g, chamber, 4., c.marker);
                }
            }
        } else {
            let r = Rect::new(0, 0, end, g.height);
            self.shell(g, r);
            self.stack(key, r, mini);
        }
        let r = Rect::new(g.width - pill, 0, pill, g.height);
        self.shell(g, r);
        let center = r.x + pill / 2;
        self.ink(
            g,
            Rect::new(r.x + 1, px(6.), pill - 2, px(if mini { 10. } else { 11. })),
            &key.flights.to_string(),
            if mini { 9.5 } else { 11. },
            700,
            if key.flights > 0 { GREEN } else { 0x8b95aa },
            Align::Center,
        );
        if key.peers {
            self.dot(g, center, px(if mini { 19. } else { 20. }), 4., 0xa78bfa);
        }
        self.chevron(g, center, g.height - px(if mini { 10. } else { 12. }), mini);
    }
}

impl Mask {
    // Average all covered source samples so compression cannot drop a thin digit.
    fn coverage(&self, x: usize, y: usize, w: usize, h: usize) -> u8 {
        if (w, h) == (self.w, self.h) {
            return self.alpha[y * w + x];
        }
        let mut sum = 0usize;
        let mut count = 0;
        for row in y * self.h / h..(y + 1) * self.h / h {
            for col in x * self.w / w..(x + 1) * self.w / w {
                sum += self.alpha[row * self.w + col] as usize;
                count += 1;
            }
        }
        (sum / count.max(1)) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RenderOutcome::*;

    #[test]
    fn reject_overflow_before_caching_frame() {
        let mut cache = RenderCache::default();
        let g = Geometry {
            width: i32::MAX,
            height: 2,
            dpi: 96,
            light: false,
            style: TaskbarStyle::ClassicCard,
            tier: ResolvedTier::Wide,
        };
        for _ in 0..2 {
            assert_eq!(cache.render_frame(&sample(), 1, g), InvalidSize);
            assert!(cache.scratch.is_empty());
        }
    }
    fn sample() -> TaskbarSnapshot {
        TaskbarSnapshot {
            online: true,
            pools: std::array::from_fn(|i| PoolReading {
                label: ["Codex", "Gemini", "Claude"][i].into(),
                short_label: ["龙", "哈", "大"][i].into(),
                rem_pct: Some([57., 80., 75.][i]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    fn geometry(style: TaskbarStyle, light: bool) -> Geometry {
        Geometry {
            width: 240,
            height: 36,
            dpi: 96,
            light,
            style,
            tier: ResolvedTier::Medium,
        }
    }
    #[test]
    fn reference_frames() {
        let mut cache = RenderCache::default();
        let mut s = sample();
        s.online_peers = 1;
        s.total_flights = 6;
        for (i, p) in s.pools.iter_mut().enumerate() {
            p.label = ["龙娘", "哈基米", "大小姐"][i].into();
            p.rem_pct = Some([90.03, 89.59, 0.][i]);
            p.hours_until_reset = Some([161., 111., 12.][i]);
            p.rate_live = Some([0.29, 7.37, 0.][i]);
            p.pace_ratio = Some(1.6);
            p.active_count = [2, 4, 0][i];
            p.calls_1h = [364, 163, 0][i];
            p.active_model_summary = ["2 6.3-as", "4 4neon-", ""][i].into();
            p.window_5h_pct = [None, Some(89.), None][i];
        }
        let style = TaskbarStyle::ClassicCard;
        for width in [540, 380, 200, 108, 48] {
            let g = Geometry {
                width,
                height: if width == 540 { 48 } else { 42 },
                dpi: 96,
                light: false,
                style,
                tier: resolve(width, 1., style, CompressionTier::Auto),
            };
            assert_eq!(cache.render_frame(&s, 1, g), Changed);
            let pixel = |x: i32, y: i32| &cache.pixels[((y * width + x) * 4) as usize..][..4];
            let bright = |x0: i32, x1: i32, y0: i32, y1: i32| {
                (y0..y1).any(|y| (x0..x1).any(|x| pixel(x, y)[..3].iter().all(|v| *v > 175)))
            };
            let key = cache.key.as_ref().unwrap();
            assert_eq!(key.flights, 6);
            let violet = [0xfa, 0x8b, 0xa7, 255];
            assert!(cache.pixels.chunks_exact(4).any(|p| p == violet));
            let gaps: &[(i32, i32)] = match width {
                540 => {
                    assert_eq!(key.cells[0].rate, "-0.29/h");
                    assert_eq!(key.cells[1].liquid.as_ref().unwrap().window, "5h 89%");
                    for (a, b) in [(3, 15), (17, 30), (33, 45)] {
                        assert!(bright(5, 55, a, b));
                    }
                    &[(170, 174), (510, 514)]
                }
                380 => {
                    assert_eq!(key.cells[2].rate, "0.00");
                    assert_eq!(key.cells[0].value, "90.03%");
                    assert_eq!(pixel(8, 13), [0x99, 0xd3, 0x34, 255]);
                    assert!(
                        (239..347).all(|x| (6..19).all(|y| pixel(x, y) != [0x99, 0xd3, 0x34, 255]))
                    );
                    assert!((235..239).all(|x| pixel(x, 20)[3] > 220));
                    &[(117, 121), (352, 356)]
                }
                200 => {
                    assert_eq!(key.cells[2].rate, "12h");
                    assert_eq!(key.cells[0].rate, "-0.3");
                    &[(174, 178)]
                }
                108 => {
                    assert_eq!(key.cells[1].label, "哈基");
                    assert_eq!(key.cells[0].value, "90%");
                    for top in [3, 16, 28] {
                        assert!(bright(50, 78, top, top + 10));
                    }
                    &[(85, 88)]
                }
                _ => {
                    assert_eq!(key.cells.len(), 3);
                    assert!(pixel(16, 8)[0] > 230 && pixel(16, 15)[1] > 180);
                    assert!(pixel(16, 22)[1] < 50);
                    &[]
                }
            };
            for &(a, b) in gaps {
                assert!((a..b).all(|x| (0..g.height).all(|y| pixel(x, y) == [0, 0, 0, 1])));
            }
            let mut offline = s.clone();
            offline.online_peers = 0;
            assert_eq!(cache.render_frame(&offline, 2, g), Changed);
            assert!(!cache.pixels.chunks_exact(4).any(|p| p == violet));
        }
    }
    #[test]
    fn compression_omits_hidden_telemetry_from_display_key() {
        let mut s = sample();
        s.pools[1].label = "哈基米".into();
        let style = TaskbarStyle::ClassicCard;
        let key = |s: &TaskbarSnapshot, w| {
            DisplayKey::new(
                s,
                Geometry {
                    width: w,
                    tier: resolve(w, 1., style, CompressionTier::Auto),
                    ..geometry(style, false)
                },
            )
        };
        assert_eq!(key(&s, 97).cells[1].label, "");
        assert_eq!(key(&s, 98).cells[1].label, "哈基");
        assert_eq!(key(&s, 193).cells[1].rate, "");
        assert_eq!(key(&s, 194).cells[1].rate, "—");
        for width in [48, 108, 193] {
            let before = key(&s, width);
            s.pools[1].rate_live = Some(width as f64);
            s.pools[1].hours_until_reset = Some(width as f64);
            s.pools[1].rate_remote = Some(width as f64);
            assert!(before == key(&s, width));
        }
    }
    #[test]
    fn icon_bars_are_horizontal_and_retain_tiny_levels() {
        let mut cache = RenderCache::default();
        let mut s = sample();
        let g = Geometry {
            width: 48,
            height: 42,
            tier: ResolvedTier::Minimal,
            ..geometry(TaskbarStyle::ClassicCard, false)
        };
        cache.render_frame(&s, 1, g);
        let at = |x: usize, y: usize| &cache.pixels[(y * 48 + x) * 4..][..4];
        for x in 9..23 {
            assert!(at(x, 8)[0] > 230);
            assert!(at(x, 15)[1] > 180);
            assert!(at(x, 22)[2] > 230);
        }
        assert_ne!(at(9, 8), at(22, 8));
        for y in [8, 15, 22] {
            assert!(at(39, y)[0] < 60);
        }
        s.pools[2].rem_pct = Some(0.001);
        cache.render_frame(&s, 2, g);
        assert!(cache.pixels[(22 * 48 + 7) * 4 + 2] > 220);
    }
    #[test]
    fn forecast_is_local_to_one_google_chamber() {
        let mut cache = RenderCache::default();
        let mut s = sample();
        let g = Geometry {
            width: 380,
            height: 42,
            ..geometry(TaskbarStyle::ClassicCard, false)
        };
        cache.render_frame(&s, 1, g);
        let plain = cache.pixels.clone();
        s.pools[1].unread_forecast = 1;
        for (idx, badge) in [
            ForecastBadge::Forecast,
            ForecastBadge::ResetConfirmed,
            ForecastBadge::BankedCredit,
            ForecastBadge::VerifiedLanded,
        ]
        .into_iter()
        .enumerate()
        {
            s.pools[1].forecast_badge = Some(badge);
            assert_eq!(cache.render_frame(&s, 2 + idx as u64, g), Changed);
            for (i, (p, q)) in plain
                .chunks_exact(4)
                .zip(cache.pixels.chunks_exact(4))
                .enumerate()
            {
                if p != q {
                    assert!((126..235).contains(&(i % 380)) && (5..37).contains(&(i / 380)));
                }
            }
        }
    }
    #[test]
    fn remote_and_pending_rates_are_independent_of_dot_visibility() {
        let p = PoolReading {
            rate_live: Some(0.004),
            rate_remote: Some(1.2),
            peer_in_flight: true,
            alert_tag: Some("ETA 2h".into()),
            calls_1h: 55,
            ..Default::default()
        };
        let mut l = Liquid::new(&p, 0, ResolvedTier::Wide);
        assert!(!l.active);
        assert_eq!(l.hint, "ETA 2h");
        assert_eq!(l.rate(&p, ResolvedTier::Wide), "0.00");
        assert_eq!(l.remote, "☁-1.20");
        let mut l = Liquid::new(&p, 0, ResolvedTier::Medium);
        assert_eq!(l.rate(&p, ResolvedTier::Medium), "☁-1.2");
        let pending = PoolReading {
            in_flight: 1,
            peer_active_count: 1,
            ..p
        };
        let mut l = Liquid::new(&pending, 1, ResolvedTier::Medium);
        assert!(l.active);
        assert_eq!(l.rate(&pending, ResolvedTier::Medium), "···");
    }
    #[test]
    fn eco_natural_width_keeps_marker_and_transparent_plate() {
        let mut cache = RenderCache::default();
        let mut s = sample();
        s.pools[0].unread_forecast = 1;
        let style = TaskbarStyle::PureTextEco;
        let width = preferred_width(style, CompressionTier::Auto);
        let g = Geometry {
            width,
            tier: resolve(width, 1., style, CompressionTier::Auto),
            ..geometry(style, false)
        };
        assert_eq!(cache.render_frame(&s, 1, g), Changed);
        let key = cache.key.as_ref().unwrap();
        assert!(key.cells.iter().all(|c| c.liquid.is_none()));
        let c = &key.cells[0];
        assert_eq!(format!("{}{} {}", c.marker, c.label, c.value), "⚡龙 57%");
        assert!(
            cache.pixels.chunks_exact(4).filter(|p| p[3] == 1).count() > cache.pixels.len() / 6
        );
        s.pools[0].in_flight = 12;
        assert_eq!(cache.render_frame(&s, 2, g), Unchanged);
    }

    #[test]
    fn reset_and_burn_bands() {
        assert_eq!(
            [Some(156.), Some(11.), Some(79.), Some(0.25), None].map(countdown),
            ["6d12h", "11h", "3d7h", "15m", "—"]
        );
        let colors = [(0., 2.), (1., 1.), (1., 1.15), (1., 1.55)].map(|(rate, pace)| {
            let p = PoolReading {
                rate_live: Some(rate),
                pace_ratio: Some(pace),
                ..Default::default()
            };
            Liquid::new(&p, 0, ResolvedTier::Wide).burn
        });
        assert_eq!(colors, [IDLE, 0xa5f3fc, AMBER, 0xfda4af]);
    }

    #[test]
    fn compressed_liquid_is_premultiplied_and_static() {
        let mut cache = RenderCache::default();
        let mut s = sample();
        s.pools[1].credits_mode = true;
        s.pools[1].credits = Some(2409.);
        s.pools[1].rate_live = Some(54.);
        s.pools[1].unread_forecast = 1;
        for dpi in [96, 120, 144, 192] {
            let scale = dpi as f32 / 96.;
            for logical in [510, 464, 463, 304, 303, 144, 143, 68, 67, 44] {
                let width = (logical as f32 * scale).ceil() as i32;
                let style = TaskbarStyle::ClassicCard;
                let g = Geometry {
                    width,
                    height: (42. * scale).round() as i32,
                    dpi,
                    style,
                    light: false,
                    tier: resolve(width, scale, style, CompressionTier::Auto),
                };
                assert_eq!(cache.render_frame(&s, 1, g), Changed);
                assert!(
                    cache
                        .pixels
                        .chunks_exact(4)
                        .all(|p| p[3] >= 1 && p[..3].iter().all(|&c| c <= p[3]))
                );
                cache.redraw_count = 0;
                assert_eq!(cache.render_frame(&s, 1, g), Unchanged);
                assert_eq!(cache.render_frame(&s, 2, g), Unchanged);
                assert_eq!(cache.redraw_count, 0);
                if g.tier == ResolvedTier::Wide {
                    let cell = &cache.key.as_ref().unwrap().cells[1];
                    assert_eq!(cell.value, "2409cr");
                    assert_eq!(cell.rate, "-54cr/h");
                    assert_eq!(cell.liquid.as_ref().unwrap().colors.2, 0xf59e0b);
                }
            }
        }
    }
    #[test]
    fn gdi_fallback_and_hover_without_hwnds() {
        let mut cache = RenderCache {
            text: None,
            ..Default::default()
        };
        let g = geometry(TaskbarStyle::PureTextEco, true);
        let s = sample();
        cache.render_frame(&s, 1, g);
        assert!(cache.fallback_count > 0);
        assert!(cache.pixels.chunks_exact(4).any(|p| p[3] > 200));
        let tip = super::super::tray::tooltip(&s);
        let (w, h) = cache.hover(
            &tip[..tip.iter().position(|&c| c == 0).unwrap()],
            144,
            false,
        );
        assert_eq!(cache.pixels.len(), (w * h * 4) as usize);
        assert!(cache.pixels.chunks_exact(4).any(|p| p[3] == 255));
    }
    #[test]
    fn vertical_stack() {
        let mut cache = RenderCache::default();
        let g = Geometry {
            width: 52,
            height: 108,
            tier: ResolvedTier::Narrow,
            ..geometry(TaskbarStyle::PureTextEco, false)
        };
        cache.render_frame(&sample(), 1, g);
        for cell in cache.pixels.chunks_exact(52 * 36 * 4) {
            assert!(cell.chunks_exact(4).any(|p| p[3] > 200));
        }
    }
    #[test]
    fn directwrite_grayscale() {
        let engine = TextEngine::new().unwrap();
        for text in ["龙", "哈", "大", "100%", "⚡", "✓", "↻", "🎁"] {
            let mask = engine.mask(text, 14., 500).unwrap();
            assert!(mask.alpha.iter().any(|&v| v > 0 && v < 255), "{text}");
        }
    }
    #[test]
    fn both_styles_both_themes() {
        for style in [TaskbarStyle::ClassicCard, TaskbarStyle::PureTextEco] {
            for light in [true, false] {
                let g = geometry(style, light);
                let mut cache = RenderCache::default();
                let mut s = sample();
                assert_eq!(cache.render_frame(&s, 1, g), Changed);
                let first = cache.pixels.clone();
                assert_eq!(first.len(), 240 * 36 * 4);
                assert!(
                    first
                        .chunks_exact(4)
                        .all(|p| p[3] > 0 && p[..3].iter().all(|&c| c <= p[3]))
                );
                assert!(
                    first
                        .chunks_exact(240 * 4)
                        .skip(10)
                        .take(15)
                        .any(|line| line.chunks_exact(4).any(|p| p[3] > 210))
                );
                assert_eq!(&first[..4], &[0, 0, 0, 1]);
                cache.redraw_count = 0;
                for _ in 0..20 {
                    assert_eq!(cache.render_frame(&s, 1, g), Unchanged)
                }
                s.pools[0].rem_pct = Some(57.002);
                assert_eq!(cache.render_frame(&s, 2, g), Unchanged);
                assert_eq!(cache.redraw_count, 0);
                s.pools[0].unread_forecast = 1;
                s.unread_total = 1;
                assert_eq!(cache.render_frame(&s, 3, g), Changed);
                assert_ne!(cache.pixels, first);
                for (a, b) in first.chunks_exact(960).zip(cache.pixels.chunks_exact(960)) {
                    assert_eq!(&a[320..], &b[320..]);
                }
                assert_eq!(cache.redraw_count, 1);
                cache.redraw_count = 0;
                assert_eq!(cache.render_frame(&s, 4, g), Unchanged);
                assert_eq!(cache.redraw_count, 0);
                assert_eq!(cache.fallback_count, 0);
            }
        }
    }
    #[test]
    fn pixel_gate_and_health() {
        let mut cache = RenderCache::default();
        let g = geometry(TaskbarStyle::PureTextEco, false);
        let mut s = sample();
        s.pools[0].credits_mode = true;
        s.pools[0].credits = Some(450.);
        cache.render_frame(&s, 1, g);
        let original = cache.pixels.clone();
        s.radar_mode = "on".into();
        s.radar_healthy = true;
        assert_eq!(cache.render_frame(&s, 2, g), Unchanged);
        // A changed model that rasterizes identically must not reach the presenter.
        s.pools[0].rem_pct = Some(60.);
        assert!(cache.key.as_ref() != Some(&DisplayKey::new(&s, g)));
        assert_eq!(cache.render_frame(&s, 3, g), Unchanged);
        assert_eq!(cache.pixels, original);
        s.radar_stale = true;
        assert_eq!(cache.render_frame(&s, 4, g), Changed);
        assert_eq!(cache.pixels.len(), original.len());
        assert_eq!(cache.redraw_count, 2);
    }
    #[test]
    fn whole_values_at_tier_boundaries() {
        let mut cache = RenderCache::default();
        let mut s = sample();
        s.pools[0].rem_pct = Some(100.);
        s.pools[1].credits_mode = true;
        s.pools[1].credits = Some(9999.);
        for w in [390, 210, 144, 48] {
            let mut g = geometry(TaskbarStyle::PureTextEco, false);
            g.width = w;
            g.tier = resolve(w, 1., g.style, CompressionTier::Auto);
            let key = DisplayKey::new(&s, g);
            if w > 48 {
                assert_eq!(key.cells[0].value, "100%");
                assert_eq!(key.cells[1].value, "9999cr");
            } else {
                assert_eq!(key.cells[0].value, "75%");
                assert_eq!(key.cells[0].rate, "+2");
            }
            cache.render_frame(&s, 1, g);
            for row in cache.pixels.chunks_exact(w as usize * 4) {
                assert_eq!(row[3], 1);
                assert_eq!(row[row.len() - 1], 1);
            }
        }
    }
}
