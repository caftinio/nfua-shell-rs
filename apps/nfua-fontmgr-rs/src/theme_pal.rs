//! NFUA 5.0 (C6 — Titanium Neon + Clean Light + Cozy Warm `modern_colors`) palette,
//! `UiStyle` (`Modern` rounded vs `Classic` sharp), crisp HiDPI vector glyphs, scrollbars,
//! and font specimen/paper tiles.

use crate::fontface::FaceRenderer;
use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{self, mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};
use serde_json::Value;
use std::env;

pub type Rgb = (u8, u8, u8);

/// Returns `true` when Fonts Manager should use sharp `0`-radius corners instead of
/// rounded Titanium Neon corners (`app_ui_styles.fontmgr == "classic"`, global `ui_style == "classic"`,
/// or `$NFUA_FONTMGR_CORNERS=sharp`).
pub fn should_use_sharp_corners() -> bool {
    if let Ok(pin) = env::var("NFUA_FONTMGR_CORNERS") {
        let t = pin.trim().to_ascii_lowercase();
        if t == "sharp" || t == "classic" || t == "0" {
            return true;
        }
        if t == "rounded" || t == "modern" {
            return false;
        }
    }
    if let Ok(pin) = env::var("NFUA_SHELL_UI_STYLE") {
        if !pin.is_empty() {
            return UiStyle::from_str_opt(&pin).unwrap_or(UiStyle::Classic) == UiStyle::Classic;
        }
    }
    let map = config::read(&theme::theme_file());
    if let Some(per_app) = map.get("app_ui_styles").and_then(Value::as_object) {
        if let Some(ov) = per_app
            .get("fontmgr")
            .or_else(|| per_app.get("nfua-fontmgr"))
            .and_then(Value::as_str)
            .and_then(UiStyle::from_str_opt)
        {
            return ov == UiStyle::Classic;
        }
    }
    theme::effective_ui_style("fontmgr") == UiStyle::Classic
}

#[inline]
/// Build `ModernTokens` honoring `modern_palette` and `modern_colors` for both dark themes
/// and Cozy Warm / Pastel Soft light presets.
pub fn resolve_tokens(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &serde_json::Map<String, Value>,
) -> ModernTokens {
    let mut tok = ModernTokens::for_palette(palette, is_light, accent_hex);
    tok.apply_overrides(overrides);
    tok
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub light: bool,
    pub sharp: bool,
    pub accent: Rgb,
    pub on_accent: Rgb,
    pub card: Rgb,
    pub card2: Rgb,
    pub row_alt: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub cp_bg: Rgb,
    pub cp_bar: Rgb,
    pub cp_bar_text: Rgb,
    pub cp_field: Rgb,
    pub cp_field_border: Rgb,
    pub cp_field_hover: Rgb,
    pub cp_heading: Rgb,
    pub cp_link: Rgb,
    pub cp_link_hover: Rgb,
    pub cp_dim: Rgb,
    pub cp_glyph: Rgb,
    pub cp_glyph_off: Rgb,
    pub pane_bg: Rgb,
    pub cmdbar: Rgb,
    pub cmdbar_line: Rgb,
    pub cmd_hover: Rgb,
    pub cmd_hover_border: Rgb,
    pub item_hover: Rgb,
    pub item_sel: Rgb,
    pub item_sel_border: Rgb,
    pub item_sel_inactive: Rgb,
    pub item_text: Rgb,
    pub item_text_hidden: Rgb,
    pub text_disabled: Rgb,
    pub details_bg: Rgb,
    pub details_label: Rgb,
    pub page: Rgb,
    pub page_edge: Rgb,
    pub page_shadow: Rgb,
    pub page_ink: Rgb,
    pub doc_bg: Rgb,
    pub doc_text: Rgb,
    pub doc_dim: Rgb,
    pub doc_rule: Rgb,
    pub note_bg: Rgb,
    pub note_text: Rgb,
    pub note_border: Rgb,
    pub header_line: Rgb,
    pub btn_bg: Rgb,
    pub btn_border: Rgb,
    pub btn_hover_bg: Rgb,
    pub btn_hover_border: Rgb,
    pub btn_disabled_bg: Rgb,
    pub btn_disabled_border: Rgb,
    pub sb_track: Rgb,
    pub sb_thumb: Rgb,
    pub sb_thumb_hover: Rgb,
    // Semantic status & badge pills
    pub ok_bg: Rgb,
    pub ok_fg: Rgb,
    pub ok_border: Rgb,
    pub warn_bg: Rgb,
    pub warn_fg: Rgb,
    pub warn_border: Rgb,
    pub danger_bg: Rgb,
    pub danger_fg: Rgb,
    pub danger_border: Rgb,
    pub badge_bg: Rgb,
    pub badge_fg: Rgb,
    pub badge_border: Rgb,
}

