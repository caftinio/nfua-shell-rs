//! Pure-Rust pixel renderer (`tiny-skia` + `swash`) for `nfua-osd-rs`.
//!
//! Matches `nfua-osd/osd.py` geometry, dark/light/accent colours, hard-pixel &
//! smooth font modes (`fonts.json`), crisp vector glyphs, wide media variant,
//! and text notification variant at any HiDPI scale factor (1x, 2x, ...).

use crate::glyphs;
use crate::media::MediaPlayer;
use nfua_common_rs::assets;
use nfua_common_rs::glass;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode, ThemeSnapshot};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use swash::scale::{Render, ScaleContext, Source};
use swash::zeno::Format;
use swash::FontRef;
use tiny_skia::{Color, FillRule, Paint, Pixmap, Transform};

// Logical sizes (100% scale, matching nfua-osd/osd.py).
pub const COL_W: i32 = 65;
pub const H: i32 = 140;
pub const MEDIA_W: i32 = 290;
pub const MARGIN_X: i32 = 56;
pub const MARGIN_Y: i32 = 60;
pub const BAR_TOP: i32 = 46;
pub const BAR_BOTTOM: i32 = 102;
pub const THUMB_W: i32 = 24;
pub const THUMB_H: i32 = 8;
pub const GLYPH_CY: i32 = 120;
pub const GLYPH_SIZE: i32 = 20;
pub const TEXT_W: i32 = COL_W + MEDIA_W;
pub const TEXT_H: i32 = 52;
pub const TEXT_H_SUB: i32 = 72;
pub const TEXT_ICON: i32 = 32;
pub const TEXT_GLYPH: i32 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsdKind {
    Volume,
    Brightness,
    Text,
}

impl OsdKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Volume => "volume",
            Self::Brightness => "brightness",
            Self::Text => "text",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TextContent {
    pub title: String,
    pub sub: String,
    pub icon: String,
    pub slot: Option<String>,
    pub ms: Option<u64>,
}

/// Metadata reported back from `render_panel` for `--status`.
#[derive(Debug, Clone, Default)]
pub struct RenderReport {
    pub slot_drawn: &'static str,
    pub icon_loaded: bool,
    /// Width in px of the PNG the text icon was drawn from (0: none); at 200 % a
    /// 32 px slot must come from a 64 px source, not an upscaled 32 px one.
    pub icon_src_px: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    None,
    Glyph,
    Bar,
    Prev,
    Play,
    Next,
}

/// Complete visual state rendered into a `Pixmap`.
#[derive(Debug, Clone)]
pub struct RenderState {
    pub kind: OsdKind,
    pub level: i32,
    pub muted: bool,
    pub player: Option<MediaPlayer>,
    pub text: Option<TextContent>,
    pub hover: HitTarget,
    pub pressed: HitTarget,
    pub dragging: bool,
    pub scale: f64,
    pub alpha: f32,
}

impl RenderState {
    pub fn px(&self, logical: i32) -> i32 {
        if logical == 0 {
            return 0;
        }
        let scaled = (f64::from(logical) * self.scale).round() as i32;
        if logical > 0 {
            scaled.max(1)
        } else {
            scaled.min(-1)
        }
    }

    pub fn is_wide(&self) -> bool {
        self.kind == OsdKind::Volume && self.player.is_some()
    }

    pub fn panel_size(&self) -> (u32, u32) {
        if self.kind == OsdKind::Text {
            let has_sub = self
                .text
                .as_ref()
                .map(|t| !t.sub.is_empty())
                .unwrap_or(false);
            let h = if has_sub { TEXT_H_SUB } else { TEXT_H };
            return (self.px(TEXT_W) as u32, self.px(h) as u32);
        }
        let w = COL_W + if self.is_wide() { MEDIA_W } else { 0 };
        (self.px(w) as u32, self.px(H) as u32)
    }

    /// Hit-test a window-local `(x, y)` coordinate in device pixels.
    pub fn hit_test(&self, x: i32, y: i32) -> HitTarget {
        if self.kind == OsdKind::Volume {
            let g = self.glyph_rect();
            if rect_contains(g, x, y) {
                return HitTarget::Glyph;
            }
            let b = self.bar_rect();
            if rect_contains(b, x, y) {
                return HitTarget::Bar;
            }
        }
        if self.is_wide() {
            for (target, r) in self.button_rects() {
                if rect_contains(r, x, y) {
                    return target;
                }
            }
        }
        HitTarget::None
    }

    pub fn bar_rect(&self) -> (i32, i32, i32, i32) {
        (
            self.px(8),
            self.px(BAR_TOP - 8),
            self.px(COL_W - 16),
            self.px(BAR_BOTTOM - BAR_TOP + 14),
        )
    }

    pub fn glyph_rect(&self) -> (i32, i32, i32, i32) {
        let g = self.px(40);
        (
            (self.px(COL_W) - g) / 2,
            self.px(GLYPH_CY) - self.px(16),
            g,
            self.px(32),
        )
    }

    pub fn button_rects(&self) -> [(HitTarget, (i32, i32, i32, i32)); 3] {
        let bw = self.px(48);
        let bh = self.px(40);
        let gap = self.px(8);
        let x0 = self.px(COL_W) + (self.px(MEDIA_W) - 3 * bw - 2 * gap) / 2;
        let y = self.px(H - 12) - bh;
        [
            (HitTarget::Prev, (x0, y, bw, bh)),
            (HitTarget::Play, (x0 + bw + gap, y, bw, bh)),
            (HitTarget::Next, (x0 + 2 * (bw + gap), y, bw, bh)),
        ]
    }

