//! Crisp vector/pixel icons for Registry Editor drawn directly onto `ShmSurface`
//! at 100%-400% HiDPI scale, matching `icons.py` 1:1.

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

fn set_pixel_blended(surf: &mut ShmSurface, x: i32, y: i32, rgb: (u8, u8, u8), alpha: u8) {
    if alpha == 0 {
        return;
    }
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    let px = surf.pixels_mut();
    if idx + 3 >= px.len() {
        return;
    }
    if alpha == 255 {
        px[idx] = rgb.2;
        px[idx + 1] = rgb.1;
        px[idx + 2] = rgb.0;
        px[idx + 3] = 255;
    } else {
        let a = alpha as u32;
        let inv = 255 - a;
        px[idx] = ((rgb.2 as u32 * a + px[idx] as u32 * inv) / 255) as u8;
        px[idx + 1] = ((rgb.1 as u32 * a + px[idx + 1] as u32 * inv) / 255) as u8;
        px[idx + 2] = ((rgb.0 as u32 * a + px[idx + 2] as u32 * inv) / 255) as u8;
        px[idx + 3] = 255;
    }
}

fn fill_polygon(surf: &mut ShmSurface, pts: &[(f32, f32)], rgb: (u8, u8, u8)) {
    if pts.len() < 3 {
        return;
    }
    let min_y = pts.iter().map(|p| p.1).fold(f32::INFINITY, f32::min).floor() as i32;
    let max_y = pts.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max).ceil() as i32;
    let mut xs = Vec::with_capacity(pts.len());
    for y in min_y..=max_y {
        let fy = y as f32 + 0.5;
        xs.clear();
        for i in 0..pts.len() {
            let (x1, y1) = pts[i];
            let (x2, y2) = pts[(i + 1) % pts.len()];
            if (y1 <= fy && y2 > fy) || (y2 <= fy && y1 > fy) {
                let t = (fy - y1) / (y2 - y1);
                xs.push(x1 + t * (x2 - x1));
            }
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for pair in xs.as_chunks::<2>().0 {
            let x0 = pair[0].floor() as i32;
            let x1 = pair[1].ceil() as i32;
            for x in x0..x1 {
                set_pixel_blended(surf, x, y, rgb, 255);
            }
        }
    }
}

fn draw_line(surf: &mut ShmSurface, x0: f32, y0: f32, x1: f32, y1: f32, thick: f32, rgb: (u8, u8, u8)) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;
    let rad = (thick * 0.5).max(0.5);
    let r_ceil = rad.ceil() as i32;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let cx = x0 + dx * t;
        let cy = y0 + dy * t;
        let ix = cx.round() as i32;
        let iy = cy.round() as i32;
        for oy in -r_ceil..=r_ceil {
            for ox in -r_ceil..=r_ceil {
                let px = (ix + ox) as f32 + 0.5;
                let py = (iy + oy) as f32 + 0.5;
                let dist = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                if dist <= rad + 0.35 {
                    let cov = ((rad + 0.35 - dist) / 0.7).clamp(0.0, 1.0);
                    set_pixel_blended(surf, ix + ox, iy + oy, rgb, (cov * 255.0).round() as u8);
                }
            }
        }
    }
}

fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, rgb: (u8, u8, u8)) {
    let x0 = (cx - r - 1.0).floor() as i32;
    let x1 = (cx + r + 1.0).ceil() as i32;
    let y0 = (cy - r - 1.0).floor() as i32;
    let y1 = (cy + r + 1.0).ceil() as i32;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = (((x as f32 + 0.5) - cx).powi(2) + ((y as f32 + 0.5) - cy).powi(2)).sqrt();
            if d <= r + 0.5 {
                let a = ((r + 0.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8;
                set_pixel_blended(surf, x, y, rgb, a);
            }
        }
    }
}

/// Draw the classic Computer monitor icon on a 16-unit grid scaled to `size` px.
pub fn draw_computer_icon(surf: &mut ShmSurface, ox: i32, oy: i32, size: i32) {
    let s = size as f32 / 16.0;
    let px = |v: f32| (v * s).round() as i32;
    let border = (0.7 * s).round().max(1.0) as i32;

    // Outer dark monitor bezel
    let bx = ox + px(1.5);
    let by = oy + px(2.5);
    let bw = px(13.0);
    let bh = px(8.5);
    surf.fill_rect(bx, by, bw, bh, (0x2f, 0x3a, 0x45));
    surf.stroke_rect(bx, by, bw, bh, border, (0x1d, 0x2a, 0x36));

    // Inner blue gradient screen (#8fd0fb -> #2c7fc8)
    let sx = ox + px(2.5);
    let sy = oy + px(3.5);
    let sw = px(11.0).max(1);
    let sh = px(6.5).max(1);
    for row in 0..sh {
        let t = if sh <= 1 {
            0.0
        } else {
            row as f32 / (sh - 1) as f32
        };
        let r = (0x8f as f32 * (1.0 - t) + 0x2c as f32 * t).round() as u8;
        let g = (0xd0 as f32 * (1.0 - t) + 0x7f as f32 * t).round() as u8;
        let b = (0xfb as f32 * (1.0 - t) + 0xc8 as f32 * t).round() as u8;
        surf.fill_rect(sx, sy + row, sw, 1, (r, g, b));
    }

    // Monitor neck & base (#8d97a1)
    let stand = (0x8d, 0x97, 0xa1);
    surf.fill_rect(ox + px(6.5), oy + px(11.0), px(3.0), px(1.6).max(1), stand);
    surf.fill_rect(ox + px(4.0), oy + px(12.6), px(8.0), px(1.2).max(1), stand);
}