impl Palette {
    pub fn from_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        Self::from_mode_style(mode, accent_hex, should_use_sharp_corners())
    }

    pub fn from_mode_style(mode: ThemeMode, accent_hex: &str, sharp: bool) -> Self {
        let is_light = mode == ThemeMode::Light;
        let overrides = modern_ui::current_custom_colors();
        let tok = resolve_tokens(
            modern_ui::current_palette_id(),
            is_light,
            accent_hex,
            &overrides,
        );
        Self::from_tokens(tok, sharp)
    }

    #[cfg(test)]
    pub fn for_palette_style(
        palette: ModernPaletteId,
        light: bool,
        accent_hex: &str,
        sharp: bool,
    ) -> Self {
        let tok = ModernTokens::for_palette(palette, light, accent_hex);
        Self::from_tokens(tok, sharp)
    }

    pub fn from_tokens(mut tok: ModernTokens, sharp: bool) -> Self {
        if sharp {
            tok.r_window = 0;
            tok.r_card = 0;
            tok.r_input = 0;
            tok.r_tile = 0;
            tok.r_pill = 0;
        }
        let light = tok.is_light;
        let accent = theme::ensure_visible_on_bg(
            theme::ensure_visible_on_bg(tok.accent, tok.canvas, 3.5),
            tok.sidebar,
            3.5,
        );
        let on_accent = theme::contrast_ink(accent);
        let card = tok.card;
        let row_alt = mix_rgb(card, tok.canvas, if light { 0.45 } else { 0.30 });

        if light {
            let ok_bg = mix_rgb(card, tok.success, 0.13);
            let ok_fg = theme::ensure_visible_on_bg((0x15, 0x80, 0x3d), ok_bg, 4.5);
            let warn_bg = mix_rgb(card, tok.warning, 0.14);
            let warn_fg = theme::ensure_visible_on_bg((0x9a, 0x42, 0x06), warn_bg, 4.5);
            let danger_bg = mix_rgb(card, tok.danger, 0.11);
            let danger_fg = theme::ensure_visible_on_bg((0xc4, 0x22, 0x22), danger_bg, 4.5);
            let badge_bg = tok.card2;
            let badge_fg = theme::ensure_visible_on_bg(mix_rgb(tok.muted, tok.text, 0.20), badge_bg, 4.5);
            let note_bg = mix_rgb(card, accent, 0.10);
            let cp_link = theme::ensure_visible_on_bg(accent, tok.sidebar, 4.5);
            let cp_link_hover = theme::ensure_visible_on_bg(mix_rgb(cp_link, tok.text, 0.22), tok.sidebar, 4.5);

            Self {
                tok,
                light: true,
                sharp,
                accent,
                on_accent,
                card,
                card2: tok.card2,
                row_alt,
                border: tok.border,
                border_strong: tok.border_strong,
                cp_bg: tok.canvas,
                cp_bar: tok.sidebar,
                cp_bar_text: tok.text,
                cp_field: card,
                cp_field_border: tok.border_strong,
                cp_field_hover: mix_rgb(tok.border_strong, accent, 0.45),
                cp_heading: tok.text,
                cp_link,
                cp_link_hover,
                cp_dim: tok.muted,
                cp_glyph: tok.text,
                cp_glyph_off: mix_rgb(tok.muted, tok.canvas, 0.35),
                pane_bg: tok.sidebar,
                cmdbar: tok.sidebar,
                cmdbar_line: tok.border,
                cmd_hover: tok.hover,
                cmd_hover_border: tok.border_strong,
                item_hover: tok.hover,
                item_sel: tok.accent_soft,
                item_sel_border: mix_rgb(tok.border, accent, 0.70),
                item_sel_inactive: tok.card2,
                item_text: tok.text,
                item_text_hidden: tok.muted,
                text_disabled: mix_rgb(tok.muted, tok.canvas, 0.32),
                details_bg: tok.sidebar,
                details_label: tok.muted,
                page: card,
                page_edge: tok.border_strong,
                page_shadow: mix_rgb(tok.canvas, tok.text, 0.10),
                page_ink: tok.text,
                doc_bg: tok.canvas,
                doc_text: tok.text,
                doc_dim: tok.muted,
                doc_rule: tok.border,
                note_bg,
                note_text: tok.text,
                note_border: mix_rgb(tok.border, accent, 0.45),
                header_line: tok.border,
                btn_bg: tok.card2,
                btn_border: tok.border_strong,
                btn_hover_bg: tok.hover,
                btn_hover_border: accent,
                btn_disabled_bg: tok.canvas,
                btn_disabled_border: tok.border,
                sb_track: tok.sidebar,
                sb_thumb: tok.border_strong,
                sb_thumb_hover: mix_rgb(tok.border_strong, tok.text, 0.25),
                ok_bg,
                ok_fg,
                ok_border: mix_rgb(tok.border, ok_fg, 0.40),
                warn_bg,
                warn_fg,
                warn_border: mix_rgb(tok.border, warn_fg, 0.40),
                danger_bg,
                danger_fg,
                danger_border: mix_rgb(tok.border, danger_fg, 0.40),
                badge_bg,
                badge_fg,
                badge_border: tok.border,
            }
        } else {
            let ok_bg = mix_rgb(card, (0x10, 0xb9, 0x81), 0.16);
            let ok_fg = theme::ensure_visible_on_bg((0x34, 0xd3, 0x99), ok_bg, 4.5);
            let warn_bg = mix_rgb(card, tok.warning, 0.18);
            let warn_fg = theme::ensure_visible_on_bg((0xfb, 0xbf, 0x24), warn_bg, 4.5);
            let danger_bg = mix_rgb(card, tok.danger, 0.20);
            let danger_fg = theme::ensure_visible_on_bg((0xf8, 0x71, 0x71), danger_bg, 4.5);
            let badge_bg = tok.card2;
            let badge_fg = theme::ensure_visible_on_bg(mix_rgb(tok.muted, tok.text, 0.24), badge_bg, 4.5);
            let note_bg = mix_rgb(card, accent, 0.16);
            let cp_link = theme::ensure_visible_on_bg(accent, tok.sidebar, 4.5);
            let cp_link_hover = theme::ensure_visible_on_bg(mix_rgb(cp_link, tok.text, 0.28), tok.sidebar, 4.5);

            Self {
                tok,
                light: false,
                sharp,
                accent,
                on_accent,
                card,
                card2: tok.card2,
                row_alt,
                border: tok.border,
                border_strong: tok.border_strong,
                cp_bg: tok.canvas,
                cp_bar: tok.sidebar,
                cp_bar_text: tok.text,
                cp_field: tok.card2,
                cp_field_border: tok.border_strong,
                cp_field_hover: mix_rgb(tok.border_strong, accent, 0.50),
                cp_heading: tok.text,
                cp_link,
                cp_link_hover,
                cp_dim: tok.muted,
                cp_glyph: tok.text,
                cp_glyph_off: mix_rgb(tok.muted, tok.canvas, 0.35),
                pane_bg: tok.sidebar,
                cmdbar: tok.sidebar,
                cmdbar_line: tok.border,
                cmd_hover: tok.hover,
                cmd_hover_border: tok.border_strong,
                item_hover: tok.hover,
                item_sel: tok.accent_soft,
                item_sel_border: mix_rgb(tok.border, accent, 0.75),
                item_sel_inactive: tok.card2,
                item_text: tok.text,
                item_text_hidden: tok.muted,
                text_disabled: mix_rgb(tok.muted, tok.canvas, 0.30),
                details_bg: tok.sidebar,
                details_label: tok.muted,
                page: tok.card2,
                page_edge: tok.border_strong,
                page_shadow: tok.canvas,
                page_ink: tok.text,
                doc_bg: tok.canvas,
                doc_text: tok.text,
                doc_dim: tok.muted,
                doc_rule: tok.border,
                note_bg,
                note_text: tok.text,
                note_border: mix_rgb(tok.border, accent, 0.55),
                header_line: tok.border_strong,
                btn_bg: tok.card2,
                btn_border: tok.border_strong,
                btn_hover_bg: tok.hover,
                btn_hover_border: accent,
                btn_disabled_bg: tok.sidebar,
                btn_disabled_border: tok.border,
                sb_track: tok.sidebar,
                sb_thumb: tok.border_strong,
                sb_thumb_hover: mix_rgb(tok.border_strong, tok.text, 0.28),
                ok_bg,
                ok_fg,
                ok_border: mix_rgb(tok.border, (0x22, 0xc5, 0x5e), 0.45),
                warn_bg,
                warn_fg,
                warn_border: mix_rgb(tok.border, tok.warning, 0.48),
                danger_bg,
                danger_fg,
                danger_border: mix_rgb(tok.border, tok.danger, 0.50),
                badge_bg,
                badge_fg,
                badge_border: tok.border,
            }
        }
    }

    #[inline]
    pub fn rad(&self, r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.sharp {
            0
        } else {
            ModernTokens::radius_px(r_lpx, w, h, scale)
        }
    }

    #[inline]
    pub fn card_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_card, w, h, scale)
    }

    #[inline]
    pub fn input_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_input, w, h, scale)
    }

    #[inline]
    pub fn tile_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_tile, w, h, scale)
    }

    #[inline]
    pub fn pill_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_pill, w, h, scale)
    }

    pub fn draw_card(&self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, scale: f32) {
        if self.sharp {
            let bw = (1.0 * scale).round().max(1.0) as i32;
            surf.fill_rect(x, y, w, h, self.card);
            surf.stroke_rect(x, y, w, h, bw, self.border);
        } else {
            modern_ui::draw_card(surf, x, y, w, h, scale, &self.tok);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_pill_badge(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    r: Rect,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    border: Rgb,
    scale: f32,
) {
    if r.w <= 4 || r.h <= 4 {
        return;
    }
    let bdr = scale.round().max(1.0) as i32;
    let rad = pal.pill_rad(r.w, r.h, scale);
    modern_ui::fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    modern_ui::stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr, border);
    let pad_x = ((7.0 * scale).round() as i32).min(r.w / 4);
    let avail = (r.w - pad_x * 2).max(1);
    let el = text_eng.elide_right(label, avail, 10.5, scale, FontRole::UiBold);
    let tw = text_eng.measure_width(&el, 10.5, scale, FontRole::UiBold);
    let baseline = text_eng.optical_baseline_y(r.y, r.h, 10.5, scale, FontRole::UiBold);
    let bw = surf.width();
    let bh = surf.height();
    text_eng.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        (r.x + (r.w - tw) / 2).max(r.x + pad_x),
        baseline,
        r.x + r.w - pad_x,
        &el,
        10.5,
        scale,
        FontRole::UiBold,
        fg,
    );
}

