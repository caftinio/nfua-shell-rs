//! 1:1 Esports look color palette and crisp 200% HiDPI drawing primitives matching
//! `nfua_games/ui/look.py` and `nfua_games/ui/widgets.py`.

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::covers::DecodedImage;

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct EsportsPalette {
    pub dark: bool,
    pub window: Rgb,
    pub nav: Rgb,
    pub panel: Rgb,
    pub card: Rgb,
    pub card_top: Rgb,
    pub card_border: Rgb,
    pub line: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_faint: Rgb,
    pub gold: Rgb,
    pub gold_text: Rgb,
    pub gold_line: Rgb,
    pub glow: Rgb,
    pub running: Rgb,
    pub danger: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub chip: Rgb,
    pub chip_text: Rgb,
    pub hover_tile: Rgb,
    pub carbon_a: Rgb,
    pub carbon_b: Rgb,
    pub tile_a: Rgb,
    pub tile_b: Rgb,
    pub seg: Rgb,
    pub seg_on_text: Rgb,
    pub nav_hover: Rgb,
    pub note: Rgb,
    pub play_top: Rgb,
    pub play_hover: Rgb,
    pub play_bottom: Rgb,
    pub tile_gold: Rgb,
    pub accent: Rgb,
    pub accent_text_bg: Rgb,
}

impl EsportsPalette {
    pub fn for_mode(dark: bool, accent: Rgb) -> Self {
        let bg = if dark {
            (0x0a, 0x0e, 0x15)
        } else {
            (0xe9, 0xed, 0xf3)
        };
        let accent = nfua_common_rs::theme::ensure_visible_on_bg(accent, bg, 3.5);
        let seg_on_text = nfua_common_rs::theme::contrast_ink(accent);
        if dark {
            Self {
                dark: true,
                window: (0x0a, 0x0e, 0x15),
                nav: (0x0d, 0x12, 0x1c),
                panel: (0x0f, 0x15, 0x20),
                card: (0x13, 0x1b, 0x28),
                card_top: (0x18, 0x22, 0x33),
                card_border: (0x26, 0x32, 0x47),
                line: (0x1d, 0x27, 0x38),
                text: (0xe8, 0xed, 0xf6),
                text_dim: (0x8d, 0x9b, 0xb3),
                text_faint: (0x5b, 0x68, 0x80),
                gold: (0xfb, 0xbf, 0x24),
                gold_text: (0x14, 0x11, 0x0a),
                gold_line: (0xc9, 0x9a, 0x1d),
                glow: (0x38, 0xbd, 0xf8),
                running: (0x22, 0xff, 0x78),
                danger: (0xff, 0x37, 0x4b),
                field: (0x0b, 0x11, 0x1b),
                field_text: (0xe8, 0xed, 0xf6),
                field_border: (0x2a, 0x38, 0x50),
                field_border_focus: (0x38, 0xbd, 0xf8),
                chip: (0x0b, 0x10, 0x19),
                chip_text: (0xcf, 0xd8, 0xe6),
                hover_tile: (0x38, 0xbd, 0xf8),
                carbon_a: (0x0f, 0x15, 0x20),
                carbon_b: (0x12, 0x1a, 0x26),
                tile_a: (0x1d, 0x27, 0x38),
                tile_b: (0x0c, 0x11, 0x19),
                seg: (0x0b, 0x11, 0x1b),
                seg_on_text,
                nav_hover: (0x15, 0x1d, 0x2b),
                note: (0xff, 0xb3, 0x5a),
                play_top: (0xfb, 0xbf, 0x24),
                play_hover: (0xfc, 0xd3, 0x4d),
                play_bottom: (0xf5, 0x9e, 0x0b),
                tile_gold: (0xfb, 0xbf, 0x24),
                accent,
                accent_text_bg: accent,
            }
        } else {
            Self {
                dark: false,
                window: (0xe9, 0xed, 0xf3),
                nav: (0xdf, 0xe5, 0xee),
                panel: (0xf4, 0xf6, 0xfa),
                card: (0xff, 0xff, 0xff),
                card_top: (0xff, 0xff, 0xff),
                card_border: (0xc3, 0xce, 0xdd),
                line: (0xd3, 0xdb, 0xe6),
                text: (0x0f, 0x17, 0x23),
                text_dim: (0x4a, 0x55, 0x68),
                text_faint: (0x7f, 0x8a, 0x9c),
                gold: (0xb8, 0x6e, 0x00),
                gold_text: (0x14, 0x11, 0x0a),
                gold_line: (0xd9, 0x92, 0x1a),
                glow: (0x0e, 0xa5, 0xe9),
                running: (0x0f, 0x9d, 0x58),
                danger: (0xd1, 0x24, 0x3a),
                field: (0xff, 0xff, 0xff),
                field_text: (0x0f, 0x17, 0x23),
                field_border: (0xb7, 0xc3, 0xd4),
                field_border_focus: (0x00, 0x78, 0xd7),
                chip: (0x0b, 0x10, 0x19),
                chip_text: (0xe8, 0xed, 0xf6),
                hover_tile: (0x0e, 0xa5, 0xe9),
                carbon_a: (0xe3, 0xe8, 0xf0),
                carbon_b: (0xe9, 0xed, 0xf3),
                tile_a: (0x2a, 0x34, 0x45),
                tile_b: (0x12, 0x18, 0x22),
                seg: (0xff, 0xff, 0xff),
                seg_on_text,
                nav_hover: (0xd3, 0xdb, 0xe6),
                note: (0x9a, 0x5b, 0x00),
                play_top: (0xfb, 0xbf, 0x24),
                play_hover: (0xfc, 0xd3, 0x4d),
                play_bottom: (0xf5, 0x9e, 0x0b),
                tile_gold: (0xfb, 0xbf, 0x24),
                accent,
                accent_text_bg: accent,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ChamferCorners {
    pub tl: bool,
    pub tr: bool,
    pub br: bool,
    pub bl: bool,
}

impl ChamferCorners {
    pub const TL_BR: Self = Self {
        tl: true,
        tr: false,
        br: true,
        bl: false,
    };
    pub const BR: Self = Self {
        tl: false,
        tr: false,
        br: true,
        bl: false,
    };
    pub const NONE: Self = Self {
        tl: false,
        tr: false,
        br: false,
        bl: false,
    };
}

#[derive(Debug, Clone, Copy)]
pub struct ClipRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl ClipRect {
    pub fn full(surf: &ShmSurface) -> Self {
        Self {
            x0: 0,
            y0: 0,
            x1: surf.width() as i32,
            y1: surf.height() as i32,
        }
    }
    pub fn rect(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            x0: x,
            y0: y,
            x1: x + w,
            y1: y + h,
        }
    }
    pub fn intersect(self, other: Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }
}

#[inline]
fn row_chamfer_bounds(y_rel: i32, w: i32, h: i32, cut: i32, c: ChamferCorners) -> (i32, i32) {
    let mut lx = 0;
    let mut rx = w;
    if c.tl && y_rel < cut {
        lx = lx.max(cut - y_rel);
    }
    if c.bl && y_rel >= h - cut {
        lx = lx.max(cut - (h - 1 - y_rel));
    }
    if c.tr && y_rel < cut {
        rx = rx.min(w - (cut - y_rel));
    }
    if c.br && y_rel >= h - cut {
        rx = rx.min(w - (cut - (h - 1 - y_rel)));
    }
    (lx, rx)
}

#[inline]
pub fn lerp_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let u = t.clamp(0.0, 1.0);
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * u).round() as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * u).round() as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * u).round() as u8,
    )
}

