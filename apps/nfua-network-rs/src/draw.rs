//! Crisp 200% HiDPI **C6 — Titanium Neon** (Code C — Soft Fluent) widget drawing
//! primitives over `ShmSurface` + `TextEngine`, powered by `nfua_common_rs::modern_ui`.

use crate::theme::{NetPalette, Rgb};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::modern_ui::{
    self, draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect,
    ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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

    pub fn contains(self, px: i32, py: i32) -> bool {
        self.w > 0
            && self.h > 0
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }
}

#[inline]
pub fn sc(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

/// Draw a single clipped pixel with alpha blending onto BGRA32 `ShmSurface`.
#[inline]
fn blend_px_clipped(
    buf: &mut [u8],
    bounds: (i32, i32),
    pos: (i32, i32),
    clip: (i32, i32),
    rgb: Rgb,
    cov: f32,
) {
    let (bw, bh) = bounds;
    let (px, py) = pos;
    let (clip_top, clip_bot) = clip;
    if px < 0
        || py < 0
        || px >= bw
        || py >= bh
        || py < clip_top
        || py >= clip_bot
        || cov <= 0.005
    {
        return;
    }
    let off = ((py as usize) * (bw as usize) + (px as usize)) * 4;
    if off + 3 >= buf.len() {
        return;
    }
    let a = (cov.clamp(0.0, 1.0) * 255.0).round() as u32;
    if a >= 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else if a > 0 {
        let inv = 255 - a;
        buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

pub fn fill_rect_clipped(
    surf: &mut ShmSurface,
    rect: Rect,
    clip_top: i32,
    clip_bot: i32,
    rgb: Rgb,
) {
    let y0 = rect.y.max(clip_top);
    let y1 = (rect.y + rect.h).min(clip_bot);
    if y1 > y0 && rect.w > 0 {
        surf.fill_rect(rect.x, y0, rect.w, y1 - y0, rgb);
    }
}

/// Anti-aliased filled rounded rectangle clipped vertically to `[clip_top, clip_bot)`.
/// Delegates directly to `modern_ui::fill_rounded_rect` when unclipped.
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    clip_top: i32,
    clip_bot: i32,
    col: Rgb,
) {
    if w <= 0 || h <= 0 || y + h <= clip_top || y >= clip_bot {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 {
        fill_rect_clipped(surf, Rect::new(x, y, w, h), clip_top, clip_bot, col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    if y >= clip_top && y + h <= clip_bot && y >= 0 && y + h <= sh {
        fill_rounded_rect(surf, x, y, w, h, r, col);
        return;
    }
    let x0 = x.max(0);
    let x1 = (x + w).min(sw);
    let y0 = y.max(clip_top).max(0);
    let y1 = (y + h).min(clip_bot).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let rf = r as f32;
    let cx_l = x as f32 + rf;
    let cx_r = (x + w) as f32 - rf;
    let cy_t = y as f32 + rf;
    let cy_b = (y + h) as f32 - rf;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let dy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        let row_off = (py as usize) * (sw as usize) * 4;
        if dy == 0.0 {
            for px in x0..x1 {
                let i = row_off + (px as usize) * 4;
                buf[i] = col.2;
                buf[i + 1] = col.1;
                buf[i + 2] = col.0;
                buf[i + 3] = 255;
            }
            continue;
        }
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let dx = if fx < cx_l {
                cx_l - fx
            } else if fx > cx_r {
                fx - cx_r
            } else {
                0.0
            };
            let cov = if dx == 0.0 {
                1.0
            } else {
                let d = (dx * dx + dy * dy).sqrt();
                (rf + 0.5 - d).clamp(0.0, 1.0)
            };
            if cov > 0.002 {
                blend_px_clipped(buf, (sw, sh), (px, py), (clip_top, clip_bot), col, cov);
            }
        }
    }
}

/// Anti-aliased stroked rounded rectangle border clipped vertically to `[clip_top, clip_bot)`.
/// Delegates directly to `modern_ui::stroke_rounded_rect` when unclipped.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    thickness: i32,
    clip_top: i32,
    clip_bot: i32,
    col: Rgb,
) {
    if w <= 0 || h <= 0 || thickness <= 0 || y + h <= clip_top || y >= clip_bot {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    if y >= clip_top && y + h <= clip_bot && y >= 0 && y + h <= sh {
        stroke_rounded_rect(surf, x, y, w, h, r, thickness, col);
        return;
    }
    let x0 = x.max(0);
    let x1 = (x + w).min(sw);
    let y0 = y.max(clip_top).max(0);
    let y1 = (y + h).min(clip_bot).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let t = thickness as f32;
    let rf = r as f32;
    let cx = x as f32 + (w as f32) * 0.5;
    let cy = y as f32 + (h as f32) * 0.5;
    let hx = (w as f32) * 0.5 - rf;
    let hy = (h as f32) * 0.5 - rf;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = (py as f32 + 0.5 - cy).abs();
        let qy = (fy - hy).max(0.0);
        for px in x0..x1 {
            let fx = (px as f32 + 0.5 - cx).abs();
            let qx = (fx - hx).max(0.0);
            let sd = (qx * qx + qy * qy).sqrt() + (fx - hx).max(fy - hy).min(0.0) - rf;
            let outer = (0.5 - sd).clamp(0.0, 1.0);
            let inner = (sd + t + 0.5).clamp(0.0, 1.0);
            let cov = outer.min(inner);
            if cov > 0.002 {
                blend_px_clipped(buf, (sw, sh), (px, py), (clip_top, clip_bot), col, cov);
            }
        }
    }
}

/// Draw a Code C — Titanium Neon `12 lpx` elevated card, clipped vertically to `[clip_top, clip_bot)`.
/// Delegates to `modern_ui::draw_card` when unclipped.
#[allow(clippy::too_many_arguments)]
pub fn draw_card_clipped(
    surf: &mut ShmSurface,
    rect: Rect,
    clip_top: i32,
    clip_bot: i32,
    scale: f32,
    tok: &ModernTokens,
) {
    if rect.w <= 0 || rect.h <= 0 || rect.y + rect.h <= clip_top || rect.y >= clip_bot {
        return;
    }
    let sh = surf.height() as i32;
    if rect.y >= clip_top && rect.y + rect.h <= clip_bot && rect.y >= 0 && rect.y + rect.h <= sh {
        draw_card(surf, rect.x, rect.y, rect.w, rect.h, scale, tok);
        return;
    }
    draw_card_tinted_clipped(
        surf, rect, tok.card, tok.border, clip_top, clip_bot, scale, tok,
    );
}

/// Draw a Code C `12 lpx` rounded card with custom fill & border colors.
#[allow(clippy::too_many_arguments)]
pub fn draw_card_tinted_clipped(
    surf: &mut ShmSurface,
    rect: Rect,
    bg: Rgb,
    border: Rgb,
    clip_top: i32,
    clip_bot: i32,
    scale: f32,
    tok: &ModernTokens,
) {
    if rect.w <= 0 || rect.h <= 0 || rect.y + rect.h <= clip_top || rect.y >= clip_bot {
        return;
    }
    let r = ModernTokens::radius_px(tok.r_card, rect.w, rect.h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, clip_top, clip_bot, bg);
    stroke_rounded_rect_clipped(
        surf, rect.x, rect.y, rect.w, rect.h, r, bw, clip_top, clip_bot, border,
    );
}

/// Draw a full-pill (`999 lpx`) status badge with optional leading indicator dot.
#[allow(clippy::too_many_arguments)]
pub fn draw_status_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    bg: Rgb,
    border: Rgb,
    fg: Rgb,
    dot_col: Option<Rgb>,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
) {
    if rect.w <= 0 || rect.h <= 0 || rect.y + rect.h <= clip_top || rect.y >= clip_bot {
        return;
    }
    let r = ModernTokens::radius_px(999, rect.w, rect.h, scale);
    let bw = sc(1.0, scale).max(1);
    fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, clip_top, clip_bot, bg);
    stroke_rounded_rect_clipped(
        surf, rect.x, rect.y, rect.w, rect.h, r, bw, clip_top, clip_bot, border,
    );
    let lay = text.layout_line(label, 11.2, scale, FontRole::UiBold);
    let dot_sz = sc(6.5, scale).max(5);
    let dot_gap = sc(6.0, scale);
    let total_w = if dot_col.is_some() {
        dot_sz + dot_gap + lay.width_phys
    } else {
        lay.width_phys
    };
    let mut cx = rect.x + (rect.w - total_w).max(sc(8.0, scale)) / 2;
    if let Some(dc) = dot_col {
        let dy = rect.y + (rect.h - dot_sz) / 2;
        fill_rounded_rect_clipped(
            surf,
            cx,
            dy,
            dot_sz,
            dot_sz,
            dot_sz / 2,
            clip_top,
            clip_bot,
            dc,
        );
        cx += dot_sz + dot_gap;
    }
    let baseline = text.optical_baseline_y(rect.y, rect.h, 11.2, scale, FontRole::UiBold);
    draw_text_clipped(
        surf,
        text,
        cx,
        baseline,
        rect.x + rect.w - sc(6.0, scale),
        clip_top,
        clip_bot,
        label,
        11.2,
        scale,
        FontRole::UiBold,
        fg,
    );
}