pub fn smooth_describe(smooth: bool) -> &'static str {
    if smooth {
        "Shown with font smoothing on (smooth edges), as text looks on this PC."
    } else {
        "Shown with font smoothing off (hard pixels), as text looks on this PC."
    }
}

/// Simple integer rectangle in physical pixels.
#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

// ---------------------------------------------------------------------------
// Crisp HiDPI line / arc primitives for navigation & toolbar glyphs
// ---------------------------------------------------------------------------

fn draw_thick_line(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    col: Rgb,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;
    let t = thickness.round().max(1.0) as i32;
    let half = t / 2;
    for i in 0..=steps {
        let frac = i as f32 / steps as f32;
        let px = (x0 + dx * frac).round() as i32;
        let py = (y0 + dy * frac).round() as i32;
        surf.fill_rect(px - half, py - half, t, t, col);
    }
}

pub fn draw_glyph_back(surf: &mut ShmSurface, r: Rect, col: Rgb) {
    let s = r.w.min(r.h) as f32;
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let t = (s / 16.0).max(1.0);
    draw_thick_line(surf, cx + s * 0.34, cy, cx - s * 0.34, cy, t, col);
    draw_thick_line(surf, cx - s * 0.34, cy, cx - s * 0.04, cy - s * 0.30, t, col);
    draw_thick_line(surf, cx - s * 0.34, cy, cx - s * 0.04, cy + s * 0.30, t, col);
}

