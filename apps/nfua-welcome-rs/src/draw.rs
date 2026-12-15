//! Crisp 2D rendering primitives, official NFUA OS **C6 — Titanium Neon** palette & Code C
//! plush shapes (`nfua_common_rs::modern_ui`), wallpaper cover-scaler, and Welcome visual
//! cards (`UiStyleCard`, `StyleCard`, `ModeTile`, `FolderStyleTile`, `WallpaperCard`,
//! `Swatch`, `ToggleRow`, Step hero icons) on `nfua_common_rs::shm_surface::ShmSurface`.

use nfua_common_rs::icon_loader::{self, IconPixmap};
use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::shm_surface::{ShmSurface, NFUA_LOGO_BLUE, NFUA_LOGO_YELLOW};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use nfua_common_rs::themes_gallery::{ThemePreset, WallpaperPresetHint};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 > x0 && y1 > y0 {
            Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub stage: Rgb,
    pub card: Rgb,
    pub card_footer: Rgb,
    pub panel: Rgb,
    pub panel_line: Rgb,
    pub heading: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_disabled: Rgb,
    pub warn: Rgb,
    pub good: Rgb,
    pub banner: Rgb,
    pub banner_text: Rgb,
    pub step_off: Rgb,
    pub pill_bg: Rgb,
    pub tile: Rgb,
    pub tile_line: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub hover_list: Rgb,
    pub link: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_fg: Rgb,
    pub ring: Rgb,
    pub scrim: (u8, u8, u8, u8),
}

pub fn hex_rgb(hex: &str) -> Rgb {
    theme::hex_to_rgb(hex).unwrap_or((56, 152, 255))
}

/// Apply `modern_colors` overrides for BOTH dark and light presets with polarity checks,
/// secondary-slot auto-derivation, and WCAG contrast enforcement.
pub fn apply_modern_color_overrides(tok: &mut ModernTokens, overrides: &Map<String, Value>) {
    tok.apply_overrides(overrides);
}

impl Palette {
    pub fn from_tokens(tok: ModernTokens) -> Self {
        let accent = tok.accent;
        let accent_fg = tok.accent_ink;
        if tok.is_light {
            let banner = mix_rgb(tok.card, tok.warning, 0.16);
            let banner_text = theme::ensure_visible_on_bg((110, 62, 4), banner, 4.5);
            let link = theme::ensure_visible_on_bg(accent, tok.card, 4.5);
            Self {
                tok,
                stage: tok.canvas,
                card: tok.card,
                card_footer: tok.sidebar,
                panel: tok.card2,
                panel_line: tok.border,
                heading: tok.text,
                text: tok.text,
                text_dim: tok.muted,
                text_disabled: mix_rgb(tok.muted, tok.card, 0.45),
                warn: tok.danger,
                good: tok.success,
                banner,
                banner_text,
                step_off: tok.muted,
                pill_bg: tok.card2,
                tile: tok.card,
                tile_line: tok.border_strong,
                field: tok.card,
                field_border: tok.border_strong,
                button: tok.card2,
                button_hover: tok.hover,
                button_border: tok.border_strong,
                hover_list: tok.hover,
                link,
                accent,
                accent_hover: mix_rgb(accent, (0, 0, 0), 0.10),
                accent_fg,
                ring: accent,
                scrim: (tok.canvas.0, tok.canvas.1, tok.canvas.2, 198),
            }
        } else {
            // Official C6 — Titanium Neon (Code C plush shapes + high-contrast jet-black armor)
            let banner = mix_rgb(tok.card, tok.warning, 0.24);
            let banner_text =
                theme::ensure_visible_on_bg(mix_rgb(tok.warning, (255, 255, 255), 0.55), banner, 4.5);
            let link = theme::ensure_visible_on_bg(mix_rgb(accent, (255, 255, 255), 0.22), tok.card, 4.5);
            Self {
                tok,
                stage: tok.canvas,
                card: tok.card,
                card_footer: tok.sidebar,
                panel: tok.card2,
                panel_line: tok.border,
                heading: tok.text,
                text: tok.text,
                text_dim: tok.muted,
                text_disabled: mix_rgb(tok.muted, tok.card, 0.48),
                warn: tok.danger,
                good: tok.success,
                banner,
                banner_text,
                step_off: tok.muted,
                pill_bg: tok.card2,
                tile: tok.card2,
                tile_line: tok.border,
                field: tok.sidebar,
                field_border: tok.border_strong,
                button: tok.card2,
                button_hover: tok.hover,
                button_border: tok.border_strong,
                hover_list: tok.hover,
                link,
                accent,
                accent_hover: mix_rgb(accent, (255, 255, 255), 0.14),
                accent_fg,
                ring: accent,
                scrim: (tok.canvas.0, tok.canvas.1, tok.canvas.2, 188),
            }
        }
    }

    /// Calm Apple-minimal flagship palette (`#11151C` canvas, `#171C24` cards, `#262D38` 1px
    /// hairlines, `#182436` + `#3B82F6` selection ring, `#2563EB` primary CTA) when no custom
    /// theme preset is active.
    pub fn for_mode(light: bool, accent_override: Option<&str>) -> Self {
        let accent_hex = accent_override
            .and_then(theme::parse_hex)
            .unwrap_or_else(|| "#2563eb".to_string());
        let pal_id = nfua_common_rs::modern_ui::current_palette_id();
        let mut tok = ModernTokens::for_palette(pal_id, light, &accent_hex);
        let overrides = nfua_common_rs::modern_ui::current_custom_colors();
        let has_overrides = !overrides.is_empty();
        apply_modern_color_overrides(&mut tok, &overrides);
        if has_overrides {
            return Self::from_tokens(tok);
        }
        tok.r_window = 14;
        tok.r_card = 12;
        tok.r_tile = 10;
        tok.r_input = 8;
        tok.r_pill = 999;

        let accent = hex_rgb(&accent_hex);
        let ring = if accent_override.is_some() {
            accent
        } else {
            (0x3b, 0x82, 0xf6)
        };
        if light {
            let card = (0xff, 0xff, 0xff);
            let banner = mix_rgb(card, (0xd9, 0x77, 0x06), 0.12);
            let banner_text = theme::ensure_visible_on_bg((0x7c, 0x2d, 0x12), banner, 4.5);
            let link = theme::ensure_visible_on_bg(accent, card, 4.5);
            tok.canvas = (0xf2, 0xf5, 0xf9);
            tok.card = card;
            tok.card2 = (0xf8, 0xfa, 0xfc);
            tok.sidebar = (0xf8, 0xfa, 0xfc);
            tok.border = (0xe2, 0xe8, 0xf0);
            tok.border_strong = (0xcb, 0xd5, 0xe1);
            tok.hover = (0xf1, 0xf5, 0xf9);
            tok.accent = accent;
            tok.accent_ink = (0xff, 0xff, 0xff);
            tok.accent_soft = mix_rgb(card, ring, 0.10);
            tok.text = (0x0f, 0x17, 0x2a);
            tok.muted = (0x64, 0x74, 0x8b);
            Self {
                tok,
                stage: (0xee, 0xf2, 0xf6),
                card,
                card_footer: (0xf8, 0xfa, 0xfc),
                panel: (0xf8, 0xfa, 0xfc),
                panel_line: (0xe2, 0xe8, 0xf0),
                heading: (0x0f, 0x17, 0x2a),
                text: (0x1e, 0x29, 0x3b),
                text_dim: (0x64, 0x74, 0x8b),
                text_disabled: (0x94, 0xa3, 0xb8),
                warn: (0xdc, 0x26, 0x26),
                good: (0x16, 0xa3, 0x4a),
                banner,
                banner_text,
                step_off: (0x64, 0x74, 0x8b),
                pill_bg: (0xf1, 0xf5, 0xf9),
                tile: (0xf8, 0xfa, 0xfc),
                tile_line: (0xe2, 0xe8, 0xf0),
                field: (0xff, 0xff, 0xff),
                field_border: (0xd8, 0xe0, 0xeb),
                button: (0xf1, 0xf5, 0xf9),
                button_hover: (0xe2, 0xe8, 0xf0),
                button_border: (0xd8, 0xe0, 0xeb),
                hover_list: (0xf1, 0xf5, 0xf9),
                link,
                accent,
                accent_hover: mix_rgb(accent, (0, 0, 0), 0.10),
                accent_fg: (0xff, 0xff, 0xff),
                ring,
                scrim: (0xee, 0xf2, 0xf6, 200),
            }
        } else {
            let card = (0x11, 0x15, 0x1c);
            let banner = mix_rgb(card, (0xd9, 0x77, 0x06), 0.20);
            let banner_text = theme::ensure_visible_on_bg((0xfd, 0xe6, 0x8a), banner, 4.5);
            let link = theme::ensure_visible_on_bg((0x60, 0xa5, 0xfa), card, 4.5);
            let hairline = (0x26, 0x2d, 0x38);
            tok.canvas = (0x0b, 0x0e, 0x14);
            tok.card = card;
            tok.card2 = (0x17, 0x1c, 0x24);
            tok.sidebar = (0x0e, 0x12, 0x18);
            tok.border = hairline;
            tok.border_strong = (0x33, 0x3c, 0x4b);
            tok.hover = (0x1d, 0x24, 0x30);
            tok.accent = accent;
            tok.accent_ink = (0xff, 0xff, 0xff);
            tok.accent_soft = if accent_override.is_some() {
                mix_rgb(card, accent, 0.16)
            } else {
                (0x18, 0x24, 0x36)
            };
            tok.text = (0xf1, 0xf5, 0xf9);
            tok.muted = (0x94, 0xa3, 0xb8);
            Self {
                tok,
                stage: (0x0b, 0x0e, 0x14),
                card,
                card_footer: (0x0e, 0x12, 0x18),
                panel: (0x17, 0x1c, 0x24),
                panel_line: hairline,
                heading: (0xf1, 0xf5, 0xf9),
                text: (0xe2, 0xe8, 0xf0),
                text_dim: (0x94, 0xa3, 0xb8),
                text_disabled: (0x52, 0x60, 0x74),
                warn: (0xf8, 0x71, 0x71),
                good: (0x34, 0xd3, 0x99),
                banner,
                banner_text,
                step_off: (0x94, 0xa3, 0xb8),
                pill_bg: (0x17, 0x1c, 0x24),
                tile: (0x17, 0x1c, 0x24),
                tile_line: hairline,
                field: (0x13, 0x18, 0x20),
                field_border: hairline,
                button: (0x1b, 0x21, 0x2c),
                button_hover: (0x22, 0x29, 0x36),
                button_border: hairline,
                hover_list: (0x1e, 0x25, 0x32),
                link,
                accent,
                accent_hover: (0x3b, 0x82, 0xf6),
                accent_fg: (0xff, 0xff, 0xff),
                ring,
                scrim: (0x0b, 0x0e, 0x14, 192),
            }
        }
    }

    /// Build a full Welcome palette for a curated [`ThemePreset`], applying all Cozy Warm /
    /// Pastel / Dark `modern_colors` surface overrides immediately (including light surfaces!).
    pub fn for_preset(preset: &ThemePreset, accent_override: Option<&str>) -> Self {
        let accent_hex = accent_override
            .and_then(theme::parse_hex)
            .unwrap_or_else(|| preset.accent_hex.to_string());
        let mut tok = ModernTokens::for_palette(
            preset.modern_palette_id(),
            !preset.dark_mode,
            &accent_hex,
        );
        let overrides = preset.modern_colors_map();
        apply_modern_color_overrides(&mut tok, &overrides);
        if !preset.rounded_corners {
            tok.r_window = 0;
            tok.r_card = 2;
            tok.r_input = 2;
            tok.r_tile = 2;
            tok.r_pill = 2;
        }
        Self::from_tokens(tok)
    }
}