/// Measure width needed for a status pill.
pub fn measure_status_pill_w(
    text: &mut TextEngine,
    label: &str,
    has_dot: bool,
    scale: f32,
) -> i32 {
    let lay = text.layout_line(label, 11.2, scale, FontRole::UiBold);
    let extra = if has_dot {
        sc(6.5, scale) + sc(6.0, scale)
    } else {
        0
    };
    lay.width_phys + extra + sc(22.0, scale)
}

/// Draw a crisp anti-aliased right chevron (`›`) centered at `(cx, cy)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_chevron_right(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    size: i32,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    col: Rgb,
) {
    let half = (size as f32) * 0.36;
    let dx = (size as f32) * 0.22;
    let thick = (1.6 * scale).max(1.4);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let p0 = (cx as f32 - dx, cy as f32 - half);
    let p1 = (cx as f32 + dx, cy as f32);
    let p2 = (cx as f32 - dx, cy as f32 + half);
    draw_segment_aa(buf, bw, bh, clip_top, clip_bot, p0, p1, thick, col);
    draw_segment_aa(buf, bw, bh, clip_top, clip_bot, p1, p2, thick, col);
}

/// Draw a crisp anti-aliased down chevron (`▾`) centered at `(cx, cy)` for dropdowns.
#[allow(clippy::too_many_arguments)]
pub fn draw_chevron_down(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    size: i32,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    col: Rgb,
) {
    let half = (size as f32) * 0.34;
    let dy = (size as f32) * 0.18;
    let thick = (1.5 * scale).max(1.3);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let p0 = (cx as f32 - half, cy as f32 - dy);
    let p1 = (cx as f32, cy as f32 + dy);
    let p2 = (cx as f32 + half, cy as f32 - dy);
    draw_segment_aa(buf, bw, bh, clip_top, clip_bot, p0, p1, thick, col);
    draw_segment_aa(buf, bw, bh, clip_top, clip_bot, p1, p2, thick, col);
}