pub fn draw_glyph_forward(surf: &mut ShmSurface, r: Rect, col: Rgb) {
    let s = r.w.min(r.h) as f32;
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let t = (s / 16.0).max(1.0);
    draw_thick_line(surf, cx - s * 0.34, cy, cx + s * 0.34, cy, t, col);
    draw_thick_line(surf, cx + s * 0.34, cy, cx + s * 0.04, cy - s * 0.30, t, col);
    draw_thick_line(surf, cx + s * 0.34, cy, cx + s * 0.04, cy + s * 0.30, t, col);
}

pub fn draw_glyph_up(surf: &mut ShmSurface, r: Rect, col: Rgb) {
    let s = r.w.min(r.h) as f32;
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let t = (s / 16.0).max(1.0);
    draw_thick_line(surf, cx, cy - s * 0.34, cx, cy + s * 0.34, t, col);
    draw_thick_line(surf, cx, cy - s * 0.34, cx - s * 0.30, cy - s * 0.04, t, col);
    draw_thick_line(surf, cx, cy - s * 0.34, cx + s * 0.30, cy - s * 0.04, t, col);
}

pub fn draw_glyph_down(surf: &mut ShmSurface, r: Rect, col: Rgb) {
    let s = r.w.min(r.h) as f32;
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let t = (s / 16.0).max(1.0);
    draw_thick_line(
        surf,
        cx - s * 0.22,
        cy - s * 0.08,
        cx,
        cy + s * 0.14,
        t,
        col,
    );
    draw_thick_line(
        surf,
        cx,
        cy + s * 0.14,
        cx + s * 0.22,
        cy - s * 0.08,
        t,
        col,
    );
}

// ---------------------------------------------------------------------------
// Anti-aliased signed-distance shapes (smooth HiDPI vector glyphs)
// ---------------------------------------------------------------------------

/// Blend `col` over the BGRA pixel at `(x, y)` with coverage `a` in `0.0..=1.0`.
fn blend_px(buf: &mut [u8], bw: i32, bh: i32, x: i32, y: i32, col: Rgb, a: f32) {
    if x < 0 || y < 0 || x >= bw || y >= bh || a <= 0.0 {
        return;
    }
    let a = a.min(1.0);
    let off = ((y as usize) * (bw as usize) + x as usize) * 4;
    let mix = |dst: u8, src: u8| (src as f32 * a + dst as f32 * (1.0 - a)).round() as u8;
    buf[off] = mix(buf[off], col.2);
    buf[off + 1] = mix(buf[off + 1], col.1);
    buf[off + 2] = mix(buf[off + 2], col.0);
    buf[off + 3] = 255;
}