#[inline]
fn blend_px(dst: &mut [u8], rgb: Rgb, alpha: u8) {
    let au = alpha as u32;
    let inv = 255 - au;
    dst[0] = ((rgb.2 as u32 * au + dst[0] as u32 * inv + 127) / 255) as u8;
    dst[1] = ((rgb.1 as u32 * au + dst[1] as u32 * inv + 127) / 255) as u8;
    dst[2] = ((rgb.0 as u32 * au + dst[2] as u32 * inv + 127) / 255) as u8;
    dst[3] = 255;
}

/// Fill a rectangle with the exact 2×2 carbon-weave pattern of `look.carbon_brush(scale)`.
pub fn fill_carbon_weave(
    surf: &mut ShmSurface,
    rect: (i32, i32, i32, i32),
    scale: f32,
    pal: &EsportsPalette,
    clip: ClipRect,
) {
    let (x, y, w, h) = rect;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let n = (6.0 * scale).round().max(4.0) as i32;
    let tile = 2 * n;
    let step = (2.0 * scale).round().max(2.0) as i32;
    let line_w = scale.round().max(1.0) as i32;
    let shade_alpha: u8 = if pal.dark { 46 } else { 13 };
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let ty = (py - y).rem_euclid(tile);
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let tx = (px - x).rem_euclid(tile);
            let in_b = (tx < n && ty < n) || (tx >= n && ty >= n);
            let mut rgb = if in_b { pal.carbon_b } else { pal.carbon_a };
            // Subtle weave lines matching `look.carbon_brush`
            let is_line = (tx < n && ty < n && (tx % step) < line_w)
                || (tx >= n && ty >= n && ((ty - n) % step) < line_w);
            if is_line {
                let inv = 255 - shade_alpha as u32;
                rgb = (
                    ((rgb.0 as u32 * inv) / 255) as u8,
                    ((rgb.1 as u32 * inv) / 255) as u8,
                    ((rgb.2 as u32 * inv) / 255) as u8,
                );
            }
            let off = (row_off + px as usize) * 4;
            buf[off] = rgb.2;
            buf[off + 1] = rgb.1;
            buf[off + 2] = rgb.0;
            buf[off + 3] = 255;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn fill_chamfer_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    corners: ChamferCorners,
    rgb: Rgb,
    clip: ClipRect,
) {
    fill_chamfer_grad_v(surf, x, y, w, h, cut, corners, rgb, rgb, clip);
}

#[allow(clippy::too_many_arguments)]
pub fn fill_chamfer_grad_v(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    corners: ChamferCorners,
    top_rgb: Rgb,
    bot_rgb: Rgb,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    let y0 = y.max(cl.y0);
    let y1 = (y + h).min(cl.y1);
    if y0 >= y1 || w <= 0 || h <= 0 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let denom = (h - 1).max(1) as f32;

    for py in y0..y1 {
        let yr = py - y;
        let (lx, rx) = row_chamfer_bounds(yr, w, h, cut, corners);
        let sx0 = (x + lx).max(cl.x0);
        let sx1 = (x + rx).min(cl.x1);
        if sx0 >= sx1 {
            continue;
        }
        let rgb = if top_rgb == bot_rgb {
            top_rgb
        } else {
            lerp_rgb(top_rgb, bot_rgb, yr as f32 / denom)
        };
        let row_off = (py as usize) * stride;
        for px in sx0..sx1 {
            let off = (row_off + px as usize) * 4;
            buf[off] = rgb.2;
            buf[off + 1] = rgb.1;
            buf[off + 2] = rgb.0;
            buf[off + 3] = 255;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn blend_chamfer_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    corners: ChamferCorners,
    rgb: Rgb,
    alpha: u8,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    let y0 = y.max(cl.y0);
    let y1 = (y + h).min(cl.y1);
    if y0 >= y1 || w <= 0 || h <= 0 || alpha == 0 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let yr = py - y;
        let (lx, rx) = row_chamfer_bounds(yr, w, h, cut, corners);
        let sx0 = (x + lx).max(cl.x0);
        let sx1 = (x + rx).min(cl.x1);
        if sx0 >= sx1 {
            continue;
        }
        let row_off = (py as usize) * stride;
        for px in sx0..sx1 {
            let off = (row_off + px as usize) * 4;
            blend_px(&mut buf[off..off + 4], rgb, alpha);
        }
    }
}

/// Vertical alpha-gradient shade clipped to a chamfered rectangle (for tile bottom & hero shading).
#[allow(clippy::too_many_arguments)]
pub fn blend_chamfer_shade_v(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    corners: ChamferCorners,
    shade_y_start: i32,
    alpha_top: u8,
    alpha_bot: u8,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    let sy0 = (y + shade_y_start).max(cl.y0).max(y);
    let sy1 = (y + h).min(cl.y1);
    if sy0 >= sy1 || w <= 0 || h <= 0 {
        return;
    }
    let span = (h - shade_y_start).max(1) as f32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in sy0..sy1 {
        let yr = py - y;
        let (lx, rx) = row_chamfer_bounds(yr, w, h, cut, corners);
        let sx0 = (x + lx).max(cl.x0);
        let sx1 = (x + rx).min(cl.x1);
        if sx0 >= sx1 {
            continue;
        }
        let t = ((yr - shade_y_start) as f32 / span).clamp(0.0, 1.0);
        let a = (alpha_top as f32 + (alpha_bot as f32 - alpha_top as f32) * t).round() as u8;
        if a == 0 {
            continue;
        }
        let row_off = (py as usize) * stride;
        for px in sx0..sx1 {
            let off = (row_off + px as usize) * 4;
            blend_px(&mut buf[off..off + 4], (0, 0, 0), a);
        }
    }
}

/// Stroke the 45° chamfered outline with thickness `t`.
#[allow(clippy::too_many_arguments)]
pub fn stroke_chamfer_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    corners: ChamferCorners,
    thickness: i32,
    rgb: Rgb,
    alpha: u8,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    let y0 = y.max(cl.y0);
    let y1 = (y + h).min(cl.y1);
    let t = thickness.max(1);
    if y0 >= y1 || w <= 0 || h <= 0 || alpha == 0 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let yr = py - y;
        let (lx, rx) = row_chamfer_bounds(yr, w, h, cut, corners);
        let row_off = (py as usize) * stride;
        let is_top_or_bot = yr < t || yr >= h - t;
        if is_top_or_bot {
            let sx0 = (x + lx).max(cl.x0);
            let sx1 = (x + rx).min(cl.x1);
            for px in sx0..sx1 {
                let off = (row_off + px as usize) * 4;
                if alpha == 255 {
                    buf[off] = rgb.2;
                    buf[off + 1] = rgb.1;
                    buf[off + 2] = rgb.0;
                    buf[off + 3] = 255;
                } else {
                    blend_px(&mut buf[off..off + 4], rgb, alpha);
                }
            }
        } else {
            // Left edge (including diagonal chamfer thickness)
            let left_w = if (corners.tl && yr < cut + t) || (corners.bl && yr >= h - cut - t) {
                t + (t / 2).max(1)
            } else {
                t
            };
            let right_w = if (corners.tr && yr < cut + t) || (corners.br && yr >= h - cut - t) {
                t + (t / 2).max(1)
            } else {
                t
            };
            let ls0 = (x + lx).max(cl.x0);
            let ls1 = (x + lx + left_w).min(x + rx).min(cl.x1);
            for px in ls0..ls1 {
                let off = (row_off + px as usize) * 4;
                if alpha == 255 {
                    buf[off] = rgb.2;
                    buf[off + 1] = rgb.1;
                    buf[off + 2] = rgb.0;
                    buf[off + 3] = 255;
                } else {
                    blend_px(&mut buf[off..off + 4], rgb, alpha);
                }
            }
            let rs0 = (x + rx - right_w).max(x + lx).max(cl.x0);
            let rs1 = (x + rx).min(cl.x1);
            for px in rs0..rs1 {
                let off = (row_off + px as usize) * 4;
                if alpha == 255 {
                    buf[off] = rgb.2;
                    buf[off + 1] = rgb.1;
                    buf[off + 2] = rgb.0;
                    buf[off + 3] = 255;
                } else {
                    blend_px(&mut buf[off..off + 4], rgb, alpha);
                }
            }
        }
    }
}