/// Draw a glowing horizontal connection bar (soft glow + crisp core) for the Status Hero diagram.
#[allow(clippy::too_many_arguments)]
pub fn draw_connection_line(
    surf: &mut ShmSurface,
    x: i32,
    cy: i32,
    w: i32,
    active: bool,
    col: Rgb,
    bg: Rgb,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
) {
    if w <= 0 {
        return;
    }
    let core_h = sc(2.5, scale).max(2);
    if active {
        // Subtle outer glow halo
        let halo_h = core_h + sc(4.0, scale);
        let halo_col = mix_rgb(bg, col, 0.28);
        fill_rounded_rect_clipped(
            surf,
            x,
            cy - halo_h / 2,
            w,
            halo_h,
            halo_h / 2,
            clip_top,
            clip_bot,
            halo_col,
        );
    }
    fill_rounded_rect_clipped(
        surf,
        x,
        cy - core_h / 2,
        w,
        core_h,
        core_h / 2,
        clip_top,
        clip_bot,
        col,
    );
}

pub fn blit_icon_clipped(
    surf: &mut ShmSurface,
    dx: i32,
    dy: i32,
    clip_top: i32,
    clip_bot: i32,
    icon: &IconPixmap,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    for sy in 0..icon.h as i32 {
        let py = dy + sy;
        if py < clip_top || py >= clip_bot || py < 0 || py >= bh {
            continue;
        }
        let srow = (sy as usize) * (icon.w as usize) * 4;
        let drow = (py as usize) * (bw as usize) * 4;
        for sx in 0..icon.w as i32 {
            let px = dx + sx;
            if px < 0 || px >= bw {
                continue;
            }
            let si = srow + (sx as usize) * 4;
            let a = icon.rgba[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = drow + (px as usize) * 4;
            let r = icon.rgba[si] as u32;
            let g = icon.rgba[si + 1] as u32;
            let b = icon.rgba[si + 2] as u32;
            if a == 255 {
                buf[di] = b as u8;
                buf[di + 1] = g as u8;
                buf[di + 2] = r as u8;
                buf[di + 3] = 255;
            } else {
                let inv = 255 - a;
                buf[di] = ((b * a + buf[di] as u32 * inv + 127) / 255) as u8;
                buf[di + 1] = ((g * a + buf[di + 1] as u32 * inv + 127) / 255) as u8;
                buf[di + 2] = ((r * a + buf[di + 2] as u32 * inv + 127) / 255) as u8;
                buf[di + 3] = 255;
            }
        }
    }
}

/// Draw single line of text clipped vertically to `[clip_top, clip_bot)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_clipped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    max_x: i32,
    clip_top: i32,
    clip_bot: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) -> i32 {
    let lh = sc(logical_px * 1.35, scale);
    if baseline_y - lh > clip_bot || baseline_y + sc(logical_px * 0.4, scale) < clip_top {
        return 0;
    }
    surf.draw_text(text, x, baseline_y, max_x, s, logical_px, scale, role, rgb)
}