/// Distance from `p` to the segment `a`-`b`.
fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (vx, vy) = (bx - ax, by - ay);
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 0.0 {
        (((px - ax) * vx + (py - ay) * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (dx, dy) = (px - ax - vx * t, py - ay - vy * t);
    (dx * dx + dy * dy).sqrt()
}

/// Signed distance to a simple polygon (negative inside).
fn polygon_sdf(px: f32, py: f32, pts: &[(f32, f32)]) -> f32 {
    let mut d = f32::MAX;
    let mut inside = false;
    let n = pts.len();
    for i in 0..n {
        let (ax, ay) = pts[i];
        let (bx, by) = pts[(i + 1) % n];
        d = d.min(seg_dist(px, py, ax, ay, bx, by));
        if (ay > py) != (by > py) && px < ax + (bx - ax) * (py - ay) / (by - ay) {
            inside = !inside;
        }
    }
    if inside {
        -d
    } else {
        d
    }
}

/// Fill the zero-level set of `sdf` (pixel-centre sampled, 1 px analytic anti-aliasing)
/// inside the pixel box `(x0, y0)..(x1, y1)`.
fn fill_sdf(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    col: Rgb,
    sdf: impl Fn(f32, f32) -> f32,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    for y in y0.max(0)..y1.min(bh) {
        for x in x0.max(0)..x1.min(bw) {
            let d = sdf(x as f32 + 0.5, y as f32 + 0.5);
            let a = (0.5 - d).clamp(0.0, 1.0);
            if a > 0.0 {
                blend_px(buf, bw, bh, x, y, col, a);
            }
        }
    }
}

/// Clockwise "refresh" glyph: a smooth anti-aliased ~295 degree circular arc with a uniform
/// DPI-scaled stroke and a sharp triangular arrowhead pointing clockwise into the gap.
pub fn draw_glyph_refresh(surf: &mut ShmSurface, r: Rect, col: Rgb) {
    use std::f32::consts::TAU;
    let s = r.w.min(r.h) as f32;
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let rad = s * 0.30;
    let half_t = (s * 0.09).max(1.2) / 2.0;
    // Screen coords (y down): increasing angle = clockwise. The arc ends at 12 o'clock and the
    // ~65 degree gap opens towards the upper right, where the arrowhead points.
    let sweep = 295.0f32.to_radians();
    let a1 = (-90.0f32).to_radians();
    let a0 = a1 - sweep;
    let (sx, sy) = (cx + rad * a0.cos(), cy + rad * a0.sin());
    // Arrowhead at the arc end, pointing along the clockwise tangent.
    let (nx, ny) = (a1.cos(), a1.sin());
    let (tx, ty) = (-ny, nx);
    let (ex, ey) = (cx + rad * nx, cy + rad * ny);
    let head_len = s * 0.25;
    let head_half = s * 0.165;
    let back = s * 0.03;
    let tri = [
        (ex + tx * head_len, ey + ty * head_len),
        (ex - tx * back + nx * head_half, ey - ty * back + ny * head_half),
        (ex - tx * back - nx * head_half, ey - ty * back - ny * head_half),
    ];
    let arc_sdf = |px: f32, py: f32| -> f32 {
        let (dx, dy) = (px - cx, py - cy);
        let theta = dy.atan2(dx);
        let rel = (theta - a0).rem_euclid(TAU);
        if rel <= sweep {
            ((dx * dx + dy * dy).sqrt() - rad).abs() - half_t
        } else {
            // Round start cap (the end cap is hidden under the arrowhead).
            let (qx, qy) = (px - sx, py - sy);
            (qx * qx + qy * qy).sqrt() - half_t
        }
    };
    let ext = (rad + head_half.max(head_len) + 2.0).ceil() as i32;
    let (icx, icy) = (cx.floor() as i32, cy.floor() as i32);
    fill_sdf(
        surf,
        icx - ext,
        icy - ext,
        icx + ext + 1,
        icy + ext + 1,
        col,
        |px, py| arc_sdf(px, py).min(polygon_sdf(px, py, &tri)),
    );
}

// ---------------------------------------------------------------------------
// Row clip: keeps everything drawn between `save` and `restore` inside a band of rows
// ---------------------------------------------------------------------------

/// Snapshot of every pixel row outside `[top, bottom)`. Drawing done between [`RowClip::save`]
/// and [`RowClip::restore`] is thereby clipped to the band, so partially scrolled grid rows can
/// never bleed over the chrome above (address bar, header, command bar) or the pane below.
/// The buffers are reused between frames.
#[derive(Debug, Default)]
pub struct RowClip {
    top: usize,
    bottom: usize,
    width: u32,
    height: u32,
    above: Vec<u8>,
    below: Vec<u8>,
}

impl RowClip {
    pub fn save(&mut self, surf: &ShmSurface, top: i32, bottom: i32) {
        let h = surf.height() as usize;
        let stride = surf.width() as usize * 4;
        let top = top.clamp(0, h as i32) as usize;
        let bottom = bottom.clamp(top as i32, h as i32) as usize;
        let px = surf.pixels();
        self.top = top;
        self.bottom = bottom;
        self.width = surf.width();
        self.height = surf.height();
        self.above.clear();
        self.above.extend_from_slice(&px[..top * stride]);
        self.below.clear();
        self.below.extend_from_slice(&px[bottom * stride..h * stride]);
    }

    pub fn restore(&self, surf: &mut ShmSurface) {
        if surf.width() != self.width || surf.height() != self.height {
            return;
        }
        let stride = self.width as usize * 4;
        let h = self.height as usize;
        let px = surf.pixels_mut();
        px[..self.top * stride].copy_from_slice(&self.above);
        px[self.bottom * stride..h * stride].copy_from_slice(&self.below);
    }
}

pub fn draw_glyph_icons(surf: &mut ShmSurface, r: Rect, col: Rgb) {
    let s = r.w.min(r.h) as f32;
    let x0 = r.x as f32 + (r.w as f32 - s) / 2.0;
    let y0 = r.y as f32 + (r.h as f32 - s) / 2.0;
    let t = (s / 16.0).round().max(1.0) as i32;
    let sq = (s * 0.32).round().max(3.0) as i32;
    for i in 0..2 {
        for j in 0..2 {
            let bx = (x0 + s * 0.13 + i as f32 * s * 0.42).round() as i32;
            let by = (y0 + s * 0.13 + j as f32 * s * 0.42).round() as i32;
            surf.stroke_rect(bx, by, sq, sq, t, col);
        }
    }
}

pub fn draw_glyph_details(surf: &mut ShmSurface, r: Rect, col: Rgb) {
    let s = r.w.min(r.h) as f32;
    let x0 = r.x as f32 + (r.w as f32 - s) / 2.0;
    let y0 = r.y as f32 + (r.h as f32 - s) / 2.0;
    let t = (s / 16.0).round().max(1.0) as i32;
    for j in 0..4 {
        let y = (y0 + s * 0.20 + j as f32 * s * 0.20).round() as i32;
        let x1 = (x0 + s * 0.12).round() as i32;
        let w1 = (s * 0.10).round().max(t as f32) as i32;
        let x2 = (x0 + s * 0.30).round() as i32;
        let w2 = (s * 0.58).round().max(2.0) as i32;
        surf.fill_rect(x1, y, w1, t, col);
        surf.fill_rect(x2, y, w2, t, col);
    }
}

pub fn draw_sort_triangle(surf: &mut ShmSurface, cx: i32, cy: i32, asc: bool, scale: f32, col: Rgb) {
    let half = (3.0 * scale).round().max(2.0) as i32;
    for row in 0..=half {
        let w = if asc { row * 2 + 1 } else { (half - row) * 2 + 1 };
        let y = cy - half / 2 + row;
        surf.fill_rect(cx - w / 2, y, w, 1, col);
    }
}

// ---------------------------------------------------------------------------
// Paper-sheet Font Tile rendering (matches icons.py `draw_tile` 1:1)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn draw_font_tile(
    surf: &mut ShmSurface,
    faces: &mut FaceRenderer,
    pal: &Palette,
    rect: Rect,
    file: &str,
    index: i32,
    stacked: bool,
    hidden: bool,
    scale: f32,
    custom_preview: Option<&str>,
) {
    let sheet_w = (rect.w as f32).min(rect.h as f32 * 0.80);
    let sheet_h = sheet_w;
    let off = if stacked { (4.0 * scale).round() } else { 0.0 };
    let x0 = rect.x as f32 + rect.w as f32 / 2.0 - sheet_w / 2.0 - off;
    let y0 = rect.y as f32 + (rect.h as f32 - sheet_h) / 2.0 - off / 2.0;

    let alpha: u8 = if hidden { 115 } else { 255 };
    let border = scale.round().max(1.0) as i32;
    let sh_off = scale.round().max(1.0) as i32;

    let layers: &[i32] = if stacked { &[2, 1, 0] } else { &[0] };
    let mut front = rect;

    for &k in layers {
        let sx = (x0 + k as f32 * off).round() as i32;
        let sy = (y0 + k as f32 * off / 2.0).round() as i32;
        let sw = sheet_w.round().max(4.0) as i32;
        let sh = sheet_h.round().max(4.0) as i32;
        let cur = Rect::new(sx, sy, sw, sh);
        let rad = pal.rad(6, cur.w, cur.h, scale);

        if alpha == 255 {
            modern_ui::fill_rounded_rect(surf, cur.x + sh_off, cur.y + sh_off, cur.w, cur.h, rad, pal.page_shadow);
            modern_ui::fill_rounded_rect(surf, cur.x, cur.y, cur.w, cur.h, rad, pal.page);
            modern_ui::stroke_rounded_rect(surf, cur.x, cur.y, cur.w, cur.h, rad, border, pal.page_edge);
        } else {
            let af = f32::from(alpha) / 255.0;
            modern_ui::fill_rounded_rect_alpha(
                surf,
                cur.x + sh_off,
                cur.y + sh_off,
                cur.w,
                cur.h,
                rad,
                pal.page_shadow,
                af,
            );
            modern_ui::fill_rounded_rect_alpha(surf, cur.x, cur.y, cur.w, cur.h, rad, pal.page, af);
            modern_ui::stroke_rounded_rect(surf, cur.x, cur.y, cur.w, cur.h, rad, border, pal.page_edge);
        }
        if k == 0 {
            front = cur;
        }
    }

    let sample = match custom_preview.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => custom.chars().take(6).collect::<String>(),
        None => faces.sample_for(file, index, 3),
    };

    let base_size = (front.h as f32 * 0.42).max(6.0);
    let mut px_size = base_size.round().max(6.0) as u32;
    let tw = faces.measure_width(file, index, &sample, px_size);
    let max_tw = (front.w as f32 * 0.84).max(4.0);
    if tw as f32 > max_tw && tw > 0 {
        px_size = ((base_size * max_tw / tw as f32).floor().max(5.0)) as u32;
    }
    let final_w = faces.measure_width(file, index, &sample, px_size);
    let met = faces.metrics(file, index, px_size);
    let pad = (2.0 * scale).round().max(1.0) as i32;
    let inner_x0 = front.x + pad;
    let inner_x1 = front.x + front.w - pad;
    let inner_y0 = front.y + pad;
    let inner_y1 = front.y + front.h - pad;

    let origin_x = front.x + (front.w - final_w) / 2;
    let baseline_y = front.y + (front.h + met.ascent - met.descent) / 2;
    let bw = surf.width();
    let bh = surf.height();
    faces.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        file,
        index,
        origin_x,
        baseline_y,
        inner_x0,
        inner_x1,
        inner_y0,
        inner_y1,
        &sample,
        px_size,
        pal.page_ink,
        alpha,
    );
}

