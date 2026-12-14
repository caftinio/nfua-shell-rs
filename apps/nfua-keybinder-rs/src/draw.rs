//! Crisp 2D anti-aliased software rasterizer directly on `ShmSurface` BGRA32 buffers.
//! Supports rounded rects, vertical gradients, diagonal banded triangle fills, neon glow lines,
//! circles, and alpha blending — zero compositor dependency and zero flicker.

use nfua_common_rs::shm_surface::ShmSurface;

#[derive(Debug, Clone, Copy, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub fn adjusted(self, dx0: f32, dy0: f32, dx1: f32, dy1: f32) -> Self {
        Self {
            x: self.x + dx0,
            y: self.y + dy0,
            w: (self.w - dx0 + dx1).max(0.0),
            h: (self.h - dy0 + dy1).max(0.0),
        }
    }

    /// Edge-snapped `(x0, y0, w, h)` in physical pixels so adjacent fractional-scale
    /// rectangles share exact pixel edges with zero 1 px seams.
    pub fn snap_edges(self) -> (i32, i32, i32, i32) {
        let x0 = self.x.round() as i32;
        let y0 = self.y.round() as i32;
        let x1 = self.right().round() as i32;
        let y1 = self.bottom().round() as i32;
        (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }
}

#[inline]
fn blend_px(buf: &mut [u8], off: usize, rgb: (u8, u8, u8), alpha: u8) {
    if alpha == 0 {
        return;
    }
    if alpha == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
    buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
    buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
    buf[off + 3] = 255;
}

/// Signed distance to a rounded rectangle (negative inside, positive outside).
#[inline]
fn rrect_sdf(px: f32, py: f32, r: RectF, rad: f32) -> f32 {
    let cx = r.x + r.w * 0.5;
    let cy = r.y + r.h * 0.5;
    let hx = r.w * 0.5;
    let hy = r.h * 0.5;
    let rr = rad.min(hx).min(hy).max(0.0);
    let qx = (px - cx).abs() - (hx - rr);
    let qy = (py - cy).abs() - (hy - rr);
    let out_d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_d = qx.max(qy).min(0.0);
    out_d + in_d - rr
}

#[inline]
fn cov_from_sdf(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

pub fn fill_rrect(surf: &mut ShmSurface, r: RectF, rad: f32, rgb: (u8, u8, u8), alpha: u8) {
    if alpha == 0 || r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = (r.x.floor() as i32 - 1).max(0);
    let y0 = (r.y.floor() as i32 - 1).max(0);
    let x1 = (r.right().ceil() as i32 + 1).min(bw);
    let y1 = (r.bottom().ceil() as i32 + 1).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let a_f = alpha as f32;
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let cov = cov_from_sdf(rrect_sdf(fx, fy, r, rad));
            if cov > 0.0 {
                let a = (cov * a_f + 0.5) as u8;
                blend_px(buf, (row + px as usize) * 4, rgb, a);
            }
        }
    }
}

pub fn fill_rrect_vgrad(
    surf: &mut ShmSurface,
    r: RectF,
    rad: f32,
    top_rgb: (u8, u8, u8),
    bot_rgb: (u8, u8, u8),
    alpha: u8,
) {
    if alpha == 0 || r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = (r.x.floor() as i32 - 1).max(0);
    let y0 = (r.y.floor() as i32 - 1).max(0);
    let x1 = (r.right().ceil() as i32 + 1).min(bw);
    let y1 = (r.bottom().ceil() as i32 + 1).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let a_f = alpha as f32;
    let inv_h = 1.0 / r.h.max(1.0);
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let t = ((fy - r.y) * inv_h).clamp(0.0, 1.0);
        let rgb = (
            (top_rgb.0 as f32 * (1.0 - t) + bot_rgb.0 as f32 * t + 0.5) as u8,
            (top_rgb.1 as f32 * (1.0 - t) + bot_rgb.1 as f32 * t + 0.5) as u8,
            (top_rgb.2 as f32 * (1.0 - t) + bot_rgb.2 as f32 * t + 0.5) as u8,
        );
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let cov = cov_from_sdf(rrect_sdf(fx, fy, r, rad));
            if cov > 0.0 {
                let a = (cov * a_f + 0.5) as u8;
                blend_px(buf, (row + px as usize) * 4, rgb, a);
            }
        }
    }
}

