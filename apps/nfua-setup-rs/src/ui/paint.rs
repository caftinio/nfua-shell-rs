//! Palette and drawing primitives in logical pixels on the shared `ShmSurface` / `TextEngine`
//! stack. Every coordinate here is logical; `px()` maps to device pixels so edges land on whole
//! pixels at 100 %, 125 %, 150 %, 175 % and 200 %, with analytical SDF anti-aliasing and optical
//! glyph ink-bounds centering.

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

pub type Rgb = (u8, u8, u8);

pub const fn hex(v: u32) -> Rgb {
    ((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// Calm default partition colours of the disk bar (kept for tests & fallback).
pub const PART_ESP: Rgb = hex(0xd99b38);
pub const PART_LINUX: Rgb = hex(0x4d7cb8);
pub const PART_OTHER: Rgb = hex(0x3d7a72);
pub const PART_FREE: Rgb = hex(0x202631);
/// Left segment of the dual-boot split slider (Existing OS in calm slate-indigo).
pub const SPLIT_EXISTING: Rgb = hex(0x425278);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub bg: Rgb,
    pub sidebar: Rgb,
    pub sidebar_sep: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub card_selected: Rgb,
    pub input: Rgb,
    pub sec_btn: Rgb,
    pub sec_btn_hover: Rgb,
    pub sec_btn_border: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub faint: Rgb,
    /// Primary button / active pill fill.
    pub accent: Rgb,
    /// Selected card / focus ring stroke (`1.5 lpx`).
    pub accent_ring: Rgb,
    /// Accent for text and thin marks on the background.
    pub accent_fg: Rgb,
    pub on_accent: Rgb,
    pub danger: Rgb,
    pub danger_fg: Rgb,
    pub danger_bg: Rgb,
    pub danger_border: Rgb,
    pub success: Rgb,
    pub warn: Rgb,
    pub warn_fg: Rgb,
    pub warn_bg: Rgb,
    pub warn_border: Rgb,
    pub free: Rgb,
    pub part_esp: Rgb,
    pub part_linux: Rgb,
    pub part_other: Rgb,
    pub erase_bg: Rgb,
    pub erase_stripe: Rgb,
    pub erase_fg: Rgb,
    pub split_existing: Rgb,
}

impl Palette {
    pub fn new(light: bool) -> Self {
        if light {
            Palette {
                light,
                bg: hex(0xf6f8fb),
                sidebar: hex(0xedf0f5),
                sidebar_sep: hex(0xdfe4ec),
                card: hex(0xffffff),
                card_hover: hex(0xf2f5fa),
                card_selected: hex(0xeff6ff),
                input: hex(0xffffff),
                sec_btn: hex(0xffffff),
                sec_btn_hover: hex(0xf1f5f9),
                sec_btn_border: hex(0xd5dce8),
                border: hex(0xe2e7f0),
                border_strong: hex(0xc7d0df),
                text: hex(0x111827),
                dim: hex(0x4b5563),
                faint: hex(0x8b95a5),
                accent: hex(0x2563eb),
                accent_ring: hex(0x2563eb),
                accent_fg: hex(0x1d4ed8),
                on_accent: hex(0xffffff),
                danger: hex(0xdc2626),
                danger_fg: hex(0xb91c1c),
                danger_bg: hex(0xfef2f2),
                danger_border: hex(0xfecaca),
                success: hex(0x16a34a),
                warn: hex(0xd97706),
                warn_fg: hex(0xb45309),
                warn_bg: hex(0xfffbeb),
                warn_border: hex(0xfde68a),
                free: hex(0xe4e8f0),
                part_esp: hex(0xd97706),
                part_linux: hex(0x3b82f6),
                part_other: hex(0x10b981),
                erase_bg: hex(0xfde8ea),
                erase_stripe: hex(0xe59da5),
                erase_fg: hex(0x881337),
                split_existing: hex(0x64748b),
            }
        } else {
            Palette {
                light,
                bg: hex(0x11151c),
                sidebar: hex(0x0c0f14),
                sidebar_sep: hex(0x1f242e),
                card: hex(0x171c24),
                card_hover: hex(0x1c222c),
                card_selected: hex(0x182436),
                input: hex(0x13171f),
                sec_btn: hex(0x1a202a),
                sec_btn_hover: hex(0x222936),
                sec_btn_border: hex(0x2b3340),
                border: hex(0x262d38),
                border_strong: hex(0x384252),
                text: hex(0xeef2f7),
                dim: hex(0x9ca6b8),
                faint: hex(0x6b7587),
                accent: hex(0x2563eb),
                accent_ring: hex(0x3b82f6),
                accent_fg: hex(0x60a5fa),
                on_accent: hex(0xffffff),
                danger: hex(0xef4444),
                danger_fg: hex(0xfca5a5),
                danger_bg: hex(0x231518),
                danger_border: hex(0x5c242b),
                success: hex(0x34d399),
                warn: hex(0xf59e0b),
                warn_fg: hex(0xfcd34d),
                warn_bg: hex(0x231c11),
                warn_border: hex(0x524022),
                free: PART_FREE,
                part_esp: PART_ESP,
                part_linux: PART_LINUX,
                part_other: PART_OTHER,
                erase_bg: hex(0x3a1b20),
                erase_stripe: hex(0x7f2933),
                erase_fg: hex(0xfce7eb),
                split_existing: SPLIT_EXISTING,
            }
        }
    }
}

/// Mix `a` towards `b` by `t` (0..=1).
pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t.clamp(0.0, 1.0)).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

#[inline]
fn blend_px(buf: &mut [u8], idx: usize, col: Rgb, alpha: f32) {
    if alpha <= 0.001 {
        return;
    }
    if alpha >= 0.999 {
        buf[idx] = col.2;
        buf[idx + 1] = col.1;
        buf[idx + 2] = col.0;
        buf[idx + 3] = 255;
        return;
    }
    let inv = 1.0 - alpha;
    buf[idx] = ((buf[idx] as f32) * inv + (col.2 as f32) * alpha).round().clamp(0.0, 255.0) as u8;
    buf[idx + 1] = ((buf[idx + 1] as f32) * inv + (col.1 as f32) * alpha).round().clamp(0.0, 255.0) as u8;
    buf[idx + 2] = ((buf[idx + 2] as f32) * inv + (col.0 as f32) * alpha).round().clamp(0.0, 255.0) as u8;
    buf[idx + 3] = 255;
}

/// A rectangle in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Rect { x, y, w, h }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x as f32 && y >= self.y as f32 && x < (self.x + self.w) as f32 && y < (self.y + self.h) as f32
    }
}