// ---------------------------------------------------------------------------
// Vertical scrollbar helper
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct ScrollbarGeom {
    pub track: Rect,
    pub thumb: Rect,
    pub max_scroll: i32,
}

pub fn calc_scrollbar(
    viewport: Rect,
    content_h: i32,
    scroll_y: i32,
    scale: f32,
) -> Option<ScrollbarGeom> {
    if content_h <= viewport.h || viewport.h <= 0 {
        return None;
    }
    let sb_w = (17.0 * scale).round().max(10.0) as i32;
    let min_thumb = (24.0 * scale).round().max(16.0) as i32;
    let track = Rect::new(viewport.x + viewport.w - sb_w, viewport.y, sb_w, viewport.h);
    let max_scroll = (content_h - viewport.h).max(1);
    // `clamp_len`: a viewport shorter than the minimum thumb (tiny window) must not panic.
    let thumb_h = clamp_len(
        (viewport.h as f64 * viewport.h as f64 / content_h as f64).round() as i32,
        min_thumb,
        viewport.h,
    );
    let avail = (viewport.h - thumb_h).max(1);
    let ratio = (scroll_y.clamp(0, max_scroll) as f64) / (max_scroll as f64);
    let thumb_y = track.y + (ratio * avail as f64).round() as i32;
    let thumb = Rect::new(track.x + 2, thumb_y, (track.w - 4).max(4), thumb_h);
    Some(ScrollbarGeom {
        track,
        thumb,
        max_scroll,
    })
}