/// Draw classic golden closed or open folder icon on a 16-unit grid scaled to `size` px.
pub fn draw_folder_icon(surf: &mut ShmSurface, ox: i32, oy: i32, size: i32, open: bool) {
    let s = size as f32 / 16.0;
    let p = |x: f32, y: f32| (ox as f32 + x * s, oy as f32 + y * s);
    let back = [
        p(1.0, 3.0),
        p(6.0, 3.0),
        p(7.5, 4.5),
        p(15.0, 4.5),
        p(15.0, 13.5),
        p(1.0, 13.5),
    ];
    fill_polygon(surf, &back, (0xe8, 0xb7, 0x40));
    let edge = (0xb8, 0x8a, 0x1c);
    let thick = (0.65 * s).max(1.0);
    for i in 0..back.len() {
        let a = back[i];
        let b = back[(i + 1) % back.len()];
        draw_line(surf, a.0, a.1, b.0, b.1, thick, edge);
    }

    if open {
        let flap = [p(3.0, 6.5), p(15.8, 6.5), p(14.0, 13.5), p(1.0, 13.5)];
        fill_polygon(surf, &flap, (0xff, 0xd9, 0x70));
        for i in 0..flap.len() {
            let a = flap[i];
            let b = flap[(i + 1) % flap.len()];
            draw_line(surf, a.0, a.1, b.0, b.1, thick, edge);
        }
    } else {
        let fx = ox + (1.0 * s).round() as i32;
        let fy = oy + (6.0 * s).round() as i32;
        let fw = (14.0 * s).round() as i32;
        let fh = (7.5 * s).round() as i32;
        surf.fill_rect(fx, fy, fw, fh, (0xff, 0xd3, 0x4f));
        surf.stroke_rect(fx, fy, fw, fh, thick.round() as i32, edge);
    }
}

/// Draw the classic value icon: red `"ab"` for strings or blue/green `"011"/"110"` for numbers.
pub fn draw_value_icon(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    ox: i32,
    oy: i32,
    size: i32,
    scale: f32,
    numeric: bool,
) {
    let s = size as f32 / 16.0;
    let border = s.round().max(1.0) as i32;
    let rx = ox + (0.5 * s).round() as i32;
    let ry = oy + (1.5 * s).round() as i32;
    let rw = (14.5 * s).round() as i32;
    let rh = (13.0 * s).round() as i32;
    surf.fill_rect(rx, ry, rw, rh, (0xff, 0xff, 0xff));
    surf.stroke_rect(rx, ry, rw, rh, border, (0x9a, 0x9a, 0x9a));

    if !numeric {
        let log_px = (9.5 * size as f32 / (16.0 * scale)).max(6.0);
        let tw = text.measure_width("ab", log_px, scale, FontRole::UiBold);
        let tx = rx + (rw - tw) / 2;
        let ty = text.optical_baseline_y(ry, rh, log_px, scale, FontRole::UiBold);
        surf.draw_text(text, tx, ty, rx + rw, "ab", log_px, scale, FontRole::UiBold, (0xc4, 0x16, 0x1c));
    } else {
        let log_px = (6.0 * size as f32 / (16.0 * scale)).max(5.0);
        let tw1 = text.measure_width("011", log_px, scale, FontRole::UiBold);
        let tw2 = text.measure_width("110", log_px, scale, FontRole::UiBold);
        let (asc, _desc, _lh) = text.line_metrics(log_px, scale, FontRole::UiBold);
        let ty1 = ry + (1.0 * s).round() as i32 + asc;
        let ty2 = ry + (6.6 * s).round() as i32 + asc;
        surf.draw_text(
            text,
            rx + (rw - tw1) / 2,
            ty1,
            rx + rw,
            "011",
            log_px,
            scale,
            FontRole::UiBold,
            (0x12, 0x60, 0xa8),
        );
        surf.draw_text(
            text,
            rx + (rw - tw2) / 2,
            ty2,
            rx + rw,
            "110",
            log_px,
            scale,
            FontRole::UiBold,
            (0x13, 0x8a, 0x5a),
        );
    }
}