/// The drawing context of one frame.
pub struct Painter<'a> {
    pub surf: &'a mut ShmSurface,
    pub text: &'a mut TextEngine,
    pub s: f32,
    pub pal: Palette,
    /// Target desktop shell style choice (previewed inside `look_card`).
    pub modern: bool,
    /// Pointer position (logical), for hover.
    pub pointer: Option<(f32, f32)>,
    /// Pointer position where primary mouse button was pressed (logical), for pressed highlight.
    pub pressed: Option<(f32, f32)>,
    /// Clip of the drawing (logical): `None` = whole window.
    pub clip_y: Option<(i32, i32)>,
}

impl<'a> Painter<'a> {
    pub fn px(&self, v: i32) -> i32 {
        (v as f32 * self.s).round() as i32
    }

    pub fn pxf(&self, v: f32) -> f32 {
        v * self.s
    }

    /// Installer UI corner radius (always smooth concentric rounding regardless of target desktop style).
    pub fn r(&self, radius: i32) -> i32 {
        radius.max(0)
    }

    fn phys(&self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let (x0, y0, x1, y1) = (self.px(x), self.px(y), self.px(x + w), self.px(y + h));
        (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }

    pub fn hovered(&self, r: Rect) -> bool {
        self.pointer.is_some_and(|(x, y)| r.contains(x, y))
    }

    pub fn is_pressed(&self, r: Rect) -> bool {
        self.pressed.is_some_and(|(x, y)| r.contains(x, y)) && self.hovered(r)
    }

    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let (x, y, w, h) = self.phys(x, y, w, h);
        self.surf.fill_rect(x, y, w, h, c);
    }

    /// Exact 1-physical-pixel horizontal hairline rule.
    pub fn hline_hair(&mut self, x: i32, y: i32, w: i32, c: Rgb) {
        let x0 = self.px(x);
        let x1 = self.px(x + w);
        let y0 = self.px(y);
        self.surf.fill_rect(x0, y0, (x1 - x0).max(0), 1, c);
    }

    /// Exact 1-physical-pixel vertical hairline rule.
    pub fn vline_hair(&mut self, x: i32, y: i32, h: i32, c: Rgb) {
        let x0 = self.px(x);
        let y0 = self.px(y);
        let y1 = self.px(y + h);
        self.surf.fill_rect(x0, y0, 1, (y1 - y0).max(0), c);
    }

    pub fn blend(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb, alpha: f32) {
        let (x, y, w, h) = self.phys(x, y, w, h);
        self.surf.blend_rect(x, y, w, h, c, (alpha.clamp(0.0, 1.0) * 255.0).round() as u8);
    }

    /// Subpixel analytical SDF rounded-rectangle fill.
    pub fn rfill(&mut self, r: Rect, radius: i32, c: Rgb) {
        self.rfill_alpha(r, radius, c, 1.0);
    }