pub fn draw_scrollbar(surf: &mut ShmSurface, geom: ScrollbarGeom, pal: &Palette, hovered: bool) {
    surf.fill_rect(
        geom.track.x,
        geom.track.y,
        geom.track.w,
        geom.track.h,
        pal.sb_track,
    );
    let col = if hovered {
        pal.sb_thumb_hover
    } else {
        pal.sb_thumb
    };
    let r = if pal.sharp { 0 } else { (geom.thumb.w / 2).max(2) };
    modern_ui::fill_rounded_rect(
        surf,
        geom.thumb.x,
        geom.thumb.y,
        geom.thumb.w,
        geom.thumb.h,
        r,
        col,
    );
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = Palette::for_palette_style(ModernPaletteId::TitaniumNeon, light, acc, false);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.pane_bg);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.on_accent, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }

    #[test]
    fn status_badges_and_cozy_warm_and_ui_style_contracts() {
        for light in [false, true] {
            let p = Palette::for_palette_style(ModernPaletteId::TitaniumNeon, light, "#3898ff", false);
            assert!(theme::contrast_ratio_rgb(p.ok_fg, p.ok_bg) >= 4.5, "ok light={light}");
            assert!(theme::contrast_ratio_rgb(p.warn_fg, p.warn_bg) >= 4.5, "warn light={light}");
            assert!(theme::contrast_ratio_rgb(p.danger_fg, p.danger_bg) >= 4.5, "danger light={light}");
            assert!(theme::contrast_ratio_rgb(p.badge_fg, p.badge_bg) >= 4.5, "badge light={light}");
        }

        let mut ov = serde_json::Map::new();
        ov.insert("canvas".into(), serde_json::json!("#faf5eb"));
        ov.insert("card".into(), serde_json::json!("#fffdf8"));
        ov.insert("text".into(), serde_json::json!("#2c241e"));
        ov.insert("muted".into(), serde_json::json!("#645549"));
        let warm = resolve_tokens(ModernPaletteId::TitaniumNeon, true, "#c85a32", &ov);
        assert_eq!(warm.canvas, (0xfa, 0xf5, 0xeb));
        assert_eq!(warm.card, (0xff, 0xfd, 0xf8));
        assert!(theme::contrast_ratio_rgb(warm.text, warm.card) >= 7.0);

        let sharp = Palette::for_palette_style(ModernPaletteId::TitaniumNeon, false, "#0078d7", true);
        assert_eq!(sharp.card_rad(200, 120, 2.0), 0);
        assert_eq!(sharp.pill_rad(100, 60, 2.0), 0);
        let round = Palette::for_palette_style(ModernPaletteId::TitaniumNeon, false, "#0078d7", false);
        assert_eq!(round.card_rad(200, 120, 2.0), 24);
        assert_eq!(round.pill_rad(100, 60, 2.0), 30);
    }

    /// A window squeezed shorter than the minimum scrollbar thumb used to panic in
    /// `clamp(min_thumb, viewport.h)`; every tiny viewport must now yield a sane thumb.
    #[test]
    fn scrollbar_never_panics_on_tiny_viewports() {
        for scale in [1.0_f32, 2.0, 3.0] {
            for h in 1..64 {
                let vp = Rect::new(0, 0, 40, h);
                let sb = calc_scrollbar(vp, 10_000, 5_000, scale).expect("content overflows");
                assert!(sb.thumb.h >= 1 && sb.thumb.h <= h.max(1), "h={h} scale={scale}");
                assert!(sb.max_scroll >= 1);
            }
        }
        assert!(calc_scrollbar(Rect::new(0, 0, 40, 0), 100, 0, 2.0).is_none());
        assert!(calc_scrollbar(Rect::new(0, 0, 40, -5), 100, 0, 2.0).is_none());
        assert!(calc_scrollbar(Rect::new(0, 0, 40, 100), 50, 0, 2.0).is_none());
    }
}

#[cfg(test)]
mod clip_and_glyph_tests {
    use super::*;
    use crate::fontdb;
    use nfua_common_rs::text::TextMode;

    fn px_at(s: &ShmSurface, x: i32, y: i32) -> [u8; 4] {
        let o = ((y as usize) * s.width() as usize + x as usize) * 4;
        let p = s.pixels();
        [p[o], p[o + 1], p[o + 2], p[o + 3]]
    }

