//! Modern dark & light palettes, rounded-surface primitives, and crisp vector glyphs
//! for NFUA OS Task Scheduler (`nfua-tasksched-rs`).

#[cfg(test)]
use nfua_common_rs::modern_ui::ModernPaletteId;
use nfua_common_rs::modern_ui::{self, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};

pub type Rgb = (u8, u8, u8);

pub fn px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

pub fn text_line_h(text: &mut TextEngine, role: FontRole, lpx: f32, scale: f32) -> i32 {
    text.line_metrics(lpx, scale, role).2
}

pub fn measure_text(text: &mut TextEngine, s: &str, role: FontRole, lpx: f32, scale: f32) -> i32 {
    text.measure_width(s, lpx, scale, role)
}

pub fn draw_text_baseline(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    pos: (i32, i32),
    font: (FontRole, f32, f32),
    rgb: Rgb,
) {
    let max_x = surf.width() as i32;
    surf.draw_text(text, pos.0, pos.1, max_x, s, font.1, font.2, font.0, rgb);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_top(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    y_top: i32,
    role: FontRole,
    lpx: f32,
    scale: f32,
    rgb: Rgb,
) {
    let (asc, _, _) = text.line_metrics(lpx, scale, role);
    draw_text_baseline(surf, text, s, (x, y_top + asc), (role, lpx, scale), rgb);
}

pub fn mix_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let k = t.clamp(0.0, 1.0);
    let inv = 1.0 - k;
    (
        (a.0 as f32 * inv + b.0 as f32 * k).round() as u8,
        (a.1 as f32 * inv + b.1 as f32 * k).round() as u8,
        (a.2 as f32 * inv + b.2 as f32 * k).round() as u8,
    )
}

/// Modern Task Scheduler color palette (Dark & Light modes).
#[derive(Debug, Clone, Copy)]
pub struct TsPalette {
    pub light: bool,
    pub rounded: bool,
    pub canvas: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub card_selected: Rgb,
    pub row_alt: Rgb,
    pub panel: Rgb,
    pub sidebar: Rgb,
    pub code_bg: Rgb,
    pub hairline: Rgb,
    pub hairline_strong: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_muted: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub on_accent: Rgb,
    pub accent_soft: Rgb,
    pub input_bg: Rgb,
    pub input_border: Rgb,
    pub btn_bg: Rgb,
    pub btn_hover: Rgb,
    pub scroll_thumb: Rgb,
    pub toggle_off: Rgb,
    pub toggle_off_knob: Rgb,
    // Semantic status & source badge tokens
    pub emerald: Rgb,
    pub emerald_bg: Rgb,
    pub emerald_fg: Rgb,
    pub crimson: Rgb,
    pub crimson_bg: Rgb,
    pub crimson_fg: Rgb,
    pub amber: Rgb,
    pub amber_bg: Rgb,
    pub amber_fg: Rgb,
    pub cyan: Rgb,
    pub cyan_bg: Rgb,
    pub cyan_fg: Rgb,
    pub violet_bg: Rgb,
    pub violet_fg: Rgb,
    pub muted_bg: Rgb,
    pub muted_fg: Rgb,
}

impl TsPalette {
    pub fn radius(&self, lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.rounded {
            ModernTokens::radius_px(lpx, w, h, scale)
        } else {
            0
        }
    }