/// Draw classic tree branch expander chevron (hollow right-triangle when closed,
/// filled bottom-right triangle when open), matching `app.py::Look::qss`.
pub fn draw_branch_chevron(
    surf: &mut ShmSurface,
    ox: i32,
    oy: i32,
    size: i32,
    open: bool,
    rgb: (u8, u8, u8),
) {
    let s = size as f32 / 16.0;
    let cx = ox as f32 + 8.0 * s;
    let cy = oy as f32 + 8.0 * s;
    if open {
        let pts = [
            (cx + 3.0 * s, cy - 3.0 * s),
            (cx + 3.0 * s, cy + 3.0 * s),
            (cx - 3.0 * s, cy + 3.0 * s),
        ];
        fill_polygon(surf, &pts, rgb);
    } else {
        let pts = [
            (cx - 2.0 * s, cy - 4.0 * s),
            (cx + 2.0 * s, cy),
            (cx - 2.0 * s, cy + 4.0 * s),
        ];
        let thick = (1.0 * s).max(1.0);
        for i in 0..3 {
            let a = pts[i];
            let b = pts[(i + 1) % 3];
            draw_line(surf, a.0, a.1, b.0, b.1, thick, rgb);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgIconKind {
    Info,
    Warning,
    Question,
    Error,
}

/// Draw a 32px-scaled message dialog icon (Info / Warning / Question / Error).
pub fn draw_msg_icon(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    ox: i32,
    oy: i32,
    size: i32,
    scale: f32,
    kind: MsgIconKind,
) {
    let cx = ox as f32 + size as f32 * 0.5;
    let cy = oy as f32 + size as f32 * 0.5;
    let r = size as f32 * 0.45;
    match kind {
        MsgIconKind::Error => {
            fill_circle(surf, cx, cy, r, (0xd1, 0x34, 0x38));
            let d = r * 0.45;
            let thick = (size as f32 * 0.11).max(2.0);
            draw_line(surf, cx - d, cy - d, cx + d, cy + d, thick, (255, 255, 255));
            draw_line(surf, cx + d, cy - d, cx - d, cy + d, thick, (255, 255, 255));
        }
        MsgIconKind::Warning => {
            let pts = [
                (cx, oy as f32 + size as f32 * 0.08),
                (ox as f32 + size as f32 * 0.94, oy as f32 + size as f32 * 0.90),
                (ox as f32 + size as f32 * 0.06, oy as f32 + size as f32 * 0.90),
            ];
            fill_polygon(surf, &pts, (0xf7, 0xc3, 0x25));
            let log_px = (size as f32 / scale) * 0.62;
            let tw = text.measure_width("!", log_px, scale, FontRole::UiBold);
            let (asc, _desc, lh) = text.line_metrics(log_px, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ox + (size - tw) / 2,
                oy + (size - lh) / 2 + asc + (size as f32 * 0.12) as i32,
                ox + size,
                "!",
                log_px,
                scale,
                FontRole::UiBold,
                (0x1f, 0x1f, 0x1f),
            );
        }
        MsgIconKind::Info | MsgIconKind::Question => {
            fill_circle(surf, cx, cy, r, (0x00, 0x78, 0xd7));
            let glyph = if kind == MsgIconKind::Info { "i" } else { "?" };
            let log_px = (size as f32 / scale) * 0.62;
            let tw = text.measure_width(glyph, log_px, scale, FontRole::UiBold);
            let (asc, _desc, lh) = text.line_metrics(log_px, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ox + (size - tw) / 2,
                oy + (size - lh) / 2 + asc,
                ox + size,
                glyph,
                log_px,
                scale,
                FontRole::UiBold,
                (255, 255, 255),
            );
        }
    }
}

/// Build an EWMH `_NET_WM_ICON` payload (32x32 ARGB) with the strict 90° sharp-corner
/// 3×3 NFUA square emblem (`#2b9df4` outer squares + `#ffd60a` center square).
pub fn build_wm_icon_argb() -> Vec<u32> {
    let sz: u32 = 32;
    let mut out = Vec::with_capacity((2 + sz * sz) as usize);
    out.push(sz);
    out.push(sz);
    let pad = 2u32;
    let gap = 2u32;
    let cell = (sz - 2 * pad - 2 * gap) / 3; // 8px per square, strict 90 deg corners
    for y in 0..sz {
        for x in 0..sz {
            let mut px = 0x0000_0000u32;
            if x >= pad && y >= pad {
                let rx = x - pad;
                let ry = y - pad;
                let stride = cell + gap;
                let col = rx / stride;
                let row = ry / stride;
                if col < 3 && row < 3 && (rx % stride) < cell && (ry % stride) < cell {
                    px = if col == 1 && row == 1 {
                        0xFFFF_D60A // #ffd60a center
                    } else {
                        0xFF2B_9DF4 // #2b9df4 outer
                    };
                }
            }
            out.push(px);
        }
    }
    out
}