pub fn stroke_rrect(
    surf: &mut ShmSurface,
    r: RectF,
    rad: f32,
    width: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if alpha == 0 || width <= 0.0 || r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    let half = width * 0.5;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let margin = half.ceil() as i32 + 2;
    let x0 = (r.x.floor() as i32 - margin).max(0);
    let y0 = (r.y.floor() as i32 - margin).max(0);
    let x1 = (r.right().ceil() as i32 + margin).min(bw);
    let y1 = (r.bottom().ceil() as i32 + margin).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let a_f = alpha as f32;
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let d = rrect_sdf(fx, fy, r, rad).abs() - half;
            let cov = cov_from_sdf(d);
            if cov > 0.0 {
                let a = (cov * a_f + 0.5) as u8;
                blend_px(buf, (row + px as usize) * 4, rgb, a);
            }
        }
    }
}

/// Fill the lower-right diagonal triangle of rounded rect `r`, banded by `(rgb, weight)`.
/// Matches Qt's `QLinearGradient(bottomRight, center)` clipped to lower-right triangle & rounded rect.
pub fn fill_rrect_diag_bands(
    surf: &mut ShmSurface,
    r: RectF,
    rad: f32,
    bands: &[((u8, u8, u8), usize)],
    alpha: u8,
) {
    if bands.is_empty() || alpha == 0 || r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    let total: usize = bands.iter().map(|(_, n)| *n).sum();
    if total == 0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = (r.x.floor() as i32).max(0);
    let y0 = (r.y.floor() as i32).max(0);
    let x1 = (r.right().ceil() as i32).min(bw);
    let y1 = (r.bottom().ceil() as i32).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    // Diagonal from bottom-left (r.x, r.bottom) to top-right (r.right, r.y).
    // Vector along diagonal: (r.w, -r.h). Inward normal toward bottom-right: (r.h, r.w).
    let diag_len = (r.w * r.w + r.h * r.h).sqrt().max(1.0);
    let br_x = r.right();
    let br_y = r.bottom();
    let vx = -r.w * 0.5;
    let vy = -r.h * 0.5;
    let v_len2 = (vx * vx + vy * vy).max(1.0);

    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let a_f = alpha as f32;
    let total_f = total as f32;

    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            // Signed distance from diagonal toward lower-right (>0 inside lower-right triangle)
            let d_diag = ((fx - r.x) * r.h + (fy - br_y) * r.w) / diag_len;
            let tri_cov = (d_diag + 0.5).clamp(0.0, 1.0);
            if tri_cov <= 0.0 {
                continue;
            }
            let rr_cov = cov_from_sdf(rrect_sdf(fx, fy, r, rad));
            if rr_cov <= 0.0 {
                continue;
            }
            let cov = tri_cov.min(rr_cov);
            // Gradient coordinate t in [0, 1] from bottomRight to center
            let t = (((fx - br_x) * vx + (fy - br_y) * vy) / v_len2).clamp(0.0, 0.9999);
            let mut acc = 0.0f32;
            let mut col = bands[0].0;
            for &(c, cnt) in bands {
                acc += cnt as f32 / total_f;
                if t < acc {
                    col = c;
                    break;
                }
            }
            let a = (cov * a_f + 0.5) as u8;
            blend_px(buf, (row + px as usize) * 4, col, a);
        }
    }
}