/// Wrap text into lines fitting `max_phys_w`.
pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_phys_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    if max_phys_w <= 20 || s.is_empty() {
        return vec![s.to_string()];
    }
    let mut lines = Vec::new();
    for para in s.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            let w = text.layout_line(&cand, logical_px, scale, role).width_phys;
            if w <= max_phys_w || cur.is_empty() {
                cur = cand;
            } else {
                lines.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Draw word-wrapped text starting at top `y`, returning the next `y` below the block.
#[allow(clippy::too_many_arguments)]
pub fn draw_wrapped_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    clip_top: i32,
    clip_bot: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) -> i32 {
    let lines = wrap_lines(text, s, max_w, logical_px, scale, role);
    let metrics = text.layout_line("Ag", logical_px, scale, role);
    let asc = metrics.ascent_phys.max(sc(logical_px * 0.8, scale));
    let lh = metrics.line_height_phys.max(sc(logical_px * 1.32, scale));
    let mut cy = y;
    for line in &lines {
        draw_text_clipped(
            surf,
            text,
            x,
            cy + asc,
            x + max_w,
            clip_top,
            clip_bot,
            line,
            logical_px,
            scale,
            role,
            rgb,
        );
        cy += lh;
    }
    cy
}

/// Measure height of word-wrapped text.
pub fn measure_wrapped_height(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let lines = wrap_lines(text, s, max_w, logical_px, scale, role);
    let metrics = text.layout_line("Ag", logical_px, scale, role);
    let lh = metrics.line_height_phys.max(sc(logical_px * 1.32, scale));
    (lines.len() as i32) * lh
}

/// Measure width needed for `draw_switch` under the active locale.
pub fn switch_width(text: &mut TextEngine, scale: f32) -> i32 {
    let pill_w = sc(44.0, scale);
    let on_w = text
        .layout_line(i18n::tr("On"), 12.0, scale, FontRole::UiBold)
        .width_phys;
    let off_w = text
        .layout_line(i18n::tr("Off"), 12.0, scale, FontRole::UiBold)
        .width_phys;
    pill_w + sc(16.0, scale) + on_w.max(off_w)
}

/// Draw a Code C — Titanium Neon smooth full-pill toggle switch (`draw_toggle_switch`) + On/Off label.
#[allow(clippy::too_many_arguments)]
pub fn draw_switch(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    on: bool,
    enabled: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    pal: &NetPalette,
) -> Rect {
    let pill_w = sc(44.0, scale);
    let pill_h = sc(22.0, scale);
    let total_h = sc(26.0, scale);
    let py = y + (total_h - pill_h) / 2;

    let sh = surf.height() as i32;
    if enabled && py >= clip_top && py + pill_h <= clip_bot && py >= 0 && py + pill_h <= sh {
        draw_toggle_switch(surf, x, py, pill_w, pill_h, on, &pal.tok);
    } else if py + pill_h > clip_top && py < clip_bot {
        let r = pill_h / 2;
        let base_track = if on { pal.tok.accent } else { pal.tok.border_strong };
        let track = if enabled {
            base_track
        } else {
            mix_rgb(base_track, pal.tok.card, 0.55)
        };
        fill_rounded_rect_clipped(surf, x, py, pill_w, pill_h, r, clip_top, clip_bot, track);
        let pad = (pill_h / 8).max(2);
        let knob = (pill_h - pad * 2).max(4);
        let kx = if on {
            x + pill_w - pad - knob
        } else {
            x + pad
        };
        let knob_col = if enabled {
            (255, 255, 255)
        } else {
            mix_rgb((255, 255, 255), pal.tok.card, 0.45)
        };
        fill_rounded_rect_clipped(
            surf,
            kx,
            py + pad,
            knob,
            knob,
            knob / 2,
            clip_top,
            clip_bot,
            knob_col,
        );
    }

    let label = if on {
        i18n::tr("On")
    } else {
        i18n::tr("Off")
    };
    let tcol = if enabled {
        pal.text
    } else {
        pal.text_disabled
    };
    let lay = text.layout_line(label, 12.0, scale, FontRole::UiBold);
    let baseline = text.optical_baseline_y(y, total_h, 12.0, scale, FontRole::UiBold);
    let lx = x + pill_w + sc(10.0, scale);
    draw_text_clipped(
        surf,
        text,
        lx,
        baseline,
        lx + lay.width_phys + sc(8.0, scale),
        clip_top,
        clip_bot,
        label,
        12.0,
        scale,
        FontRole::UiBold,
        tcol,
    );
    Rect::new(x, y, pill_w + sc(14.0, scale) + lay.width_phys, total_h)
}