    pub fn level_at_y(&self, y: i32) -> i32 {
        let top = self.px(BAR_TOP);
        let bottom = self.px(BAR_BOTTOM);
        let span = (bottom - top).max(1) as f64;
        let frac = f64::from(bottom - y) / span;
        (frac * 100.0).round().clamp(0.0, 100.0) as i32
    }
}

fn rect_contains(r: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

/// Colour table matching `nfua-osd/osd.py` `LOOK`, with `fill` and `thumb`
/// honouring `theme.json`'s `accent` colour.
struct Look {
    bg: Color,
    border: Color,
    text: Color,
    dim: Color,
    track: Color,
    fill: Color,
    thumb: Color,
    thumb_hover: Color,
    thumb_down: Color,
    hover: Color,
    down: Color,
    off: Color,
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgba8(r, g, b, 255)
}

fn look_for(snap: &ThemeSnapshot) -> Look {
    let raw_accent = theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
    match snap.shell_mode {
        ThemeMode::Dark => {
            let bg_rgb = (0x1f, 0x1f, 0x1f);
            let (ar, ag, ab) = theme::ensure_visible_on_bg(raw_accent, bg_rgb, 3.5);
            let accent = rgb(ar, ag, ab);
            Look {
                bg: rgb(bg_rgb.0, bg_rgb.1, bg_rgb.2),
                border: rgb(0x3d, 0x3d, 0x3d),
                text: rgb(0xff, 0xff, 0xff),
                dim: rgb(0xa6, 0xa6, 0xa6),
                track: rgb(0x7a, 0x7a, 0x7a),
                fill: accent,
                thumb: accent,
                thumb_hover: rgb(0xff, 0xff, 0xff),
                thumb_down: rgb(0xcc, 0xcc, 0xcc),
                hover: rgb(0x35, 0x35, 0x35),
                down: rgb(0x4c, 0x4c, 0x4c),
                off: rgb(0x6d, 0x6d, 0x6d),
            }
        }
        ThemeMode::Light => {
            let bg_rgb = (0xf2, 0xf2, 0xf2);
            let (ar, ag, ab) = theme::ensure_visible_on_bg(raw_accent, bg_rgb, 3.5);
            let accent = rgb(ar, ag, ab);
            Look {
                bg: rgb(bg_rgb.0, bg_rgb.1, bg_rgb.2),
                border: rgb(0xc4, 0xc4, 0xc4),
                text: rgb(0x00, 0x00, 0x00),
                dim: rgb(0x57, 0x57, 0x57),
                track: rgb(0x8f, 0x8f, 0x8f),
                fill: accent,
                thumb: accent,
                thumb_hover: rgb(0x17, 0x17, 0x17),
                thumb_down: rgb(0xcc, 0xcc, 0xcc),
                hover: rgb(0xda, 0xda, 0xda),
                down: rgb(0xc2, 0xc2, 0xc2),
                off: rgb(0xa0, 0xa0, 0xa0),
            }
        }
    }
}

/// Cached UI font data + `swash` rasterization context.
pub struct TextRenderer {
    font_data: Option<Vec<u8>>,
    scale_ctx: ScaleContext,
}

impl TextRenderer {
    pub fn new() -> Self {
        let font_data = load_ui_font_bytes();
        Self {
            font_data,
            scale_ctx: ScaleContext::new(),
        }
    }

    fn font_ref(&self) -> Option<FontRef<'_>> {
        self.font_data
            .as_deref()
            .and_then(|bytes| FontRef::from_index(bytes, 0))
    }

    fn measure_width(&self, text: &str, px_size: f32) -> f32 {
        let Some(font) = self.font_ref() else {
            return (text.chars().count() as f32) * px_size * 0.6;
        };
        let charmap = font.charmap();
        let metrics = font.glyph_metrics(&[]).scale(px_size);
        let mut w = 0.0f32;
        for ch in text.chars() {
            let gid = charmap.map(ch);
            w += metrics.advance_width(gid);
        }
        w
    }

    /// The ellipsis used when shortening: `…` when the font has the glyph, else `...`.
    fn ellipsis(&self) -> &'static str {
        match self.font_ref() {
            Some(font) if font.charmap().map('\u{2026}') == 0 => "...",
            _ => "\u{2026}",
        }
    }

    /// Shorten `text` with an ellipsis to fit `max_width`. One pass over the advances
    /// (linear time), so even a very long title cannot stall the event loop.
    fn elide(&self, text: &str, px_size: f32, max_width: f32) -> String {
        if self.measure_width(text, px_size) <= max_width {
            return text.to_string();
        }
        let ell = self.ellipsis();
        let budget = max_width - self.measure_width(ell, px_size);
        let font = self.font_ref();
        let charmap = font.map(|f| f.charmap());
        let metrics = font.map(|f| f.glyph_metrics(&[]).scale(px_size));
        let mut used = 0.0f32;
        let mut cut = 0usize;
        for (i, ch) in text.char_indices() {
            used += match (&charmap, &metrics) {
                (Some(cm), Some(gm)) => gm.advance_width(cm.map(ch)),
                _ => px_size * 0.6,
            };
            if used > budget {
                break;
            }
            cut = i + ch.len_utf8();
        }
        let mut out = text[..cut].trim_end().to_string();
        out.push_str(ell);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        rect: (i32, i32, i32, i32),
        center_h: bool,
        px_size: f32,
        color: Color,
        smooth: bool,
    ) {
        if text.is_empty() {
            return;
        }
        let r_u8 = (color.red() * 255.0).round() as u8;
        let g_u8 = (color.green() * 255.0).round() as u8;
        let b_u8 = (color.blue() * 255.0).round() as u8;

        let Some(font_bytes) = self.font_data.as_deref() else {
            draw_bitmap_fallback(pixmap, text, rect, center_h, px_size, (r_u8, g_u8, b_u8));
            return;
        };
        let Some(font) = FontRef::from_index(font_bytes, 0) else {
            draw_bitmap_fallback(pixmap, text, rect, center_h, px_size, (r_u8, g_u8, b_u8));
            return;
        };

        let charmap = font.charmap();
        let m = font.metrics(&[]).scale(px_size);
        let gmetrics = font.glyph_metrics(&[]).scale(px_size);

        let glyphs_and_adv: Vec<(u16, f32)> = text
            .chars()
            .map(|ch| {
                let gid = charmap.map(ch);
                (gid, gmetrics.advance_width(gid))
            })
            .collect();

        let total_w: f32 = glyphs_and_adv.iter().map(|(_, a)| *a).sum();
        let start_x = if center_h {
            (rect.0 as f32) + ((rect.2 as f32) - total_w) * 0.5
        } else {
            rect.0 as f32
        };

        // Vertically centre cap-height/ascent-descent inside rect.
        let baseline_y =
            (rect.1 as f32) + ((rect.3 as f32) + m.ascent - m.descent) * 0.5;

        let mut scaler = self
            .scale_ctx
            .builder(font)
            .size(px_size)
            .hint(true)
            .build();

        let mut pen_x = start_x.round();
        let clip_x0 = rect.0.max(0);
        let clip_y0 = rect.1.max(0);
        let clip_x1 = (rect.0 + rect.2).min(pixmap.width() as i32);
        let clip_y1 = (rect.1 + rect.3).min(pixmap.height() as i32);

        let pw = pixmap.width() as i32;
        let pixels = pixmap.data_mut();

        for (gid, adv) in glyphs_and_adv {
            if let Some(img) = Render::new(&[Source::Outline])
                .format(Format::Alpha)
                .render(&mut scaler, gid)
            {
                let gx = pen_x as i32 + img.placement.left;
                let gy = baseline_y.round() as i32 - img.placement.top;
                let gw = img.placement.width as i32;
                let gh = img.placement.height as i32;

                for row in 0..gh {
                    let dy = gy + row;
                    if dy < clip_y0 || dy >= clip_y1 {
                        continue;
                    }
                    for col in 0..gw {
                        let dx = gx + col;
                        if dx < clip_x0 || dx >= clip_x1 {
                            continue;
                        }
                        let raw_cov = img.data[(row * gw + col) as usize];
                        let cov = if smooth {
                            raw_cov
                        } else if raw_cov >= 128 {
                            255
                        } else {
                            0
                        };
                        if cov == 0 {
                            continue;
                        }
                        let idx = ((dy * pw + dx) * 4) as usize;
                        blend_pixel_premul(&mut pixels[idx..idx + 4], r_u8, g_u8, b_u8, cov);
                    }
                }
            }
            pen_x += adv;
        }
    }
}