    /// Subpixel analytical SDF rounded-rectangle fill with alpha (`0.0..=1.0`).
    pub fn rfill_alpha(&mut self, r: Rect, radius: i32, c: Rgb, alpha: f32) {
        let (x, y, w, h) = self.phys(r.x, r.y, r.w, r.h);
        if w <= 0 || h <= 0 || alpha <= 0.001 {
            return;
        }
        let rf = (radius.max(0) as f32 * self.s).min((w.min(h) as f32) * 0.5);
        if rf <= 0.01 && alpha >= 0.999 {
            self.surf.fill_rect(x, y, w, h, c);
            return;
        }
        let sw = self.surf.width() as i32;
        let sh = self.surf.height() as i32;
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(sw);
        let y1 = (y + h).min(sh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cx = x as f32 + w as f32 * 0.5;
        let cy = y as f32 + h as f32 * 0.5;
        let hx = (w as f32 * 0.5 - rf).max(0.0);
        let hy = (h as f32 * 0.5 - rf).max(0.0);
        let r_ceil = rf.ceil() as i32;
        let mid_a = (x + r_ceil).clamp(x0, x1);
        let mid_b = (x + w - r_ceil).clamp(mid_a, x1);
        let buf = self.surf.pixels_mut();
        for py in y0..y1 {
            let fy = (py as f32 + 0.5 - cy).abs();
            let qy = (fy - hy).max(0.0);
            let row_off = py as usize * sw as usize * 4;
            if qy == 0.0 && fy <= hy && alpha >= 0.999 {
                let s0 = row_off + x0 as usize * 4;
                let s1 = row_off + x1 as usize * 4;
                nfua_common_rs::simd::fill_bgra(&mut buf[s0..s1], [c.2, c.1, c.0, 255]);
                continue;
            }
            let eval_px = |buf: &mut [u8], px: i32| {
                let fx = (px as f32 + 0.5 - cx).abs();
                let qx = (fx - hx).max(0.0);
                let sd = (qx * qx + qy * qy).sqrt() + (fx - hx).max(fy - hy).min(0.0) - rf;
                let cov = (0.5 - sd).clamp(0.0, 1.0);
                if cov > 0.001 {
                    blend_px(buf, row_off + px as usize * 4, c, cov * alpha);
                }
            };
            for px in x0..mid_a {
                eval_px(buf, px);
            }
            if mid_a < mid_b {
                let cov_mid = (0.5 - (fy - hy - rf)).clamp(0.0, 1.0) * alpha;
                if cov_mid >= 0.999 {
                    let s0 = row_off + mid_a as usize * 4;
                    let s1 = row_off + mid_b as usize * 4;
                    nfua_common_rs::simd::fill_bgra(&mut buf[s0..s1], [c.2, c.1, c.0, 255]);
                } else if cov_mid > 0.001 {
                    let s0 = row_off + mid_a as usize * 4;
                    let s1 = row_off + mid_b as usize * 4;
                    nfua_common_rs::simd::blend_const_f32(&mut buf[s0..s1], c, cov_mid);
                }
            }
            for px in mid_b..x1 {
                eval_px(buf, px);
            }
        }
    }

    /// Single-pass subpixel SDF rounded rectangle with concentric border (`border_phys` in device px).
    /// Zero overdraw, zero outer AA halo, exact `border` at straight outer pixels for `border_phys >= 1.0`.
    pub fn outlined_rrect(&mut self, r: Rect, radius: i32, border_phys: f32, fill: Rgb, border: Rgb) {
        let (x, y, w, h) = self.phys(r.x, r.y, r.w, r.h);
        if w <= 0 || h <= 0 {
            return;
        }
        let bw = border_phys.max(0.0);
        if bw <= 0.001 {
            self.rfill(r, radius, fill);
            return;
        }
        let rf = (radius.max(0) as f32 * self.s).min((w.min(h) as f32) * 0.5);
        let sw = self.surf.width() as i32;
        let sh = self.surf.height() as i32;
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(sw);
        let y1 = (y + h).min(sh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cx = x as f32 + w as f32 * 0.5;
        let cy = y as f32 + h as f32 * 0.5;
        let hx = (w as f32 * 0.5 - rf).max(0.0);
        let hy = (h as f32 * 0.5 - rf).max(0.0);
        let band = rf.max(bw + 1.5).ceil() as i32;
        let band_a = (x + band).clamp(x0, x1);
        let band_b = (x + w - band).clamp(band_a, x1);
        let buf = self.surf.pixels_mut();
        for py in y0..y1 {
            let fy = (py as f32 + 0.5 - cy).abs();
            let dy_box = fy - hy;
            let qy = dy_box.max(0.0);
            let row_off = py as usize * sw as usize * 4;
            let eval_px = |buf: &mut [u8], px: i32| {
                let fx = (px as f32 + 0.5 - cx).abs();
                let dx_box = fx - hx;
                let qx = dx_box.max(0.0);
                let sd = (qx * qx + qy * qy).sqrt() + dx_box.max(dy_box).min(0.0) - rf;
                let outer = (0.5 - sd).clamp(0.0, 1.0);
                if outer <= 0.001 {
                    return;
                }
                let inner = (0.5 - (sd + bw)).clamp(0.0, 1.0);
                let idx = row_off + px as usize * 4;
                if outer >= 0.999 && inner >= 0.999 {
                    buf[idx] = fill.2;
                    buf[idx + 1] = fill.1;
                    buf[idx + 2] = fill.0;
                    buf[idx + 3] = 255;
                    return;
                }
                if outer >= 0.999 && inner <= 0.001 {
                    buf[idx] = border.2;
                    buf[idx + 1] = border.1;
                    buf[idx + 2] = border.0;
                    buf[idx + 3] = 255;
                    return;
                }
                let border_a = (outer - inner).max(0.0);
                let bg_a = 1.0 - outer;
                buf[idx] = (buf[idx] as f32 * bg_a + border.2 as f32 * border_a + fill.2 as f32 * inner)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                buf[idx + 1] = (buf[idx + 1] as f32 * bg_a + border.1 as f32 * border_a + fill.1 as f32 * inner)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                buf[idx + 2] = (buf[idx + 2] as f32 * bg_a + border.0 as f32 * border_a + fill.0 as f32 * inner)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                buf[idx + 3] = 255;
            };
            if py >= y + band && py < y + h - band {
                for px in x0..band_a {
                    eval_px(buf, px);
                }
                if band_a < band_b {
                    let s0 = row_off + band_a as usize * 4;
                    let s1 = row_off + band_b as usize * 4;
                    nfua_common_rs::simd::fill_bgra(&mut buf[s0..s1], [fill.2, fill.1, fill.0, 255]);
                }
                for px in band_b..x1 {
                    eval_px(buf, px);
                }
            } else {
                for px in x0..x1 {
                    eval_px(buf, px);
                }
            }
        }
    }

    /// Outline, `t` logical pixels thick (at least one device pixel).
    pub fn rstroke(&mut self, r: Rect, radius: i32, t: f32, c: Rgb) {
        let (x, y, w, h) = self.phys(r.x, r.y, r.w, r.h);
        if w <= 0 || h <= 0 {
            return;
        }
        let bw = (t * self.s).max(1.0);
        let rf = (radius.max(0) as f32 * self.s).min((w.min(h) as f32) * 0.5);
        let sw = self.surf.width() as i32;
        let sh = self.surf.height() as i32;
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(sw);
        let y1 = (y + h).min(sh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cx = x as f32 + w as f32 * 0.5;
        let cy = y as f32 + h as f32 * 0.5;
        let hx = (w as f32 * 0.5 - rf).max(0.0);
        let hy = (h as f32 * 0.5 - rf).max(0.0);
        let band = rf.max(bw + 1.5).ceil() as i32;
        let band_a = (x + band).clamp(x0, x1);
        let band_b = (x + w - band).clamp(band_a, x1);
        let buf = self.surf.pixels_mut();
        for py in y0..y1 {
            let fy = (py as f32 + 0.5 - cy).abs();
            let dy_box = fy - hy;
            let qy = dy_box.max(0.0);
            let row_off = py as usize * sw as usize * 4;
            let eval_px = |buf: &mut [u8], px: i32| {
                let fx = (px as f32 + 0.5 - cx).abs();
                let dx_box = fx - hx;
                let qx = dx_box.max(0.0);
                let sd = (qx * qx + qy * qy).sqrt() + dx_box.max(dy_box).min(0.0) - rf;
                let cov = (0.5 - sd).clamp(0.0, 1.0).min((sd + bw + 0.5).clamp(0.0, 1.0));
                if cov > 0.001 {
                    blend_px(buf, row_off + px as usize * 4, c, cov);
                }
            };
            if py < y + band || py >= y + h - band {
                for px in x0..x1 {
                    eval_px(buf, px);
                }
            } else {
                for px in x0..band_a {
                    eval_px(buf, px);
                }
                for px in band_b..x1 {
                    eval_px(buf, px);
                }
            }
        }
    }

    /// Elevated card: smooth `12 lpx` concentric surface + `1 phys px` hairline border.
    pub fn card(&mut self, r: Rect, fill: Rgb, border: Rgb) {
        self.outlined_rrect(r, self.r(12), 1.0, fill, border);
    }

    /// Analytical subpixel SDF circle.
    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, c: Rgb) {
        let pcx = cx * self.s;
        let pcy = cy * self.s;
        let pr = r * self.s;
        if pr <= 0.0 {
            return;
        }
        let sw = self.surf.width() as i32;
        let sh = self.surf.height() as i32;
        let x0 = ((pcx - pr - 1.0).floor() as i32).max(0);
        let x1 = ((pcx + pr + 1.0).ceil() as i32).min(sw - 1);
        let y0 = ((pcy - pr - 1.0).floor() as i32).max(0);
        let y1 = ((pcy + pr + 1.0).ceil() as i32).min(sh - 1);
        let buf = self.surf.pixels_mut();
        for py in y0..=y1 {
            let dy = py as f32 + 0.5 - pcy;
            let row_off = py as usize * sw as usize * 4;
            for px in x0..=x1 {
                let dx = px as f32 + 0.5 - pcx;
                let d = (dx * dx + dy * dy).sqrt();
                let cov = (pr + 0.5 - d).clamp(0.0, 1.0);
                if cov > 0.001 {
                    blend_px(buf, row_off + px as usize * 4, c, cov);
                }
            }
        }
    }

    /// Analytical subpixel SDF ring.
    pub fn ring(&mut self, cx: f32, cy: f32, r: f32, t: f32, c: Rgb) {
        let pcx = cx * self.s;
        let pcy = cy * self.s;
        let pr = r * self.s;
        let pt = (t * self.s).max(1.0);
        if pr <= 0.0 {
            return;
        }
        let sw = self.surf.width() as i32;
        let sh = self.surf.height() as i32;
        let x0 = ((pcx - pr - 1.0).floor() as i32).max(0);
        let x1 = ((pcx + pr + 1.0).ceil() as i32).min(sw - 1);
        let y0 = ((pcy - pr - 1.0).floor() as i32).max(0);
        let y1 = ((pcy + pr + 1.0).ceil() as i32).min(sh - 1);
        let inner_r = (pr - pt).max(0.0);
        let buf = self.surf.pixels_mut();
        for py in y0..=y1 {
            let dy = py as f32 + 0.5 - pcy;
            let row_off = py as usize * sw as usize * 4;
            for px in x0..=x1 {
                let dx = px as f32 + 0.5 - pcx;
                let d = (dx * dx + dy * dy).sqrt();
                let outer = (pr + 0.5 - d).clamp(0.0, 1.0);
                let inner = (d - inner_r + 0.5).clamp(0.0, 1.0);
                let cov = outer.min(inner);
                if cov > 0.001 {
                    blend_px(buf, row_off + px as usize * 4, c, cov);
                }
            }
        }
    }

    /// Diagonal stripe overlay clipped strictly inside rounded rectangle `clip_r` (`radius` in lpx).
    pub fn diagonal_stripes_in_rrect(&mut self, clip_r: Rect, radius: i32, step_lpx: f32, width_lpx: f32, c: Rgb) {
        let (x, y, w, h) = self.phys(clip_r.x, clip_r.y, clip_r.w, clip_r.h);
        if w <= 0 || h <= 0 {
            return;
        }
        let rf = (radius.max(0) as f32 * self.s).min((w.min(h) as f32) * 0.5);
        let sw = self.surf.width() as i32;
        let sh = self.surf.height() as i32;
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(sw);
        let y1 = (y + h).min(sh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cx = x as f32 + w as f32 * 0.5;
        let cy = y as f32 + h as f32 * 0.5;
        let hx = (w as f32 * 0.5 - rf).max(0.0);
        let hy = (h as f32 * 0.5 - rf).max(0.0);
        let period = (step_lpx * self.s).max(3.0) * std::f32::consts::SQRT_2;
        let half_w = (width_lpx * self.s * 0.5).max(0.5) * std::f32::consts::SQRT_2;
        let buf = self.surf.pixels_mut();
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            let ay = (fy - cy).abs();
            let qy = (ay - hy).max(0.0);
            let row_off = py as usize * sw as usize * 4;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let u = fx + fy;
                let m = u.rem_euclid(period);
                let dist_stripe = m.min(period - m);
                let stripe_cov = (half_w + 0.5 - dist_stripe).clamp(0.0, 1.0);
                if stripe_cov <= 0.001 {
                    continue;
                }
                let ax = (fx - cx).abs();
                let qx = (ax - hx).max(0.0);
                let sd = (qx * qx + qy * qy).sqrt() + (ax - hx).max(ay - hy).min(0.0) - rf;
                let clip_cov = (0.5 - sd).clamp(0.0, 1.0);
                let cov = stripe_cov * clip_cov;
                if cov > 0.001 {
                    blend_px(buf, row_off + px as usize * 4, c, cov);
                }
            }
        }
    }

    /// Anti-aliased line (capsule) in logical coordinates.
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: Rgb) {
        let s = self.s;
        let (ax, ay, bx, by) = (x0 * s, y0 * s, x1 * s, y1 * s);
        let hw = (width * s / 2.0).max(0.6);
        let (bw, bh) = (self.surf.width() as i32, self.surf.height() as i32);
        let minx = ((ax.min(bx) - hw - 1.0).floor() as i32).max(0);
        let maxx = ((ax.max(bx) + hw + 1.0).ceil() as i32).min(bw - 1);
        let miny = ((ay.min(by) - hw - 1.0).floor() as i32).max(0).max(self.clip_y.map_or(0, |c| self.px(c.0)));
        let maxy = ((ay.max(by) + hw + 1.0).ceil() as i32).min(bh - 1).min(self.clip_y.map_or(i32::MAX, |c| self.px(c.1) - 1));
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = (dx * dx + dy * dy).max(1e-6);
        let stride = bw as usize;
        let buf = self.surf.pixels_mut();
        for py in miny..=maxy {
            for px in minx..=maxx {
                let (fx, fy) = (px as f32 + 0.5, py as f32 + 0.5);
                let t = (((fx - ax) * dx + (fy - ay) * dy) / len2).clamp(0.0, 1.0);
                let (qx, qy) = (ax + t * dx - fx, ay + t * dy - fy);
                let d = (qx * qx + qy * qy).sqrt();
                let cov = (hw - d + 0.5).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let o = (py as usize * stride + px as usize) * 4;
                if o + 3 >= buf.len() {
                    continue;
                }
                blend_px(buf, o, c, cov);
            }
        }
    }