/// Draw a Code C — Titanium Neon full-pill (`999 lpx`) push button.
/// Primary (`default_btn`) uses solid `pal.accent` fill + `pal.accent_ink` bold text.
/// Secondary uses `pal.tok.card2` / `pal.tok.hover` with continuous `stroke_rounded_rect` border.
#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    enabled: bool,
    hovered: bool,
    default_btn: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    pal: &NetPalette,
) {
    if rect.w <= 0 || rect.h <= 0 || rect.y + rect.h <= clip_top || rect.y >= clip_bot {
        return;
    }
    let r = ModernTokens::radius_px(pal.tok.r_pill, rect.w, rect.h, scale);
    let bw = sc(1.0, scale).max(1);
    let (bg, border, fg, role) = if !enabled {
        (
            pal.tok.card,
            pal.tok.border,
            pal.text_disabled,
            FontRole::UiRegular,
        )
    } else if default_btn {
        let fill = if hovered {
            pal.accent_hover
        } else {
            pal.accent
        };
        (fill, fill, pal.accent_ink, FontRole::UiBold)
    } else if hovered {
        (
            pal.tok.hover,
            pal.accent,
            pal.tok.text,
            FontRole::UiRegular,
        )
    } else {
        (
            pal.tok.card2,
            pal.tok.border_strong,
            pal.tok.text,
            FontRole::UiRegular,
        )
    };
    fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, clip_top, clip_bot, bg);
    stroke_rounded_rect_clipped(
        surf, rect.x, rect.y, rect.w, rect.h, r, bw, clip_top, clip_bot, border,
    );
    if !label.is_empty() {
        let lay = text.layout_line(label, 12.0, scale, role);
        let tx = rect.x + (rect.w - lay.width_phys).max(sc(10.0, scale)) / 2;
        let baseline = text.optical_baseline_y(rect.y, rect.h, 12.0, scale, role);
        draw_text_clipped(
            surf,
            text,
            tx,
            baseline,
            rect.x + rect.w - sc(8.0, scale),
            clip_top,
            clip_bot,
            label,
            12.0,
            scale,
            role,
            fg,
        );
    }
}

/// Draw a full-pill (`999 lpx`) danger action button (e.g. Reset now / Remove).
#[allow(clippy::too_many_arguments)]
pub fn draw_danger_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    enabled: bool,
    hovered: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    pal: &NetPalette,
) {
    if rect.w <= 0 || rect.h <= 0 || rect.y + rect.h <= clip_top || rect.y >= clip_bot {
        return;
    }
    let r = ModernTokens::radius_px(pal.tok.r_pill, rect.w, rect.h, scale);
    let bw = sc(1.0, scale).max(1);
    let (bg, border, fg, role) = if !enabled {
        (
            pal.tok.card,
            pal.tok.border,
            pal.text_disabled,
            FontRole::UiRegular,
        )
    } else if hovered {
        let fill = mix_rgb(pal.red, (255, 255, 255), 0.12);
        (fill, fill, (255, 255, 255), FontRole::UiBold)
    } else {
        (pal.red, pal.red, (255, 255, 255), FontRole::UiBold)
    };
    fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, clip_top, clip_bot, bg);
    stroke_rounded_rect_clipped(
        surf, rect.x, rect.y, rect.w, rect.h, r, bw, clip_top, clip_bot, border,
    );
    let lay = text.layout_line(label, 12.0, scale, role);
    let tx = rect.x + (rect.w - lay.width_phys).max(sc(10.0, scale)) / 2;
    let baseline = text.optical_baseline_y(rect.y, rect.h, 12.0, scale, role);
    draw_text_clipped(
        surf,
        text,
        tx,
        baseline,
        rect.x + rect.w - sc(8.0, scale),
        clip_top,
        clip_bot,
        label,
        12.0,
        scale,
        role,
        fg,
    );
}