/// Draw a subtle 2-ring cyan glow outside the selected game tile (matching `grid.py`).
#[allow(clippy::too_many_arguments)]
pub fn draw_tile_glow(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    scale: f32,
    rgb: Rgb,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    for (pad, alpha) in [(s(5), 26u8), (s(3), 56u8)] {
        stroke_chamfer_rect(
            surf,
            x - pad,
            y - pad,
            w + pad * 2,
            h + pad * 2,
            cut + pad / 2,
            ChamferCorners::TL_BR,
            pad,
            rgb,
            alpha,
            clip,
        );
    }
}

/// Draw the gold bottom-right corner tick on the selected game tile (matching `grid.py`).
#[allow(clippy::too_many_arguments)]
pub fn draw_gold_corner_tick(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    scale: f32,
    rgb: Rgb,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    let t = (3.0 * scale).round().max(2.0) as i32;
    let ext = (10.0 * scale).round() as i32;
    let r = x + w - 1;
    let b = y + h - 1;
    // Horizontal bottom lip
    let hx0 = (r - cut - ext).max(cl.x0);
    let hx1 = (r - cut + 1).min(cl.x1);
    let hy0 = (b - t + 1).max(cl.y0);
    let hy1 = (b + 1).min(cl.y1);
    if hx0 < hx1 && hy0 < hy1 {
        surf.fill_rect(hx0, hy0, hx1 - hx0, hy1 - hy0, rgb);
    }
    // 45-degree diagonal along BR chamfer
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for i in 0..=cut {
        let px_base = r - cut + i;
        let py_base = b - i;
        for dt in 0..t {
            let px = px_base - dt;
            let py = py_base;
            if px >= cl.x0 && px < cl.x1 && py >= cl.y0 && py < cl.y1 {
                let off = ((py as usize) * stride + px as usize) * 4;
                buf[off] = rgb.2;
                buf[off + 1] = rgb.1;
                buf[off + 2] = rgb.0;
                buf[off + 3] = 255;
            }
        }
    }
}

/// Blit a decoded BGRA image inside a chamfered box with clipping.
#[allow(clippy::too_many_arguments)]
pub fn blit_chamfer_image(
    surf: &mut ShmSurface,
    img: &DecodedImage,
    img_x: i32,
    img_y: i32,
    box_x: i32,
    box_y: i32,
    box_w: i32,
    box_h: i32,
    cut: i32,
    corners: ChamferCorners,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    let y0 = img_y.max(box_y).max(cl.y0);
    let y1 = (img_y + img.h as i32).min(box_y + box_h).min(cl.y1);
    if y0 >= y1 || img.w == 0 || img.h == 0 {
        return;
    }
    let stride = surf.width() as usize;
    let src_stride = img.w as usize;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let yr_box = py - box_y;
        let (lx, rx) = row_chamfer_bounds(yr_box, box_w, box_h, cut, corners);
        let sx0 = img_x.max(box_x + lx).max(cl.x0);
        let sx1 = (img_x + img.w as i32).min(box_x + rx).min(cl.x1);
        if sx0 >= sx1 {
            continue;
        }
        let sy = (py - img_y) as usize;
        let d_row = (py as usize) * stride;
        let s_row = sy * src_stride;
        if !img.has_alpha {
            let count = (sx1 - sx0) as usize;
            let s_start = (s_row + (sx0 - img_x) as usize) * 4;
            let d_start = (d_row + sx0 as usize) * 4;
            buf[d_start..d_start + count * 4].copy_from_slice(&img.bgra[s_start..s_start + count * 4]);
        } else {
            for px in sx0..sx1 {
                let si = (s_row + (px - img_x) as usize) * 4;
                let a = img.bgra[si + 3];
                if a == 0 {
                    continue;
                }
                let di = (d_row + px as usize) * 4;
                if a == 255 {
                    buf[di..di + 4].copy_from_slice(&img.bgra[si..si + 4]);
                } else {
                    blend_px(
                        &mut buf[di..di + 4],
                        (img.bgra[si + 2], img.bgra[si + 1], img.bgra[si]),
                        a,
                    );
                }
            }
        }
    }
}

/// Blit an unchamfered BGRA image clipped to `clip`.
pub fn blit_image_clipped(
    surf: &mut ShmSurface,
    img: &DecodedImage,
    x: i32,
    y: i32,
    clip: ClipRect,
) {
    blit_chamfer_image(
        surf,
        img,
        x,
        y,
        x,
        y,
        img.w as i32,
        img.h as i32,
        0,
        ChamferCorners::NONE,
        clip,
    );
}

/// Draw a chamfered Esports card (`widgets.Card`) with vertical gradient, 1px border, and top gold lip.
#[allow(clippy::too_many_arguments)]
pub fn draw_esports_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    pal: &EsportsPalette,
    gold_lip: bool,
    clip: ClipRect,
) {
    let cut = (12.0 * scale).round().max(2.0) as i32;
    let b = (1.0 * scale).round().max(1.0) as i32;
    fill_chamfer_grad_v(surf, x, y, w, h, cut, ChamferCorners::TL_BR, pal.card_top, pal.card, clip);
    stroke_chamfer_rect(surf, x, y, w, h, cut, ChamferCorners::TL_BR, b, pal.card_border, 255, clip);
    if gold_lip {
        let cl = clip.intersect(ClipRect::full(surf));
        let lx0 = (x + cut + b).max(cl.x0);
        let lx1 = (x + w - b).min(cl.x1);
        let ly0 = (y + b).max(cl.y0);
        let ly1 = (y + b + b).min(cl.y1);
        if lx0 < lx1 && ly0 < ly1 {
            surf.fill_rect(lx0, ly0, lx1 - lx0, ly1 - ly0, pal.gold_line);
        }
    }
}

/// Draw a chamfered badge chip (`STEAM`, `OTHER`, `RUNNING`, `OFFLINE`, etc.) and return its width.
#[allow(clippy::too_many_arguments)]
pub fn draw_chip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    fg: Rgb,
    bg: Rgb,
    border: Option<Rgb>,
    scale: f32,
    clip: ClipRect,
) -> i32 {
    let pad = (5.0 * scale).round().max(3.0) as i32;
    let spacing = (1.0 * scale).round().max(1.0) as i32;
    let (_, _, lh) = text.line_metrics(9.0, scale, FontRole::UiBold);
    let tw = measure_spaced_text(text, label, 9.0, scale, FontRole::UiBold, spacing);
    let w = tw + pad * 2;
    let h = lh + (2.0 * scale).round().max(2.0) as i32;
    let cut = (4.0 * scale).round().max(2.0) as i32;
    fill_chamfer_rect(surf, x, y, w, h, cut, ChamferCorners::TL_BR, bg, clip);
    if let Some(bc) = border {
        stroke_chamfer_rect(
            surf,
            x,
            y,
            w,
            h,
            cut,
            ChamferCorners::TL_BR,
            scale.round().max(1.0) as i32,
            bc,
            255,
            clip,
        );
    }
    if y >= clip.y0 && y + h <= clip.y1 {
        let base = text.optical_baseline_y(y, h, 9.0, scale, FontRole::UiBold);
        draw_spaced_text(
            surf,
            text,
            x + pad,
            base,
            x + w - pad + 4,
            label,
            9.0,
            scale,
            FontRole::UiBold,
            spacing,
            fg,
        );
    }
    w
}