impl Default for TextRenderer {
    fn default() -> Self {
        Self::new()
    }
}

fn blend_pixel_premul(dst: &mut [u8], r: u8, g: u8, b: u8, alpha: u8) {
    if alpha == 255 {
        dst[0] = r;
        dst[1] = g;
        dst[2] = b;
        dst[3] = 255;
        return;
    }
    let a = u32::from(alpha);
    let inv = 255 - a;
    dst[0] = ((u32::from(r) * a + u32::from(dst[0]) * inv + 127) / 255) as u8;
    dst[1] = ((u32::from(g) * a + u32::from(dst[1]) * inv + 127) / 255) as u8;
    dst[2] = ((u32::from(b) * a + u32::from(dst[2]) * inv + 127) / 255) as u8;
    dst[3] = 255;
}

fn fc_match_file(pattern: &str) -> Option<PathBuf> {
    let out = Command::new("fc-match")
        .args(["-f", "%{file}", pattern])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let p = PathBuf::from(s);
    if p.is_file() {
        Some(p)
    } else {
        None
    }
}

fn load_ui_font_bytes() -> Option<Vec<u8>> {
    if let Some(fam) = theme::ui_font_family() {
        if let Some(p) = fc_match_file(&fam) {
            if let Ok(bytes) = fs::read(p) {
                return Some(bytes);
            }
        }
    }
    if let Some(p) = fc_match_file("sans-serif") {
        if let Ok(bytes) = fs::read(p) {
            return Some(bytes);
        }
    }
    const FALLBACKS: &[&str] = &[
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ];
    for p in FALLBACKS {
        if let Ok(bytes) = fs::read(p) {
            return Some(bytes);
        }
    }
    None
}