/// Draw a `10 lpx` (`r_input`) rounded dropdown button with trailing down chevron.
#[allow(clippy::too_many_arguments)]
pub fn draw_dropdown(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    enabled: bool,
    hovered: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    pal: &NetPalette,
) {
    if rect.w <= 0 || rect.h <= 0 || rect.y + rect.h <= clip_top || rect.y >= clip_bot {
        return;
    }
    let r = ModernTokens::radius_px(pal.tok.r_input, rect.w, rect.h, scale);
    let bw = sc(1.0, scale).max(1);
    let bg = if !enabled {
        pal.tok.card
    } else if hovered {
        pal.tok.hover
    } else {
        pal.input_bg
    };
    let border = if !enabled {
        pal.tok.border
    } else if hovered {
        pal.accent
    } else {
        pal.input_border
    };
    fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, clip_top, clip_bot, bg);
    stroke_rounded_rect_clipped(
        surf, rect.x, rect.y, rect.w, rect.h, r, bw, clip_top, clip_bot, border,
    );
    let tcol = if enabled {
        pal.text
    } else {
        pal.text_disabled
    };
    let pad_x = sc(11.0, scale);
    let chev_space = sc(26.0, scale);
    let avail = (rect.w - pad_x - chev_space).max(20);
    let elided = text.elide_right(label, avail, 12.0, scale, FontRole::UiRegular);
    let baseline = text.optical_baseline_y(rect.y, rect.h, 12.0, scale, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        rect.x + pad_x,
        baseline,
        rect.x + rect.w - chev_space,
        clip_top,
        clip_bot,
        &elided,
        12.0,
        scale,
        FontRole::UiRegular,
        tcol,
    );
    draw_chevron_down(
        surf,
        rect.x + rect.w - sc(14.0, scale),
        rect.y + rect.h / 2,
        sc(12.0, scale),
        scale,
        clip_top,
        clip_bot,
        if enabled { pal.text_dim } else { pal.text_disabled },
    );
}

/// Draw crisp Code C rounded 16×16 logical checkbox + label.
#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    pal: &NetPalette,
) -> Rect {
    let sz = sc(16.0, scale);
    let row_h = sc(24.0, scale);
    let by = y + (row_h - sz) / 2;
    let r = nfua_common_rs::scrollbar::clamp_len(sc(4.0, scale), 2, sz / 3);
    let bthick = sc(1.0, scale).max(1);
    if checked {
        let fill = if enabled {
            pal.accent
        } else {
            pal.text_disabled
        };
        fill_rounded_rect_clipped(surf, x, by, sz, sz, r, clip_top, clip_bot, fill);
        let bw = surf.width() as i32;
        let bh = surf.height() as i32;
        let buf = surf.pixels_mut();
        let thick = (1.6 * scale).max(1.5);
        let p0 = (x as f32 + sz as f32 * 0.22, by as f32 + sz as f32 * 0.52);
        let p1 = (x as f32 + sz as f32 * 0.43, by as f32 + sz as f32 * 0.74);
        let p2 = (x as f32 + sz as f32 * 0.80, by as f32 + sz as f32 * 0.28);
        let tick = if enabled {
            pal.accent_ink
        } else {
            (255, 255, 255)
        };
        draw_segment_aa(buf, bw, bh, clip_top, clip_bot, p0, p1, thick, tick);
        draw_segment_aa(buf, bw, bh, clip_top, clip_bot, p1, p2, thick, tick);
    } else {
        let bg = pal.input_bg;
        let border = if enabled {
            pal.border_strong
        } else {
            pal.tok.border
        };
        fill_rounded_rect_clipped(surf, x, by, sz, sz, r, clip_top, clip_bot, bg);
        stroke_rounded_rect_clipped(surf, x, by, sz, sz, r, bthick, clip_top, clip_bot, border);
    }
    let lay = text.layout_line(label, 12.0, scale, FontRole::UiRegular);
    let baseline = text.optical_baseline_y(y, row_h, 12.0, scale, FontRole::UiRegular);
    let tcol = if enabled {
        pal.text
    } else {
        pal.text_disabled
    };
    draw_text_clipped(
        surf,
        text,
        x + sz + sc(9.0, scale),
        baseline,
        x + sz + sc(18.0, scale) + lay.width_phys,
        clip_top,
        clip_bot,
        label,
        12.0,
        scale,
        FontRole::UiRegular,
        tcol,
    );
    Rect::new(x, y, sz + sc(12.0, scale) + lay.width_phys, row_h)
}