    #[cfg(test)]
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        Self::for_style(mode, UiStyle::Modern, accent_hex)
    }

    #[cfg(test)]
    pub fn for_style(mode: ThemeMode, style: UiStyle, accent_hex: &str) -> Self {
        let is_light = mode == ThemeMode::Light;
        let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, is_light, accent_hex);
        Self::from_tokens(tok, style)
    }

    pub fn for_style_live(mode: ThemeMode, style: UiStyle, accent_hex: &str) -> Self {
        let is_light = mode == ThemeMode::Light;
        let tok = ModernTokens::from_mode_accent(is_light, accent_hex);
        Self::from_tokens(tok, style)
    }

    fn from_tokens(tok: ModernTokens, style: UiStyle) -> Self {
        let rounded = style.is_modern();
        let pill_fg = |fg: Rgb, bg: Rgb, card: Rgb| -> Rgb {
            let mut c = theme::ensure_visible_on_bg(fg, bg, 4.6);
            if theme::contrast_ratio_rgb(c, card) < 4.6 {
                c = theme::ensure_visible_on_bg(c, card, 4.6);
            }
            c
        };
        let off_knob = modern_ui::toggle_off_knob(&tok);
        if !tok.is_light {
            let card = tok.card;
            let accent = tok.accent;
            let accent_hover = mix_rgb(accent, (255, 255, 255), 0.14);
            let accent_soft = tok.accent_soft;
            let btn_bg = tok.card2;
            let muted_bg = tok.card2;
            let mut text_dim = mix_rgb(tok.muted, tok.text, 0.20);
            if theme::contrast_ratio_rgb(text_dim, card) < 5.4 {
                text_dim = theme::ensure_visible_on_bg(text_dim, card, 5.4);
            }
            if theme::contrast_ratio_rgb(text_dim, btn_bg) < 5.2 {
                text_dim = theme::ensure_visible_on_bg(text_dim, btn_bg, 5.2);
            }
            let mut text_muted = mix_rgb(text_dim, card, 0.14);
            for surf in [btn_bg, card, tok.canvas] {
                if theme::contrast_ratio_rgb(text_muted, surf) < 4.55 {
                    text_muted = theme::ensure_visible_on_bg(text_muted, surf, 4.6);
                }
            }
            let emerald_bg = mix_rgb(card, tok.success, 0.16);
            let crimson_bg = mix_rgb(card, tok.danger, 0.18);
            let amber_bg = mix_rgb(card, tok.warning, 0.18);
            let cyan_bg = mix_rgb(card, (0x38, 0xbd, 0xf8), 0.16);
            let violet_bg = mix_rgb(card, (0xa8, 0x55, 0xf7), 0.18);
            Self {
                light: false,
                rounded,
                canvas: tok.canvas,
                card,
                card_hover: tok.hover,
                card_selected: mix_rgb(card, accent, 0.14),
                row_alt: mix_rgb(card, tok.canvas, 0.35),
                panel: tok.card2,
                sidebar: tok.sidebar,
                code_bg: mix_rgb(tok.canvas, card, 0.35),
                hairline: tok.border,
                hairline_strong: tok.border_strong,
                text: tok.text,
                text_dim,
                text_muted,
                accent,
                accent_hover,
                on_accent: tok.accent_ink,
                accent_soft,
                input_bg: tok.sidebar,
                input_border: tok.border,
                btn_bg,
                btn_hover: tok.hover,
                scroll_thumb: tok.border_strong,
                toggle_off: tok.border_strong,
                toggle_off_knob: off_knob,
                emerald: tok.success,
                emerald_bg,
                emerald_fg: pill_fg((0x4a, 0xde, 0x80), emerald_bg, card),
                crimson: tok.danger,
                crimson_bg,
                crimson_fg: pill_fg((0xfc, 0xa5, 0xa5), crimson_bg, card),
                amber: tok.warning,
                amber_bg,
                amber_fg: pill_fg((0xfc, 0xd3, 0x4d), amber_bg, card),
                cyan: (0x38, 0xbd, 0xf8),
                cyan_bg,
                cyan_fg: pill_fg((0x7d, 0xd3, 0xfc), cyan_bg, card),
                violet_bg,
                violet_fg: pill_fg((0xc4, 0x8b, 0xfa), violet_bg, card),
                muted_bg,
                muted_fg: text_dim,
            }
        } else {
            let card = tok.card;
            let accent = tok.accent;
            let accent_hover = mix_rgb(accent, (0, 0, 0), 0.12);
            let accent_soft = tok.accent_soft;
            let btn_bg = tok.card2;
            let muted_bg = tok.card2;
            let mut text_dim = mix_rgb(tok.muted, tok.text, 0.25);
            for surf in [card, btn_bg, muted_bg, tok.canvas] {
                if theme::contrast_ratio_rgb(text_dim, surf) < 5.4 {
                    text_dim = theme::ensure_visible_on_bg(text_dim, surf, 5.4);
                }
            }
            let mut text_muted = mix_rgb(text_dim, card, 0.16);
            for surf in [muted_bg, btn_bg, card, tok.canvas] {
                if theme::contrast_ratio_rgb(text_muted, surf) < 4.55 {
                    text_muted = theme::ensure_visible_on_bg(text_muted, surf, 4.6);
                }
            }
            let emerald_bg = mix_rgb(card, tok.success, 0.14);
            let crimson_bg = mix_rgb(card, tok.danger, 0.12);
            let amber_bg = mix_rgb(card, tok.warning, 0.15);
            let cyan_bg = mix_rgb(card, (0x02, 0x84, 0xc7), 0.13);
            let violet_bg = mix_rgb(card, (0x7c, 0x3a, 0xed), 0.12);
            Self {
                light: true,
                rounded,
                canvas: tok.canvas,
                card,
                card_hover: tok.hover,
                card_selected: mix_rgb(card, accent, 0.09),
                row_alt: tok.card2,
                panel: tok.card2,
                sidebar: tok.sidebar,
                code_bg: tok.card2,
                hairline: tok.border,
                hairline_strong: tok.border_strong,
                text: tok.text,
                text_dim,
                text_muted,
                accent,
                accent_hover,
                on_accent: tok.accent_ink,
                accent_soft,
                input_bg: tok.card,
                input_border: tok.border_strong,
                btn_bg,
                btn_hover: tok.hover,
                scroll_thumb: tok.border_strong,
                toggle_off: tok.border_strong,
                toggle_off_knob: off_knob,
                emerald: tok.success,
                emerald_bg,
                emerald_fg: pill_fg((0x15, 0x80, 0x3d), emerald_bg, card),
                crimson: tok.danger,
                crimson_bg,
                crimson_fg: pill_fg((0xb9, 0x1c, 0x1c), crimson_bg, card),
                amber: tok.warning,
                amber_bg,
                amber_fg: pill_fg((0xb4, 0x53, 0x09), amber_bg, card),
                cyan: (0x02, 0x84, 0xc7),
                cyan_bg,
                cyan_fg: pill_fg((0x03, 0x69, 0xa1), cyan_bg, card),
                violet_bg,
                violet_fg: pill_fg((0x6d, 0x28, 0xd9), violet_bg, card),
                muted_bg,
                muted_fg: text_dim,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pixel & antialiased vector drawing primitives on ShmSurface
// ---------------------------------------------------------------------------

fn put_px_alpha(surf: &mut ShmSurface, x: i32, y: i32, rgb: Rgb, a: u8) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h || a == 0 {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    let buf = surf.pixels_mut();
    if idx + 3 >= buf.len() {
        return;
    }
    if a == 255 {
        buf[idx] = rgb.2;
        buf[idx + 1] = rgb.1;
        buf[idx + 2] = rgb.0;
        buf[idx + 3] = 255;
    } else {
        let af = a as u32;
        let inv = 255 - af;
        buf[idx] = ((rgb.2 as u32 * af + buf[idx] as u32 * inv + 127) / 255) as u8;
        buf[idx + 1] = ((rgb.1 as u32 * af + buf[idx + 1] as u32 * inv + 127) / 255) as u8;
        buf[idx + 2] = ((rgb.0 as u32 * af + buf[idx + 2] as u32 * inv + 127) / 255) as u8;
        buf[idx + 3] = 255;
    }
}

/// Fast, antialiased filled rounded rectangle (interior slabs use fast memcpy `fill_rect`,
/// only the 4 corner quadrants compute SDF AA coverage).
pub fn fill_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    rgb: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.clamp(0, (w / 2).min(h / 2));
    if r <= 1 {
        surf.fill_rect(x, y, w, h, rgb);
        return;
    }
    // Interior fast rects
    if h > 2 * r {
        surf.fill_rect(x, y + r, w, h - 2 * r, rgb);
    }
    if w > 2 * r {
        surf.fill_rect(x + r, y, w - 2 * r, r, rgb);
        surf.fill_rect(x + r, y + h - r, w - 2 * r, r, rgb);
    }
    // 4 antialiased corner quadrants
    let rf = r as f32;
    let corners = [
        (x, y, x as f32 + rf, y as f32 + rf),
        (x + w - r, y, (x + w) as f32 - rf, y as f32 + rf),
        (x, y + h - r, x as f32 + rf, (y + h) as f32 - rf),
        (x + w - r, y + h - r, (x + w) as f32 - rf, (y + h) as f32 - rf),
    ];
    for (qx, qy, cx, cy) in corners {
        for py in qy..(qy + r) {
            for px_i in qx..(qx + r) {
                let d = ((px_i as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
                if d <= rf + 0.5 {
                    let cov = (rf + 0.5 - d).clamp(0.0, 1.0);
                    put_px_alpha(surf, px_i, py, rgb, (cov * 255.0) as u8);
                }
            }
        }
    }
}

/// Fast, antialiased stroked rounded rectangle border.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    thickness: i32,
    rgb: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let t = thickness.max(1);
    let r = radius.clamp(0, (w / 2).min(h / 2));
    if r <= 1 {
        surf.stroke_rect(x, y, w, h, t, rgb);
        return;
    }
    // Straight segments
    if w > 2 * r {
        surf.fill_rect(x + r, y, w - 2 * r, t, rgb);
        surf.fill_rect(x + r, y + h - t, w - 2 * r, t, rgb);
    }
    if h > 2 * r {
        surf.fill_rect(x, y + r, t, h - 2 * r, rgb);
        surf.fill_rect(x + w - t, y + r, t, h - 2 * r, rgb);
    }
    // Corner arcs
    let outer_r = r as f32;
    let inner_r = (outer_r - t as f32).max(0.0);
    let corners = [
        (x, y, x as f32 + outer_r, y as f32 + outer_r),
        (x + w - r, y, (x + w) as f32 - outer_r, y as f32 + outer_r),
        (x, y + h - r, x as f32 + outer_r, (y + h) as f32 - outer_r),
        (
            x + w - r,
            y + h - r,
            (x + w) as f32 - outer_r,
            (y + h) as f32 - outer_r,
        ),
    ];
    for (qx, qy, cx, cy) in corners {
        for py in qy..(qy + r) {
            for px_i in qx..(qx + r) {
                let d = ((px_i as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
                let cov_out = (outer_r + 0.5 - d).clamp(0.0, 1.0);
                let cov_in = (d - (inner_r - 0.5)).clamp(0.0, 1.0);
                let cov = cov_out.min(cov_in);
                if cov > 0.0 {
                    put_px_alpha(surf, px_i, py, rgb, (cov * 255.0) as u8);
                }
            }
        }
    }
}

pub fn draw_line_thick(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    rgb: Rgb,
) {
    let min_x = (x0.min(x1) - width - 1.0).floor() as i32;
    let max_x = (x0.max(x1) + width + 1.0).ceil() as i32;
    let min_y = (y0.min(y1) - width - 1.0).floor() as i32;
    let max_y = (y0.max(y1) + width + 1.0).ceil() as i32;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;
    let half = (width * 0.5).max(0.5);
    for py in min_y..=max_y {
        for px_i in min_x..=max_x {
            let fx = px_i as f32 + 0.5;
            let fy = py as f32 + 0.5;
            let t = if len2 > 1e-6 {
                (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = x0 + t * dx;
            let cy = y0 + t * dy;
            let dist = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
            if dist <= half + 0.6 {
                let cov = ((half + 0.6 - dist) / 1.1).clamp(0.0, 1.0);
                put_px_alpha(surf, px_i, py, rgb, (cov * 255.0) as u8);
            }
        }
    }
}

pub fn fill_circle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    fill: Option<Rgb>,
    stroke: Option<(Rgb, f32)>,
) {
    let sw = stroke.map(|s| s.1).unwrap_or(0.0);
    let pad = r + sw + 2.0;
    let min_x = (cx - pad).floor() as i32;
    let max_x = (cx + pad).ceil() as i32;
    let min_y = (cy - pad).floor() as i32;
    let max_y = (cy + pad).ceil() as i32;
    for py in min_y..=max_y {
        for px_i in min_x..=max_x {
            let d = ((px_i as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
            if let Some(fc) = fill {
                if d <= r + 0.5 {
                    let cov = (r + 0.5 - d).clamp(0.0, 1.0);
                    put_px_alpha(surf, px_i, py, fc, (cov * 255.0) as u8);
                }
            }
            if let Some((sc, w)) = stroke {
                let half = (w * 0.5).max(0.5);
                let dist = (d - r).abs();
                if dist <= half + 0.5 {
                    let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
                    put_px_alpha(surf, px_i, py, sc, (cov * 255.0) as u8);
                }
            }
        }
    }
}

pub fn fill_triangle(
    surf: &mut ShmSurface,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    rgb: Rgb,
) {
    let min_x = p0.0.min(p1.0).min(p2.0).floor() as i32 - 1;
    let max_x = p0.0.max(p1.0).max(p2.0).ceil() as i32 + 1;
    let min_y = p0.1.min(p1.1).min(p2.1).floor() as i32 - 1;
    let max_y = p0.1.max(p1.1).max(p2.1).ceil() as i32 + 1;
    let area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
    if area.abs() < 1e-4 {
        return;
    }
    let sign = if area > 0.0 { 1.0 } else { -1.0 };
    for py in min_y..=max_y {
        for px_i in min_x..=max_x {
            let x = px_i as f32 + 0.5;
            let y = py as f32 + 0.5;
            let e0 = ((p1.0 - p0.0) * (y - p0.1) - (p1.1 - p0.1) * (x - p0.0)) * sign;
            let e1 = ((p2.0 - p1.0) * (y - p1.1) - (p2.1 - p1.1) * (x - p1.0)) * sign;
            let e2 = ((p0.0 - p2.0) * (y - p2.1) - (p0.1 - p2.1) * (x - p2.0)) * sign;
            if e0 >= -0.2 && e1 >= -0.2 && e2 >= -0.2 {
                put_px_alpha(surf, px_i, py, rgb, 255);
            }
        }
    }
}

/// Draw elevated NFUA 5.0 card (rounded or sharp per `pal.rounded`).
pub fn draw_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    pal: &TsPalette,
) {
    let r = pal.radius(12, w, h, scale);
    let bw = px(1, scale).max(1);
    fill_rounded_rect(surf, x, y, w, h, r, pal.card);
    stroke_rounded_rect(surf, x, y, w, h, r, bw, pal.hairline);
}

/// Draw modern pill toggle switch (`on` = emerald/accent right thumb, `off` = muted left thumb).
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_switch(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    enabled: bool,
    hovered: bool,
    pal: &TsPalette,
) {
    let r = if pal.rounded { h / 2 } else { 0 };
    let track = if !enabled {
        pal.muted_bg
    } else if on {
        if hovered {
            mix_rgb(pal.emerald, (255, 255, 255), 0.12)
        } else {
            pal.emerald
        }
    } else if hovered {
        mix_rgb(pal.toggle_off, pal.text, 0.14)
    } else {
        pal.toggle_off
    };
    fill_rounded_rect(surf, x, y, w, h, r, track);
    let pad = (h / 7).max(2);
    let knob = if !enabled {
        pal.text_muted
    } else if on {
        theme::contrast_ink(track)
    } else {
        pal.toggle_off_knob
    };
    if pal.rounded {
        let kr = ((h - pad * 2) as f32) * 0.5;
        let kcx = if on {
            (x + w - pad) as f32 - kr
        } else {
            (x + pad) as f32 + kr
        };
        let kcy = y as f32 + h as f32 * 0.5;
        fill_circle(surf, kcx, kcy, kr, Some(knob), None);
    } else {
        let ks = (h - pad * 2).max(4);
        let kx = if on { x + w - pad - ks } else { x + pad };
        surf.fill_rect(kx, y + pad, ks, ks, knob);
    }
}

/// Draw a modern rounded/sharp pill badge (optional leading dot) and return its rendered width.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    dot: Option<Rgb>,
    border: Option<Rgb>,
    lpx: f32,
    scale: f32,
    rounded: bool,
) -> i32 {
    let pad_x = px(8, scale);
    let dot_space = if dot.is_some() { px(11, scale) } else { 0 };
    let tw = measure_text(text, label, FontRole::UiBold, lpx, scale);
    let w = pad_x * 2 + dot_space + tw;
    let rad = if rounded { h / 2 } else { 0 };
    fill_rounded_rect(surf, x, y, w, h, rad, bg);
    if let Some(bc) = border {
        stroke_rounded_rect(surf, x, y, w, h, rad, px(1, scale).max(1), bc);
    }
    if let Some(dc) = dot {
        fill_circle(
            surf,
            (x + pad_x + px(3, scale)) as f32,
            y as f32 + h as f32 * 0.5,
            (3.0 * scale).max(2.5),
            Some(dc),
            None,
        );
    }
    let baseline = text.optical_baseline_y(y, h, lpx, scale, FontRole::UiBold);
    draw_text_baseline(
        surf,
        text,
        label,
        (x + pad_x + dot_space, baseline),
        (FontRole::UiBold, lpx, scale),
        fg,
    );
    w
}

/// Draw dropdown chevron pointing down.
pub fn draw_down_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, rgb: Rgb) {
    let r = 3.2 * scale;
    let fx = cx as f32;
    let fy = cy as f32;
    let w = (1.5 * scale).max(1.2);
    draw_line_thick(surf, fx - r, fy - r * 0.4, fx, fy + r * 0.55, w, rgb);
    draw_line_thick(surf, fx, fy + r * 0.55, fx + r, fy - r * 0.4, w, rgb);
}

/// Draw modern rounded checkbox (`size` px, accent fill + crisp checkmark when checked).
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    checked: bool,
    enabled: bool,
    pal: &TsPalette,
) {
    let r = if pal.rounded { (size / 4).max(2) } else { 0 };
    let bdr = (size / 12).max(1);
    if !enabled {
        let fill = if checked { pal.text_muted } else { pal.muted_bg };
        fill_rounded_rect(surf, x, y, size, size, r, fill);
        stroke_rounded_rect(surf, x, y, size, size, r, bdr, pal.hairline);
    } else if checked {
        fill_rounded_rect(surf, x, y, size, size, r, pal.accent);
    } else {
        fill_rounded_rect(surf, x, y, size, size, r, pal.input_bg);
        stroke_rounded_rect(surf, x, y, size, size, r, bdr, pal.hairline_strong);
    }
    if checked {
        let u = size as f32 / 14.0;
        let ck = if enabled { pal.on_accent } else { pal.card };
        draw_line_thick(
            surf,
            x as f32 + 3.0 * u,
            y as f32 + 7.2 * u,
            x as f32 + 5.8 * u,
            y as f32 + 10.2 * u,
            (1.7 * u).max(1.3),
            ck,
        );
        draw_line_thick(
            surf,
            x as f32 + 5.8 * u,
            y as f32 + 10.2 * u,
            x as f32 + 11.2 * u,
            y as f32 + 4.0 * u,
            (1.7 * u).max(1.3),
            ck,
        );
    }
}

/// Draw modern radio button (`size` px, accent ring + inner dot when selected).
pub fn draw_radio(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    selected: bool,
    enabled: bool,
    pal: &TsPalette,
) {
    let cx = x as f32 + size as f32 * 0.5;
    let cy = y as f32 + size as f32 * 0.5;
    let r = size as f32 * 0.46;
    let sw = (size as f32 / 9.5).max(1.2);
    let ring = if !enabled {
        pal.text_muted
    } else if selected {
        pal.accent
    } else {
        pal.hairline_strong
    };
    let bg = if enabled { pal.input_bg } else { pal.muted_bg };
    fill_circle(surf, cx, cy, r, Some(bg), Some((ring, sw)));
    if selected {
        fill_circle(surf, cx, cy, r * 0.48, Some(ring), None);
    }
}

// ---------------------------------------------------------------------------
// Clean geometric UI glyphs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphKind {
    ClockLogo,
    Search,
    Plus,
    Play,
    Stop,
    Refresh,
    Inspector,
    MoreDots,
    Warning,
    ClearX,
}

pub fn draw_glyph(
    surf: &mut ShmSurface,
    kind: GlyphKind,
    x: i32,
    y: i32,
    size: i32,
    rgb: Rgb,
    pal: &TsPalette,
) {
    let fx = x as f32;
    let fy = y as f32;
    let s = size as f32;
    let u = s / 16.0;

    match kind {
        GlyphKind::ClockLogo => {
            let cx = fx + 8.0 * u;
            let cy = fy + 8.0 * u;
            let r = 6.6 * u;
            fill_circle(
                surf,
                cx,
                cy,
                r,
                Some(pal.accent_soft),
                Some((pal.accent, (1.7 * u).max(1.4))),
            );
            let hw = (1.6 * u).max(1.2);
            draw_line_thick(surf, cx, cy, cx, cy - r * 0.55, hw, pal.accent);
            draw_line_thick(surf, cx, cy, cx + r * 0.48, cy + r * 0.16, hw, pal.accent);
            fill_circle(surf, cx, cy, (1.2 * u).max(1.0), Some(pal.accent), None);
        }
        GlyphKind::Search => {
            let cx = fx + 6.8 * u;
            let cy = fy + 6.8 * u;
            let r = 4.3 * u;
            let sw = (1.5 * u).max(1.2);
            fill_circle(surf, cx, cy, r, None, Some((rgb, sw)));
            draw_line_thick(
                surf,
                cx + r * 0.72,
                cy + r * 0.72,
                fx + 13.8 * u,
                fy + 13.8 * u,
                (1.7 * u).max(1.4),
                rgb,
            );
        }
        GlyphKind::Plus => {
            let sw = (1.8 * u).max(1.4);
            draw_line_thick(surf, fx + 8.0 * u, fy + 3.0 * u, fx + 8.0 * u, fy + 13.0 * u, sw, rgb);
            draw_line_thick(surf, fx + 3.0 * u, fy + 8.0 * u, fx + 13.0 * u, fy + 8.0 * u, sw, rgb);
        }
        GlyphKind::Play => {
            fill_triangle(
                surf,
                (fx + 4.5 * u, fy + 2.8 * u),
                (fx + 13.0 * u, fy + 8.0 * u),
                (fx + 4.5 * u, fy + 13.2 * u),
                rgb,
            );
        }
        GlyphKind::Stop => {
            fill_rounded_rect(
                surf,
                (fx + 3.8 * u).round() as i32,
                (fy + 3.8 * u).round() as i32,
                (8.4 * u).round().max(4.0) as i32,
                (8.4 * u).round().max(4.0) as i32,
                (1.5 * u).round() as i32,
                rgb,
            );
        }
        GlyphKind::Refresh => {
            let cx = fx + 8.0 * u;
            let cy = fy + 8.0 * u;
            let r = 4.9 * u;
            let sw = (1.6 * u).max(1.3);
            for deg in (35..310).step_by(8) {
                let a0 = (deg as f32).to_radians();
                let a1 = ((deg + 10) as f32).to_radians();
                draw_line_thick(
                    surf,
                    cx + a0.cos() * r,
                    cy + a0.sin() * r,
                    cx + a1.cos() * r,
                    cy + a1.sin() * r,
                    sw,
                    rgb,
                );
            }
            fill_triangle(
                surf,
                (fx + 10.2 * u, fy + 1.8 * u),
                (fx + 14.2 * u, fy + 5.2 * u),
                (fx + 9.4 * u, fy + 6.4 * u),
                rgb,
            );
        }
        GlyphKind::Inspector => {
            let sw = (1.3 * u).max(1.0).round() as i32;
            let rx = (fx + 1.8 * u).round() as i32;
            let ry = (fy + 2.6 * u).round() as i32;
            let rw = (12.4 * u).round() as i32;
            let rh = (10.8 * u).round() as i32;
            stroke_rounded_rect(surf, rx, ry, rw, rh, (2.0 * u).round() as i32, sw, rgb);
            let div_x = (fx + 9.8 * u).round() as i32;
            surf.fill_rect(div_x, ry, sw, rh, rgb);
        }
        GlyphKind::MoreDots => {
            let cy = fy + 8.0 * u;
            let r = (1.4 * u).max(1.2);
            for cx_u in [3.5_f32, 8.0, 12.5] {
                fill_circle(surf, fx + cx_u * u, cy, r, Some(rgb), None);
            }
        }
        GlyphKind::Warning => {
            let p0 = (fx + 8.0 * u, fy + 1.5 * u);
            let p1 = (fx + 15.0 * u, fy + 14.0 * u);
            let p2 = (fx + 1.0 * u, fy + 14.0 * u);
            fill_triangle(surf, p0, p1, p2, pal.amber);
            let sw = (1.6 * u).max(1.3);
            draw_line_thick(surf, fx + 8.0 * u, fy + 5.6 * u, fx + 8.0 * u, fy + 9.8 * u, sw, (0x06, 0x07, 0x09));
            fill_circle(surf, fx + 8.0 * u, fy + 12.0 * u, (1.0 * u).max(1.0), Some((0x06, 0x07, 0x09)), None);
        }
        GlyphKind::ClearX => {
            let sw = (1.5 * u).max(1.2);
            draw_line_thick(surf, fx + 4.2 * u, fy + 4.2 * u, fx + 11.8 * u, fy + 11.8 * u, sw, rgb);
            draw_line_thick(surf, fx + 11.8 * u, fy + 4.2 * u, fx + 4.2 * u, fy + 11.8 * u, sw, rgb);
        }
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = TsPalette::for_mode(if light { ThemeMode::Light } else { ThemeMode::Dark }, acc);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.canvas);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.on_accent, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }

    /// Body, secondary and muted text stay readable (WCAG AA 4.5:1) on every surface
    /// they are drawn on; muted text stays at least large-text legible (3:1) on hover.
    #[test]
    fn text_tiers_are_readable_on_every_surface() {
        use nfua_common_rs::theme::contrast_ratio_rgb as cr;
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let p = TsPalette::for_mode(mode, "#0078d7");
            let mut surfaces = vec![("canvas", p.canvas), ("card", p.card), ("btn", p.btn_bg)];
            if p.light {
                surfaces.push(("muted_bg", p.muted_bg));
            }
            for (name, bg) in &surfaces {
                for (tier, fg) in [("text", p.text), ("dim", p.text_dim), ("muted", p.text_muted)] {
                    let r = cr(fg, *bg);
                    assert!(r >= 4.5, "{mode:?} {tier} on {name}: {r:.2}");
                }
            }
            assert!(cr(p.text_muted, p.card_hover) >= 4.0, "{mode:?} muted on hover");
            assert!(cr(p.muted_fg, p.muted_bg) >= 4.5, "{mode:?} muted pill");
            // The tiers must stay visibly ordered: text > dim > muted.
            assert!(cr(p.text, p.card) > cr(p.text_dim, p.card));
            assert!(cr(p.text_dim, p.card) > cr(p.text_muted, p.card));
        }
    }

    #[test]
    fn corner_style_rounded_and_sharp_radii() {
        let rounded = TsPalette::for_style(ThemeMode::Dark, UiStyle::Modern, "#0078d7");
        let sharp = TsPalette::for_style(ThemeMode::Dark, UiStyle::Classic, "#0078d7");
        assert!(rounded.rounded);
        assert!(!sharp.rounded);
        assert!(rounded.radius(12, 400, 200, 2.0) > 0);
        assert_eq!(sharp.radius(12, 400, 200, 2.0), 0);
        assert_eq!(sharp.radius(999, 120, 32, 2.0), 0);
    }
}