/// True when `r` fits completely inside `clip` (or no clip is active), allowing direct
/// `nfua_common_rs::modern_ui` drawing without scroll overflow.
#[inline]
pub fn is_fully_inside(r: Rect, clip: Option<Rect>) -> bool {
    match clip {
        None => true,
        Some(c) => r.x >= c.x && r.y >= c.y && r.right() <= c.right() && r.bottom() <= c.bottom(),
    }
}

/// Draw a Code C (`12 lpx`) elevated card with smooth analytical SDF AA corners and 1px hairline.
#[allow(clippy::too_many_arguments)]
pub fn draw_modern_card(
    surf: &mut ShmSurface,
    r: Rect,
    bg_override: Option<Rgb>,
    border_override: Option<(Rgb, i32)>,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let rad = ModernTokens::radius_px(pal.tok.r_card, r.w, r.h, s) as f32;
    let border = border_override
        .map(|(c, w)| (c, w as f32))
        .unwrap_or((pal.panel_line, 1.0));
    draw_calm_card(surf, r, rad, bg_override.unwrap_or(pal.panel), Some(border), clip);
}

/// Draw an elevated card using analytical SDF AA (`fill_round_rect`) with float radius & stroke width.
pub fn draw_calm_card(
    surf: &mut ShmSurface,
    r: Rect,
    radius_px: f32,
    bg: Rgb,
    border: Option<(Rgb, f32)>,
    clip: Option<Rect>,
) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    fill_round_rect(surf, r, radius_px, bg, border, clip);
}

/// Compute `y` for `draw_text_clipped` so the cap-height ink (or symbol ink) is optically
/// centered vertically inside `r` (`|top_gap - bot_gap| <= 1` physical pixel at every scale).
pub fn optical_center_y(
    text_engine: &mut TextEngine,
    r: Rect,
    sample: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let probe = if sample.chars().any(|c| c.is_ascii_alphanumeric()) {
        "H"
    } else if !sample.is_empty() {
        sample
    } else {
        "H"
    };
    let layout = text_engine.layout_line(probe, logical_px, scale, role);
    let mut min_top = i32::MAX;
    let mut max_bot = i32::MIN;
    for g in &layout.glyphs {
        if g.width_phys > 0 && g.height_phys > 0 {
            let t = -g.top_phys;
            let b = t + g.height_phys as i32;
            min_top = min_top.min(t);
            max_bot = max_bot.max(b);
        }
    }
    if min_top <= max_bot {
        let baseline_y = r.y + (r.h - min_top - max_bot) / 2;
        baseline_y - layout.ascent_phys
    } else {
        r.y + (r.h - layout.line_height_phys) / 2
    }
}

/// Compute `(tx, ty)` for optically centered single-line text inside `r`
/// (symmetric horizontal ink margins + `<= 1 px` vertical gap difference).
pub fn optical_center_xy(
    text_engine: &mut TextEngine,
    r: Rect,
    s_txt: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> (i32, i32) {
    let layout = text_engine.layout_line(s_txt, logical_px, scale, role);
    let mut min_x = i32::MAX;
    let mut max_x = i32::MIN;
    for g in &layout.glyphs {
        if g.width_phys > 0 {
            let l = g.x_phys + g.left_phys;
            min_x = min_x.min(l);
            max_x = max_x.max(l + g.width_phys as i32);
        }
    }
    let tx = if min_x < max_x {
        r.x + (r.w - (max_x - min_x)) / 2 - min_x
    } else {
        r.x + (r.w - layout.width_phys) / 2
    };
    let ty = optical_center_y(text_engine, r, s_txt, logical_px, scale, role);
    (tx, ty)
}

/// Draw a full-pill toggle switch with analytical SDF AA corners and optically centered label.
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    on: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let sw = px(36.0).max(20);
    let sh = px(20.0).max(12);
    let sy = r.y + (r.h - sh) / 2;
    let tr = Rect::new(r.x, sy, sw, sh);

    let track = if !enabled {
        pal.panel_line
    } else if on {
        pal.accent
    } else if hovered {
        mix_rgb(pal.tok.border_strong, pal.accent, 0.35)
    } else {
        pal.tok.border_strong
    };
    fill_round_rect(surf, tr, (sh as f32) * 0.5, track, None, clip);
    let pad = (sh / 7).max(2);
    let knob = (sh - pad * 2).max(4);
    let kx = if on { tr.x + tr.w - pad - knob } else { tr.x + pad };
    let knob_col = if enabled { (255, 255, 255) } else { pal.text_dim };
    fill_round_rect(
        surf,
        Rect::new(kx, tr.y + pad, knob, knob),
        (knob as f32) * 0.5,
        knob_col,
        None,
        clip,
    );

    let col = if !enabled {
        pal.text_disabled
    } else if hovered {
        pal.heading
    } else {
        pal.text
    };
    let max_tw = (r.w - sw - px(10.0)).max(20);
    let elided = text.elide_right(label, max_tw, 12.0, s, FontRole::UiRegular);
    let ty = optical_center_y(text, r, &elided, 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + sw + px(9.0),
        ty,
        12.0,
        s,
        FontRole::UiRegular,
        col,
        clip,
    );
}

#[inline]
pub fn blend_pixel(buf: &mut [u8], sw: i32, sh: i32, x: i32, y: i32, rgb: Rgb, alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 || x >= sw || y >= sh {
        return;
    }
    let idx = ((y as usize) * (sw as usize) + (x as usize)) * 4;
    if alpha == 255 {
        buf[idx] = rgb.2;
        buf[idx + 1] = rgb.1;
        buf[idx + 2] = rgb.0;
        buf[idx + 3] = 255;
    } else {
        let a = alpha as u32;
        let inv = 255 - a;
        buf[idx] = ((rgb.2 as u32 * a + buf[idx] as u32 * inv + 127) / 255) as u8;
        buf[idx + 1] = ((rgb.1 as u32 * a + buf[idx + 1] as u32 * inv + 127) / 255) as u8;
        buf[idx + 2] = ((rgb.0 as u32 * a + buf[idx + 2] as u32 * inv + 127) / 255) as u8;
        buf[idx + 3] = 255;
    }
}

/// Signed distance to a rounded box centered at `(0,0)` with half-size `(bx, by)` and corner radius `r`.
#[inline]
fn sd_round_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - r
}

pub fn fill_rect_clipped(surf: &mut ShmSurface, r: Rect, rgb: Rgb, clip: Option<Rect>) {
    let full = Rect::new(0, 0, surf.width() as i32, surf.height() as i32);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    surf.fill_rect(bounds.x, bounds.y, bounds.w, bounds.h, rgb);
}

pub fn fill_round_rect(
    surf: &mut ShmSurface,
    r: Rect,
    radius: f32,
    fill: Rgb,
    border: Option<(Rgb, f32)>,
    clip: Option<Rect>,
) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let rad = radius.max(0.0).min((r.w.min(r.h) as f32) * 0.5);
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    if rad <= 0.5 {
        surf.fill_rect(bounds.x, bounds.y, bounds.w, bounds.h, fill);
        if let Some((bcol, bw)) = border {
            let t = (bw.round() as i32).max(1);
            // Draw 4 clipped border edges
            fill_rect_clipped(surf, Rect::new(r.x, r.y, r.w, t), bcol, clip);
            fill_rect_clipped(surf, Rect::new(r.x, r.bottom() - t, r.w, t), bcol, clip);
            fill_rect_clipped(surf, Rect::new(r.x, r.y, t, r.h), bcol, clip);
            fill_rect_clipped(surf, Rect::new(r.right() - t, r.y, t, r.h), bcol, clip);
        }
        return;
    }
    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let bx = r.w as f32 * 0.5;
    let by = r.h as f32 * 0.5;
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let dy = py as f32 + 0.5 - cy;
        for px in bounds.x..bounds.right() {
            let dx = px as f32 + 0.5 - cx;
            let dist = sd_round_box(dx, dy, bx, by, rad);
            if dist >= 0.75 {
                continue;
            }
            let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
            let a_outer = (outer_cov * 255.0).round() as u8;
            if let Some((bcol, bw)) = border {
                let inner_dist = dist + bw;
                if inner_dist >= 0.5 {
                    blend_pixel(buf, sw, sh, px, py, bcol, a_outer);
                } else if inner_dist <= -0.5 {
                    blend_pixel(buf, sw, sh, px, py, fill, a_outer);
                } else {
                    let t = (inner_dist + 0.5).clamp(0.0, 1.0);
                    let mix = (
                        (fill.0 as f32 * (1.0 - t) + bcol.0 as f32 * t).round() as u8,
                        (fill.1 as f32 * (1.0 - t) + bcol.1 as f32 * t).round() as u8,
                        (fill.2 as f32 * (1.0 - t) + bcol.2 as f32 * t).round() as u8,
                    );
                    blend_pixel(buf, sw, sh, px, py, mix, a_outer);
                }
            } else {
                blend_pixel(buf, sw, sh, px, py, fill, a_outer);
            }
        }
    }
}

pub fn fill_circle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    color: Rgb,
    clip: Option<Rect>,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let r = Rect::new(
        (cx - radius - 1.5).floor() as i32,
        (cy - radius - 1.5).floor() as i32,
        (radius * 2.0 + 4.0).ceil() as i32,
        (radius * 2.0 + 4.0).ceil() as i32,
    );
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let dy = py as f32 + 0.5 - cy;
        for px in bounds.x..bounds.right() {
            let dx = px as f32 + 0.5 - cx;
            let dist = dx.hypot(dy) - radius;
            if dist < 0.75 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                blend_pixel(buf, sw, sh, px, py, color, (cov * 255.0).round() as u8);
            }
        }
    }
}

pub fn stroke_circle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    thickness: f32,
    color: Rgb,
    clip: Option<Rect>,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let half = thickness * 0.5;
    let r = Rect::new(
        (cx - radius - half - 1.5).floor() as i32,
        (cy - radius - half - 1.5).floor() as i32,
        ((radius + half) * 2.0 + 4.0).ceil() as i32,
        ((radius + half) * 2.0 + 4.0).ceil() as i32,
    );
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let dy = py as f32 + 0.5 - cy;
        for px in bounds.x..bounds.right() {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx.hypot(dy) - radius).abs() - half;
            if dist < 0.75 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                blend_pixel(buf, sw, sh, px, py, color, (cov * 255.0).round() as u8);
            }
        }
    }
}