    /// A scrolled grid (rows straddling both edges, stacked shadows, selection highlight,
    /// sample text) must leave 0 pixels modified above `grid_top` and below `grid_bottom`.
    #[test]
    fn scrolled_grid_never_paints_outside_viewport() {
        let pal = Palette::from_mode(ThemeMode::Light, "#0078d7");
        let mut faces = FaceRenderer::new(TextMode::HardPixel).expect("libfreetype available");
        let installed = fontdb::installed_faces();
        let face = installed.iter().find(|f| f.file.ends_with(".ttf"));
        let (file, index) = face
            .map(|f| (f.file.clone(), f.index))
            .unwrap_or_else(|| ("/nonexistent.ttf".to_string(), 0));
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            let (w, h) = (900, 700);
            let mut s = ShmSurface::new_offscreen(w, h);
            // Distinct chrome pattern everywhere so any stray write is detectable.
            for y in 0..h as i32 {
                s.fill_rect(0, y, w as i32, 1, ((y * 7 % 256) as u8, 0x40, (y % 256) as u8));
            }
            let before = s.pixels().to_vec();
            let grid_top = (120.0 * scale) as i32;
            let grid_bottom = (h as i32) - (90.0 * scale) as i32;
            let cell_w = (100.0 * scale).round() as i32;
            let cell_h = (117.0 * scale).round() as i32;
            let stride_y = cell_h + (4.0 * scale).round() as i32;
            let mut clip = RowClip::default();
            for scroll in [17, 63, (cell_h / 2), cell_h - 3] {
                s.pixels_mut().copy_from_slice(&before);
                clip.save(&s, grid_top, grid_bottom);
                let origin_y = grid_top + (6.0 * scale) as i32 - scroll;
                for row in 0..6 {
                    for col in 0..6 {
                        let cell = Rect::new(8 + col * (cell_w + 4), origin_y + row * stride_y, cell_w, cell_h);
                        s.fill_rect(cell.x, cell.y, cell.w, cell.h, pal.item_sel);
                        s.stroke_rect(cell.x, cell.y, cell.w, cell.h, 1, pal.item_sel_border);
                        let tile = Rect::new(cell.x, cell.y + (4.0 * scale) as i32, cell.w, (72.0 * scale) as i32);
                        draw_font_tile(&mut s, &mut faces, &pal, tile, &file, index, col % 2 == 0, row == 1, scale, None);
                    }
                }
                clip.restore(&mut s);
                let stride = w as usize * 4;
                let top = grid_top as usize * stride;
                let bot = grid_bottom as usize * stride;
                let after = s.pixels();
                let above_changed = after[..top].iter().zip(&before[..top]).filter(|(a, b)| a != b).count();
                let below_changed = after[bot..].iter().zip(&before[bot..]).filter(|(a, b)| a != b).count();
                assert_eq!(above_changed, 0, "scale {scale} scroll {scroll}: bytes changed above grid_top");
                assert_eq!(below_changed, 0, "scale {scale} scroll {scroll}: bytes changed below grid_bottom");
                let inside_changed = after[top..bot].iter().zip(&before[top..bot]).any(|(a, b)| a != b);
                assert!(inside_changed, "scale {scale}: the grid itself must still be drawn");
            }
        }
    }

    /// The refresh glyph is a smooth anti-aliased arc + arrowhead: partial-coverage edge
    /// pixels exist, the stroke scales with DPI, and the gap at the top stays open.
    #[test]
    fn refresh_glyph_is_antialiased_and_scales() {
        let mut inked = Vec::new();
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            let sz = (16.0 * scale).round() as i32;
            let mut s = ShmSurface::new_offscreen(sz as u32 + 20, sz as u32 + 20);
            s.clear((255, 255, 255));
            draw_glyph_refresh(&mut s, Rect::new(10, 10, sz, sz), (0, 0, 0));
            let (mut full, mut partial, mut ink) = (0, 0, 0.0f32);
            for y in 0..s.height() as i32 {
                for x in 0..s.width() as i32 {
                    let v = px_at(&s, x, y)[0];
                    if v == 0 {
                        full += 1;
                    } else if v < 255 {
                        partial += 1;
                    }
                    ink += (255 - v) as f32 / 255.0;
                }
            }
            assert!(full > 0, "scale {scale}: solid stroke pixels");
            assert!(partial > 0, "scale {scale}: anti-aliased edge pixels");
            // The gap at about 1 o'clock (between the arrow tip and the arc start)
            // must stay background.
            let c = 10.0 + sz as f32 / 2.0;
            let rad = sz as f32 * 0.30;
            let a = (-55.0f32).to_radians();
            let gx = (c + rad * a.cos()) as i32;
            let gy = (c + rad * a.sin()) as i32;
            assert!(px_at(&s, gx, gy)[0] > 200, "scale {scale}: gap must stay open");
            // The opposite side of the ring is solidly inked.
            let by = (c + rad) as i32;
            assert!(px_at(&s, c as i32, by)[0] < 128, "scale {scale}: ring bottom inked");
            inked.push(ink);
        }
        // Ink grows monotonically with DPI (uniform stroke scaled cleanly).
        assert!(inked.windows(2).all(|w| w[1] > w[0]), "{inked:?}");
        assert!(inked[3] > inked[0] * 3.0, "{inked:?}");
    }
}