    /// A check mark inside the square `(x, y, size)`.
    pub fn check(&mut self, x: f32, y: f32, size: f32, width: f32, c: Rgb) {
        let p = |fx: f32, fy: f32| (x + fx * size, y + fy * size);
        let (a, b, d) = (p(0.20, 0.53), p(0.42, 0.74), p(0.80, 0.29));
        self.line(a.0, a.1, b.0, b.1, width, c);
        self.line(b.0, b.1, d.0, d.1, width, c);
    }

    /// An X mark inside the square `(x, y, size)`.
    pub fn cross(&mut self, x: f32, y: f32, size: f32, width: f32, c: Rgb) {
        self.line(x + size * 0.27, y + size * 0.27, x + size * 0.73, y + size * 0.73, width, c);
        self.line(x + size * 0.73, y + size * 0.27, x + size * 0.27, y + size * 0.73, width, c);
    }

    /// A down chevron centred at `(cx, cy)`.
    pub fn chevron_down(&mut self, cx: f32, cy: f32, size: f32, c: Rgb) {
        self.line(cx - size, cy - size * 0.45, cx, cy + size * 0.45, 1.5, c);
        self.line(cx, cy + size * 0.45, cx + size, cy - size * 0.45, 1.5, c);
    }

    /// A small padlock in the square `(x, y, size)`.
    pub fn lock(&mut self, x: f32, y: f32, size: f32, c: Rgb) {
        let bw = size * 0.72;
        let bx = x + (size - bw) / 2.0;
        let by = y + size * 0.45;
        let r = Rect::new(bx.round() as i32, by.round() as i32, bw.round() as i32, (size * 0.5).round() as i32);
        self.rfill(r, 2, c);
        let sx = x + size * 0.3;
        let ex = x + size * 0.7;
        self.line(sx, by, sx, y + size * 0.25, size * 0.12, c);
        self.line(ex, by, ex, y + size * 0.25, size * 0.12, c);
        self.line(sx, y + size * 0.22, (sx + ex) / 2.0, y + size * 0.08, size * 0.12, c);
        self.line((sx + ex) / 2.0, y + size * 0.08, ex, y + size * 0.22, size * 0.12, c);
    }