/// Draw crisp circular radio button + label.
#[allow(clippy::too_many_arguments)]
pub fn draw_radio(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    selected: bool,
    enabled: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    pal: &NetPalette,
) -> Rect {
    let sz = sc(16.0, scale);
    let row_h = sc(24.0, scale);
    let r = sz as f32 * 0.5;
    let cx = x as f32 + r;
    let cy = y as f32 + row_h as f32 * 0.5;
    let col = if !enabled {
        pal.text_disabled
    } else if selected {
        pal.accent
    } else {
        pal.border_strong
    };
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let stroke = (1.6 * scale).max(1.3);
    let x0 = ((cx - r).floor() as i32 - 2).max(0);
    let y0 = ((cy - r).floor() as i32 - 2).max(0);
    let x1 = ((cx + r).ceil() as i32 + 2).min(bw - 1);
    let y1 = ((cy + r).ceil() as i32 + 2).min(bh - 1);
    for py in y0..=y1 {
        let dy = py as f32 + 0.5 - cy;
        for px in x0..=x1 {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let ring_d = (dist - (r - stroke * 0.5)).abs() - stroke * 0.5;
            if ring_d < 0.75 {
                blend_px_clipped(
                    buf,
                    (bw, bh),
                    (px, py),
                    (clip_top, clip_bot),
                    col,
                    (0.5 - ring_d).clamp(0.0, 1.0),
                );
            }
            if selected {
                let dot_d = dist - r * 0.44;
                if dot_d < 0.75 {
                    blend_px_clipped(
                        buf,
                        (bw, bh),
                        (px, py),
                        (clip_top, clip_bot),
                        col,
                        (0.5 - dot_d).clamp(0.0, 1.0),
                    );
                }
            }
        }
    }

    let lay = text.layout_line(label, 12.0, scale, FontRole::UiRegular);
    let baseline = text.optical_baseline_y(y, row_h, 12.0, scale, FontRole::UiRegular);
    let tcol = if enabled {
        pal.text
    } else {
        pal.text_disabled
    };
    draw_text_clipped(
        surf,
        text,
        x + sz + sc(9.0, scale),
        baseline,
        x + sz + sc(18.0, scale) + lay.width_phys,
        clip_top,
        clip_bot,
        label,
        12.0,
        scale,
        FontRole::UiRegular,
        tcol,
    );
    Rect::new(x, y, sz + sc(12.0, scale) + lay.width_phys, row_h)
}

/// Draw a Code C `10 lpx` (`r_input`) rounded text input field with focus ring and error border.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_field(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    value: &str,
    placeholder: &str,
    focused: bool,
    enabled: bool,
    bad: bool,
    password_mask: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    pal: &NetPalette,
) {
    if rect.w <= 0 || rect.h <= 0 || rect.y + rect.h <= clip_top || rect.y >= clip_bot {
        return;
    }
    let r = ModernTokens::radius_px(pal.tok.r_input, rect.w, rect.h, scale);
    let bg = if enabled { pal.input_bg } else { pal.tok.card };
    let border = if bad {
        pal.red
    } else if focused && enabled {
        pal.accent
    } else {
        pal.input_border
    };
    let bthick = if (focused || bad) && enabled {
        sc(1.8, scale).max(2)
    } else {
        sc(1.0, scale).max(1)
    };
    fill_rounded_rect_clipped(surf, rect.x, rect.y, rect.w, rect.h, r, clip_top, clip_bot, bg);
    stroke_rounded_rect_clipped(
        surf, rect.x, rect.y, rect.w, rect.h, r, bthick, clip_top, clip_bot, border,
    );

    let pad_x = sc(10.0, scale);
    let shown: String = if value.is_empty() {
        placeholder.to_string()
    } else if password_mask {
        "•".repeat(value.chars().count())
    } else {
        value.to_string()
    };
    let col = if value.is_empty() || !enabled {
        pal.text_dim
    } else {
        pal.text
    };
    let baseline = text.optical_baseline_y(rect.y, rect.h, 12.0, scale, FontRole::UiRegular);
    let drawn_w = if !shown.is_empty() {
        draw_text_clipped(
            surf,
            text,
            rect.x + pad_x,
            baseline,
            rect.x + rect.w - pad_x,
            clip_top,
            clip_bot,
            &shown,
            12.0,
            scale,
            FontRole::UiRegular,
            col,
        )
    } else {
        0
    };
    if focused && enabled {
        let caret_x = (rect.x + pad_x + if value.is_empty() { 0 } else { drawn_w } + sc(1.0, scale))
            .min(rect.x + rect.w - pad_x);
        let caret_h = sc(15.0, scale);
        let caret_y = rect.y + (rect.h - caret_h) / 2;
        fill_rect_clipped(
            surf,
            Rect::new(caret_x, caret_y, sc(1.2, scale).max(1), caret_h),
            clip_top,
            clip_bot,
            pal.accent,
        );
    }
}