pub fn measure_spaced_text(
    text: &mut TextEngine,
    s: &str,
    size: f32,
    scale: f32,
    role: FontRole,
    extra_px: i32,
) -> i32 {
    if extra_px <= 0 || s.is_empty() {
        return text.measure_width(s, size, scale, role);
    }
    let mut w = 0i32;
    let mut count = 0i32;
    let mut buf = [0u8; 4];
    for ch in s.chars() {
        let sub = ch.encode_utf8(&mut buf);
        w += text.measure_width(sub, size, scale, role);
        count += 1;
    }
    w + extra_px * (count - 1).max(0)
}

#[allow(clippy::too_many_arguments)]
pub fn draw_spaced_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    max_x: i32,
    s: &str,
    size: f32,
    scale: f32,
    role: FontRole,
    extra_px: i32,
    rgb: Rgb,
) {
    if extra_px <= 0 {
        surf.draw_text(text, x, baseline_y, max_x, s, size, scale, role, rgb);
        return;
    }
    let mut cx = x;
    let mut buf = [0u8; 4];
    for ch in s.chars() {
        let sub = ch.encode_utf8(&mut buf);
        let cw = text.measure_width(sub, size, scale, role);
        if cx + cw > max_x {
            break;
        }
        surf.draw_text(surf_text_engine(text), cx, baseline_y, max_x, sub, size, scale, role, rgb);
        cx += cw + extra_px;
    }
}

#[inline]
fn surf_text_engine(t: &mut TextEngine) -> &mut TextEngine {
    t
}

pub fn initials(name: &str) -> String {
    let words: Vec<String> = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(String::from)
        .collect();
    if words.is_empty() {
        return "?".into();
    }
    if words.len() == 1 {
        return words[0].chars().take(2).collect::<String>().to_uppercase();
    }
    let c0 = words[0].chars().next().unwrap_or('?');
    let c1 = words[1].chars().next().unwrap_or('?');
    format!("{c0}{c1}").to_uppercase()
}