    /// An eye (show password); `slash` crosses it out.
    pub fn eye(&mut self, cx: f32, cy: f32, size: f32, slash: bool, c: Rgb) {
        let w = size;
        let h = size * 0.55;
        let steps = 10;
        for side in [-1.0f32, 1.0] {
            let mut prev = (cx - w / 2.0, cy);
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                let xx = cx - w / 2.0 + w * t;
                let yy = cy + side * (h / 2.0) * (std::f32::consts::PI * t).sin();
                self.line(prev.0, prev.1, xx, yy, 1.4, c);
                prev = (xx, yy);
            }
        }
        self.circle(cx, cy, size * 0.16, c);
        if slash {
            self.line(cx - w * 0.42, cy + h * 0.75, cx + w * 0.42, cy - h * 0.75, 1.5, c);
        }
    }

    /// The NFUA 3×3 emblem: strict 90° corners (`rx=0`), 8 `#38bdf8` tiles + `#ffd700` centre.
    pub fn emblem(&mut self, x: i32, y: i32, size: i32) {
        let (px, py, ps) = (self.px(x), self.px(y), self.px(size));
        self.surf.draw_nfua_logo_3x3(px, py, ps);
    }

    fn role(bold: bool) -> FontRole {
        if bold {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        }
    }

    /// Real rasterized ink bounding box `(min_x, min_y_rel_base, max_x, max_y_rel_base)` in device px.
    pub fn ink_bounds(&mut self, t: &str, size: f32, role: FontRole) -> Option<(i32, i32, i32, i32)> {
        if t.is_empty() {
            return None;
        }
        let layout = self.text.layout_line(t, size, self.s, role);
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;
        for g in &layout.glyphs {
            if g.width_phys == 0 || g.height_phys == 0 {
                continue;
            }
            let gx0 = g.x_phys + g.left_phys;
            let gy0 = -g.top_phys;
            let gx1 = gx0 + g.width_phys as i32;
            let gy1 = gy0 + g.height_phys as i32;
            min_x = min_x.min(gx0);
            min_y = min_y.min(gy0);
            max_x = max_x.max(gx1);
            max_y = max_y.max(gy1);
        }
        if min_x < max_x && min_y < max_y {
            Some((min_x, min_y, max_x, max_y))
        } else {
            None
        }
    }

    /// Optical vertical midpoint relative to baseline using cap height (`"H"`).
    fn cap_mid_rel_base(&mut self, size: f32, role: FontRole) -> i32 {
        if let Some((_, y0, _, y1)) = self.ink_bounds("H", size, role) {
            (y0 + y1) / 2
        } else {
            let (asc, desc, _) = self.text.line_metrics(size, self.s, role);
            -(asc - desc) / 2
        }
    }

    /// Width of `t` in logical pixels.
    pub fn text_w(&mut self, t: &str, size: f32, bold: bool) -> f32 {
        self.text.measure_width(t, size, self.s, Self::role(bold)) as f32 / self.s
    }

    pub fn mono_w(&mut self, t: &str, size: f32) -> f32 {
        self.text.measure_width(t, size, self.s, FontRole::Mono) as f32 / self.s
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(&mut self, x: f32, cy: f32, t: &str, size: f32, role: FontRole, c: Rgb, max_w: f32) -> f32 {
        if t.is_empty() {
            return 0.0;
        }
        if let Some((y0, y1)) = self.clip_y {
            if cy < y0 as f32 || cy > y1 as f32 {
                return 0.0;
            }
        }
        let cap_mid = self.cap_mid_rel_base(size, role);
        let base = (cy * self.s).round() as i32 - cap_mid;
        let ox = (x * self.s).round() as i32;
        let maxp = ((max_w * self.s).round() as i32).max(1);
        let s = self.text.elide_right(t, maxp, size, self.s, role);
        let clip = ox + maxp + 1;
        let w = self.surf.draw_text(self.text, ox, base, clip, &s, size, self.s, role, c);
        w as f32 / self.s
    }

    /// Text optically centred on `cy` (via cap-height ink bounds), elided to `max_w`.
    #[allow(clippy::too_many_arguments)]
    pub fn text(&mut self, x: f32, cy: f32, t: &str, size: f32, bold: bool, c: Rgb, max_w: f32) -> f32 {
        self.draw(x, cy, t, size, Self::role(bold), c, max_w)
    }

    /// Text vertically centred on `cy`, hard-clipped to `max_w` without ellipsis (for active inputs).
    #[allow(clippy::too_many_arguments)]
    pub fn text_clipped(&mut self, x: f32, cy: f32, t: &str, size: f32, bold: bool, c: Rgb, max_w: f32) -> f32 {
        if t.is_empty() {
            return 0.0;
        }
        if let Some((y0, y1)) = self.clip_y {
            if cy < y0 as f32 || cy > y1 as f32 {
                return 0.0;
            }
        }
        let role = Self::role(bold);
        let cap_mid = self.cap_mid_rel_base(size, role);
        let base = (cy * self.s).round() as i32 - cap_mid;
        let ox = (x * self.s).round() as i32;
        let maxp = ((max_w * self.s).round() as i32).max(1);
        let clip = ox + maxp + 1;
        let w = self.surf.draw_text(self.text, ox, base, clip, t, size, self.s, role, c);
        w as f32 / self.s
    }

    pub fn mono(&mut self, x: f32, cy: f32, t: &str, size: f32, c: Rgb, max_w: f32) -> f32 {
        self.draw(x, cy, t, size, FontRole::Mono, c, max_w)
    }

    /// Text centred in `r` with inner horizontal padding and optical cap-height baseline alignment.
    pub fn text_center(&mut self, r: Rect, t: &str, size: f32, bold: bool, c: Rgb) {
        let pad = 8.0_f32.min((r.w as f32 * 0.15).max(0.0));
        self.text_center_pad(r, t, size, bold, c, pad);
    }

    /// Text centred in `r` with explicit horizontal padding `pad` and symmetric ink-X / cap-Y centering.
    pub fn text_center_pad(&mut self, r: Rect, t: &str, size: f32, bold: bool, c: Rgb, pad: f32) {
        if t.is_empty() {
            return;
        }
        let (rx, ry, rw, rh) = self.phys(r.x, r.y, r.w, r.h);
        let p = (pad.max(0.0).min((r.w as f32 * 0.4).max(0.0)) * self.s).round() as i32;
        let avail_p = (rw - p * 2).max(1);
        let role = Self::role(bold);
        let s = self.text.elide_right(t, avail_p, size, self.s, role);
        let cap_mid = self.cap_mid_rel_base(size, role);
        let base = ry + rh / 2 - cap_mid;
        let ox = if let Some((ix0, _, ix1, _)) = self.ink_bounds(&s, size, role) {
            let ink_w = ix1 - ix0;
            let target_x0 = rx + p + (avail_p - ink_w) / 2;
            (target_x0 - ix0).max(rx + p)
        } else {
            let w = self.text.measure_width(&s, size, self.s, role).min(avail_p);
            rx + p + (avail_p - w) / 2
        };
        let clip = rx + rw - p + 1;
        self.surf.draw_text(self.text, ox, base, clip, &s, size, self.s, role, c);
    }

    /// Center `t` inside `r` using the exact rendered glyph ink bounding box in BOTH X and Y
    /// (`|top_gap - bot_gap| <= 1 px` at 200% — ideal for badges `en/uk/SATA/EFI/Dry run`, step `1..6`, `!`).
    pub fn text_center_ink(&mut self, r: Rect, t: &str, size: f32, bold: bool, c: Rgb, pad: f32) {
        if t.is_empty() {
            return;
        }
        let (rx, ry, rw, rh) = self.phys(r.x, r.y, r.w, r.h);
        let p = (pad.max(0.0).min((r.w as f32 * 0.4).max(0.0)) * self.s).round() as i32;
        let avail_p = (rw - p * 2).max(1);
        let role = Self::role(bold);
        let s = self.text.elide_right(t, avail_p, size, self.s, role);
        let (ox, base) = if let Some((ix0, iy0, ix1, iy1)) = self.ink_bounds(&s, size, role) {
            let ink_w = ix1 - ix0;
            let ink_h = iy1 - iy0;
            let target_x0 = rx + p + (avail_p - ink_w) / 2;
            let target_y0 = ry + (rh - ink_h) / 2;
            ((target_x0 - ix0).max(rx + p), target_y0 - iy0)
        } else {
            let cap_mid = self.cap_mid_rel_base(size, role);
            let w = self.text.measure_width(&s, size, self.s, role).min(avail_p);
            (rx + p + (avail_p - w) / 2, ry + rh / 2 - cap_mid)
        };
        let clip = rx + rw - p + 1;
        self.surf.draw_text(self.text, ox, base, clip, &s, size, self.s, role, c);
    }

    /// Right-aligned text ending at `right`.
    pub fn text_right(&mut self, right: f32, cy: f32, t: &str, size: f32, bold: bool, c: Rgb) -> f32 {
        let w = self.text_w(t, size, bold);
        self.text(right - w, cy, t, size, bold, c, w + 2.0);
        w
    }

    /// Right-aligned text ending at `right`, bounded to `max_w` so it never collides to the left.
    #[allow(clippy::too_many_arguments)]
    pub fn text_right_max(&mut self, right: f32, cy: f32, t: &str, size: f32, bold: bool, c: Rgb, max_w: f32) -> f32 {
        let cap = max_w.max(1.0);
        let w = self.text_w(t, size, bold).min(cap);
        self.text(right - w, cy, t, size, bold, c, cap);
        w
    }

    fn role_w(&mut self, t: &str, size: f32, role: FontRole) -> f32 {
        self.text.measure_width(t, size, self.s, role) as f32 / self.s
    }

    /// Push a single unspaced token that exceeds `max_w`, breaking cleanly at UTF-8 char boundaries
    /// so long paths (`/tmp/...`), UUIDs, and CJK/Thai text never truncate.
    fn push_long_token(&mut self, token: &str, size: f32, role: FontRole, max_w: f32, lines: &mut Vec<String>, cur: &mut String) {
        for ch in token.chars() {
            let prev_len = cur.len();
            cur.push(ch);
            if prev_len > 0 && self.role_w(cur, size, role) > max_w {
                cur.truncate(prev_len);
                lines.push(std::mem::take(cur));
                cur.push(ch);
            }
        }
    }

    fn wrap_role(&mut self, t: &str, size: f32, role: FontRole, max_w: f32) -> Vec<String> {
        let max_w = max_w.max(1.0);
        if !t.contains('\n') && self.role_w(t, size, role) <= max_w {
            return vec![t.to_string()];
        }
        let mut lines = Vec::new();
        for para in t.split('\n') {
            let mut cur = String::new();
            for word in para.split(' ') {
                if cur.is_empty() {
                    if self.role_w(word, size, role) <= max_w {
                        cur.push_str(word);
                    } else {
                        self.push_long_token(word, size, role, max_w, &mut lines, &mut cur);
                    }
                } else {
                    let cand = format!("{cur} {word}");
                    if self.role_w(&cand, size, role) <= max_w {
                        cur = cand;
                    } else {
                        lines.push(std::mem::take(&mut cur));
                        if self.role_w(word, size, role) <= max_w {
                            cur.push_str(word);
                        } else {
                            self.push_long_token(word, size, role, max_w, &mut lines, &mut cur);
                        }
                    }
                }
            }
            lines.push(cur);
        }
        lines
    }

    /// Word-wrap `t` to `max_w`, breaking oversized unspaced tokens (paths, UUIDs, CJK) at char boundaries.
    pub fn wrap(&mut self, t: &str, size: f32, bold: bool, max_w: f32) -> Vec<String> {
        self.wrap_role(t, size, Self::role(bold), max_w)
    }

    /// Monospace wrap `t` to `max_w` (for install logs), breaking long unspaced tokens cleanly.
    pub fn wrap_mono(&mut self, t: &str, size: f32, max_w: f32) -> Vec<String> {
        self.wrap_role(t, size, FontRole::Mono, max_w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_long_paths_and_cjk_without_truncation() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut surf = ShmSurface::new_offscreen(400, 100);
        let mut p = Painter {
            surf: &mut surf,
            text: &mut text,
            s: 1.0,
            pal: Palette::new(false),
            modern: true,
            pointer: None,
            pressed: None,
            clip_y: None,
        };
        let path = "/tmp/nfua-setup-root-0123456789abcdef/usr/lib/firmware/nvidia/595.45.04/gsp_tu10x.bin";
        let max_w = 180.0;
        let lines = p.wrap(path, 12.0, false, max_w);
        assert!(lines.len() >= 3, "long path should wrap across multiple lines, got {lines:?}");
        assert_eq!(lines.concat(), path, "every character of the path must be preserved");
        for l in &lines {
            assert!(p.text_w(l, 12.0, false) <= max_w + 1.0, "wrapped line {l:?} exceeds max_w={max_w}");
        }

        let prefixed = format!("Failed to write {path}");
        let lines2 = p.wrap(&prefixed, 12.0, false, max_w);
        assert!(lines2.len() >= 4, "prefixed long path should wrap cleanly: {lines2:?}");
        assert!(lines2.join(" ").contains("gsp_tu10x.bin") || lines2.concat().contains("gsp_tu10x.bin"));

        let cjk = "これはスペースを含まない長い日本語のエラーメッセージで文字境界で折り返されます";
        let cjk_lines = p.wrap(cjk, 12.0, false, 120.0);
        assert!(cjk_lines.len() >= 2, "unspaced CJK text must wrap across lines: {cjk_lines:?}");
        assert_eq!(cjk_lines.concat(), cjk, "every CJK character must be preserved");
    }

    #[test]
    fn optical_ink_centering_within_1px_at_200_percent() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let s = 2.0f32;
        let pal = Palette::new(false);
        for (lbl, r, sz, bold) in [
            ("1", Rect::new(26, 10, 24, 24), 12.5, true),
            ("en", Rect::new(10, 10, 34, 20), 11.0, true),
            ("EFI", Rect::new(10, 10, 38, 18), 10.5, true),
            ("NVMe", Rect::new(10, 10, 52, 20), 11.0, true),
            ("Dry run", Rect::new(10, 10, 140, 26), 11.5, true),
        ] {
            let mut surf = ShmSurface::new_offscreen(400, 120);
            surf.clear(pal.card);
            {
                let mut p = Painter {
                    surf: &mut surf,
                    text: &mut text,
                    s,
                    pal,
                    modern: true,
                    pointer: None,
                    pressed: None,
                    clip_y: None,
                };
                p.text_center_ink(r, lbl, sz, bold, pal.text, 4.0);
            }
            let (rx, ry, rw, rh) = ((r.x as f32 * s).round() as usize, (r.y as f32 * s).round() as usize, (r.w as f32 * s).round() as usize, (r.h as f32 * s).round() as usize);
            let stride = surf.width() as usize;
            let buf = surf.pixels();
            let mut min_y = usize::MAX;
            let mut max_y = 0usize;
            for py in ry..(ry + rh) {
                for px in rx..(rx + rw) {
                    let o = (py * stride + px) * 4;
                    if (buf[o + 2], buf[o + 1], buf[o]) != pal.card {
                        min_y = min_y.min(py);
                        max_y = max_y.max(py);
                    }
                }
            }
            assert!(min_y <= max_y, "no ink drawn for {lbl:?}");
            let top_gap = min_y - ry;
            let bot_gap = (ry + rh - 1) - max_y;
            assert!(
                top_gap.abs_diff(bot_gap) <= 1,
                "{lbl:?}: top_gap={top_gap} vs bot_gap={bot_gap} (> 1 px at 200%)"
            );
        }
    }
}