pub fn draw_line(
    surf: &mut ShmSurface,
    p0: (f32, f32),
    p1: (f32, f32),
    thickness: f32,
    color: Rgb,
    clip: Option<Rect>,
) {
    let (x0, y0) = p0;
    let (x1, y1) = p1;
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let half = (thickness * 0.5).max(0.5);
    let min_x = (x0.min(x1) - half - 1.5).floor() as i32;
    let max_x = (x0.max(x1) + half + 1.5).ceil() as i32;
    let min_y = (y0.min(y1) - half - 1.5).floor() as i32;
    let max_y = (y0.max(y1) + half + 1.5).ceil() as i32;
    let r = Rect::new(min_x, min_y, (max_x - min_x).max(1), (max_y - min_y).max(1));
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let vx = x1 - x0;
    let vy = y1 - y0;
    let len2 = vx * vx + vy * vy;
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let fy = py as f32 + 0.5;
        for px in bounds.x..bounds.right() {
            let fx = px as f32 + 0.5;
            let t = if len2 > 1e-6 {
                (((fx - x0) * vx + (fy - y0) * vy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = x0 + t * vx;
            let cy = y0 + t * vy;
            let dist = (fx - cx).hypot(fy - cy) - half;
            if dist < 0.75 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                blend_pixel(buf, sw, sh, px, py, color, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Draw text clipped to `clip` (using `TextEngine` directly onto the BGRA surface).
#[allow(clippy::too_many_arguments)]
pub fn draw_text_clipped(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    s: &str,
    x: i32,
    y: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    clip: Option<Rect>,
) -> i32 {
    if s.is_empty() {
        return 0;
    }
    let sw = surf.width();
    let sh = surf.height();
    let (ascent, _desc, _lh) = text_engine.line_metrics(logical_px, scale, role);
    let baseline_y = y + ascent;
    if let Some(c) = clip {
        if baseline_y - ascent >= c.bottom() || baseline_y + ascent < c.y {
            return 0;
        }
        let layout = text_engine.layout_line(s, logical_px, scale, role);
        let tw = layout.width_phys;
        if x >= c.x && x + tw <= c.right() && y >= c.y && y + layout.line_height_phys <= c.bottom()
        {
            return text_engine.draw_line_bgra(
                surf.pixels_mut(),
                sw,
                sh,
                x,
                baseline_y,
                c.right(),
                s,
                logical_px,
                scale,
                role,
                color,
            );
        }
        let bw = (tw + 8).max(1) as u32;
        let bh = (layout.line_height_phys + 8).max(1) as u32;
        let mut tmp = vec![0u8; (bw as usize) * (bh as usize) * 4];
        let ox = x;
        let oy = y;
        let dst = surf.pixels_mut();
        for ty in 0..bh as i32 {
            let sy = oy + ty;
            if sy < 0 || sy >= sh as i32 {
                continue;
            }
            for tx in 0..bw as i32 {
                let sx = ox + tx;
                if sx < 0 || sx >= sw as i32 {
                    continue;
                }
                let si = ((sy as usize) * (sw as usize) + (sx as usize)) * 4;
                let di = ((ty as usize) * (bw as usize) + (tx as usize)) * 4;
                tmp[di..di + 4].copy_from_slice(&dst[si..si + 4]);
            }
        }
        text_engine.draw_line_bgra(&mut tmp, bw, bh, 0, ascent, bw as i32, s, logical_px, scale, role, color);
        for ty in 0..bh as i32 {
            let sy = oy + ty;
            if sy < c.y || sy >= c.bottom() || sy < 0 || sy >= sh as i32 {
                continue;
            }
            for tx in 0..bw as i32 {
                let sx = ox + tx;
                if sx < c.x || sx >= c.right() || sx < 0 || sx >= sw as i32 {
                    continue;
                }
                let si = ((ty as usize) * (bw as usize) + (tx as usize)) * 4;
                let di = ((sy as usize) * (sw as usize) + (sx as usize)) * 4;
                dst[di..di + 4].copy_from_slice(&tmp[si..si + 4]);
            }
        }
        return tw;
    }
    text_engine.draw_line_bgra(
        surf.pixels_mut(),
        sw,
        sh,
        x,
        baseline_y,
        sw as i32,
        s,
        logical_px,
        scale,
        role,
        color,
    )
}

/// Word-wrap text into lines fitting within `max_w_phys` physical pixels.
pub fn wrap_lines(
    text_engine: &mut TextEngine,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w_phys: i32,
) -> Vec<String> {
    let mut out = Vec::new();
    let max_w = max_w_phys.max(20);
    for para in text.split('\n') {
        if para.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text_engine.measure_width(&cand, logical_px, scale, role) <= max_w {
                cur = cand;
            } else {
                if !cur.is_empty() {
                    out.push(cur);
                }
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Decoded active-region image (cropped free of transparent letterbox bars).
pub struct DecodedImage {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

impl DecodedImage {
    /// Decode a wallpaper / preview image and shrink it to fit `max_side × max_side`.
    ///
    /// Raster formats (JPEG, PNG, WebP, BMP, GIF) go through the `image` crate, sniffing the
    /// content first so a mislabelled extension still decodes; SVG goes through the shared icon
    /// loader. Returns `None` for unreadable or fully transparent files.
    pub fn decode_file(path: &str, max_side: u32) -> Option<Self> {
        let p = Path::new(path);
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "svg" || ext == "svgz" {
            let pm = icon_loader::decode_icon_file(p, max_side)?;
            return Self::from_icon_pixmap(pm);
        }
        let bytes = std::fs::read(p).ok()?;
        Self::decode_bytes(&bytes, max_side)
    }

    /// Decode raster image bytes (format sniffed from the content).
    pub fn decode_bytes(bytes: &[u8], max_side: u32) -> Option<Self> {
        let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        let img = reader.decode().ok()?;
        let side = max_side.max(1);
        let img = if img.width() > side || img.height() > side {
            img.thumbnail(side, side)
        } else {
            img
        };
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        Self::from_icon_pixmap(IconPixmap {
            w,
            h,
            rgba: rgba.into_raw(),
        })
    }

    fn from_icon_pixmap(pm: IconPixmap) -> Option<Self> {
        let w = pm.w as usize;
        let h = pm.h as usize;
        if w == 0 || h == 0 {
            return None;
        }
        let mut min_x = w;
        let mut min_y = h;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        for y in 0..h {
            for x in 0..w {
                if pm.rgba[(y * w + x) * 4 + 3] > 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if max_x < min_x || max_y < min_y {
            return None;
        }
        let cw = max_x - min_x + 1;
        let ch = max_y - min_y + 1;
        let mut rgba = vec![0u8; cw * ch * 4];
        for y in 0..ch {
            let src_row = ((min_y + y) * w + min_x) * 4;
            let dst_row = y * cw * 4;
            rgba[dst_row..dst_row + cw * 4].copy_from_slice(&pm.rgba[src_row..src_row + cw * 4]);
        }
        Some(Self {
            w: cw as u32,
            h: ch as u32,
            rgba,
        })
    }
}

/// Longest side of a decoded wallpaper thumbnail.
pub const THUMB_SIDE: u32 = 260;

/// Cache of decoded wallpapers (JPEG / PNG / WebP / SVG) for backdrop and thumbnail previews.
#[derive(Default)]
pub struct WallpaperCache {
    decoded: HashMap<(String, u32), DecodedImage>,
}

impl WallpaperCache {
    pub fn insert(&mut self, path: String, max_side: u32, img: DecodedImage) {
        self.decoded.insert((path, max_side), img);
    }

    pub fn get_cached(&self, path: &str, max_side: u32) -> Option<&DecodedImage> {
        self.decoded.get(&(path.to_string(), max_side))
    }
}

/// Cover-scale a `DecodedImage` into `dst_rect` with optional rounded corners and optional scrim.
#[allow(clippy::too_many_arguments)]
pub fn blit_image_cover(
    surf: &mut ShmSurface,
    img: &DecodedImage,
    dst: Rect,
    radius: f32,
    scrim: Option<(u8, u8, u8, u8)>,
    clip: Option<Rect>,
) {
    if dst.w <= 0 || dst.h <= 0 || img.w == 0 || img.h == 0 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match dst.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match dst.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let iw = img.w as f32;
    let ih = img.h as f32;
    let dw = dst.w as f32;
    let dh = dst.h as f32;
    let scale = (dw / iw).max(dh / ih);
    let scaled_w = iw * scale;
    let scaled_h = ih * scale;
    let off_x = (scaled_w - dw) * 0.5;
    let off_y = (scaled_h - dh) * 0.5;

    let rad = radius.max(0.0).min((dst.w.min(dst.h) as f32) * 0.5);
    let cx = dst.x as f32 + dw * 0.5;
    let cy = dst.y as f32 + dh * 0.5;
    let bx = dw * 0.5;
    let by = dh * 0.5;

    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let sy_f = ((py - dst.y) as f32 + off_y) / scale;
        let sy = (sy_f.floor() as i32).clamp(0, img.h as i32 - 1) as usize;
        let dy = py as f32 + 0.5 - cy;
        for px in bounds.x..bounds.right() {
            let cov = if rad > 0.5 {
                let dx = px as f32 + 0.5 - cx;
                let dist = sd_round_box(dx, dy, bx, by, rad);
                if dist >= 0.75 {
                    continue;
                }
                (0.5 - dist).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let sx_f = ((px - dst.x) as f32 + off_x) / scale;
            let sx = (sx_f.floor() as i32).clamp(0, img.w as i32 - 1) as usize;
            let si = (sy * img.w as usize + sx) * 4;
            let mut r = img.rgba[si];
            let mut g = img.rgba[si + 1];
            let mut b = img.rgba[si + 2];
            if let Some((sr, sg, sb, sa)) = scrim {
                let a = sa as u32;
                let inv = 255 - a;
                r = ((sr as u32 * a + r as u32 * inv + 127) / 255) as u8;
                g = ((sg as u32 * a + g as u32 * inv + 127) / 255) as u8;
                b = ((sb as u32 * a + b as u32 * inv + 127) / 255) as u8;
            }
            blend_pixel(buf, sw, sh, px, py, (r, g, b), (cov * 255.0).round() as u8);
        }
    }
}

/// Draw step hero vector icons (40×40 logical px, accent tinted) matching `nfua-welcome`.
pub fn draw_step_hero_icon(surf: &mut ShmSurface, step_key: &str, r: Rect, color: Rgb, s: f32) {
    let px = |v: f32| v * s;
    let lw = px(2.2).max(1.5);
    match step_key {
        "network" => {
            // Wi-Fi arcs + center dot
            let cx = r.x as f32 + r.w as f32 * 0.5;
            let cy = r.y as f32 + r.h as f32 * 0.76;
            fill_circle(surf, cx, cy, px(3.0), color, None);
            for rad in [px(9.0), px(15.0), px(21.0)] {
                let steps = 28;
                let a0 = -std::f32::consts::FRAC_PI_4 * 3.0;
                let a1 = -std::f32::consts::FRAC_PI_4;
                for i in 0..steps {
                    let t0 = a0 + (a1 - a0) * (i as f32 / steps as f32);
                    let t1 = a0 + (a1 - a0) * ((i + 1) as f32 / steps as f32);
                    draw_line(
                        surf,
                        (cx + rad * t0.cos(), cy + rad * t0.sin()),
                        (cx + rad * t1.cos(), cy + rad * t1.sin()),
                        lw,
                        color,
                        None,
                    );
                }
            }
        }
        "system" => {
            // Monitor outline + stand, with a small power symbol on the screen
            let x0 = r.x as f32 + px(4.0);
            let y0 = r.y as f32 + px(6.0);
            let x1 = r.x as f32 + px(36.0);
            let y1 = r.y as f32 + px(28.0);
            draw_line(surf, (x0, y0), (x1, y0), lw, color, None);
            draw_line(surf, (x0, y1), (x1, y1), lw, color, None);
            draw_line(surf, (x0, y0), (x0, y1), lw, color, None);
            draw_line(surf, (x1, y0), (x1, y1), lw, color, None);
            let cx = r.x as f32 + px(20.0);
            draw_line(surf, (cx, y1), (cx, r.y as f32 + px(34.0)), lw, color, None);
            draw_line(surf, (cx - px(7.0), r.y as f32 + px(34.0)), (cx + px(7.0), r.y as f32 + px(34.0)), lw, color, None);
            let pcy = (y0 + y1) * 0.5 + px(1.0);
            stroke_circle(surf, cx, pcy, px(5.5), lw * 0.85, color, None);
            draw_line(surf, (cx, pcy - px(8.0)), (cx, pcy - px(1.5)), lw * 0.85, color, None);
        }
        "look" => {
            // Paint brush silhouette (matching shot_py_look_dark.png)
            let bx = r.x as f32 + px(8.0);
            let by = r.y as f32 + px(4.0);
            let bw = px(24.0);
            let bh = px(18.0);
            // Brush head box
            draw_line(surf, (bx, by), (bx + bw, by), lw, color, None);
            draw_line(surf, (bx, by), (bx, by + bh), lw, color, None);
            draw_line(surf, (bx + bw, by), (bx + bw, by + bh), lw, color, None);
            draw_line(surf, (bx, by + bh * 0.62), (bx + bw, by + bh * 0.62), lw, color, None);
            // Bristle notches
            draw_line(surf, (bx + bw * 0.35, by), (bx + bw * 0.35, by + px(5.0)), lw * 0.85, color, None);
            draw_line(surf, (bx + bw * 0.65, by), (bx + bw * 0.65, by + px(4.0)), lw * 0.85, color, None);
            // Taper to handle
            let hx = bx + bw * 0.5;
            let hy0 = by + bh;
            let hy1 = r.y as f32 + px(35.0);
            let hw = px(4.0);
            draw_line(surf, (bx, hy0), (hx - hw, hy0 + px(4.0)), lw, color, None);
            draw_line(surf, (bx + bw, hy0), (hx + hw, hy0 + px(4.0)), lw, color, None);
            draw_line(surf, (hx - hw, hy0 + px(4.0)), (hx - hw, hy1), lw, color, None);
            draw_line(surf, (hx + hw, hy0 + px(4.0)), (hx + hw, hy1), lw, color, None);
            draw_line(surf, (hx - hw, hy1), (hx + hw, hy1), lw, color, None);
        }
        "extras" => {
            // 2×2 tiles + top-right plus (matching shot_py_extras_dark.png)
            let sz = px(13.0).round() as i32;
            let gap = px(3.0).round() as i32;
            let x0 = r.x + px(5.0).round() as i32;
            let y0 = r.y + px(5.0).round() as i32;
            let stroke_box = |surf: &mut ShmSurface, bx: i32, by: i32| {
                let sw = surf.width() as i32;
                let sh = surf.height() as i32;
                let cx = bx as f32 + sz as f32 * 0.5;
                let cy = by as f32 + sz as f32 * 0.5;
                let hx = sz as f32 * 0.5;
                let rad = px(2.5);
                let buf = surf.pixels_mut();
                for py in by.max(0)..(by + sz).min(sh) {
                    let dy = py as f32 + 0.5 - cy;
                    for px_i in bx.max(0)..(bx + sz).min(sw) {
                        let dx = px_i as f32 + 0.5 - cx;
                        let d = sd_round_box(dx, dy, hx, hx, rad);
                        if d <= 0.5 && d >= -(lw + 0.5) {
                            let cov = (0.5 - d).min(d + lw + 0.5).clamp(0.0, 1.0);
                            blend_pixel(buf, sw, sh, px_i, py, color, (cov * 255.0).round() as u8);
                        }
                    }
                }
            };
            stroke_box(surf, x0, y0);
            stroke_box(surf, x0, y0 + sz + gap);
            stroke_box(surf, x0 + sz + gap, y0 + sz + gap);
            // Plus sign in top-right quadrant
            let pcx = (x0 + sz + gap) as f32 + sz as f32 * 0.5;
            let pcy = y0 as f32 + sz as f32 * 0.5;
            let arm = px(5.5);
            draw_line(surf, (pcx - arm, pcy), (pcx + arm, pcy), lw, color, None);
            draw_line(surf, (pcx, pcy - arm), (pcx, pcy + arm), lw, color, None);
        }
        "done" => {
            let cx = r.x as f32 + r.w as f32 * 0.5;
            let cy = r.y as f32 + r.h as f32 * 0.5;
            stroke_circle(surf, cx, cy, px(16.0), lw, color, None);
            draw_line(
                surf,
                (cx - px(7.0), cy + px(0.5)),
                (cx - px(2.0), cy + px(5.5)),
                lw * 1.1,
                color,
                None,
            );
            draw_line(
                surf,
                (cx - px(2.0), cy + px(5.5)),
                (cx + px(8.0), cy - px(5.5)),
                lw * 1.1,
                color,
                None,
            );
        }
        _ => {}
    }
}

#[inline]
fn draw_mini_nfua_logo(
    surf: &mut ShmSurface,
    lx: i32,
    ly: i32,
    sq: i32,
    sq_gap: i32,
    tb_bg: Rgb,
    clip: Option<Rect>,
) {
    let logo_sz = sq * 3 + sq_gap * 2;
    if theme::contrast_ratio_rgb(NFUA_LOGO_BLUE, tb_bg) < 2.1 {
        fill_rect_clipped(
            surf,
            Rect::new(lx - 1, ly - 1, logo_sz + 2, logo_sz + 2),
            (0x0c, 0x10, 0x18),
            clip,
        );
    }
    for row in 0..3 {
        for col_i in 0..3 {
            let c = if row == 1 && col_i == 1 {
                NFUA_LOGO_YELLOW
            } else {
                NFUA_LOGO_BLUE
            };
            fill_rect_clipped(
                surf,
                Rect::new(lx + col_i * (sq + sq_gap), ly + row * (sq + sq_gap), sq, sq),
                c,
                clip,
            );
        }
    }
}

/// Draw `ModeTile` (Dark / Light preview tile) with 12 lpx SDF AA corners & 1.5 lpx selection ring.
#[allow(clippy::too_many_arguments)]
pub fn draw_mode_tile(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    preview_light: bool,
    label: &str,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if checked {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.tile
    };
    let (bcol, bw) = if checked {
        (pal.ring, (1.5 * s).max(1.5))
    } else if hovered {
        (pal.tok.border_strong, 1.0)
    } else {
        (pal.tile_line, 1.0)
    };
    draw_calm_card(surf, r, pxf(12.0), bg, Some((bcol, bw)), clip);

    let tp = Palette::for_mode(preview_light, None);
    let pad = px(8.0);
    let label_h = px(22.0);
    let scr_h = (r.h - pad * 2 - label_h).max(px(36.0));
    let scr = Rect::new(r.x + pad, r.y + pad, (r.w - pad * 2).max(px(40.0)), scr_h);
    let scr_rad = pxf(6.0);

    // Mini desktop backdrop + taskbar cleanly clipped to scr's rounded corners
    let tb_h = (scr.h * 18 / 100).clamp(px(8.0), px(14.0));
    let tb_y = scr.bottom() - tb_h;
    let tb_frac = tb_h as f32 / scr.h.max(1) as f32;
    let top_bg = if preview_light {
        mix_rgb(tp.stage, (219, 234, 254), 0.35)
    } else {
        mix_rgb(tp.stage, pal.ring, 0.14)
    };
    let bot_bg = tp.stage;
    draw_rounded_artwork(surf, scr, scr_rad, Some((tp.panel_line, 1.0)), clip, |_u, v, _asp| {
        if v >= 1.0 - tb_frac {
            [tp.card_footer.0 as f32, tp.card_footer.1 as f32, tp.card_footer.2 as f32]
        } else {
            let t = (v / (1.0 - tb_frac).max(0.01)).clamp(0.0, 1.0);
            [
                top_bg.0 as f32 * (1.0 - t) + bot_bg.0 as f32 * t,
                top_bg.1 as f32 * (1.0 - t) + bot_bg.1 as f32 * t,
                top_bg.2 as f32 * (1.0 - t) + bot_bg.2 as f32 * t,
            ]
        }
    });
    let sq = if scr.h >= px(60.0) { px(2.0).max(2) } else { px(1.5).max(1) };
    let sq_gap = px(1.0).max(1);
    let logo_sz = sq * 3 + sq_gap * 2;
    let lx = scr.x + px(6.0);
    let ly = tb_y + (tb_h - logo_sz) / 2;
    draw_mini_nfua_logo(surf, lx, ly, sq, sq_gap, tp.card_footer, clip);
    fill_round_rect(
        surf,
        Rect::new(lx + logo_sz + px(5.0), tb_y + (tb_h - px(4.0).max(2)) / 2, px(16.0), px(4.0).max(2)),
        pxf(1.5),
        mix_rgb(tp.card_footer, tp.text_dim, 0.35),
        None,
        clip,
    );

    // Proportioned mini-window inside desktop area
    let desk_h = (scr.h - tb_h).max(px(20.0));
    let win_w = (scr.w * 60 / 100).max(px(40.0));
    let win_h = (desk_h * 72 / 100).max(px(18.0));
    let win = Rect::new(scr.x + (scr.w - win_w) / 2, scr.y + (desk_h - win_h) / 2, win_w, win_h);
    fill_round_rect(surf, win, pxf(4.0), tp.card, Some((tp.panel_line, 1.0)), clip);
    let bar_h = (win.h * 22 / 100).clamp(px(5.0), px(10.0));
    fill_rect_clipped(surf, Rect::new(win.x + 1, win.y + 1, win.w - 2, bar_h), pal.ring, clip);
    let line_x = win.x + px(7.0);
    let line_y = win.y + bar_h + px(6.0);
    let line_h = px(4.0).max(2);
    if line_y + line_h < win.bottom() - px(3.0) {
        fill_round_rect(
            surf,
            Rect::new(line_x, line_y, (win.w * 48 / 100).max(8), line_h),
            pxf(2.0),
            mix_rgb(tp.card, tp.heading, 0.25),
            None,
            clip,
        );
    }
    let line2_y = line_y + line_h + px(4.0);
    if line2_y + line_h < win.bottom() - px(3.0) {
        fill_round_rect(
            surf,
            Rect::new(line_x, line2_y, (win.w * 72 / 100).max(10), line_h),
            pxf(2.0),
            mix_rgb(tp.card, tp.text_dim, 0.20),
            None,
            clip,
        );
    }

    let role = if checked {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let label_r = Rect::new(r.x, scr.bottom() + px(2.0), r.w, (r.bottom() - scr.bottom() - px(4.0)).max(12));
    let (tx, ty) = optical_center_xy(text, label_r, label, 11.5, s, role);
    draw_text_clipped(surf, text, label, tx, ty, 11.5, s, role, if checked { pal.heading } else { pal.text }, clip);
}

/// Draw `StylePresetTile` (`Classic` / `Modern`) with 12 lpx SDF AA corners & 1.5 lpx selection ring.
#[allow(clippy::too_many_arguments)]
pub fn draw_style_preset_tile(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    is_modern: bool,
    title: &str,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if checked {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.tile
    };
    let (bcol, bw) = if checked {
        (pal.ring, (1.5 * s).max(1.5))
    } else if hovered {
        (pal.tok.border_strong, 1.0)
    } else {
        (pal.tile_line, 1.0)
    };
    draw_calm_card(surf, r, pxf(12.0), bg, Some((bcol, bw)), clip);

    let pad = px(8.0);
    let label_h = px(22.0);
    let scr_h = (r.h - pad * 2 - label_h).max(px(36.0));
    let scr = Rect::new(r.x + pad, r.y + pad, (r.w - pad * 2).max(px(40.0)), scr_h);
    let scr_rad = if is_modern { pxf(6.0) } else { pxf(1.5) };
    fill_round_rect(surf, scr, scr_rad, pal.stage, Some((pal.panel_line, 1.0)), clip);

    // Mini taskbar: classic = sharp left-aligned Start + app bars, modern = centered dock pills
    let tb_h = (scr.h * 19 / 100).clamp(px(8.0), px(14.0));
    let tb_y = scr.bottom() - tb_h - 1;
    fill_rect_clipped(surf, Rect::new(scr.x + 1, tb_y, scr.w - 2, tb_h), pal.card_footer, clip);
    let sq = if scr.h >= px(60.0) { px(2.0).max(2) } else { px(1.5).max(1) };
    let sq_gap = px(1.0).max(1);
    let logo_sz = sq * 3 + sq_gap * 2;
    let pill_h = (tb_h - px(5.0)).max(3);
    let pill_y = tb_y + (tb_h - pill_h) / 2;
    if is_modern {
        let dock_w = logo_sz + px(28.0);
        let dock_x = scr.x + (scr.w - dock_w) / 2;
        draw_mini_nfua_logo(surf, dock_x, tb_y + (tb_h - logo_sz) / 2, sq, sq_gap, pal.card_footer, clip);
        fill_round_rect(
            surf,
            Rect::new(dock_x + logo_sz + px(5.0), pill_y, px(22.0), pill_h),
            pill_h as f32 * 0.5,
            pal.ring,
            None,
            clip,
        );
    } else {
        let lx = scr.x + px(5.0);
        draw_mini_nfua_logo(surf, lx, tb_y + (tb_h - logo_sz) / 2, sq, sq_gap, pal.card_footer, clip);
        fill_rect_clipped(
            surf,
            Rect::new(lx + logo_sz + px(5.0), pill_y, px(20.0), pill_h),
            pal.ring,
            clip,
        );
        fill_rect_clipped(
            surf,
            Rect::new(lx + logo_sz + px(28.0), pill_y, px(14.0), pill_h),
            mix_rgb(pal.card_footer, pal.text_dim, 0.30),
            clip,
        );
    }

    // Proportioned mini-window: sharp 0px for Classic, plush rounded for Modern
    let desk_h = (scr.h - tb_h).max(px(20.0));
    let win_w = (scr.w * 60 / 100).max(px(40.0));
    let win_h = (desk_h * 72 / 100).max(px(18.0));
    let win = Rect::new(scr.x + (scr.w - win_w) / 2, scr.y + (desk_h - win_h) / 2, win_w, win_h);
    let win_rad = if is_modern { pxf(5.0) } else { 0.0 };
    fill_round_rect(surf, win, win_rad, pal.panel, Some((pal.panel_line, 1.0)), clip);
    let bar_h = (win.h * 22 / 100).clamp(px(5.0), px(10.0));
    if is_modern {
        fill_round_rect(
            surf,
            Rect::new(win.x + px(4.0), win.y + px(3.0), win.w - px(8.0), bar_h),
            pxf(2.5),
            mix_rgb(pal.panel, pal.ring, 0.25),
            None,
            clip,
        );
    } else {
        fill_rect_clipped(surf, Rect::new(win.x + 1, win.y + 1, win.w - 2, bar_h), pal.ring, clip);
    }
    let line_x = win.x + px(7.0);
    let line_y = win.y + bar_h + px(6.0);
    let line_h = px(4.0).max(2);
    if line_y + line_h < win.bottom() - px(3.0) {
        fill_round_rect(
            surf,
            Rect::new(line_x, line_y, (win.w * 46 / 100).max(8), line_h),
            if is_modern { pxf(2.0) } else { 0.0 },
            pal.ring,
            None,
            clip,
        );
    }
    let line2_y = line_y + line_h + px(4.0);
    if line2_y + line_h < win.bottom() - px(3.0) {
        fill_round_rect(
            surf,
            Rect::new(line_x, line2_y, (win.w * 72 / 100).max(10), line_h),
            if is_modern { pxf(2.0) } else { 0.0 },
            mix_rgb(pal.panel, pal.text_dim, 0.22),
            None,
            clip,
        );
    }

    let role = if checked {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let label_r = Rect::new(r.x, scr.bottom() + px(2.0), r.w, (r.bottom() - scr.bottom() - px(4.0)).max(12));
    let (tx, ty) = optical_center_xy(text, label_r, title, 11.5, s, role);
    draw_text_clipped(surf, text, title, tx, ty, 11.5, s, role, if checked { pal.heading } else { pal.text }, clip);
}

const BAYER4_DITHER: [[f32; 4]; 4] = [
    [-0.46875, 0.03125, -0.34375, 0.15625],
    [0.28125, -0.21875, 0.40625, -0.09375],
    [-0.28125, 0.21875, -0.40625, 0.09375],
    [0.46875, -0.03125, 0.34375, -0.15625],
];

#[inline]
fn hash_u32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

#[inline]
fn smoothstep_f(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let k = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * k,
        a[1] + (b[1] - a[1]) * k,
        a[2] + (b[2] - a[2]) * k,
    ]
}

#[inline]
fn add_screen(base: [f32; 3], glow: [f32; 3], alpha: f32) -> [f32; 3] {
    let a = alpha.clamp(0.0, 1.0);
    [
        base[0] + (255.0 - base[0]) * ((glow[0] / 255.0) * a).min(1.0),
        base[1] + (255.0 - base[1]) * ((glow[1] / 255.0) * a).min(1.0),
        base[2] + (255.0 - base[2]) * ((glow[2] / 255.0) * a).min(1.0),
    ]
}

fn draw_rounded_artwork<F>(
    surf: &mut ShmSurface,
    r: Rect,
    radius: f32,
    border: Option<(Rgb, f32)>,
    clip: Option<Rect>,
    mut shader: F,
) where
    F: FnMut(f32, f32, f32) -> [f32; 3],
{
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let rad = radius.max(0.0).min((r.w.min(r.h) as f32) * 0.5);
    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let bx = r.w as f32 * 0.5;
    let by = r.h as f32 * 0.5;
    let inv_w = 1.0 / r.w.max(1) as f32;
    let inv_h = 1.0 / r.h.max(1) as f32;
    let asp = r.w as f32 / r.h.max(1) as f32;
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let dy = py as f32 + 0.5 - cy;
        let v = (py - r.y) as f32 * inv_h + 0.5 * inv_h;
        let drow = &BAYER4_DITHER[(py as usize) & 3];
        for px in bounds.x..bounds.right() {
            let dx = px as f32 + 0.5 - cx;
            let dist = sd_round_box(dx, dy, bx, by, rad);
            if dist >= 0.75 {
                continue;
            }
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            let a_outer = (cov * 255.0).round() as u8;
            let u = (px - r.x) as f32 * inv_w + 0.5 * inv_w;
            let c = shader(u, v, asp);
            let d = drow[(px as usize) & 3];
            let fill = (
                (c[0] + d).clamp(0.0, 255.0).round() as u8,
                (c[1] + d).clamp(0.0, 255.0).round() as u8,
                (c[2] + d).clamp(0.0, 255.0).round() as u8,
            );
            if let Some((bcol, bw)) = border {
                let inner_dist = dist + bw;
                if inner_dist >= 0.5 {
                    blend_pixel(buf, sw, sh, px, py, bcol, a_outer);
                } else if inner_dist <= -0.5 {
                    blend_pixel(buf, sw, sh, px, py, fill, a_outer);
                } else {
                    let t = (inner_dist + 0.5).clamp(0.0, 1.0);
                    let mix = (
                        (fill.0 as f32 * (1.0 - t) + bcol.0 as f32 * t).round() as u8,
                        (fill.1 as f32 * (1.0 - t) + bcol.1 as f32 * t).round() as u8,
                        (fill.2 as f32 * (1.0 - t) + bcol.2 as f32 * t).round() as u8,
                    );
                    blend_pixel(buf, sw, sh, px, py, mix, a_outer);
                }
            } else {
                blend_pixel(buf, sw, sh, px, py, fill, a_outer);
            }
        }
    }
}

fn sample_starfield(u: f32, v: f32, asp: f32, cols: u32, rows: u32, max_v: f32, salt: u32) -> [f32; 3] {
    if v > max_v {
        return [0.0; 3];
    }
    let gx = u * cols as f32;
    let gy = v * rows as f32;
    let ix = gx.floor() as i32;
    let iy = gy.floor() as i32;
    let mut acc = [0.0f32; 3];
    for oy in -1..=1 {
        let cy = iy + oy;
        if cy < 0 || cy >= rows as i32 {
            continue;
        }
        for ox in -1..=1 {
            let cx = ix + ox;
            if cx < 0 || cx >= cols as i32 {
                continue;
            }
            let h = hash_u32(((cx as u32) * 73856093) ^ ((cy as u32) * 19349663) ^ salt);
            if (h & 7) > 2 {
                continue;
            }
            let sx = (cx as f32 + 0.2 + ((h >> 4) & 0xff) as f32 / 255.0 * 0.6) / cols as f32;
            let sy = (cy as f32 + 0.2 + ((h >> 12) & 0xff) as f32 / 255.0 * 0.6) / rows as f32;
            let dx = (u - sx) * asp;
            let dy = v - sy;
            let d = dx.hypot(dy);
            let rad = 0.012 + (((h >> 20) & 0x0f) as f32 / 15.0) * 0.010;
            if d < rad {
                let b = (1.0 - d / rad).powf(2.4) * (0.45 + 0.55 * (((h >> 24) & 0x0f) as f32 / 15.0));
                let tint = if (h & 16) != 0 {
                    [200.0, 230.0, 255.0]
                } else if (h & 32) != 0 {
                    [255.0, 238.0, 200.0]
                } else {
                    [245.0, 248.0, 255.0]
                };
                acc[0] += tint[0] * b;
                acc[1] += tint[1] * b;
                acc[2] += tint[2] * b;
            }
        }
    }
    acc
}

fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> (f32, f32) {
    let vx = bx - ax;
    let vy = by - ay;
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 1e-6 {
        (((px - ax) * vx + (py - ay) * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cx = ax + t * vx;
    let cy = ay + t * vy;
    ((px - cx).hypot(py - cy), t)
}

/// Render crisp procedural wallpaper artwork inside `tr` (clipped by analytical SDF AA corners).
pub fn draw_showcase_artwork(
    surf: &mut ShmSurface,
    tr: Rect,
    radius: f32,
    showcase_id: &str,
    badge_rgb: Rgb,
    clip: Option<Rect>,
) {
    match showcase_id {
        "crimson-chevron" => {
            // Layered bevelled obsidian & crimson chevrons matching nfua-crimson-chevron-4k
            const CHEVRONS: [(f32, f32, f32); 6] = [
                (0.39, 0.25, 0.14),
                (0.48, 0.52, 0.14),
                (0.57, 1.00, 0.16),
                (0.67, 0.62, 0.14),
                (0.76, 0.44, 0.13),
                (0.86, 0.30, 0.12),
            ];
            draw_rounded_artwork(surf, tr, radius, None, clip, |u, v, asp| {
                let mut col = [4.0f32, 2.5, 3.5];
                let dy = (v - 0.5).abs();
                // Subtle obsidian slate-crimson ambient warmth on the right half
                let bg_glow = smoothstep_f(0.25, 0.98, u) * (1.0 - smoothstep_f(0.0, 0.55, dy));
                col = mix3(col, [18.0, 7.0, 11.0], bg_glow * 0.45);
                // Faint horizontal center crease line to the right of hero apex
                if u > 0.57 {
                    let spine = (-(dy * 52.0).powi(2)).exp() * 0.18 * (1.0 - (u - 0.57).min(0.4) * 1.4);
                    col = add_screen(col, [145.0, 32.0, 56.0], spine);
                }
                for &(ax, gain, bevel_w) in &CHEVRONS {
                    // Distance along normal to chevron V-edge pointing left
                    let d = (u - ax) * asp - dy * 1.18;
                    if d > 0.0 && d < bevel_w {
                        // Slate-charcoal bevel facet on the right side of each ridge
                        let facet = (1.0 - d / bevel_w).powf(1.8) * (0.28 + 0.45 * gain);
                        let top_tint = if v < 0.5 { 1.15 } else { 0.72 };
                        col = [
                            (col[0] + 24.0 * facet * top_tint).min(255.0),
                            (col[1] + 19.0 * facet * top_tint).min(255.0),
                            (col[2] + 22.0 * facet * top_tint).min(255.0),
                        ];
                    }
                    // Razor-sharp crimson rim along d == 0
                    let rim = (-d.abs() * 76.0).exp() * gain;
                    let halo = (-d.abs() * 19.0).exp() * gain * 0.34;
                    let apex_boost = (-(dy * 8.5).powi(2)).exp() * 0.48 * gain;
                    let arm_fade = 1.0 - smoothstep_f(0.16, 0.52, dy) * 0.48;
                    let rim_col = if gain > 0.85 {
                        mix3([225.0, 45.0, 77.0], [255.0, 180.0, 194.0], apex_boost)
                    } else {
                        [184.0, 29.0, 58.0]
                    };
                    col = add_screen(col, rim_col, (rim + halo) * arm_fade);
                }
                col
            });
        }
        "aurora-borealis" => {
            draw_rounded_artwork(surf, tr, radius, None, clip, |u, v, asp| {
                // Arctic midnight sky gradient
                let mut col = mix3([2.0, 6.0, 16.0], [6.0, 20.0, 38.0], v);
                let stars = sample_starfield(u, v, asp, 14, 9, 0.72, 0xA404_A001);
                col = add_screen(col, stars, 0.9);

                // Three flowing S-curve auroral curtains with vertical tilted ray drapes
                const CURTAINS: [(f32, f32, f32, f32, f32); 3] = [
                    (0.42, 0.06, 0.28, 0.6, 0.55),
                    (0.56, 0.08, 0.34, 2.1, 1.00),
                    (0.66, 0.05, 0.25, 4.2, 0.78),
                ];
                for &(base_y, amp, height, ph, gain) in &CURTAINS {
                    let y_rim = base_y + amp * (u * 5.2 + ph).sin() + amp * 0.45 * (u * 10.5 - ph).cos();
                    let h_above = y_rim - v;
                    let rays = 0.68
                        + 0.32 * ((u + 0.14 * h_above.max(0.0)) * 38.0 + ph * 2.0).sin()
                        + 0.14 * ((u + 0.14 * h_above.max(0.0)) * 73.0 - ph).cos();
                    let vert = if h_above >= 0.0 {
                        let t = (h_above / height).clamp(0.0, 1.2);
                        (-t * 2.1).exp() * (1.0 - smoothstep_f(0.75, 1.15, t))
                    } else {
                        (-(-h_above / 0.032).powi(2)).exp() * 0.55
                    };
                    let intensity = (vert * rays * gain).clamp(0.0, 1.0);
                    if intensity > 0.005 {
                        let alt = (h_above / height).clamp(0.0, 1.0);
                        let mut aur = if alt < 0.28 {
                            mix3([32.0, 255.0, 136.0], [0.0, 216.0, 192.0], alt / 0.28)
                        } else if alt < 0.68 {
                            mix3([0.0, 216.0, 192.0], [146.0, 56.0, 255.0], (alt - 0.28) / 0.40)
                        } else {
                            mix3([146.0, 56.0, 255.0], [184.0, 50.0, 128.0], (alt - 0.68) / 0.32)
                        };
                        if alt < 0.08 && gain > 0.9 {
                            aur = mix3([224.0, 64.0, 160.0], aur, alt / 0.08);
                        }
                        col = add_screen(col, aur, intensity * 0.85);
                    }
                }

                // Crisp dark alpine mountain ridge at bottom
                let ridge = 0.84
                    - 0.065 * (u * 7.5 + 0.4).sin().abs()
                    - 0.035 * (u * 17.0 + 1.3).cos().abs()
                    - 0.015 * (u * 33.0).sin();
                if v >= ridge {
                    let edge = smoothstep_f(ridge, ridge + 0.012, v);
                    col = mix3(col, [4.0, 9.0, 17.0], edge);
                }
                col
            });
        }
        "twilight-comets" => {
            draw_rounded_artwork(surf, tr, radius, None, clip, |u, v, asp| {
                // Deep dusk navy -> indigo -> warm violet-amber horizon
                let mut col = if v < 0.55 {
                    mix3([7.0, 11.0, 30.0], [19.0, 24.0, 58.0], v / 0.55)
                } else {
                    mix3([19.0, 24.0, 58.0], [48.0, 28.0, 68.0], (v - 0.55) / 0.45)
                };
                // Subtle diagonal Milky Way veil
                let mw_d = ((u - 0.5) * 0.72 + (v - 0.42)).abs();
                let mw = (-mw_d * mw_d * 18.0).exp() * 0.26;
                col = add_screen(col, [96.0, 132.0, 235.0], mw);
                // Warm twilight glow near horizon
                let hor = smoothstep_f(0.55, 0.95, v) * (1.0 - (u - 0.42).abs() * 0.8).max(0.0);
                col = add_screen(col, [235.0, 130.0, 88.0], hor * 0.22);

                let stars = sample_starfield(u, v, asp, 15, 10, 0.86, 0xC03E_7502);
                col = add_screen(col, stars, 0.95);

                // Three diagonal comets streaking from upper-right toward lower-left
                const COMETS: [(f32, f32, f32, f32, f32); 3] = [
                    (0.28, 0.54, 0.82, 0.16, 1.00),
                    (0.56, 0.68, 0.92, 0.42, 0.68),
                    (0.14, 0.36, 0.42, 0.14, 0.46),
                ];
                let px_a = u * asp;
                for &(hx, hy, tx, ty, gain) in &COMETS {
                    let (d, t) = dist_to_segment(px_a, v, hx * asp, hy, tx * asp, ty);
                    let width = 0.008 + t * 0.032;
                    let along = (1.0 - t).powf(1.55);
                    let tail = (-(d / width).powi(2)).exp() * along * gain;
                    let tail_col = mix3([56.0, 182.0, 255.0], [245.0, 180.0, 82.0], t * 0.45);
                    col = add_screen(col, tail_col, tail * 0.90);

                    // Luminous comet head + bloom
                    let dh = (px_a - hx * asp).hypot(v - hy);
                    let head = (-dh * 68.0).exp() * gain + (-dh * 24.0).exp() * 0.45 * gain;
                    col = add_screen(col, [242.0, 250.0, 255.0], head);
                }

                // Distant dusk ridge silhouette at very bottom
                let ridge = 0.88 - 0.032 * (u * 6.5 + 1.0).sin().abs() - 0.014 * (u * 19.0).cos();
                if v >= ridge {
                    let edge = smoothstep_f(ridge, ridge + 0.012, v);
                    col = mix3(col, [8.0, 9.0, 20.0], edge);
                }
                col
            });
        }
        "midnight-rain" => {
            draw_rounded_artwork(surf, tr, radius, None, clip, |u, v, asp| {
                // Deep midnight indigo-slate night sky
                let mut col = mix3([6.0, 9.0, 20.0], [16.0, 21.0, 44.0], v);

                // Blurred neon city bokeh orbs near the lower horizon
                const BOKEH: [(f32, f32, f32, [f32; 3]); 7] = [
                    (0.16, 0.72, 0.11, [0.0, 212.0, 255.0]),
                    (0.31, 0.78, 0.13, [225.0, 29.0, 132.0]),
                    (0.46, 0.69, 0.09, [99.0, 102.0, 241.0]),
                    (0.58, 0.79, 0.14, [245.0, 158.0, 11.0]),
                    (0.73, 0.73, 0.12, [0.0, 212.0, 255.0]),
                    (0.86, 0.77, 0.11, [236.0, 72.0, 153.0]),
                    (0.24, 0.86, 0.10, [56.0, 189.0, 248.0]),
                ];
                for &(bx, by, br, bcol) in &BOKEH {
                    let d = ((u - bx) * asp).hypot(v - by) / br;
                    if d < 1.35 {
                        let disc = (1.0 - smoothstep_f(0.55, 1.0, d)) * 0.42
                            + (-(d * 1.4).powi(2)).exp() * 0.25;
                        col = add_screen(col, bcol, disc);
                    }
                }
                // Wet street reflection sheen along bottom 18%
                if v > 0.80 {
                    let refl = smoothstep_f(0.80, 0.98, v) * 0.22;
                    let rcol = mix3([0.0, 180.0, 255.0], [225.0, 29.0, 132.0], u);
                    col = add_screen(col, rcol, refl);
                }

                // Crisp diagonal neon rain streaks (dx/dy = -0.24)
                let slant = u * asp + v * 0.24;
                for layer in 0..2 {
                    let freq = if layer == 0 { 22.0 } else { 36.0 };
                    let phase = slant * freq;
                    let idx = phase.floor() as i32;
                    let fx = (phase - idx as f32) - 0.5;
                    let h = hash_u32(((idx as u32).wrapping_mul(2654435761)) ^ (layer * 0x517c_c1b7));
                    let offset = (h & 0xff) as f32 / 255.0;
                    let seg_v = (v * 2.4 + offset * 3.0).fract();
                    if (h & 3) != 0 && seg_v < 0.62 {
                        let streak = (-(fx * 9.5).powi(2)).exp()
                            * smoothstep_f(0.0, 0.14, seg_v)
                            * (1.0 - smoothstep_f(0.38, 0.62, seg_v));
                        let scol = if (h & 8) != 0 {
                            [185.0, 165.0, 255.0]
                        } else {
                            [115.0, 224.0, 255.0]
                        };
                        col = add_screen(col, scol, streak * if layer == 0 { 0.85 } else { 0.45 });
                    }
                }
                col
            });
        }
        "sakura-night" => {
            draw_rounded_artwork(surf, tr, radius, None, clip, |u, v, asp| {
                // Deep twilight plum -> indigo sky
                let mut col = mix3([19.0, 12.0, 29.0], [46.0, 22.0, 56.0], v);
                let stars = sample_starfield(u, v, asp, 12, 8, 0.65, 0x5A40_9904);
                col = add_screen(col, stars, 0.7);

                // Soft glowing pale moon in upper-right
                let mx = 0.74 * asp;
                let my = 0.30;
                let dm = (u * asp - mx).hypot(v - my);
                let moon_halo = (-dm * 4.5).exp() * 0.42 + (-dm * 12.0).exp() * 0.35;
                col = add_screen(col, [244.0, 172.0, 212.0], moon_halo);
                let moon_r = 0.135;
                if dm < moon_r + 0.015 {
                    let disc = 1.0 - smoothstep_f(moon_r - 0.008, moon_r + 0.008, dm);
                    let moon_tint = mix3([255.0, 245.0, 232.0], [251.0, 207.0, 232.0], (v - 0.16) * 2.5);
                    col = mix3(col, moon_tint, disc);
                }

                // Delicate dark branch silhouette arching from top-left
                let px_a = u * asp;
                let (d_b1, t1) = dist_to_segment(px_a, v, -0.02 * asp, 0.18, 0.24 * asp, 0.26);
                let (d_b2, t2) = dist_to_segment(px_a, v, 0.24 * asp, 0.26, 0.46 * asp, 0.39);
                let (d_b3, _) = dist_to_segment(px_a, v, 0.16 * asp, 0.23, 0.32 * asp, 0.13);
                let w1 = 0.024 * (1.0 - t1 * 0.35);
                let w2 = 0.015 * (1.0 - t2 * 0.65);
                let branch = (1.0 - smoothstep_f(w1 - 0.006, w1 + 0.006, d_b1))
                    .max(1.0 - smoothstep_f(w2 - 0.005, w2 + 0.005, d_b2))
                    .max(1.0 - smoothstep_f(0.007, 0.014, d_b3));
                if branch > 0.01 {
                    col = mix3(col, [14.0, 7.0, 18.0], branch);
                }

                // Blossom clusters along branch + drifting pink petals
                const PETALS: [(f32, f32, f32, f32); 11] = [
                    (0.11, 0.20, 0.036, 0.4),
                    (0.22, 0.17, 0.032, 1.1),
                    (0.30, 0.14, 0.028, -0.5),
                    (0.36, 0.31, 0.030, 0.9),
                    (0.45, 0.38, 0.024, 1.8),
                    (0.28, 0.48, 0.022, -0.8),
                    (0.54, 0.56, 0.024, 0.6),
                    (0.68, 0.64, 0.020, 1.4),
                    (0.40, 0.72, 0.023, -1.2),
                    (0.82, 0.76, 0.021, 0.3),
                    (0.18, 0.78, 0.019, 2.0),
                ];
                for &(px0, py0, rad, ang) in &PETALS {
                    let dx = u * asp - px0 * asp;
                    let dy = v - py0;
                    let (ca, sa) = (ang.cos(), ang.sin());
                    let rx = dx * ca + dy * sa;
                    let ry = -dx * sa + dy * ca;
                    let el = (rx / (rad * 1.45)).hypot(ry / (rad * 0.75));
                    if el < 1.3 {
                        let cov = 1.0 - smoothstep_f(0.72, 1.08, el);
                        let pcol = mix3([251.0, 207.0, 232.0], [244.0, 114.0, 182.0], (rx / (rad * 1.45) + 1.0) * 0.5);
                        col = mix3(col, pcol, cov * 0.92);
                    }
                }
                col
            });
        }
        _ => {
            let base = mix_rgb(badge_rgb, (16, 20, 28), 0.65);
            draw_rounded_artwork(surf, tr, radius, None, clip, |u, v, _asp| {
                let top = [base.0 as f32, base.1 as f32, base.2 as f32];
                let bot = [badge_rgb.0 as f32 * 0.45, badge_rgb.1 as f32 * 0.45, badge_rgb.2 as f32 * 0.45];
                mix3(top, bot, (u * 0.4 + v * 0.6).clamp(0.0, 1.0))
            });
        }
    }
}

/// Draw a curated 4K Showcase Wallpaper card (real decoded static asset or crisp artwork + optional Live pill).
#[allow(clippy::too_many_arguments)]
pub fn draw_showcase_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    wp_cache: &mut WallpaperCache,
    r: Rect,
    showcase_id: &str,
    wp_path: Option<&str>,
    title: &str,
    badge_rgb: Rgb,
    is_live: bool,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if checked {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.panel
    };
    let (bcol, bw) = if checked {
        (pal.ring, (1.5 * s).max(1.5))
    } else if hovered {
        (pal.tok.border_strong, 1.0)
    } else {
        (pal.panel_line, 1.0)
    };
    draw_calm_card(surf, r, pxf(10.0), bg, Some((bcol, bw)), clip);

    let pad = px(5.0);
    let label_area_h = px(24.0);
    let tr = Rect::new(
        r.x + pad,
        r.y + pad,
        (r.w - pad * 2).max(px(28.0)),
        (r.h - pad - label_area_h).max(px(28.0)),
    );
    if let Some(img) = wp_path.and_then(|p| wp_cache.get_cached(p, THUMB_SIDE)) {
        blit_image_cover(surf, img, tr, pxf(6.0), None, clip);
    } else {
        draw_showcase_artwork(surf, tr, pxf(6.0), showcase_id, badge_rgb, clip);
    }
    if is_live {
        let live_txt = "Live";
        let live_tw = text.measure_width(live_txt, 8.5, s, FontRole::UiBold);
        let dot = px(5.0).max(4);
        let pill_h = px(15.0).max(12);
        let pill_w = px(6.0) + dot + px(4.0) + live_tw + px(6.0);
        let margin = px(5.0);
        if pill_w + margin * 2 <= tr.w && pill_h + margin * 2 <= tr.h {
            let pill = Rect::new(tr.right() - pill_w - margin, tr.y + margin, pill_w, pill_h);
            let pill_bg = mix_rgb((10, 14, 22), badge_rgb, 0.14);
            let pill_bd = mix_rgb((48, 56, 72), badge_rgb, 0.35);
            fill_round_rect(surf, pill, pill_h as f32 * 0.5, pill_bg, Some((pill_bd, 1.0)), clip);
            let dot_cx = pill.x as f32 + px(6.0) as f32 + dot as f32 * 0.5;
            let dot_cy = pill.y as f32 + pill.h as f32 * 0.5;
            fill_circle(surf, dot_cx, dot_cy, dot as f32 * 0.5, badge_rgb, clip);
            let ty = optical_center_y(text, pill, live_txt, 8.5, s, FontRole::UiBold);
            draw_text_clipped(
                surf,
                text,
                live_txt,
                pill.x + px(6.0) + dot + px(4.0),
                ty,
                8.5,
                s,
                FontRole::UiBold,
                (244, 248, 255),
                clip,
            );
        }
    }

    let role = if checked {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let clean_title = title.trim_end_matches(" (0% CPU)");
    let elided = text.elide_right(clean_title, (r.w - px(10.0)).max(20), 10.5, s, role);
    let label_r = Rect::new(r.x, tr.bottom() + px(2.0), r.w, (r.bottom() - tr.bottom() - px(4.0)).max(12));
    let (tx, ty) = optical_center_xy(text, label_r, &elided, 10.5, s, role);
    let col = if checked { pal.heading } else { pal.text_dim };
    draw_text_clipped(surf, text, &elided, tx, ty, 10.5, s, role, col, clip);
}

/// Draw a curated [`ThemePreset`] gallery card with miniature desktop preview (including a strict
/// 90-degree 3x3 NFUA logo), active highlight, category/active state, and 4 palette dots.
#[allow(clippy::too_many_arguments)]
pub fn draw_theme_preset_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    preset: &ThemePreset,
    active: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    if r.w <= 8 || r.h <= 8 {
        return;
    }
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if active {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.tile
    };
    let (bcol, bw) = if active {
        (pal.ring, (1.5 * s).max(1.5))
    } else if hovered {
        (pal.tok.border_strong, 1.0)
    } else {
        (pal.tile_line, 1.0)
    };
    let card_rad = if !preset.rounded_corners {
        0.0
    } else {
        pxf(12.0)
    };
    draw_calm_card(surf, r, card_rad, bg, Some((bcol, bw)), clip);

    let pad = px(4.0);
    let prev_h = (r.h - px(24.0)).max(px(22.0));
    let pr = Rect::new(r.x + pad, r.y + pad, r.w - pad * 2, prev_h);
    let prev_rad = if preset.rounded_corners { pxf(5.0) } else { 0.0 };
    let sw_bg = preset.preview_swatches[0];
    let sw_surface = preset.preview_swatches[1];
    let sw_card = preset.preview_swatches[2];
    let sw_accent = preset.preview_swatches[3];
    let frame_bg = preset
        .frame_tint_hex
        .and_then(theme::hex_to_rgb)
        .unwrap_or(sw_surface);
    let tb_bg = preset
        .taskbar_tint_hex
        .and_then(theme::hex_to_rgb)
        .unwrap_or_else(|| mix_rgb(sw_surface, (0, 0, 0), if preset.dark_mode { 0.22 } else { 0.06 }));

    // Backdrop inside preview
    match preset.wallpaper_hint {
        WallpaperPresetHint::LiveScene { .. } => {
            let a_col = mix_rgb(sw_bg, sw_accent, 0.45);
            draw_rounded_artwork(surf, pr, prev_rad, None, clip, |u, v, _asp| {
                let wave = (0.35 + 0.55 * (u * 2.2 - v * 1.4).cos().max(0.0)).clamp(0.0, 1.0);
                mix3(
                    [sw_bg.0 as f32, sw_bg.1 as f32, sw_bg.2 as f32],
                    [a_col.0 as f32, a_col.1 as f32, a_col.2 as f32],
                    wave * 0.72,
                )
            });
        }
        WallpaperPresetHint::StaticAsset(_) => {
            let a_col = mix_rgb(sw_bg, sw_accent, 0.36);
            draw_rounded_artwork(surf, pr, prev_rad, None, clip, |u, v, _asp| {
                let diag = (1.0 - ((u - 0.58) - (v - 0.5).abs() * 0.7).abs() * 3.8).clamp(0.0, 1.0);
                mix3(
                    [sw_bg.0 as f32, sw_bg.1 as f32, sw_bg.2 as f32],
                    [a_col.0 as f32, a_col.1 as f32, a_col.2 as f32],
                    diag * 0.65,
                )
            });
        }
        WallpaperPresetHint::SolidColor(_) => {
            fill_round_rect(surf, pr, prev_rad, sw_bg, None, clip);
        }
    }

    // Mini window inside preview (proportioned cleanly to pr.h)
    let tb_h = (pr.h * 18 / 100).max(px(10.0)).min(pr.h / 3);
    let tb_y = pr.bottom() - tb_h;
    let desk_h = (pr.h - tb_h).max(px(14.0));
    let win_w = (pr.w * 60 / 100).max(px(28.0));
    let win_h = (desk_h * 72 / 100).max(px(12.0));
    let win_r = Rect::new(pr.x + (pr.w - win_w) / 2, pr.y + (desk_h - win_h) / 2, win_w, win_h);
    let win_rad = if preset.rounded_corners { pxf(3.5) } else { 0.0 };
    fill_round_rect(surf, win_r, win_rad, sw_card, None, clip);
    let tb_bar_h = (win_h * 24 / 100).clamp(px(4.0).max(2), px(9.0));
    fill_rect_clipped(
        surf,
        Rect::new(win_r.x, win_r.y, win_r.w, tb_bar_h),
        if preset.accent_on_bars { sw_accent } else { frame_bg },
        clip,
    );
    let bar1_y = win_r.y + tb_bar_h + px(3.0);
    let bar_h = px(3.0).max(2);
    if bar1_y + bar_h < win_r.bottom() - px(2.0) {
        fill_rect_clipped(
            surf,
            Rect::new(win_r.x + px(4.0), bar1_y, (win_r.w * 46 / 100).max(4), bar_h),
            sw_accent,
            clip,
        );
    }
    let bar2_y = bar1_y + bar_h + px(3.0);
    if bar2_y + bar_h < win_r.bottom() - px(2.0) {
        fill_rect_clipped(
            surf,
            Rect::new(win_r.x + px(4.0), bar2_y, (win_r.w * 68 / 100).max(6), bar_h),
            mix_rgb(sw_card, preset.text_fg, 0.22),
            clip,
        );
    }

    // Mini bottom taskbar + strict 90-degree sharp 3x3 NFUA Start logo (rx=0 always!)
    fill_rect_clipped(surf, Rect::new(pr.x, tb_y, pr.w, tb_h), tb_bg, clip);
    let sq = if pr.h >= px(64.0) { px(2.5).max(2) } else { px(2.0).max(1) };
    let sq_gap = px(1.0).max(1);
    let logo_sz = sq * 3 + sq_gap * 2;
    let lx = pr.x + px(4.0);
    let ly = tb_y + (tb_h - logo_sz) / 2;
    draw_mini_nfua_logo(surf, lx, ly, sq, sq_gap, tb_bg, clip);

    // Mini taskbar accent underline indicator
    let ind_x = lx + logo_sz + px(4.0);
    let ind_w = px(10.0).max(4);
    fill_rect_clipped(
        surf,
        Rect::new(ind_x, tb_y + px(2.0), ind_w, (tb_h - px(4.0)).max(2)),
        mix_rgb(tb_bg, preset.text_fg, 0.22),
        clip,
    );
    fill_rect_clipped(
        surf,
        Rect::new(ind_x, tb_y + tb_h - px(2.0).max(1), ind_w, px(1.5).max(1)),
        sw_accent,
        clip,
    );

    // Bottom label row: theme name + 4 tiny palette dots
    let sw_sz = px(5.5).max(4);
    let sw_gap = px(2.5).max(1);
    let swatches_w = 4 * sw_sz + 3 * sw_gap;
    let footer_y = pr.bottom() + px(2.0);
    let footer_h = (r.bottom() - footer_y - px(2.0)).max(10);
    let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
    let max_tw = (r.w - pad * 2 - swatches_w - px(4.0)).max(24);
    let elided = text.elide_right(preset.name, max_tw, 9.5, s, role);
    let label_r = Rect::new(r.x + pad, footer_y, max_tw, footer_h);
    let ty = optical_center_y(text, label_r, &elided, 9.5, s, role);
    let fg = if active { pal.heading } else { pal.text };
    draw_text_clipped(surf, text, &elided, r.x + pad, ty, 9.5, s, role, fg, clip);

    let sx0 = r.right() - pad - swatches_w;
    let cy = footer_y as f32 + footer_h as f32 * 0.5;
    let dot_r = sw_sz as f32 * 0.5;
    for (idx, &col) in preset.preview_swatches.iter().enumerate() {
        let cx = sx0 as f32 + (idx as f32) * (sw_sz + sw_gap) as f32 + dot_r;
        fill_circle(surf, cx, cy, dot_r, col, clip);
    }
}

#[inline]
fn fill_scanline(row: &mut [u8], rgb: Rgb) {
    let px = [rgb.2, rgb.1, rgb.0, 255];
    for chunk in row.as_chunks_mut::<4>().0 {
        *chunk = px;
    }
}

/// Fast atmospheric backdrop renderer for live 4K scene previews and solid Cozy Warm presets.
pub fn draw_showcase_backdrop(
    surf: &mut ShmSurface,
    scene_and_color: Option<(&str, &str)>,
    solid_rgb: Option<Rgb>,
    accent: Rgb,
    scrim: (u8, u8, u8, u8),
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    if sw <= 0 || sh <= 0 {
        return;
    }

    let (top, bottom, glow_a, glow_b) = match scene_and_color {
        Some(("aurora-silk", color)) => {
            let glow = if color == "borealis" {
                (0x14, 0xf1, 0x95)
            } else {
                accent
            };
            ((0x05, 0x10, 0x1c), (0x08, 0x0b, 0x16), glow, (0x00, 0xb8, 0xd4))
        }
        Some(("twilight-comets", _)) => {
            ((0x08, 0x0d, 0x22), (0x17, 0x12, 0x2b), (0x38, 0xb6, 0xff), (0xf5, 0x9e, 0x0b))
        }
        Some(("midnight-rain", _)) => {
            ((0x06, 0x09, 0x14), (0x0c, 0x10, 0x22), (0x00, 0xd4, 0xff), (0xe1, 0x1d, 0x84))
        }
        Some(("sakura-night", _)) => {
            ((0x13, 0x0c, 0x1d), (0x24, 0x13, 0x29), (0xf4, 0x72, 0xb6), (0xfb, 0xcf, 0xe8))
        }
        Some((_, _)) => ((0x09, 0x0e, 0x18), (0x0e, 0x14, 0x24), accent, (0x38, 0xb6, 0xff)),
        None => {
            let base = solid_rgb.unwrap_or((scrim.0, scrim.1, scrim.2));
            let top = mix_rgb(base, (255, 255, 255), 0.04);
            let bot = mix_rgb(base, (0, 0, 0), 0.05);
            surf.clear(base);
            let buf = surf.pixels_mut();
            for y in 0..sh {
                let t = y as f32 / (sh.max(1) as f32);
                let row_rgb = mix_rgb(top, bot, t);
                let row_off = (y as usize) * (sw as usize) * 4;
                fill_scanline(&mut buf[row_off..row_off + (sw as usize) * 4], row_rgb);
            }
            return;
        }
    };

    // Vertical dusk/night sky gradient with gentle scrim tint
    let buf = surf.pixels_mut();
    let scrim_a = (scrim.3 as f32 / 255.0) * 0.45;
    let scrim_rgb = (scrim.0, scrim.1, scrim.2);
    for y in 0..sh {
        let t = y as f32 / (sh.max(1) as f32);
        let sky = mix_rgb(top, bottom, t);
        // Add horizontal auroral/ambient wave sheen in upper half
        let band = ((1.0 - (t * 2.2 - 0.55).abs()).max(0.0)).powf(2.0) * 0.24;
        let lit = mix_rgb(sky, glow_a, band);
        let final_rgb = mix_rgb(lit, scrim_rgb, scrim_a);
        let row_off = (y as usize) * (sw as usize) * 4;
        fill_scanline(&mut buf[row_off..row_off + (sw as usize) * 4], final_rgb);
    }

    // Soft glowing highlights behind card edges
    let c1 = (sw as f32 * 0.16, sh as f32 * 0.24);
    let c2 = (sw as f32 * 0.84, sh as f32 * 0.72);
    let r1 = (sw.min(sh) as f32 * 0.28).max(40.0);
    for (center, col) in [(c1, glow_a), (c2, glow_b)] {
        let x0 = ((center.0 - r1) as i32).max(0);
        let x1 = ((center.0 + r1) as i32).min(sw);
        let y0 = ((center.1 - r1) as i32).max(0);
        let y1 = ((center.1 + r1) as i32).min(sh);
        for py in y0..y1 {
            let dy = py as f32 - center.1;
            for px_i in x0..x1 {
                let dx = px_i as f32 - center.0;
                let d = (dx * dx + dy * dy).sqrt() / r1;
                if d < 1.0 {
                    let a = ((1.0 - d) * (1.0 - d) * 42.0).round() as u8;
                    blend_pixel(buf, sw, sh, px_i, py, col, a);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::themes_gallery::find_theme;

    #[test]
    fn cozy_warm_and_pastel_presets_override_light_surfaces() {
        let warm = find_theme("warm-cream").unwrap();
        let pal_warm = Palette::for_preset(warm, None);
        assert!(pal_warm.tok.is_light);
        assert_eq!(pal_warm.stage, (0xfa, 0xf5, 0xeb), "Warm Cream canvas");
        assert_eq!(pal_warm.card, (0xff, 0xfd, 0xf8), "Warm Cream card");
        assert_eq!(pal_warm.text, (0x2c, 0x24, 0x1e), "Warm Cream ink");
        assert_ne!(pal_warm.stage, (0xf5, 0xf6, 0xf9), "must not stay generic light");

        let sakura = find_theme("sakura-pastel").unwrap();
        let pal_sakura = Palette::for_preset(sakura, None);
        assert!(pal_sakura.tok.is_light);
        assert_eq!(pal_sakura.stage, (0xfd, 0xf5, 0xf7), "Sakura Pastel canvas");
        assert_eq!(pal_sakura.card, (0xff, 0xff, 0xff), "Sakura Pastel card");

        let midnight = find_theme("midnight-neon").unwrap();
        let pal_mid = Palette::for_preset(midnight, None);
        assert!(!pal_mid.tok.is_light);
        assert_eq!(pal_mid.stage, (0x0a, 0x0b, 0x16));
        assert_eq!(pal_mid.card, (0x13, 0x15, 0x28));

        let stealth = find_theme("esports-stealth").unwrap();
        let pal_st = Palette::for_preset(stealth, None);
        assert_eq!(pal_st.tok.r_window, 0);
        assert_eq!(pal_st.accent, (0xe5, 0x39, 0x35));
    }

    #[test]
    fn preset_card_draws_strict_90deg_3x3_logo() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let preset = find_theme("warm-cream").unwrap();
        let pal = Palette::for_preset(preset, None);
        let mut surf = ShmSurface::new_offscreen(200, 100);
        surf.clear(pal.card);
        let r = Rect::new(10, 10, 160, 62);
        draw_theme_preset_card(&mut surf, &mut text, r, preset, true, false, &pal, 1.0, None);
        // Active card border must paint warm terracotta accent on the top edge
        let pix = surf.pixels();
        let o = (10usize * 200 + 80) * 4;
        let (b, g, red) = (pix[o], pix[o + 1], pix[o + 2]);
        assert!(red > 150 && g < 120 && b < 90, "expected terracotta border, got ({red},{g},{b})");

        // Verify the strict 90° sharp 3x3 NFUA emblem inside the mini taskbar:
        // pad=4, prev_h=38 -> pr=(14,14,152,38), tb_h=10, tb_y=42, sq=2, gap=1 -> lx=18, ly=43.
        let rgb_at = |x: usize, y: usize| -> Rgb {
            let idx = (y * 200 + x) * 4;
            (pix[idx + 2], pix[idx + 1], pix[idx])
        };
        assert_eq!(rgb_at(18, 43), NFUA_LOGO_BLUE, "top-left corner pixel of 3x3 emblem must be strict 90deg blue");
        assert_eq!(rgb_at(25, 43), NFUA_LOGO_BLUE, "top-right corner pixel of 3x3 emblem must be strict 90deg blue");
        assert_eq!(rgb_at(18, 50), NFUA_LOGO_BLUE, "bottom-left corner pixel of 3x3 emblem must be strict 90deg blue");
        assert_eq!(rgb_at(25, 50), NFUA_LOGO_BLUE, "bottom-right corner pixel of 3x3 emblem must be strict 90deg blue");
        assert_eq!(rgb_at(21, 46), NFUA_LOGO_YELLOW, "center cell of 3x3 emblem must be NFUA yellow");
    }
}