/// Minimal built-in 5x7 digit/uppercase fallback used only if zero system TTF fonts exist.
fn draw_bitmap_fallback(
    pixmap: &mut Pixmap,
    text: &str,
    rect: (i32, i32, i32, i32),
    center_h: bool,
    px_size: f32,
    rgb_c: (u8, u8, u8),
) {
    let scale = (px_size / 8.0).round().max(1.0) as i32;
    let cw = 6 * scale;
    let ch = 7 * scale;
    let total_w = (text.chars().count() as i32) * cw;
    let x0 = if center_h {
        rect.0 + (rect.2 - total_w) / 2
    } else {
        rect.0
    };
    let y0 = rect.1 + (rect.3 - ch) / 2;
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let pixels = pixmap.data_mut();

    for (ci, ch_val) in text.chars().enumerate() {
        let rows = glyph_5x7(ch_val);
        let cx = x0 + (ci as i32) * cw;
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits >> (4 - rx)) & 1 != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let dx = cx + rx * scale + sx;
                            let dy = y0 + (ry as i32) * scale + sy;
                            if dx >= 0 && dx < pw && dy >= 0 && dy < ph {
                                let idx = ((dy * pw + dx) * 4) as usize;
                                pixels[idx] = rgb_c.0;
                                pixels[idx + 1] = rgb_c.1;
                                pixels[idx + 2] = rgb_c.2;
                                pixels[idx + 3] = 255;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn glyph_5x7(c: char) -> [u8; 7] {
    match c {
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
        '3' => [0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
        _ => [0x00, 0x0e, 0x11, 0x11, 0x11, 0x0e, 0x00],
    }
}

fn fill_solid_rect(pixmap: &mut Pixmap, x: i32, y: i32, w: i32, h: i32, color: Color) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(rect) = tiny_skia::Rect::from_xywh(x as f32, y as f32, w as f32, h as f32) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = false;
    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
}

fn slot_glyph_name(slot: &str) -> Option<&'static str> {
    match slot {
        "osd.airplane-on" => Some("airplane"),
        "osd.airplane-off" => Some("airplane_off"),
        "osd.touchpad-on" => Some("touchpad"),
        "osd.touchpad-off" => Some("touchpad_off"),
        _ => None,
    }
}

/// Render the OSD panel into a fresh `tiny_skia::Pixmap` (RGBA premultiplied)
/// along with icon/slot rendering metadata.
///
/// If `backdrop_rgba` is provided and `state.alpha < 1.0`, blends the rendered panel
/// over the captured backdrop (non-composited fade).
pub fn render_panel_with_report(
    state: &RenderState,
    theme_snap: &ThemeSnapshot,
    text_renderer: &mut TextRenderer,
    backdrop_rgba: Option<&[u8]>,
) -> Option<(Pixmap, RenderReport)> {
    let (w, h) = state.panel_size();
    let (w, h) = (w.max(1), h.max(1));
    let mut pixmap = Pixmap::new(w, h)?;
    let mut report = RenderReport::default();
    let c = look_for(theme_snap);
    let smooth = theme_snap.font_smoothing == FontSmoothing::On;

    // Background + 1 device-px border (Tier 1 blurred glass when enabled and backdrop captured)
    let glass_cfg = glass::current_config();
    let expected = (w as usize) * (h as usize) * 4;
    let glass_painted = if glass_cfg.glass_enabled {
        if let Some(bg) = backdrop_rgba.filter(|b| b.len() == expected) {
            let mut bgra = vec![0u8; expected];
            for (s, d) in bg
                .as_chunks::<4>()
                .0
                .iter()
                .zip(bgra.as_chunks_mut::<4>().0.iter_mut())
            {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
            let mut tmp = ShmSurface::new_offscreen(w, h);
            let light = theme_snap.shell_mode == ThemeMode::Light;
            let modern = theme::ui_style().is_modern();
            let corner_r = glass::popup_corner_radius(modern, w as i32, h as i32, state.scale as f32);
            if glass::render_glass_backdrop_into(
                &mut tmp,
                &bgra,
                w,
                h,
                0,
                0,
                w as i32,
                h as i32,
                corner_r,
                state.scale as f32,
                light,
                glass_cfg.glass_strength,
            ) {
                let dst = pixmap.data_mut();
                for (s, d) in tmp
                    .pixels()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
                true
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };
    if !glass_painted {
        pixmap.fill(c.bg);
        fill_solid_rect(&mut pixmap, 0, 0, w as i32, 1, c.border);
        fill_solid_rect(&mut pixmap, 0, h as i32 - 1, w as i32, 1, c.border);
        fill_solid_rect(&mut pixmap, 0, 0, 1, h as i32, c.border);
        fill_solid_rect(&mut pixmap, w as i32 - 1, 0, 1, h as i32, c.border);
    }

    match state.kind {
        OsdKind::Text => {
            report = render_text_panel(&mut pixmap, state, &c, text_renderer, smooth);
        }
        OsdKind::Volume | OsdKind::Brightness => {
            render_column(&mut pixmap, state, &c, text_renderer, smooth);
            if state.is_wide() {
                render_media(&mut pixmap, state, &c, text_renderer, smooth);
            }
        }
    }

    // Blend over backdrop if non-composited fade is in progress.
    if state.alpha < 1.0 {
        if let Some(bg) = backdrop_rgba {
            let expected = (w as usize) * (h as usize) * 4;
            if bg.len() == expected {
                let a = state.alpha.clamp(0.0, 1.0);
                let inv = 1.0 - a;
                let dst = pixmap.data_mut();
                for i in (0..expected).step_by(4) {
                    dst[i] = (f32::from(dst[i]) * a + f32::from(bg[i]) * inv).round() as u8;
                    dst[i + 1] =
                        (f32::from(dst[i + 1]) * a + f32::from(bg[i + 1]) * inv).round() as u8;
                    dst[i + 2] =
                        (f32::from(dst[i + 2]) * a + f32::from(bg[i + 2]) * inv).round() as u8;
                    dst[i + 3] = 255;
                }
            }
        }
    }

    Some((pixmap, report))
}

#[cfg(test)]
pub fn render_panel(
    state: &RenderState,
    theme_snap: &ThemeSnapshot,
    text_renderer: &mut TextRenderer,
    backdrop_rgba: Option<&[u8]>,
) -> Pixmap {
    render_panel_with_report(state, theme_snap, text_renderer, backdrop_rgba)
        .expect("test panel size is valid")
        .0
}

fn render_column(
    pixmap: &mut Pixmap,
    state: &RenderState,
    c: &Look,
    text_renderer: &mut TextRenderer,
    smooth: bool,
) {
    let col = state.px(COL_W);
    let off = state.kind == OsdKind::Volume && state.muted;

    // Top level number (stack-formatted, zero heap allocation per frame)
    let mut num_buf = [0u8; 16];
    let num_str = format_i32_stack(state.level, &mut num_buf);
    text_renderer.draw_text(
        pixmap,
        num_str,
        (0, state.px(12), col, state.px(26)),
        true,
        state.px(16) as f32,
        c.text,
        smooth,
    );

    // Vertical slider: track, accent fill from bottom, rounded pill thumb
    let cx = col / 2;
    let tw = state.px(2);
    let top = state.px(BAR_TOP);
    let bottom = state.px(BAR_BOTTOM);
    let clamped = state.level.clamp(0, 100) as f64;
    let fy = bottom - (f64::from(bottom - top) * clamped / 100.0).round() as i32;

    fill_solid_rect(pixmap, cx - tw / 2, top, tw, (fy - top).max(0), c.track);
    fill_solid_rect(
        pixmap,
        cx - tw / 2,
        fy,
        tw,
        (bottom - fy).max(0),
        if off { c.off } else { c.fill },
    );

    let th = state.px(THUMB_H) as f32;
    let thw = state.px(THUMB_W) as f32;
    let mut thumb_color = c.thumb;
    if state.kind == OsdKind::Volume {
        if state.pressed == HitTarget::Bar || state.dragging {
            thumb_color = c.thumb_down;
        } else if state.hover == HitTarget::Bar {
            thumb_color = c.thumb_hover;
        }
    }
    if off && thumb_color == c.thumb {
        thumb_color = c.off;
    }

    if let Some(pill) = glyphs::rounded_rect_path(
        (cx as f32) - thw / 2.0,
        (fy as f32) - th / 2.0,
        thw,
        th,
        th / 2.0,
    ) {
        let mut paint = Paint::default();
        paint.set_color(thumb_color);
        paint.anti_alias = true;
        pixmap.fill_path(&pill, &paint, FillRule::Winding, Transform::identity(), None);
    }

    // Bottom glyph (interactive mute button for volume, sun for brightness)
    let g = state.glyph_rect();
    if state.kind == OsdKind::Volume && state.hover == HitTarget::Glyph {
        let fill = if state.pressed == HitTarget::Glyph {
            c.down
        } else {
            c.hover
        };
        fill_solid_rect(pixmap, g.0, g.1, g.2, g.3, fill);
    }
    let glyph_name = match state.kind {
        OsdKind::Volume => glyphs::speaker_name(state.level, state.muted),
        OsdKind::Brightness => "sun",
        OsdKind::Text => "sun",
    };
    let gcx = (g.0 as f32) + (g.2 as f32) / 2.0;
    let gcy = (g.1 as f32) + (g.3 as f32) / 2.0;
    glyphs::draw(pixmap, glyph_name, gcx, gcy, state.px(GLYPH_SIZE) as f32, c.text);
}

fn render_text_panel(
    pixmap: &mut Pixmap,
    state: &RenderState,
    c: &Look,
    text_renderer: &mut TextRenderer,
    smooth: bool,
) -> RenderReport {
    let mut report = RenderReport::default();
    let Some(t) = state.text.as_ref() else {
        return report;
    };
    let h = pixmap.height() as i32;
    let w = pixmap.width() as i32;
    let mut x0 = state.px(16);

    if let Some(slot) = t.slot.as_deref() {
        let a = state.px(TEXT_ICON);
        // Ask for the device-pixel size (not the logical 32 px) so HiDPI picks the
        // matching `_64` source instead of upscaling `_32` into a blurry icon.
        if let Some(resolved) = assets::resolve_slot_png(slot, a.max(1) as u32, true) {
            if let Some(icon_pm) = load_png_pixmap(&resolved.path) {
                report.icon_src_px = icon_pm.width();
                let tint_rgb = if resolved.tint {
                    Some((
                        (c.text.red() * 255.0).round() as u8,
                        (c.text.green() * 255.0).round() as u8,
                        (c.text.blue() * 255.0).round() as u8,
                    ))
                } else {
                    None
                };
                blit_scaled_alpha(pixmap, &icon_pm, x0, (h - a) / 2, a, tint_rgb);
                report.slot_drawn = "picture";
            }
        }
        if report.slot_drawn.is_empty() {
            if let Some(gname) = slot_glyph_name(slot) {
                glyphs::draw(
                    pixmap,
                    gname,
                    (x0 as f32) + (a as f32) * 0.5,
                    (h as f32) * 0.5,
                    state.px(TEXT_GLYPH) as f32,
                    c.text,
                );
                report.slot_drawn = "glyph";
            }
        }
        x0 += a + state.px(12);
    } else if !t.icon.is_empty() {
        let a = state.px(TEXT_ICON);
        if let Some(path) = assets::resolve_icon_png(&t.icon, a.max(1) as u32) {
            if let Some(icon_pm) = load_png_pixmap(&path) {
                report.icon_src_px = icon_pm.width();
                blit_scaled_alpha(pixmap, &icon_pm, x0, (h - a) / 2, a, None);
                report.icon_loaded = true;
                x0 += a + state.px(12);
            }
        }
    }

    let tw = (w - state.px(16) - x0).max(10);
    let big = state.px(15) as f32;
    let small = state.px(12) as f32;
    let title = text_renderer.elide(&t.title, big, tw as f32);
    if !t.sub.is_empty() {
        let sub = text_renderer.elide(&t.sub, small, tw as f32);
        text_renderer.draw_text(
            pixmap,
            &title,
            (x0, state.px(14), tw, state.px(22)),
            false,
            big,
            c.text,
            smooth,
        );
        text_renderer.draw_text(
            pixmap,
            &sub,
            (x0, state.px(39), tw, state.px(18)),
            false,
            small,
            c.dim,
            smooth,
        );
    } else {
        text_renderer.draw_text(
            pixmap,
            &title,
            (x0, 0, tw, h),
            false,
            big,
            c.text,
            smooth,
        );
    }
    report
}

fn render_media(
    pixmap: &mut Pixmap,
    state: &RenderState,
    c: &Look,
    text_renderer: &mut TextRenderer,
    smooth: bool,
) {
    let Some(m) = state.player.as_ref() else {
        return;
    };
    let x0 = state.px(COL_W) + state.px(12);
    let mut right = (pixmap.width() as i32) - state.px(12);

    // Optional PNG cover art (64x64 logical px)
    if let Some(art_path) = crate::media::art_path(&m.art) {
        if let Some(art_pm) = load_png_pixmap(&art_path) {
            let a = state.px(64);
            blit_scaled_square(pixmap, &art_pm, right - a, state.px(12), a);
            right -= a + state.px(10);
        }
    }

    let tw = (right - x0).max(10);
    let small = state.px(12) as f32;
    let big = state.px(15) as f32;

    let name = text_renderer.elide(&m.name, small, tw as f32);
    let title = text_renderer.elide(&m.title, big, tw as f32);
    let artist = text_renderer.elide(&m.artist, small, tw as f32);

    text_renderer.draw_text(
        pixmap,
        &name,
        (x0, state.px(10), tw, state.px(18)),
        false,
        small,
        c.dim,
        smooth,
    );
    text_renderer.draw_text(
        pixmap,
        &title,
        (x0, state.px(32), tw, state.px(22)),
        false,
        big,
        c.text,
        smooth,
    );
    text_renderer.draw_text(
        pixmap,
        &artist,
        (x0, state.px(55), tw, state.px(18)),
        false,
        small,
        c.dim,
        smooth,
    );

    for (target, r) in state.button_rects() {
        let able = match target {
            HitTarget::Prev => m.can_prev,
            HitTarget::Play => m.can_play,
            HitTarget::Next => m.can_next,
            _ => false,
        };
        if able && state.hover == target {
            let fill = if state.pressed == target {
                c.down
            } else {
                c.hover
            };
            fill_solid_rect(pixmap, r.0, r.1, r.2, r.3, fill);
        }
        let gname = match target {
            HitTarget::Prev => "prev",
            HitTarget::Play => {
                if m.status == "Playing" {
                    "pause"
                } else {
                    "play"
                }
            }
            HitTarget::Next => "next",
            _ => continue,
        };
        let cx = (r.0 as f32) + (r.2 as f32) * 0.5;
        let cy = (r.1 as f32) + (r.3 as f32) * 0.5;
        glyphs::draw(
            pixmap,
            gname,
            cx,
            cy,
            state.px(16) as f32,
            if able { c.text } else { c.off },
        );
    }
}

fn load_png_pixmap(path: &std::path::Path) -> Option<Pixmap> {
    let file = fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let mut pm = Pixmap::new(info.width, info.height)?;
    let dst = pm.data_mut();
    match info.color_type {
        png::ColorType::Rgba => {
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(bytes.as_chunks::<4>().0.iter()) {
                let a = u16::from(s[3]);
                d[0] = ((u16::from(s[0]) * a + 127) / 255) as u8;
                d[1] = ((u16::from(s[1]) * a + 127) / 255) as u8;
                d[2] = ((u16::from(s[2]) * a + 127) / 255) as u8;
                d[3] = s[3];
            }
        }
        png::ColorType::Rgb => {
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(bytes.as_chunks::<3>().0.iter()) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
                d[3] = 255;
            }
        }
        // Monochrome icon sets often ship grey / grey+alpha PNGs.
        png::ColorType::GrayscaleAlpha => {
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(bytes.as_chunks::<2>().0.iter()) {
                let v = ((u16::from(s[0]) * u16::from(s[1]) + 127) / 255) as u8;
                d[0] = v;
                d[1] = v;
                d[2] = v;
                d[3] = s[1];
            }
        }
        png::ColorType::Grayscale => {
            for (d, &v) in dst.as_chunks_mut::<4>().0.iter_mut().zip(bytes.iter()) {
                d[0] = v;
                d[1] = v;
                d[2] = v;
                d[3] = 255;
            }
        }
        _ => return None,
    }
    Some(pm)
}

fn blit_scaled_alpha(
    dst: &mut Pixmap,
    src: &Pixmap,
    box_x: i32,
    box_y: i32,
    box_size: i32,
    tint_rgb: Option<(u8, u8, u8)>,
) {
    if box_size <= 0 {
        return;
    }
    let sw = src.width() as i32;
    let sh = src.height() as i32;
    if sw <= 0 || sh <= 0 {
        return;
    }
    let scale = (box_size as f32 / sw.max(sh) as f32).min(box_size as f32);
    let rw = ((sw as f32 * scale).round() as i32).max(1);
    let rh = ((sh as f32 * scale).round() as i32).max(1);
    let dx0 = box_x + (box_size - rw) / 2;
    let dy0 = box_y + (box_size - rh) / 2;

    let dw = dst.width() as i32;
    let dh = dst.height() as i32;
    let spix = src.data();
    let dpix = dst.data_mut();
    for y in 0..rh {
        let dy = dy0 + y;
        if dy < 0 || dy >= dh {
            continue;
        }
        let sy = ((y as i64 * sh as i64) / rh as i64).clamp(0, (sh - 1) as i64) as i32;
        for x in 0..rw {
            let dx = dx0 + x;
            if dx < 0 || dx >= dw {
                continue;
            }
            let sx = ((x as i64 * sw as i64) / rw as i64).clamp(0, (sw - 1) as i64) as i32;
            let si = ((sy * sw + sx) * 4) as usize;
            let alpha = spix[si + 3];
            if alpha == 0 {
                continue;
            }
            let (r, g, b) = if let Some(tr) = tint_rgb {
                tr
            } else {
                // Unpremultiply for clean blending
                let a = u32::from(alpha);
                (
                    ((u32::from(spix[si]) * 255) / a).min(255) as u8,
                    ((u32::from(spix[si + 1]) * 255) / a).min(255) as u8,
                    ((u32::from(spix[si + 2]) * 255) / a).min(255) as u8,
                )
            };
            let di = ((dy * dw + dx) * 4) as usize;
            blend_pixel_premul(&mut dpix[di..di + 4], r, g, b, alpha);
        }
    }
}

fn blit_scaled_square(dst: &mut Pixmap, src: &Pixmap, dx0: i32, dy0: i32, size: i32) {
    if size <= 0 {
        return;
    }
    let sw = src.width() as i32;
    let sh = src.height() as i32;
    let dw = dst.width() as i32;
    let dh = dst.height() as i32;
    let spix = src.data();
    let dpix = dst.data_mut();
    for y in 0..size {
        let dy = dy0 + y;
        if dy < 0 || dy >= dh {
            continue;
        }
        let sy = ((y as i64 * sh as i64) / size as i64).clamp(0, (sh - 1) as i64) as i32;
        for x in 0..size {
            let dx = dx0 + x;
            if dx < 0 || dx >= dw {
                continue;
            }
            let sx = ((x as i64 * sw as i64) / size as i64).clamp(0, (sw - 1) as i64) as i32;
            let si = ((sy * sw + sx) * 4) as usize;
            let di = ((dy * dw + dx) * 4) as usize;
            dpix[di..di + 4].copy_from_slice(&spix[si..si + 4]);
        }
    }
}

/// Format an `i32` into a caller-provided stack buffer with zero heap allocation.
fn format_i32_stack(n: i32, buf: &mut [u8; 16]) -> &str {
    let mut pos = buf.len();
    let neg = n < 0;
    let mut v = n.unsigned_abs();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("0")
}

/// Convert `tiny_skia::Pixmap` (RGBA) into a caller-provided X11 BGRX (32 bpp) buffer.
pub fn pixmap_to_bgrx_into(pixmap: &Pixmap, out: &mut Vec<u8>) {
    let src = pixmap.data();
    out.resize(src.len(), 0);
    for (d, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
        d[0] = s[2]; // B
        d[1] = s[1]; // G
        d[2] = s[0]; // R
        d[3] = 0xff; // X
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_snapshot(mode: ThemeMode, smooth: FontSmoothing) -> ThemeSnapshot {
        ThemeSnapshot {
            apps_mode: mode,
            shell_mode: mode,
            accent: "#0078d7".into(),
            font_smoothing: smooth,
        }
    }

    #[test]
    fn test_render_1x_and_2x_non_empty_crisp_pixels() {
        let mut tr = TextRenderer::new();
        for &(scale, expected_w, expected_h) in &[(1.0, 65u32, 140u32), (2.0, 130u32, 280u32)] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                let state = RenderState {
                    kind: OsdKind::Volume,
                    level: 40,
                    muted: false,
                    player: None,
                    text: None,
                    hover: HitTarget::None,
                    pressed: HitTarget::None,
                    dragging: false,
                    scale,
                    alpha: 1.0,
                };
                let pm = render_panel(&state, &test_snapshot(mode, FontSmoothing::Off), &mut tr, None);
                assert_eq!((pm.width(), pm.height()), (expected_w, expected_h));

                // Verify we have background, border, accent fill, and text/glyph pixels.
                let mut distinct = std::collections::HashSet::new();
                for px in pm.data().as_chunks::<4>().0 {
                    distinct.insert((px[0], px[1], px[2]));
                }
                assert!(
                    distinct.len() >= 4,
                    "expected >= 4 distinct colours (bg, border, track, accent, text), got {}",
                    distinct.len()
                );
            }
        }
    }

    #[test]
    fn test_render_brightness_muted_and_wide_media() {
        let mut tr = TextRenderer::new();
        let snap = test_snapshot(ThemeMode::Dark, FontSmoothing::Off);

        let muted_state = RenderState {
            kind: OsdKind::Volume,
            level: 40,
            muted: true,
            player: None,
            text: None,
            hover: HitTarget::None,
            pressed: HitTarget::None,
            dragging: false,
            scale: 2.0,
            alpha: 1.0,
        };
        let pm_muted = render_panel(&muted_state, &snap, &mut tr, None);
        assert_eq!((pm_muted.width(), pm_muted.height()), (130, 280));

        let bright_state = RenderState {
            kind: OsdKind::Brightness,
            level: 60,
            muted: false,
            player: None,
            text: None,
            hover: HitTarget::None,
            pressed: HitTarget::None,
            dragging: false,
            scale: 2.0,
            alpha: 1.0,
        };
        let pm_bright = render_panel(&bright_state, &snap, &mut tr, None);
        assert_eq!((pm_bright.width(), pm_bright.height()), (130, 280));
        assert_ne!(pm_muted.data(), pm_bright.data());

        let wide_state = RenderState {
            kind: OsdKind::Volume,
            level: 50,
            muted: false,
            player: Some(MediaPlayer {
                bus: "org.mpris.MediaPlayer2.test".into(),
                name: "Player".into(),
                status: "Playing".into(),
                title: "Track One".into(),
                artist: "Artist".into(),
                art: String::new(),
                can_prev: true,
                can_next: true,
                can_play: true,
            }),
            text: None,
            hover: HitTarget::None,
            pressed: HitTarget::None,
            dragging: false,
            scale: 2.0,
            alpha: 1.0,
        };
        let pm_wide = render_panel(&wide_state, &snap, &mut tr, None);
        assert_eq!((pm_wide.width(), pm_wide.height()), (710, 280));
    }

    #[test]
    fn test_elide_is_linear_fits_and_keeps_char_boundaries() {
        let tr = TextRenderer::new();
        let ell = tr.ellipsis();
        assert_eq!(tr.elide("Short", 30.0, 10_000.0), "Short");
        // 200k Ukrainian chars: one pass, must finish fast and fit the width.
        let long = "Пісня про щастя ".repeat(12_500);
        let t0 = std::time::Instant::now();
        let out = tr.elide(&long, 30.0, 560.0);
        assert!(t0.elapsed() < std::time::Duration::from_secs(2), "elide too slow");
        assert!(out.ends_with(ell));
        assert!(tr.measure_width(&out, 30.0) <= 560.0 + 0.5, "{out}");
        assert!(out.chars().count() > ell.chars().count());
        // Narrower than the ellipsis itself: only the ellipsis, no panic.
        assert_eq!(tr.elide("Їжак", 30.0, 1.0), ell);
        assert_eq!(tr.elide("", 30.0, 0.0), "");
    }

    #[test]
    fn test_text_panel_with_hostile_text_renders_in_both_themes() {
        let mut tr = TextRenderer::new();
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            for scale in [1.0, 2.0, 4.0] {
                let state = RenderState {
                    kind: OsdKind::Text,
                    level: 0,
                    muted: false,
                    player: None,
                    text: Some(TextContent {
                        title: "Українська ".repeat(500),
                        sub: "\u{0}\u{7}\u{202e}\u{fffd}".repeat(50),
                        icon: "/nonexistent/../../etc/passwd".into(),
                        slot: Some("../../evil".into()),
                        ms: None,
                    }),
                    hover: HitTarget::None,
                    pressed: HitTarget::None,
                    dragging: false,
                    scale,
                    alpha: 0.5,
                };
                let backdrop_wrong_size = vec![0u8; 16];
                let (pm, rep) = render_panel_with_report(
                    &state,
                    &test_snapshot(mode, FontSmoothing::Off),
                    &mut tr,
                    Some(&backdrop_wrong_size),
                )
                .unwrap();
                assert_eq!(pm.width(), (f64::from(TEXT_W) * scale).round() as u32);
                assert!(!rep.icon_loaded);
                assert_eq!(rep.slot_drawn, "");
            }
        }
    }

    #[test]
    fn test_level_and_hit_test_never_panic_out_of_range() {
        let state = RenderState {
            kind: OsdKind::Volume,
            level: i32::MAX,
            muted: false,
            player: None,
            text: None,
            hover: HitTarget::None,
            pressed: HitTarget::None,
            dragging: false,
            scale: 1.0,
            alpha: 1.0,
        };
        assert_eq!(state.level_at_y(i32::MIN / 2), 100);
        assert_eq!(state.level_at_y(i32::MAX / 2), 0);
        assert_eq!(state.hit_test(-5, -5), HitTarget::None);
        let mut tr = TextRenderer::new();
        let pm = render_panel(&state, &test_snapshot(ThemeMode::Dark, FontSmoothing::On), &mut tr, None);
        assert_eq!((pm.width(), pm.height()), (65, 140));
    }

    fn write_png(path: &std::path::Path, color: png::ColorType, data: &[u8], side: u32) {
        let f = fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(f, side, side);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(data).unwrap();
    }

    #[test]
    fn test_png_loader_handles_gray_and_rejects_garbage() {
        let dir = std::env::temp_dir().join(format!("nfua-osd-png-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let ga = dir.join("ga.png");
        write_png(&ga, png::ColorType::GrayscaleAlpha, &[200, 255, 100, 0, 50, 128, 0, 255], 2);
        let pm = load_png_pixmap(&ga).expect("gray+alpha loads");
        assert_eq!(&pm.data()[0..4], &[200, 200, 200, 255]);
        assert_eq!(&pm.data()[4..8], &[0, 0, 0, 0]);
        assert_eq!(pm.data()[11], 128);

        let g = dir.join("g.png");
        write_png(&g, png::ColorType::Grayscale, &[9, 8, 7, 6], 2);
        let pm = load_png_pixmap(&g).expect("gray loads");
        assert_eq!(&pm.data()[12..16], &[6, 6, 6, 255]);

        let junk = dir.join("junk.png");
        fs::write(&junk, b"\x89PNG\r\n\x1a\nnot really").unwrap();
        assert!(load_png_pixmap(&junk).is_none());
        fs::write(&junk, b"").unwrap();
        assert!(load_png_pixmap(&junk).is_none());
        assert!(load_png_pixmap(&dir.join("missing.png")).is_none());
        assert!(load_png_pixmap(&dir).is_none()); // a directory

        let _ = fs::remove_dir_all(&dir);
    }
}