/// Draw a Code C `12 lpx` titled card (modern replacement for classic GroupBox).
#[allow(clippy::too_many_arguments)]
pub fn draw_groupbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    title: &str,
    _bg_fill: Rgb,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
    pal: &NetPalette,
) {
    draw_card_clipped(surf, rect, clip_top, clip_bot, scale, &pal.tok);
    if !title.is_empty() {
        let lay = text.layout_line(title, 12.5, scale, FontRole::UiBold);
        draw_text_clipped(
            surf,
            text,
            rect.x + sc(14.0, scale),
            rect.y + sc(10.0, scale) + lay.ascent_phys,
            rect.x + rect.w - sc(12.0, scale),
            clip_top,
            clip_bot,
            title,
            12.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
    }
}

/// Draw a modern rounded pill vertical scrollbar when `content_h > viewport_h`.
/// Returns `Some(VScrollbar)` when scrollable so the event loop can support smooth thumb dragging.
#[allow(clippy::too_many_arguments)]
pub fn draw_scrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    viewport_h: i32,
    content_h: i32,
    scroll_y: i32,
    hovered: bool,
    scale: f32,
    pal: &NetPalette,
) -> Option<VScrollbar> {
    if content_h <= viewport_h || viewport_h <= 0 || w <= 0 {
        return None;
    }
    let pad_y = sc(4.0, scale);
    let avail_h = (viewport_h - 2 * pad_y).max(1);
    let sb = VScrollbar::compute(
        x,
        y + pad_y,
        w,
        avail_h,
        viewport_h,
        content_h,
        scroll_y,
        VScrollbar::min_thumb_px(w, avail_h),
        sc(16.0, scale).max(16),
    )?;
    surf.fill_rect(x, y, w, viewport_h, pal.page);
    let thumb_w = if hovered {
        sc(7.0, scale).min(w - 2).max(4)
    } else {
        sc(5.0, scale).min(w - 4).max(3)
    };
    let thumb_x = x + (w - thumb_w) / 2;
    let col = if hovered {
        pal.scroll_thumb_hover
    } else {
        pal.scroll_thumb
    };
    modern_ui::fill_rounded_rect(surf, thumb_x, sb.thumb_y, thumb_w, sb.thumb_h, thumb_w / 2, col);
    Some(sb)
}

#[allow(clippy::too_many_arguments)]
fn draw_segment_aa(
    buf: &mut [u8],
    bw: i32,
    bh: i32,
    clip_top: i32,
    clip_bot: i32,
    a: (f32, f32),
    b: (f32, f32),
    thickness: f32,
    rgb: Rgb,
) {
    let half = thickness * 0.5;
    let x0 = (a.0.min(b.0) - half - 2.0).floor() as i32;
    let y0 = (a.1.min(b.1) - half - 2.0).floor() as i32;
    let x1 = (a.0.max(b.0) + half + 2.0).ceil() as i32;
    let y1 = (a.1.max(b.1) + half + 2.0).ceil() as i32;
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-6 {
        return;
    }
    for py in y0.max(0)..=y1.min(bh - 1) {
        let fy = py as f32 + 0.5;
        for px in x0.max(0)..=x1.min(bw - 1) {
            let fx = px as f32 + 0.5;
            let t = (((fx - a.0) * dx + (fy - a.1) * dy) / len2).clamp(0.0, 1.0);
            let cx = a.0 + t * dx;
            let cy = a.1 + t * dy;
            let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() - half;
            if d < 0.75 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                blend_px_clipped(buf, (bw, bh), (px, py), (clip_top, clip_bot), rgb, cov);
            }
        }
    }
}