/// Fill a small bottom-right corner triangle of side `s` clipped to rounded rect `r`.
pub fn fill_rrect_corner_tri(
    surf: &mut ShmSurface,
    r: RectF,
    rad: f32,
    side: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if side <= 0.5 || alpha == 0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let br_x = r.right();
    let br_y = r.bottom();
    let x0 = ((br_x - side).floor() as i32 - 1).max(0);
    let y0 = ((br_y - side).floor() as i32 - 1).max(0);
    let x1 = (br_x.ceil() as i32 + 1).min(bw);
    let y1 = (br_y.ceil() as i32 + 1).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let a_f = alpha as f32;
    let inv_s2 = 1.0 / std::f32::consts::SQRT_2;
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            // Inside triangle if (fx - (br_x - side)) + (fy - br_y) >= 0 -> fx + fy >= br_x + br_y - side
            let d = (fx + fy - (br_x + br_y - side)) * inv_s2;
            let tri_cov = (d + 0.5).clamp(0.0, 1.0);
            if tri_cov <= 0.0 {
                continue;
            }
            let rr_cov = cov_from_sdf(rrect_sdf(fx, fy, r, rad));
            if rr_cov <= 0.0 {
                continue;
            }
            let a = (tri_cov.min(rr_cov) * a_f + 0.5) as u8;
            blend_px(buf, (row + px as usize) * 4, rgb, a);
        }
    }
}

/// Anti-aliased line segment with round caps (matches `QPen(..., Qt.PenCapStyle.RoundCap)`).
#[allow(clippy::too_many_arguments)]
pub fn draw_aa_line(
    surf: &mut ShmSurface,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    width: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if alpha == 0 || width <= 0.0 {
        return;
    }
    let half = width * 0.5;
    let margin = half.ceil() as i32 + 2;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = (ax.min(bx).floor() as i32 - margin).max(0);
    let y0 = (ay.min(by).floor() as i32 - margin).max(0);
    let x1 = (ax.max(bx).ceil() as i32 + margin).min(bw);
    let y1 = (ay.max(by).ceil() as i32 + margin).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = (dx * dx + dy * dy).max(1e-6);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let a_f = alpha as f32;
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let t = (((fx - ax) * dx + (fy - ay) * dy) / len2).clamp(0.0, 1.0);
            let cx = ax + t * dx;
            let cy = ay + t * dy;
            let dist = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() - half;
            let cov = cov_from_sdf(dist);
            if cov > 0.0 {
                let a = (cov * a_f + 0.5) as u8;
                blend_px(buf, (row + px as usize) * 4, rgb, a);
            }
        }
    }
}

pub fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: (u8, u8, u8), alpha: u8) {
    if radius <= 0.0 || alpha == 0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let m = radius.ceil() as i32 + 2;
    let x0 = (cx.floor() as i32 - m).max(0);
    let y0 = (cy.floor() as i32 - m).max(0);
    let x1 = (cx.ceil() as i32 + m).min(bw);
    let y1 = (cy.ceil() as i32 + m).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let a_f = alpha as f32;
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let dist = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() - radius;
            let cov = cov_from_sdf(dist);
            if cov > 0.0 {
                let a = (cov * a_f + 0.5) as u8;
                blend_px(buf, (row + px as usize) * 4, rgb, a);
            }
        }
    }
}

pub fn stroke_circle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    width: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if radius <= 0.0 || width <= 0.0 || alpha == 0 {
        return;
    }
    let half = width * 0.5;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let m = (radius + half).ceil() as i32 + 2;
    let x0 = (cx.floor() as i32 - m).max(0);
    let y0 = (cy.floor() as i32 - m).max(0);
    let x1 = (cx.ceil() as i32 + m).min(bw);
    let y1 = (cy.ceil() as i32 + m).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let a_f = alpha as f32;
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let dist = (((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() - radius).abs() - half;
            let cov = cov_from_sdf(dist);
            if cov > 0.0 {
                let a = (cov * a_f + 0.5) as u8;
                blend_px(buf, (row + px as usize) * 4, rgb, a);
            }
        }
    }
}