/// Word-wrap `s` into lines fitting within `max_w` pixels.
pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    size: f32,
    scale: f32,
    role: FontRole,
    max_lines: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    for para in s.split('\n') {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, size, scale, role) <= max_w || cur.is_empty() {
                cur = cand;
            } else {
                out.push(cur);
                if out.len() >= max_lines {
                    return out;
                }
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            out.push(cur);
            if out.len() >= max_lines {
                return out;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Crisp 200% HiDPI Vector Icons matching `assets/slots.json`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub enum UiIcon {
    NavAll,
    NavRecent,
    NavFavourites,
    NavSteam,
    NavLocal,
    NavRunning,
    NavHidden,
    Search,
    Refresh,
    Play,
    StarFilled,
    Gauge,
    Rocket,
    Wrench,
    Folder,
    Document,
    Copy,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_ui_icon(
    surf: &mut ShmSurface,
    icon: UiIcon,
    x: i32,
    y: i32,
    sz: i32,
    rgb: Rgb,
    scale: f32,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    if x + sz <= cl.x0 || x >= cl.x1 || y + sz <= cl.y0 || y >= cl.y1 || sz < 6 {
        return;
    }
    let st = (1.5 * scale).round().max(1.0) as i32;
    let put_rect = |s: &mut ShmSurface, rx: i32, ry: i32, rw: i32, rh: i32| {
        let ax0 = rx.max(cl.x0);
        let ay0 = ry.max(cl.y0);
        let ax1 = (rx + rw).min(cl.x1);
        let ay1 = (ry + rh).min(cl.y1);
        if ax0 < ax1 && ay0 < ay1 {
            s.fill_rect(ax0, ay0, ax1 - ax0, ay1 - ay0, rgb);
        }
    };
    let put_outline = |s: &mut ShmSurface, rx: i32, ry: i32, rw: i32, rh: i32, t: i32| {
        put_rect(s, rx, ry, rw, t);
        put_rect(s, rx, ry + rh - t, rw, t);
        put_rect(s, rx, ry, t, rh);
        put_rect(s, rx + rw - t, ry, t, rh);
    };

    let cx = x + sz / 2;
    let cy = y + sz / 2;

    match icon {
        UiIcon::NavAll => {
            // 2x2 outlined squares
            let pad = (sz / 8).max(1);
            let gap = (sz / 8).max(2);
            let box_s = (sz - pad * 2 - gap) / 2;
            for r in 0..2 {
                for c in 0..2 {
                    put_outline(
                        surf,
                        x + pad + c * (box_s + gap),
                        y + pad + r * (box_s + gap),
                        box_s,
                        box_s,
                        st,
                    );
                }
            }
        }
        UiIcon::NavRecent => {
            draw_circle_outline(surf, cx, cy, (sz * 4) / 10, st, rgb, cl);
            put_rect(surf, cx - st / 2, cy - (sz * 22) / 100, st, (sz * 24) / 100);
            put_rect(surf, cx, cy - st / 2, (sz * 20) / 100, st);
        }
        UiIcon::NavFavourites => {
            draw_star(surf, cx, cy, (sz * 44) / 100, false, st, rgb, cl);
        }
        UiIcon::StarFilled => {
            draw_star(surf, cx, cy, (sz * 44) / 100, true, st, rgb, cl);
        }
        UiIcon::NavSteam => {
            // Gamepad outline + D-pad + buttons
            let gx = x + sz / 10;
            let gy = y + (sz * 22) / 100;
            let gw = (sz * 80) / 100;
            let gh = (sz * 54) / 100;
            put_outline(surf, gx, gy, gw, gh, st);
            // D-pad left
            let dx = gx + (gw * 24) / 100;
            let dy = gy + gh / 2;
            let arm = (sz * 13) / 100;
            put_rect(surf, dx - arm, dy - st / 2, arm * 2 + st, st);
            put_rect(surf, dx - st / 2, dy - arm, st, arm * 2 + st);
            // Buttons right
            let bx = gx + (gw * 72) / 100;
            let dot = (st + 1).max(2);
            put_rect(surf, bx - dot, dy - dot, dot, dot);
            put_rect(surf, bx + dot / 2, dy + dot / 4, dot, dot);
        }
        UiIcon::NavLocal | UiIcon::Folder => {
            let fx = x + sz / 10;
            let fy = y + (sz * 20) / 100;
            let fw = (sz * 80) / 100;
            let fh = (sz * 62) / 100;
            let tab_w = (fw * 42) / 100;
            let tab_h = (fh * 22) / 100;
            put_rect(surf, fx, fy, tab_w, st);
            put_rect(surf, fx, fy, st, fh);
            put_rect(surf, fx + tab_w, fy, st, tab_h + st);
            put_rect(surf, fx + tab_w, fy + tab_h, fw - tab_w, st);
            put_rect(surf, fx + fw - st, fy + tab_h, st, fh - tab_h);
            put_rect(surf, fx, fy + fh - st, fw, st);
        }
        UiIcon::NavRunning => {
            draw_circle_outline(surf, cx, cy, (sz * 42) / 100, st, rgb, cl);
            draw_play_triangle(surf, cx + st / 2, cy, (sz * 22) / 100, true, st, rgb, cl);
        }
        UiIcon::NavHidden => {
            // Eye with slash
            let ew = (sz * 76) / 100;
            let eh = (sz * 40) / 100;
            put_outline(surf, cx - ew / 2, cy - eh / 2, ew, eh, st);
            draw_circle_outline(surf, cx, cy, (sz * 14) / 100, st, rgb, cl);
            draw_diag_line(surf, x + sz / 6, y + sz / 6, x + sz - sz / 6, y + sz - sz / 6, st, rgb, cl);
        }
        UiIcon::Search => {
            draw_search_sdf(surf, x, y, sz, rgb, scale, cl);
        }
        UiIcon::Refresh => {
            draw_refresh_sdf(surf, x, y, sz, rgb, scale, cl);
        }
        UiIcon::Play => {
            draw_play_triangle(surf, cx, cy, (sz * 38) / 100, false, st, rgb, cl);
        }
        UiIcon::Gauge => {
            draw_circle_outline(surf, cx, cy, (sz * 42) / 100, st, rgb, cl);
            draw_diag_line(surf, cx, cy, cx + (sz * 22) / 100, cy - (sz * 22) / 100, st, rgb, cl);
            put_rect(surf, cx - st, cy - st, st * 2, st * 2);
        }
        UiIcon::Rocket => {
            draw_diag_line(surf, x + sz / 5, y + (sz * 4) / 5, x + (sz * 4) / 5, y + sz / 5, st * 2, rgb, cl);
            put_rect(surf, x + (sz * 55) / 100, y + sz / 5, (sz * 26) / 100, st);
            put_rect(surf, x + (sz * 75) / 100, y + sz / 5, st, (sz * 26) / 100);
        }
        UiIcon::Wrench => {
            draw_diag_line(surf, x + sz / 5, y + (sz * 4) / 5, x + (sz * 75) / 100, y + (sz * 25) / 100, st * 2, rgb, cl);
            draw_circle_outline(surf, x + (sz * 72) / 100, y + (sz * 28) / 100, (sz * 20) / 100, st, rgb, cl);
        }
        UiIcon::Document => {
            let dx = x + (sz * 20) / 100;
            let dy = y + (sz * 12) / 100;
            let dw = (sz * 60) / 100;
            let dh = (sz * 76) / 100;
            put_outline(surf, dx, dy, dw, dh, st);
            put_rect(surf, dx + st * 2, dy + (dh * 34) / 100, dw - st * 4, st);
            put_rect(surf, dx + st * 2, dy + (dh * 56) / 100, dw - st * 4, st);
            put_rect(surf, dx + st * 2, dy + (dh * 76) / 100, (dw * 55) / 100, st);
        }
        UiIcon::Copy => {
            let s1 = (sz * 58) / 100;
            put_outline(surf, x + sz / 8, y + sz / 8, s1, s1, st);
            put_outline(surf, x + (sz * 32) / 100, y + (sz * 32) / 100, s1, s1, st);
        }
    }
}

#[inline]
fn blend_px_bgra(surf: &mut ShmSurface, x: i32, y: i32, col: Rgb, alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 {
        return;
    }
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x >= w || y >= h {
        return;
    }
    let idx = ((y * w + x) * 4) as usize;
    let pix = surf.pixels_mut();
    if idx + 3 >= pix.len() {
        return;
    }
    if alpha == 255 {
        pix[idx] = col.2;
        pix[idx + 1] = col.1;
        pix[idx + 2] = col.0;
        pix[idx + 3] = 255;
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    pix[idx] = ((col.2 as u32 * a + pix[idx] as u32 * inv + 127) / 255) as u8;
    pix[idx + 1] = ((col.1 as u32 * a + pix[idx + 1] as u32 * inv + 127) / 255) as u8;
    pix[idx + 2] = ((col.0 as u32 * a + pix[idx + 2] as u32 * inv + 127) / 255) as u8;
    pix[idx + 3] = 255;
}

/// Exact Euclidean distance from `(px, py)` to the line segment `(ax, ay)-(bx, by)`.
#[inline]
fn sdf_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 1e-6 {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (px - (ax + dx * t)).hypot(py - (ay + dy * t))
}

/// Exact signed distance from `(px, py)` to a filled triangle `(v0, v1, v2)` (negative inside).
#[inline]
fn sdf_triangle(
    px: f32,
    py: f32,
    v0: (f32, f32),
    v1: (f32, f32),
    v2: (f32, f32),
) -> f32 {
    let d0 = sdf_segment(px, py, v0.0, v0.1, v1.0, v1.1);
    let d1 = sdf_segment(px, py, v1.0, v1.1, v2.0, v2.1);
    let d2 = sdf_segment(px, py, v2.0, v2.1, v0.0, v0.1);
    let dist = d0.min(d1).min(d2);
    let c0 = (v1.0 - v0.0) * (py - v0.1) - (v1.1 - v0.1) * (px - v0.0);
    let c1 = (v2.0 - v1.0) * (py - v1.1) - (v2.1 - v1.1) * (px - v1.0);
    let c2 = (v0.0 - v2.0) * (py - v2.1) - (v0.1 - v2.1) * (px - v2.0);
    let inside = (c0 >= 0.0 && c1 >= 0.0 && c2 >= 0.0) || (c0 <= 0.0 && c1 <= 0.0 && c2 <= 0.0);
    if inside { -dist } else { dist }
}

/// Exact distance from `(px, py)` to a clockwise circular arc starting at `start_ang`
/// and sweeping `sweep` radians (`0 < sweep < TAU`), yielding circular round end-caps.
#[inline]
fn sdf_arc(
    px: f32,
    py: f32,
    cx: f32,
    cy: f32,
    r: f32,
    start_ang: f32,
    sweep: f32,
) -> f32 {
    let dx = px - cx;
    let dy = py - cy;
    let mut rel = (dy.atan2(dx) - start_ang) % std::f32::consts::TAU;
    if rel < 0.0 {
        rel += std::f32::consts::TAU;
    }
    if rel <= sweep {
        (dx.hypot(dy) - r).abs()
    } else {
        let sx = cx + r * start_ang.cos();
        let sy = cy + r * start_ang.sin();
        let end_ang = start_ang + sweep;
        let ex = cx + r * end_ang.cos();
        let ey = cy + r * end_ang.sin();
        (px - sx).hypot(py - sy).min((px - ex).hypot(py - ey))
    }
}

/// Subpixel anti-aliased union-SDF clockwise 282-degree circular refresh arrow
/// with round end-caps and a crisp tangent-aligned filled triangular arrowhead.
#[allow(clippy::too_many_arguments)]
fn draw_refresh_sdf(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    rgb: Rgb,
    scale: f32,
    cl: ClipRect,
) {
    let fr = (sz as f32 * 0.31).max(2.5);
    let half_t = (scale * 0.85).max(0.68);
    let fcx = x as f32 + sz as f32 * 0.5;
    let fcy = y as f32 + sz as f32 * 0.5;
    // Clockwise 282-degree arc from ~+29 deg (4 o'clock) to ~-49 deg (1:30 o'clock),
    // leaving a crisp gap at the right/top-right with the arrowhead pointing along the clockwise tangent.
    let start_ang = 0.50_f32;
    let sweep = 4.92_f32;
    let end_ang = start_ang + sweep;
    let tip_x = fcx + fr * end_ang.cos();
    let tip_y = fcy + fr * end_ang.sin();
    // Unit clockwise tangent and outward radial normal at arc end
    let tx = -end_ang.sin();
    let ty = end_ang.cos();
    let nx = end_ang.cos();
    let ny = end_ang.sin();
    let head_len = (fr * 0.54).max(2.6);
    let head_half_w = (fr * 0.34).max(1.8);
    let v0 = (tip_x + tx * (head_len * 0.62), tip_y + ty * (head_len * 0.62));
    let v1 = (
        tip_x - tx * (head_len * 0.38) - nx * head_half_w,
        tip_y - ty * (head_len * 0.38) - ny * head_half_w,
    );
    let v2 = (
        tip_x - tx * (head_len * 0.38) + nx * head_half_w,
        tip_y - ty * (head_len * 0.38) + ny * head_half_w,
    );

    let min_x = x.max(cl.x0);
    let max_x = (x + sz).min(cl.x1);
    let min_y = y.max(cl.y0);
    let max_y = (y + sz).min(cl.y1);
    for py in min_y..max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..max_x {
            let fx = px as f32 + 0.5;
            let d_arc = sdf_arc(fx, fy, fcx, fcy, fr, start_ang, sweep) - half_t;
            let d_tri = sdf_triangle(fx, fy, v0, v1, v2);
            let d = d_arc.min(d_tri);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.004 {
                blend_px_bgra(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Subpixel anti-aliased union-SDF magnifying glass (circular ring + 45-degree capsule handle).
#[allow(clippy::too_many_arguments)]
fn draw_search_sdf(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    rgb: Rgb,
    scale: f32,
    cl: ClipRect,
) {
    let fr = (sz as f32 * 0.31).max(2.5);
    let half_t = (scale * 0.85).max(0.68);
    let rad = fr * 0.88;
    let fcx = x as f32 + sz as f32 * 0.5;
    let fcy = y as f32 + sz as f32 * 0.5;
    let ocx = fcx - fr * 0.24;
    let ocy = fcy - fr * 0.24;
    let inv_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;
    let hx0 = ocx + rad * inv_sqrt2;
    let hy0 = ocy + rad * inv_sqrt2;
    let handle_len = fr * 0.92;
    let hx1 = hx0 + handle_len * inv_sqrt2;
    let hy1 = hy0 + handle_len * inv_sqrt2;

    let min_x = x.max(cl.x0);
    let max_x = (x + sz).min(cl.x1);
    let min_y = y.max(cl.y0);
    let max_y = (y + sz).min(cl.y1);
    for py in min_y..max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..max_x {
            let fx = px as f32 + 0.5;
            let d_ring = ((fx - ocx).hypot(fy - ocy) - rad).abs() - half_t;
            let d_handle = sdf_segment(fx, fy, hx0, hy0, hx1, hy1) - half_t;
            let d = d_ring.min(d_handle);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.004 {
                blend_px_bgra(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

fn draw_circle_outline(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r: i32,
    thick: i32,
    rgb: Rgb,
    cl: ClipRect,
) {
    if r <= 1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let r_out = r as f32 + 0.4;
    let r_in = (r - thick).max(0) as f32 - 0.3;
    let x0 = (cx - r - 1).max(cl.x0);
    let x1 = (cx + r + 2).min(cl.x1);
    let y0 = (cy - r - 1).max(cl.y0);
    let y1 = (cy + r + 2).min(cl.y1);
    for py in y0..y1 {
        let dy = (py - cy) as f32;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let dx = (px - cx) as f32;
            let d = (dx * dx + dy * dy).sqrt();
            if d <= r_out && d >= r_in {
                let off = (row + px as usize) * 4;
                buf[off] = rgb.2;
                buf[off + 1] = rgb.1;
                buf[off + 2] = rgb.0;
                buf[off + 3] = 255;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_play_triangle(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r: i32,
    filled: bool,
    thick: i32,
    rgb: Rgb,
    cl: ClipRect,
) {
    let x_left = cx - (r * 7) / 10;
    let x_right = cx + r;
    let span_x = (x_right - x_left).max(1) as f32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in (cy - r).max(cl.y0)..=(cy + r).min(cl.y1 - 1) {
        let dy = (py - cy).abs() as f32;
        let max_dx = ((1.0 - dy / (r.max(1) as f32)) * span_x).round() as i32;
        if max_dx < 0 {
            continue;
        }
        let row = (py as usize) * stride;
        let rx_end = x_left + max_dx;
        for px in x_left.max(cl.x0)..=rx_end.min(cl.x1 - 1) {
            let on_edge = px < x_left + thick || px > rx_end - thick - 1;
            if filled || on_edge {
                let off = (row + px as usize) * 4;
                buf[off] = rgb.2;
                buf[off + 1] = rgb.1;
                buf[off + 2] = rgb.0;
                buf[off + 3] = 255;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_star(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r: i32,
    filled: bool,
    thick: i32,
    rgb: Rgb,
    cl: ClipRect,
) {
    let mut pts = [(0.0f32, 0.0f32); 10];
    let r_out = r as f32;
    let r_in = r_out * 0.44;
    for (i, pt) in pts.iter_mut().enumerate() {
        let ang = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::PI / 5.0;
        let rad = if i % 2 == 0 { r_out } else { r_in };
        *pt = (cx as f32 + rad * ang.cos(), cy as f32 + rad * ang.sin());
    }
    if filled {
        let stride = surf.width() as usize;
        let buf = surf.pixels_mut();
        for py in (cy - r - 1).max(cl.y0)..=(cy + r + 1).min(cl.y1 - 1) {
            let y = py as f32 + 0.5;
            let row = (py as usize) * stride;
            for px in (cx - r - 1).max(cl.x0)..=(cx + r + 1).min(cl.x1 - 1) {
                let x = px as f32 + 0.5;
                if point_in_poly(x, y, &pts) {
                    let off = (row + px as usize) * 4;
                    buf[off] = rgb.2;
                    buf[off + 1] = rgb.1;
                    buf[off + 2] = rgb.0;
                    buf[off + 3] = 255;
                }
            }
        }
    } else {
        for i in 0..10 {
            let a = pts[i];
            let b = pts[(i + 1) % 10];
            draw_diag_line(surf, a.0.round() as i32, a.1.round() as i32, b.0.round() as i32, b.1.round() as i32, thick, rgb, cl);
        }
    }
}

fn point_in_poly(x: f32, y: f32, pts: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = pts.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi + 1e-6) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

#[allow(clippy::too_many_arguments)]
pub fn draw_diag_line(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thick: i32,
    rgb: Rgb,
    cl: ClipRect,
) {
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    let steps = dx.max(dy).max(1);
    let half = thick / 2;
    for i in 0..=steps {
        let px = x0 + (x1 - x0) * i / steps;
        let py = y0 + (y1 - y0) * i / steps;
        let rx0 = (px - half).max(cl.x0);
        let ry0 = (py - half).max(cl.y0);
        let rx1 = (px - half + thick).min(cl.x1);
        let ry1 = (py - half + thick).min(cl.y1);
        if rx0 < rx1 && ry0 < ry1 {
            surf.fill_rect(rx0, ry0, rx1 - rx0, ry1 - ry0, rgb);
        }
    }
}

/// Draw a small filled triangle pointing up or down (for ComboBox / SpinBox arrows).
#[allow(clippy::too_many_arguments)]
pub fn draw_caret_tri(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    half_w: i32,
    up: bool,
    rgb: Rgb,
    cl: ClipRect,
) {
    let h = half_w.max(2);
    for row in 0..h {
        let span = if up { row } else { h - 1 - row };
        let py = cy - h / 2 + row;
        if py < cl.y0 || py >= cl.y1 {
            continue;
        }
        let x0 = (cx - span).max(cl.x0);
        let x1 = (cx + span + 1).min(cl.x1);
        if x0 < x1 {
            surf.fill_rect(x0, py, x1 - x0, 1, rgb);
        }
    }
}

/// Draw a crisp checkbox (checked = accent fill + white check mark; unchecked = field fill + border).
#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    checked: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    if x + sz <= cl.x0 || x >= cl.x1 || y + sz <= cl.y0 || y >= cl.y1 {
        return;
    }
    let b = (1.0 * scale).round().max(1.0) as i32;
    let fill = if checked { pal.accent } else { pal.field };
    let border = if checked { pal.accent } else { pal.field_border };
    let rx0 = x.max(cl.x0);
    let ry0 = y.max(cl.y0);
    let rx1 = (x + sz).min(cl.x1);
    let ry1 = (y + sz).min(cl.y1);
    if rx0 < rx1 && ry0 < ry1 {
        surf.fill_rect(rx0, ry0, rx1 - rx0, ry1 - ry0, fill);
    }
    if !checked && x >= cl.x0 && y >= cl.y0 && x + sz <= cl.x1 && y + sz <= cl.y1 {
        surf.stroke_rect(x, y, sz, sz, b, border);
    }
    if checked {
        let st = (2.0 * scale).round().max(1.0) as i32;
        let x1 = x + (sz * 22) / 100;
        let y1 = y + (sz * 52) / 100;
        let x2 = x + (sz * 42) / 100;
        let y2 = y + (sz * 72) / 100;
        let x3 = x + (sz * 78) / 100;
        let y3 = y + (sz * 28) / 100;
        draw_diag_line(surf, x1, y1, x2, y2, st, (255, 255, 255), cl);
        draw_diag_line(surf, x2, y2, x3, y3, st, (255, 255, 255), cl);
    }
}

/// Derive a soft, low-saturation ambient backdrop color from an icon or banner image.
/// Monochrome/grayscale icons fall back to a refined cool slate tint derived from `fallback`.
pub fn extract_ambient_color(img: &DecodedImage, fallback: Rgb) -> Rgb {
    let mono_fallback = lerp_rgb(fallback, (0x54, 0x71, 0x96), 0.60);
    if img.w == 0 || img.h == 0 || img.bgra.len() < 4 {
        return mono_fallback;
    }
    let total_px = (img.w as usize) * (img.h as usize);
    let step = if total_px > 16384 { 2 } else { 1 };
    let mut w_all = 0.0f64;
    let mut sum_rc = 0.0f64;
    let mut sum_gc = 0.0f64;
    let mut sum_bc = 0.0f64;
    let mut w_c = 0.0f64;
    let mut chroma_sum = 0.0f64;

    let stride = img.w as usize;
    let mut y = 0usize;
    while y < img.h as usize {
        let row = y * stride;
        let mut x = 0usize;
        while x < stride {
            let off = (row + x) * 4;
            if off + 3 >= img.bgra.len() {
                break;
            }
            let a = if img.has_alpha { img.bgra[off + 3] } else { 255 };
            if a >= 32 {
                let b = img.bgra[off] as f64;
                let g = img.bgra[off + 1] as f64;
                let r = img.bgra[off + 2] as f64;
                let af = a as f64 / 255.0;
                let mx = r.max(g).max(b);
                let mn = r.min(g).min(b);
                let chroma = mx - mn;

                w_all += af;
                chroma_sum += chroma * af;

                if chroma > 20.0 && mx > 24.0 {
                    let cw = af * (chroma / 255.0);
                    sum_rc += r * cw;
                    sum_gc += g * cw;
                    sum_bc += b * cw;
                    w_c += cw;
                }
            }
            x += step;
        }
        y += step;
    }

    if w_all <= 1e-6 {
        return mono_fallback;
    }

    let avg_chroma = chroma_sum / w_all;
    if w_c <= 0.015 * w_all || avg_chroma < 14.0 {
        return mono_fallback;
    }

    let raw_r = sum_rc / w_c;
    let raw_g = sum_gc / w_c;
    let raw_b = sum_bc / w_c;

    // Soften saturation toward perceived luminance and normalize brightness into a comfortable
    // luxury glow range (118..162) so overlaid icons and titles remain crisp and legible.
    let luma = (0.2126 * raw_r + 0.7152 * raw_g + 0.0722 * raw_b).max(1.0);
    let sr = luma + (raw_r - luma) * 0.62;
    let sg = luma + (raw_g - luma) * 0.62;
    let sb = luma + (raw_b - luma) * 0.62;
    let target_luma = luma.clamp(118.0, 162.0);
    let lum_scale = target_luma / luma;
    (
        (sr * lum_scale).round().clamp(0.0, 255.0) as u8,
        (sg * lum_scale).round().clamp(0.0, 255.0) as u8,
        (sb * lum_scale).round().clamp(0.0, 255.0) as u8,
    )
}

/// Blend a soft quadratic radial glow clipped cleanly to a chamfered box.
#[allow(clippy::too_many_arguments)]
pub fn blend_chamfer_radial_glow(
    surf: &mut ShmSurface,
    box_x: i32,
    box_y: i32,
    box_w: i32,
    box_h: i32,
    cut: i32,
    corners: ChamferCorners,
    cx: i32,
    cy: i32,
    radius: i32,
    rgb: Rgb,
    max_alpha: u8,
    clip: ClipRect,
) {
    if radius <= 0 || max_alpha == 0 || box_w <= 0 || box_h <= 0 {
        return;
    }
    let cl = clip.intersect(ClipRect::full(surf));
    let y0 = box_y.max(cy - radius).max(cl.y0);
    let y1 = (box_y + box_h).min(cy + radius + 1).min(cl.y1);
    if y0 >= y1 {
        return;
    }
    let r_f = radius as f32;
    let r_sq = r_f * r_f;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let max_a_f = max_alpha as f32;

    for py in y0..y1 {
        let dy = (py - cy) as f32;
        let dy_sq = dy * dy;
        if dy_sq >= r_sq {
            continue;
        }
        let max_dx = (r_sq - dy_sq).sqrt().floor() as i32;
        let yr = py - box_y;
        let (lx, rx) = row_chamfer_bounds(yr, box_w, box_h, cut, corners);
        let sx0 = (box_x + lx).max(cx - max_dx).max(cl.x0);
        let sx1 = (box_x + rx).min(cx + max_dx + 1).min(cl.x1);
        if sx0 >= sx1 {
            continue;
        }
        let row_off = (py as usize) * stride;
        for px in sx0..sx1 {
            let dx = (px - cx) as f32;
            let t = ((dx * dx + dy_sq).sqrt() / r_f).clamp(0.0, 1.0);
            let falloff = (1.0 - t) * (1.0 - t);
            let a = (max_a_f * falloff).round() as u8;
            if a > 0 {
                let off = (row_off + px as usize) * 4;
                blend_px(&mut buf[off..off + 4], rgb, a);
            }
        }
    }
}

/// Fill a crisp left accent stripe inside a chamfered box, hugging both chamfered and square corners.
#[allow(clippy::too_many_arguments)]
pub fn fill_chamfer_left_stripe(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    corners: ChamferCorners,
    inset: i32,
    stripe_w: i32,
    rgb: Rgb,
    clip: ClipRect,
) {
    if w <= 0 || h <= 0 || stripe_w <= 0 {
        return;
    }
    let cl = clip.intersect(ClipRect::full(surf));
    let y0 = (y + inset).max(cl.y0);
    let y1 = (y + h - inset).min(cl.y1);
    if y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let yr = py - y;
        let (lx, rx) = row_chamfer_bounds(yr, w, h, cut, corners);
        let sx0 = (x + lx + inset).max(cl.x0);
        let sx1 = (x + lx + inset + stripe_w).min(x + rx - inset).min(cl.x1);
        if sx0 >= sx1 {
            continue;
        }
        let row_off = (py as usize) * stride;
        for px in sx0..sx1 {
            let off = (row_off + px as usize) * 4;
            buf[off] = rgb.2;
            buf[off + 1] = rgb.1;
            buf[off + 2] = rgb.0;
            buf[off + 3] = 255;
        }
    }
}

/// Draw a subtle inner horizontal top sheen inside a chamfered box.
#[allow(clippy::too_many_arguments)]
pub fn draw_chamfer_top_highlight(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cut: i32,
    corners: ChamferCorners,
    inset: i32,
    thickness: i32,
    rgb: Rgb,
    alpha: u8,
    clip: ClipRect,
) {
    if w <= 0 || h <= 0 || alpha == 0 || thickness <= 0 {
        return;
    }
    let cl = clip.intersect(ClipRect::full(surf));
    let y0 = (y + inset).max(cl.y0);
    let y1 = (y + inset + thickness).min(y + h - inset).min(cl.y1);
    if y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let yr = py - y;
        let (lx, rx) = row_chamfer_bounds(yr, w, h, cut, corners);
        let sx0 = (x + lx + inset).max(cl.x0);
        let sx1 = (x + rx - inset).min(cl.x1);
        if sx0 >= sx1 {
            continue;
        }
        let row_off = (py as usize) * stride;
        for px in sx0..sx1 {
            let off = (row_off + px as usize) * 4;
            blend_px(&mut buf[off..off + 4], rgb, alpha);
        }
    }
}

/// Draw a crisp anti-aliased filled circle (for status dots and halos).
pub fn draw_filled_circle_aa(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    radius: f32,
    rgb: Rgb,
    alpha: u8,
    clip: ClipRect,
) {
    if radius <= 0.0 || alpha == 0 {
        return;
    }
    let cl = clip.intersect(ClipRect::full(surf));
    let r_ceil = (radius + 1.0).ceil() as i32;
    let x0 = (cx - r_ceil).max(cl.x0);
    let x1 = (cx + r_ceil + 1).min(cl.x1);
    let y0 = (cy - r_ceil).max(cl.y0);
    let y1 = (cy + r_ceil + 1).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = py as f32 - cy as f32;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let dx = px as f32 - cx as f32;
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - d).clamp(0.0, 1.0);
            let a = (alpha as f32 * cov).round() as u8;
            if a > 0 {
                let off = (row_off + px as usize) * 4;
                blend_px(&mut buf[off..off + 4], rgb, a);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambient_color_handles_monochrome_and_chromatic_icons() {
        let fallback = (0x38, 0xbd, 0xf8);
        // Empty / fully transparent -> mono fallback
        let empty = DecodedImage {
            w: 4,
            h: 4,
            bgra: vec![0; 64],
            has_alpha: true,
        };
        let mc = extract_ambient_color(&empty, fallback);
        // White-on-transparent monochrome icon -> cool slate fallback
        let mut mono_bgra = vec![0u8; 64];
        for px in mono_bgra.as_chunks_mut::<4>().0.iter_mut() {
            *px = [240, 240, 240, 255];
        }
        let mono = DecodedImage {
            w: 4,
            h: 4,
            bgra: mono_bgra,
            has_alpha: true,
        };
        assert_eq!(extract_ambient_color(&mono, fallback), mc);

        // Bright sky-blue square icon -> blue-dominant soft glow
        let mut blue_bgra = vec![0u8; 64];
        for px in blue_bgra.as_chunks_mut::<4>().0.iter_mut() {
            *px = [245, 160, 20, 255]; // BGRA: vibrant sky blue
        }
        let blue = DecodedImage {
            w: 4,
            h: 4,
            bgra: blue_bgra,
            has_alpha: false,
        };
        let bc = extract_ambient_color(&blue, fallback);
        assert!(bc.2 > bc.0 && bc.2 > bc.1, "expected blue-dominant ambient glow, got {bc:?}");
    }

    #[test]
    fn radial_glow_stays_strictly_inside_chamfer_bounds() {
        let mut surf = ShmSurface::new_offscreen(100, 100);
        surf.clear((10, 14, 21));
        let clip = ClipRect::full(&surf);
        blend_chamfer_radial_glow(
            &mut surf,
            20,
            20,
            60,
            60,
            12,
            ChamferCorners::TL_BR,
            50,
            50,
            50,
            (56, 189, 248),
            120,
            clip,
        );
        // Corner (20, 20) is cut off by TL chamfer -> must remain untouched background!
        let px = surf.pixels();
        let tl_off = (20 * 100 + 20) * 4;
        assert_eq!((px[tl_off + 2], px[tl_off + 1], px[tl_off]), (10, 14, 21));
        // Center (50, 50) must be tinted brighter than background!
        let c_off = (50 * 100 + 50) * 4;
        assert!(px[c_off] > 21, "center blue channel should be glowing");
    }

    #[test]
    fn sdf_refresh_and_search_icons_render_antialiased_inside_bounds() {
        let bg = (10u8, 14u8, 21u8);
        let fg = (230u8, 238u8, 248u8);
        for (scale, sz) in [(1.0f32, 18i32), (2.0f32, 36i32)] {
            for icon in [UiIcon::Refresh, UiIcon::Search] {
                let mut surf = ShmSurface::new_offscreen(80, 80);
                surf.clear(bg);
                let clip = ClipRect::full(&surf);
                let ox = 20;
                let oy = 20;
                draw_ui_icon(&mut surf, icon, ox, oy, sz, fg, scale, clip);

                let px = surf.pixels();
                let mut core_count = 0usize;
                let mut aa_count = 0usize;
                for py in 0..80 {
                    for pxx in 0..80 {
                        let off = ((py * 80 + pxx) * 4) as usize;
                        let rgb = (px[off + 2], px[off + 1], px[off]);
                        let inside = pxx >= ox && pxx < ox + sz && py >= oy && py < oy + sz;
                        if !inside {
                            assert_eq!(
                                rgb, bg,
                                "pixel ({pxx},{py}) outside bounding box for {icon:?} scale={scale}"
                            );
                        } else if rgb == fg {
                            core_count += 1;
                        } else if rgb != bg {
                            // Anti-aliased fractional coverage pixel strictly between bg and fg
                            assert!(rgb.0 >= bg.0 && rgb.0 <= fg.0);
                            assert!(rgb.1 >= bg.1 && rgb.1 <= fg.1);
                            assert!(rgb.2 >= bg.2 && rgb.2 <= fg.2);
                            aa_count += 1;
                        }
                    }
                }
                assert!(
                    core_count >= 12,
                    "expected solid core pixels for {icon:?} scale={scale}, got {core_count}"
                );
                assert!(
                    aa_count >= 12,
                    "expected subpixel anti-aliased edge pixels for {icon:?} scale={scale}, got {aa_count}"
                );

                // For Refresh specifically, verify the 3 o'clock arc gap (no closed circle!)
                if matches!(icon, UiIcon::Refresh) {
                    let gap_x = ox + sz / 2 + ((sz as f32 * 0.31).round() as i32);
                    let gap_y = oy + sz / 2 + ((sz as f32 * 0.04).round() as i32);
                    let off = ((gap_y * 80 + gap_x) * 4) as usize;
                    let gap_rgb = (px[off + 2], px[off + 1], px[off]);
                    assert_eq!(
                        gap_rgb, bg,
                        "expected open clockwise arc gap at 3 o'clock for Refresh scale={scale}, got {gap_rgb:?}"
                    );
                }
            }
        }
    }
}
