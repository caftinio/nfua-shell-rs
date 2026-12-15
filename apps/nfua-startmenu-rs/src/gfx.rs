//! 200% HiDPI crisp CPU drawing primitives, icons, 2x2 folder previews, vector glyphs,
//! user avatar, and compositor-off X11 SHAPE rounded-corner mask.

use std::path::PathBuf;

use nfua_common_rs::icon_loader::{self, IconPixmap};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{Rectangle, Window};
use x11rb::rust_connection::RustConnection;

use crate::catalog::{FileKind, IconCache, NfuaOsLink, Rgb};
use crate::settings::home_dir;

pub fn blend_rgb(fg: Rgb, bg: Rgb, a: f32) -> Rgb {
    (
        (fg.0 as f32 * a + bg.0 as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8,
        (fg.1 as f32 * a + bg.1 as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8,
        (fg.2 as f32 * a + bg.2 as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_centered_v(
    surf: &mut ShmSurface,
    eng: &mut Option<TextEngine>,
    x: i32,
    box_y: i32,
    box_h: i32,
    max_x: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) {
    if let Some(ref mut e) = eng {
        let baseline = e.optical_baseline_y(box_y, box_h, logical_px, scale, role);
        let elided = e.elide_right(text, (max_x - x).max(16), logical_px, scale, role);
        surf.draw_text(e, x, baseline, max_x, &elided, logical_px, scale, role, color);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_centered_hv(
    surf: &mut ShmSurface,
    eng: &mut Option<TextEngine>,
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) {
    if let Some(ref mut e) = eng {
        let elided = e.elide_right(text, (bw - 4).max(12), logical_px, scale, role);
        let tw = e.measure_width(&elided, logical_px, scale, role);
        let tx = bx + (bw - tw) / 2;
        let baseline = e.optical_baseline_y(by, bh, logical_px, scale, role);
        surf.draw_text(e, tx, baseline, bx + bw, &elided, logical_px, scale, role, color);
    }
}

/// Recorded device-pixel geometry of the rendered search input text, used for exact mouse
/// click & drag character hit-testing across both Classic and Modern Start Menu layouts.
#[derive(Debug, Clone, Copy, Default)]
pub struct SearchTextMetrics {
    pub text_x: i32,
    pub scroll_x: i32,
    pub logical_px: f32,
}

/// Map a window-local pointer X coordinate (`mx`) to the exact nearest character boundary
/// inside `text` using live font width measurement.
pub fn search_char_index_at_x(
    text: &str,
    eng: &mut Option<TextEngine>,
    metrics: &SearchTextMetrics,
    scale: f32,
    mx: i32,
) -> usize {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return 0;
    }
    let rel_x = mx - metrics.text_x + metrics.scroll_x;
    if rel_x <= 0 {
        return 0;
    }
    let Some(ref mut e) = eng else {
        // Fallback approximation if TextEngine is not initialized (e.g. unit test without font)
        let avg_w = ((metrics.logical_px.max(10.0) * 0.55) * scale).max(4.0);
        return ((rel_x as f32 / avg_w).round() as usize).min(chars.len());
    };
    let mut prev_w = 0i32;
    let mut prefix = String::with_capacity(text.len());
    for (i, &ch) in chars.iter().enumerate() {
        prefix.push(ch);
        let cur_w = e.measure_width(&prefix, metrics.logical_px, scale, FontRole::UiRegular);
        let mid = prev_w + (cur_w - prev_w) / 2;
        if rel_x < mid {
            return i;
        }
        prev_w = cur_w;
    }
    chars.len()
}

/// Draw single-line search input text with crisp accent selection highlight (high-contrast ink)
/// and exact caret position. Returns the horizontal scroll offset (`scroll_x`) in device pixels.
#[allow(clippy::too_many_arguments)]
pub fn draw_search_input_text(
    surf: &mut ShmSurface,
    eng: &mut Option<TextEngine>,
    x: i32,
    box_y: i32,
    box_h: i32,
    max_x: i32,
    query: &str,
    placeholder: &str,
    cursor: usize,
    sel_range: Option<(usize, usize)>,
    logical_px: f32,
    scale: f32,
    text_color: Rgb,
    placeholder_color: Rgb,
    accent: Rgb,
    show_caret: bool,
    caret_inset_log: i32,
) -> i32 {
    let p = |v: i32| ((v as f32) * scale).round() as i32;
    if query.is_empty() {
        draw_text_centered_v(
            surf,
            eng,
            x,
            box_y,
            box_h,
            max_x,
            placeholder,
            logical_px,
            scale,
            FontRole::UiRegular,
            placeholder_color,
        );
        if show_caret {
            let cw = p(1).clamp(1, 2);
            let (cy0, ch) = if let Some(ref mut e) = eng {
                let by = e.optical_baseline_y(box_y, box_h, logical_px, scale, FontRole::UiRegular);
                let cap_h = e.cap_height_phys(logical_px, scale, FontRole::UiRegular);
                nfua_common_rs::text::caret_rect(by, cap_h)
            } else {
                (box_y + p(caret_inset_log), (box_h - p(caret_inset_log * 2)).max(p(10)))
            };
            let gap = p(2).max(2);
            surf.fill_rect(x - cw - gap, cy0, cw, ch, text_color);
        }
        return 0;
    }

    let chars: Vec<char> = query.chars().collect();
    let len = chars.len();
    let cur = cursor.min(len);
    let sel = sel_range
        .map(|(a, b)| (a.min(len), b.min(len)))
        .filter(|(a, b)| a < b);

    if let Some(ref mut e) = eng {
        let avail_w = (max_x - x).max(16);
        let full_w = e.measure_width(query, logical_px, scale, FontRole::UiRegular);
        let prefix_cur: String = chars[..cur].iter().collect();
        let cur_w = e.measure_width(&prefix_cur, logical_px, scale, FontRole::UiRegular);
        let scroll_x = if full_w > avail_w {
            (cur_w - avail_w + p(4)).max(0)
        } else {
            0
        };
        let baseline = e.optical_baseline_y(box_y, box_h, logical_px, scale, FontRole::UiRegular);
        let cap_h = e.cap_height_phys(logical_px, scale, FontRole::UiRegular);
        let (caret_y0, caret_ch) = nfua_common_rs::text::caret_rect(baseline, cap_h);

        if let Some((a, b)) = sel {
            let pre: String = chars[..a].iter().collect();
            let mid: String = chars[a..b].iter().collect();
            let post: String = chars[b..].iter().collect();
            let aw = e.measure_width(&pre, logical_px, scale, FontRole::UiRegular);
            let bw = e.measure_width(
                &chars[..b].iter().collect::<String>(),
                logical_px,
                scale,
                FontRole::UiRegular,
            );
            let sx0 = (x + aw - scroll_x).max(x);
            let sx1 = (x + bw - scroll_x).min(max_x);
            let sel_ink = theme::ensure_visible_on_bg(theme::contrast_ink(accent), accent, 4.5);
            if sx1 > sx0 {
                let hy0 = box_y + p((caret_inset_log - 2).max(2));
                let hh = (box_h - p((caret_inset_log - 2).max(2) * 2)).max(p(12));
                surf.fill_rect(sx0, hy0, sx1 - sx0, hh, accent);
            }
            if !pre.is_empty() && sx0 > x {
                surf.draw_text(
                    e,
                    x - scroll_x,
                    baseline,
                    sx0,
                    &pre,
                    logical_px,
                    scale,
                    FontRole::UiRegular,
                    text_color,
                );
            }
            if !mid.is_empty() && sx1 > sx0 {
                surf.draw_text(
                    e,
                    x + aw - scroll_x,
                    baseline,
                    sx1,
                    &mid,
                    logical_px,
                    scale,
                    FontRole::UiRegular,
                    sel_ink,
                );
            }
            if !post.is_empty() && max_x > sx1 {
                surf.draw_text(
                    e,
                    x + bw - scroll_x,
                    baseline,
                    max_x,
                    &post,
                    logical_px,
                    scale,
                    FontRole::UiRegular,
                    text_color,
                );
            }
            if show_caret {
                let cw = p(1).clamp(1, 2);
                let cx = (x + cur_w - scroll_x).clamp(x, (max_x - cw).max(x));
                let caret_col = if cx >= sx0 && cx < sx1 { sel_ink } else { text_color };
                surf.fill_rect(cx, caret_y0, cw, caret_ch, caret_col);
            }
        } else {
            surf.draw_text(
                e,
                x - scroll_x,
                baseline,
                max_x,
                query,
                logical_px,
                scale,
                FontRole::UiRegular,
                text_color,
            );
            if show_caret {
                let cw = p(1).clamp(1, 2);
                let cx = (x + cur_w - scroll_x).clamp(x, (max_x - cw).max(x));
                surf.fill_rect(cx, caret_y0, cw, caret_ch, text_color);
            }
        }
        return scroll_x;
    }
    0
}

/// Split text cleanly into at most 2 lines with right-elision on line 2 (matching `modern_view._elide_two_lines`).
pub fn elide_two_lines(
    eng: &mut TextEngine,
    text: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return vec![String::new()];
    }
    if eng.measure_width(text, logical_px, scale, role) <= max_w {
        return vec![text.to_string()];
    }
    let mut line1 = String::new();
    let mut idx = 0usize;
    while idx < words.len() {
        let cand = if line1.is_empty() {
            words[idx].to_string()
        } else {
            format!("{line1} {}", words[idx])
        };
        if eng.measure_width(&cand, logical_px, scale, role) <= max_w {
            line1 = cand;
            idx += 1;
        } else {
            break;
        }
    }
    let rem = if line1.is_empty() {
        let chars: Vec<char> = text.chars().collect();
        let mut cut = 1usize;
        while cut < chars.len() {
            let sub: String = chars[..=cut].iter().collect();
            if eng.measure_width(&sub, logical_px, scale, role) <= max_w {
                cut += 1;
            } else {
                break;
            }
        }
        line1 = chars[..cut].iter().collect();
        chars[cut..].iter().collect::<String>().trim().to_string()
    } else {
        words[idx..].join(" ")
    };
    if rem.is_empty() {
        return vec![line1];
    }
    let line2 = eng.elide_right(&rem, max_w, logical_px, scale, role);
    vec![line1, line2]
}

pub fn blit_rgba_on_surface(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    rgba: &[u8],
) {
    let sw = surface.width() as i32;
    let sh = surface.height() as i32;
    let dst = surface.pixels_mut();
    for iy in 0..h as i32 {
        let dy = y + iy;
        if dy < 0 || dy >= sh {
            continue;
        }
        for ix in 0..w as i32 {
            let dx = x + ix;
            if dx < 0 || dx >= sw {
                continue;
            }
            let soff = ((iy as u32 * w + ix as u32) as usize) * 4;
            let a = rgba[soff + 3] as u32;
            if a == 0 {
                continue;
            }
            let doff = ((dy * sw + dx) as usize) * 4;
            if a == 255 {
                dst[doff] = rgba[soff + 2];
                dst[doff + 1] = rgba[soff + 1];
                dst[doff + 2] = rgba[soff];
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] = ((rgba[soff + 2] as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                dst[doff + 1] =
                    ((rgba[soff + 1] as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                dst[doff + 2] =
                    ((rgba[soff] as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

pub fn blit_premul_pixmap(surf: &mut ShmSurface, x: i32, y: i32, pm: &tiny_skia::Pixmap) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let src = pm.data();
    let dst = surf.pixels_mut();
    for iy in 0..ph {
        let dy = y + iy;
        if dy < 0 || dy >= sh {
            continue;
        }
        for ix in 0..pw {
            let dx = x + ix;
            if dx < 0 || dx >= sw {
                continue;
            }
            let soff = ((iy * pw + ix) as usize) * 4;
            let a = src[soff + 3] as u32;
            if a == 0 {
                continue;
            }
            let doff = ((dy * sw + dx) as usize) * 4;
            if a == 255 {
                dst[doff] = src[soff + 2];
                dst[doff + 1] = src[soff + 1];
                dst[doff + 2] = src[soff];
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] =
                    (src[soff + 2] as u32 + (dst[doff] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 1] =
                    (src[soff + 1] as u32 + (dst[doff + 1] as u32 * inv + 127) / 255).min(255)
                        as u8;
                dst[doff + 2] =
                    (src[soff] as u32 + (dst[doff + 2] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<tiny_skia::Path> {
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = tiny_skia::PathBuilder::new();
    if r <= 0.01 {
        pb.move_to(x, y);
        pb.line_to(x + w, y);
        pb.line_to(x + w, y + h);
        pb.line_to(x, y + h);
        pb.close();
        return pb.finish();
    }
    let k = 0.552_284_8 * r;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_rect(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    fill: Rgb,
    border: Option<(Rgb, f32)>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    if radius <= 0.5 {
        surface.fill_rect(x, y, w, h, fill);
        if let Some((bc, bw)) = border {
            surface.stroke_rect(x, y, w, h, bw.round().max(1.0) as i32, bc);
        }
        return;
    }
    let Some(mut pm) = tiny_skia::Pixmap::new(w as u32, h as u32) else {
        surface.fill_rect(x, y, w, h, fill);
        return;
    };
    let wf = w as f32;
    let hf = h as f32;
    if let Some(path) = rounded_rect_path(0.0, 0.0, wf, hf, radius) {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(fill.0, fill.1, fill.2, 255);
        paint.anti_alias = true;
        pm.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    if let Some((bc, bw)) = border {
        let half = bw * 0.5;
        if let Some(spath) =
            rounded_rect_path(half, half, (wf - bw).max(1.0), (hf - bw).max(1.0), (radius - half).max(0.0))
        {
            let mut sp = tiny_skia::Paint::default();
            sp.set_color_rgba8(bc.0, bc.1, bc.2, 255);
            sp.anti_alias = true;
            let stroke = tiny_skia::Stroke {
                width: bw,
                ..Default::default()
            };
            pm.stroke_path(&spath, &sp, &stroke, tiny_skia::Transform::identity(), None);
        }
    }
    blit_premul_pixmap(surface, x, y, &pm);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_border_only(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    border: Rgb,
    bw: f32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let thick = bw.round().max(1.0) as i32;
    if radius <= 0.5 {
        surface.stroke_rect(x, y, w, h, thick, border);
        return;
    }
    // Zero-allocation fast path: straight edges + direct AA circle-arc corners (avoids 6+ MB full-frame Pixmap!)
    let r = radius.min(w as f32 * 0.5).min(h as f32 * 0.5);
    let ri = r.ceil() as i32;
    if w > 2 * ri {
        surface.fill_rect(x + ri, y, w - 2 * ri, thick, border);
        surface.fill_rect(x + ri, y + h - thick, w - 2 * ri, thick, border);
    }
    if h > 2 * ri {
        surface.fill_rect(x, y + ri, thick, h - 2 * ri, border);
        surface.fill_rect(x + w - thick, y + ri, thick, h - 2 * ri, border);
    }
    let sw = surface.width() as i32;
    let sh = surface.height() as i32;
    let dst = surface.pixels_mut();
    let r_out = r;
    let r_in = (r - bw).max(0.0);
    let corners = [
        (x, y, x as f32 + r, y as f32 + r),
        (x + w - ri, y, x as f32 + w as f32 - r, y as f32 + r),
        (x, y + h - ri, x as f32 + r, y as f32 + h as f32 - r),
        (x + w - ri, y + h - ri, x as f32 + w as f32 - r, y as f32 + h as f32 - r),
    ];
    for (bx, by, cx, cy) in corners {
        for py in by..(by + ri) {
            if py < 0 || py >= sh {
                continue;
            }
            let dy = py as f32 + 0.5 - cy;
            for px in bx..(bx + ri) {
                if px < 0 || px >= sw {
                    continue;
                }
                let dx = px as f32 + 0.5 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov_out = (r_out + 0.5 - dist).clamp(0.0, 1.0);
                let cov_in = (dist - (r_in - 0.5)).clamp(0.0, 1.0);
                let a = (cov_out * cov_in * 255.0).round() as u32;
                if a == 0 {
                    continue;
                }
                let off = ((py * sw + px) as usize) * 4;
                if a >= 255 {
                    dst[off] = border.2;
                    dst[off + 1] = border.1;
                    dst[off + 2] = border.0;
                    dst[off + 3] = 255;
                } else {
                    let inv = 255 - a;
                    dst[off] = ((border.2 as u32 * a + dst[off] as u32 * inv + 127) / 255) as u8;
                    dst[off + 1] = ((border.1 as u32 * a + dst[off + 1] as u32 * inv + 127) / 255) as u8;
                    dst[off + 2] = ((border.0 as u32 * a + dst[off + 2] as u32 * inv + 127) / 255) as u8;
                    dst[off + 3] = 255;
                }
            }
        }
    }
}

pub fn draw_vertical_gradient(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    top: Rgb,
    bot: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let denom = (h - 1).max(1) as f32;
    for row in 0..h {
        let t = row as f32 / denom;
        let c = blend_rgb(bot, top, t);
        surface.fill_rect(x, y + row, w, 1, c);
    }
}

/// Sample a 1-D color gradient at normalized `t` in `0.0..=1.0` from `(stop, Rgb)` pairs.
fn sample_rgb_stops(stops: &[(f32, Rgb)], t: f32) -> Rgb {
    let mut c = stops[0].1;
    for pair in stops.windows(2) {
        let (t0, c0) = pair[0];
        let (t1, c1) = pair[1];
        if t >= t0 && t <= t1 {
            let frac = if (t1 - t0).abs() < 1e-6 {
                0.0
            } else {
                (t - t0) / (t1 - t0)
            };
            return blend_rgb(c1, c0, frac);
        }
    }
    if t >= stops.last().unwrap().0 {
        c = stops.last().unwrap().1;
    }
    c
}

/// Draw a 4-stop grayscale vertical gradient (exact match for Classic Shut down glass button).
pub fn draw_stops_vgradient(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    stops: &[(f32, u8)],
) {
    if w <= 0 || h <= 0 || stops.is_empty() {
        return;
    }
    let rgb_stops: Vec<(f32, Rgb)> = stops.iter().map(|&(t, v)| (t, (v, v, v))).collect();
    draw_rgb_stops_vgradient(surface, x, y, w, h, &rgb_stops);
}

/// Draw a multi-stop RGB vertical gradient (used by themed Classic Shut down glass buttons).
pub fn draw_rgb_stops_vgradient(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    stops: &[(f32, Rgb)],
) {
    if w <= 0 || h <= 0 || stops.is_empty() {
        return;
    }
    let denom = (h - 1).max(1) as f32;
    for row in 0..h {
        let t = row as f32 / denom;
        surface.fill_rect(x, y + row, w, 1, sample_rgb_stops(stops, t));
    }
}

/// Crisp filled right- or left-pointing triangle matching `nfua-startmenu.py::triangle()`.
pub fn draw_triangle(
    surface: &mut ShmSurface,
    x: f32,
    cy: f32,
    right: bool,
    size_px: f32,
    color: Rgb,
) {
    let w = (size_px.ceil() as i32 + 4).max(8);
    let h = ((size_px * 2.0).ceil() as i32 + 4).max(8);
    let Some(mut pm) = tiny_skia::Pixmap::new(w as u32, h as u32) else {
        return;
    };
    let ox = 2.0f32;
    let oy = h as f32 * 0.5;
    let mut pb = tiny_skia::PathBuilder::new();
    if right {
        pb.move_to(ox, oy - size_px);
        pb.line_to(ox + size_px, oy);
        pb.line_to(ox, oy + size_px);
    } else {
        pb.move_to(ox + size_px, oy - size_px);
        pb.line_to(ox, oy);
        pb.line_to(ox + size_px, oy + size_px);
    }
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, 255);
        paint.anti_alias = true;
        pm.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    blit_premul_pixmap(surface, (x - ox).round() as i32, (cy - oy).round() as i32, &pm);
}

/// Down-pointing triangle (expanded tree node) occupying the same box as `draw_triangle`
/// at the same `x` / `cy`: `2 * size_px` wide, centred on `x + size_px / 2`.
pub fn triangle_down_points(x: f32, cy: f32, size_px: f32) -> [(f32, f32); 3] {
    let cx = x + size_px * 0.5;
    let half_h = size_px * 0.5;
    [
        (cx - size_px, cy - half_h),
        (cx + size_px, cy - half_h),
        (cx, cy + half_h),
    ]
}

pub fn draw_triangle_down(surface: &mut ShmSurface, x: f32, cy: f32, size_px: f32, color: Rgb) {
    let pad = 2.0f32;
    let w = ((size_px * 2.0).ceil() as i32 + 4).max(8);
    let h = (size_px.ceil() as i32 + 4).max(8);
    let Some(mut pm) = tiny_skia::Pixmap::new(w as u32, h as u32) else {
        return;
    };
    // Local origin: top-left of the pixmap maps to (cx - size - pad, cy - h/2).
    let ox = x + size_px * 0.5 - size_px - pad;
    let oy = cy - h as f32 * 0.5;
    let pts = triangle_down_points(x, cy, size_px);
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(pts[0].0 - ox.round(), pts[0].1 - oy.round());
    pb.line_to(pts[1].0 - ox.round(), pts[1].1 - oy.round());
    pb.line_to(pts[2].0 - ox.round(), pts[2].1 - oy.round());
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, 255);
        paint.anti_alias = true;
        pm.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    blit_premul_pixmap(surface, ox.round() as i32, oy.round() as i32, &pm);
}

/// Classic search box trailing magnifier (distinct ring + handle colors matching `search_icon()`).
pub fn draw_classic_magnifier(
    surface: &mut ShmSurface,
    cx: i32,
    cy: i32,
    scale: f32,
    ring_col: Rgb,
    handle_col: Rgb,
) {
    let s = (12.0 * scale).round().max(12.0) as u32;
    let Some(mut pm) = tiny_skia::Pixmap::new(s, s) else {
        return;
    };
    let sf = s as f32;
    let tf = tiny_skia::Transform::identity();
    // Classic search icon points bottom-left (ring top-right, handle bottom-left)
    let rcx = sf * 0.60;
    let rcy = sf * 0.40;
    let r = sf * 0.25;
    let mut hp = tiny_skia::Paint::default();
    hp.set_color_rgba8(handle_col.0, handle_col.1, handle_col.2, 255);
    hp.anti_alias = true;
    let hstroke = tiny_skia::Stroke {
        width: (1.5 * scale).max(1.3),
        line_cap: tiny_skia::LineCap::Round,
        ..Default::default()
    };
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(rcx - r * 0.72, rcy + r * 0.72);
    pb.line_to(sf * 0.14, sf * 0.86);
    if let Some(handle) = pb.finish() {
        pm.stroke_path(&handle, &hp, &hstroke, tf, None);
    }
    let mut rp = tiny_skia::Paint::default();
    rp.set_color_rgba8(ring_col.0, ring_col.1, ring_col.2, 255);
    rp.anti_alias = true;
    let rstroke = tiny_skia::Stroke {
        width: (1.3 * scale).max(1.2),
        ..Default::default()
    };
    if let Some(circle) = tiny_skia::PathBuilder::from_circle(rcx, rcy, r) {
        pm.stroke_path(&circle, &rp, &rstroke, tf, None);
    }
    blit_premul_pixmap(surface, cx - (s as i32) / 2, cy - (s as i32) / 2, &pm);
}

/// Vector glyphs matching `modern_view.py::_draw_glyph_icon` 1:1!
#[derive(Debug, Clone, Copy)]
pub enum ModernGlyph {
    Search,
    Grid,
    Pc,
    Downloads,
    Documents,
    Settings,
    Power,
}

pub fn draw_modern_glyph(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    phys: i32,
    kind: ModernGlyph,
    ink: Rgb,
) {
    if phys <= 4 {
        return;
    }
    let Some(mut pm) = tiny_skia::Pixmap::new(phys as u32, phys as u32) else {
        return;
    };
    let s = phys as f32;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(ink.0, ink.1, ink.2, 255);
    paint.anti_alias = true;
    let sw = (s * 0.095).max(1.4);
    let stroke = tiny_skia::Stroke {
        width: sw,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };
    let tf = tiny_skia::Transform::identity();

    match kind {
        ModernGlyph::Grid => {
            // 2x2 sharp 90-degree squares for Full-grid toggle
            let m = ((s * 0.18) as i32).max(2);
            let g = ((s * 0.12) as i32).max(2);
            let sq = ((phys - 2 * m - g) / 2).max(2);
            for r in 0..2 {
                for c in 0..2 {
                    surface.fill_rect(x + m + c * (sq + g), y + m + r * (sq + g), sq, sq, ink);
                }
            }
            return;
        }
        ModernGlyph::Search => {
            let cx = s * 0.44;
            let cy = s * 0.44;
            let r = s * 0.26;
            if let Some(c) = tiny_skia::PathBuilder::from_circle(cx, cy, r) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(cx + r * 0.72, cy + r * 0.72);
            pb.line_to(s * 0.84, s * 0.84);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
        }
        ModernGlyph::Pc => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(s * 0.14, s * 0.18);
            pb.line_to(s * 0.86, s * 0.18);
            pb.line_to(s * 0.86, s * 0.66);
            pb.line_to(s * 0.14, s * 0.66);
            pb.close();
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
            let mut st = tiny_skia::PathBuilder::new();
            st.move_to(s * 0.50, s * 0.66);
            st.line_to(s * 0.50, s * 0.82);
            st.move_to(s * 0.30, s * 0.82);
            st.line_to(s * 0.70, s * 0.82);
            if let Some(p) = st.finish() {
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
        }
        ModernGlyph::Downloads => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(s * 0.50, s * 0.16);
            pb.line_to(s * 0.50, s * 0.64);
            pb.move_to(s * 0.30, s * 0.46);
            pb.line_to(s * 0.50, s * 0.66);
            pb.line_to(s * 0.70, s * 0.46);
            pb.move_to(s * 0.20, s * 0.82);
            pb.line_to(s * 0.80, s * 0.82);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
        }
        ModernGlyph::Documents => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(s * 0.24, s * 0.16);
            pb.line_to(s * 0.58, s * 0.16);
            pb.line_to(s * 0.76, s * 0.34);
            pb.line_to(s * 0.76, s * 0.84);
            pb.line_to(s * 0.24, s * 0.84);
            pb.close();
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
            let mut ln = tiny_skia::PathBuilder::new();
            ln.move_to(s * 0.36, s * 0.50);
            ln.line_to(s * 0.64, s * 0.50);
            ln.move_to(s * 0.36, s * 0.66);
            ln.line_to(s * 0.64, s * 0.66);
            if let Some(p) = ln.finish() {
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
        }
        ModernGlyph::Settings => {
            let cx = s * 0.5;
            let cy = s * 0.5;
            if let Some(c1) = tiny_skia::PathBuilder::from_circle(cx, cy, s * 0.16) {
                pm.stroke_path(&c1, &paint, &stroke, tf, None);
            }
            if let Some(c2) = tiny_skia::PathBuilder::from_circle(cx, cy, s * 0.34) {
                pm.stroke_path(&c2, &paint, &stroke, tf, None);
            }
        }
        ModernGlyph::Power => {
            let cx = s * 0.5;
            let cy = s * 0.53;
            let r = s * 0.34;
            let mut arc = tiny_skia::PathBuilder::new();
            let start = -50.0_f32.to_radians();
            let end = 230.0_f32.to_radians();
            let steps = 28;
            for i in 0..=steps {
                let a = start + (end - start) * (i as f32 / steps as f32);
                let px = cx + r * a.cos();
                let py = cy + r * a.sin();
                if i == 0 {
                    arc.move_to(px, py);
                } else {
                    arc.line_to(px, py);
                }
            }
            if let Some(p) = arc.finish() {
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
            let mut stem = tiny_skia::PathBuilder::new();
            stem.move_to(cx, s * 0.14);
            stem.line_to(cx, cy - r * 0.15);
            if let Some(p) = stem.finish() {
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
        }
    }

    blit_premul_pixmap(surface, x, y, &pm);
}

/// Circular user avatar matching `modern_view.py::user_avatar_pixmap`.
#[allow(clippy::too_many_arguments)]
pub fn draw_user_avatar(
    surface: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    user: &str,
    x: i32,
    y: i32,
    phys: i32,
    scale: f32,
    accent: Rgb,
    dark: bool,
) {
    let cands = [
        home_dir().join(".face"),
        home_dir().join(".face.icon"),
        PathBuf::from("/var/lib/AccountsService/icons").join(user),
    ];
    let mut loaded: Option<IconPixmap> = None;
    for cand in cands {
        if cand.is_file() {
            if let Some(pm) = icon_loader::decode_icon_file(&cand, phys as u32) {
                loaded = Some(pm);
                break;
            }
        }
    }

    let ring = if dark {
        (0x55, 0x55, 0x55)
    } else {
        (0xbb, 0xbb, 0xbb)
    };
    let bw = (scale * 0.75).max(1.0);

    if let Some(ref ic) = loaded {
        // Circularly mask avatar pixels
        let r = phys as f32 * 0.5;
        let sw = surface.width() as i32;
        let sh = surface.height() as i32;
        let dst = surface.pixels_mut();
        for iy in 0..phys {
            let dy = y + iy;
            if dy < 0 || dy >= sh {
                continue;
            }
            let fy = iy as f32 + 0.5 - r;
            for ix in 0..phys {
                let dx = x + ix;
                if dx < 0 || dx >= sw {
                    continue;
                }
                let fx = ix as f32 + 0.5 - r;
                if fx * fx + fy * fy <= (r - 0.5) * (r - 0.5) {
                    let sx = (ix as u32).min(ic.w.saturating_sub(1));
                    let sy = (iy as u32).min(ic.h.saturating_sub(1));
                    let soff = ((sy * ic.w + sx) as usize) * 4;
                    let doff = ((dy * sw + dx) as usize) * 4;
                    dst[doff] = ic.rgba[soff + 2];
                    dst[doff + 1] = ic.rgba[soff + 1];
                    dst[doff + 2] = ic.rgba[soff];
                    dst[doff + 3] = 255;
                }
            }
        }
        draw_rounded_border_only(surface, x, y, phys, phys, r, ring, bw);
    } else {
        draw_rounded_rect(surface, x, y, phys, phys, phys as f32 * 0.5, accent, Some((ring, bw)));
        let initial = user
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "U".into());
        let lpx = ((phys as f32 / scale) * 0.48).max(10.0);
        draw_text_centered_hv(
            surface,
            engine,
            x,
            y,
            phys,
            phys,
            &initial,
            lpx,
            scale,
            FontRole::UiBold,
            theme::contrast_ink(accent),
        );
    }
}

/// 2x2 mini-icon folder preview tile matching `modern_view.py::render_folder_preview`.
#[allow(clippy::too_many_arguments)]
pub fn draw_folder_preview_2x2(
    surface: &mut ShmSurface,
    icons: &mut IconCache,
    engine: &mut Option<TextEngine>,
    app_icons_and_names: &[(String, String)],
    x: i32,
    y: i32,
    phys: i32,
    scale: f32,
    box_bg: Rgb,
    box_border: Rgb,
    corner_radius: i32,
) {
    let rad_log = if corner_radius > 0 {
        corner_radius.min(8)
    } else {
        4
    };
    draw_rounded_rect(
        surface,
        x,
        y,
        phys,
        phys,
        rad_log as f32 * scale,
        box_bg,
        Some((box_border, scale.max(1.0))),
    );
    let pad = ((phys as f32) * 0.12).round().max(2.0) as i32;
    let gap = ((phys as f32) * 0.08).round().max(1.0) as i32;
    let cell = ((phys - 2 * pad - gap) / 2).max(4);
    let ox = x + (phys - (2 * cell + gap)) / 2;
    let oy = y + (phys - (2 * cell + gap)) / 2;

    for (idx, (icon_name, label)) in app_icons_and_names.iter().take(4).enumerate() {
        let col = (idx % 2) as i32;
        let row = (idx / 2) as i32;
        let tx = ox + col * (cell + gap);
        let ty = oy + row * (cell + gap);
        draw_app_icon(surface, icons, engine, icon_name, label, tx, ty, cell, scale);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_app_icon(
    surface: &mut ShmSurface,
    icons: &mut IconCache,
    engine: &mut Option<TextEngine>,
    icon_name: &str,
    label: &str,
    x: i32,
    y: i32,
    size_px: i32,
    scale: f32,
) {
    // Recent Items file-type icons: theme candidates, then crisp built-in vector art.
    if let Some(kind) = FileKind::from_icon_name(icon_name) {
        if let Some(img) = icons.load_file_kind(kind, size_px.max(1) as u32) {
            let dx = x + (size_px - img.w as i32) / 2;
            let dy = y + (size_px - img.h as i32) / 2;
            blit_rgba_on_surface(surface, dx, dy, img.w, img.h, &img.rgba);
            return;
        }
    }
    if !icon_name.is_empty() {
        if let Some(img) = icons.load_scaled(icon_name, size_px.max(1) as u32) {
            let dx = x + (size_px - img.w as i32) / 2;
            let dy = y + (size_px - img.h as i32) / 2;
            blit_rgba_on_surface(surface, dx, dy, img.w, img.h, &img.rgba);
            return;
        }
    }
    let lower = format!("{} {}", icon_name.to_lowercase(), label.to_lowercase());
    let (bg, letter) = if lower.contains("explorer") || lower.contains("files") || lower.contains("folder") {
        ((0xe8, 0xb3, 0x39), "F")
    } else if lower.contains("setting") || lower.contains("control") {
        ((0x00, 0x78, 0xd7), "S")
    } else if lower.contains("game") || lower.contains("steam") {
        ((0x7c, 0x3a, 0xed), "G")
    } else if lower.contains("calc") {
        ((0x05, 0x96, 0x69), "=")
    } else if lower.contains("note") || lower.contains("text") || lower.contains("edit") {
        ((0x02, 0x84, 0xc7), "N")
    } else if lower.contains("term") || lower.contains("shell") || lower.contains("konsole") {
        ((0x1f, 0x29, 0x37), ">_")
    } else if lower.contains("fire") || lower.contains("chrom") || lower.contains("web") || lower.contains("browser") {
        ((0xea, 0x58, 0x0c), "W")
    } else if lower.contains("paint") || lower.contains("photo") || lower.contains("image") {
        ((0xdb, 0x27, 0x77), "P")
    } else {
        let h: usize = label.bytes().fold(0usize, |a, b| a.wrapping_mul(31) ^ b as usize);
        let palette = [
            (0x25, 0x63, 0xeb),
            (0x0d, 0x94, 0x88),
            (0xd9, 0x77, 0x06),
            (0x93, 0x33, 0xea),
            (0xdc, 0x26, 0x26),
            (0x16, 0xa3, 0x4a),
        ];
        (palette[h % palette.len()], "")
    };
    let rad = (size_px as f32 * 0.22).max(3.0);
    draw_rounded_rect(surface, x, y, size_px, size_px, rad, bg, None);
    let ch = if !letter.is_empty() {
        letter.to_string()
    } else {
        label
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "A".into())
    };
    let lpx = ((size_px as f32 / scale) * 0.50).max(8.0);
    draw_text_centered_hv(
        surface,
        engine,
        x,
        y,
        size_px,
        size_px,
        &ch,
        lpx,
        scale,
        FontRole::UiBold,
        (255, 255, 255),
    );
}

pub fn draw_category_icon(
    surface: &mut ShmSurface,
    icons: &mut IconCache,
    category: &str,
    colourway: &str,
    x: i32,
    y: i32,
    size_px: i32,
) {
    if let Some(img) = icons.load_category(category, colourway, size_px.max(1) as u32) {
        let dx = x + (size_px - img.w as i32) / 2;
        let dy = y + (size_px - img.h as i32) / 2;
        blit_rgba_on_surface(surface, dx, dy, img.w, img.h, &img.rgba);
        return;
    }
    draw_folder_icon(surface, x, y, size_px);
}

pub fn draw_folder_icon(surface: &mut ShmSurface, x: i32, y: i32, size_px: i32) {
    let tab_w = (size_px * 44) / 100;
    let tab_h = (size_px * 18) / 100;
    let body_y = y + tab_h;
    let body_h = size_px - tab_h - (size_px / 10);
    surface.fill_rect(x + 1, y + 1, tab_w, tab_h + 2, (0xd4, 0x9b, 0x2a));
    surface.fill_rect(x + 1, body_y, size_px - 2, body_h, (0xf2, 0xc3, 0x4b));
    surface.fill_rect(
        x + 1,
        body_y,
        size_px - 2,
        (size_px / 12).max(2),
        (0xff, 0xdf, 0x7a),
    );
    surface.stroke_rect(x + 1, body_y, size_px - 2, body_h, 1, (0xb5, 0x7e, 0x18));
}

#[allow(clippy::too_many_arguments)]
pub fn draw_link_icon(
    surface: &mut ShmSurface,
    icons: &mut IconCache,
    engine: &mut Option<TextEngine>,
    link: &NfuaOsLink,
    x: i32,
    y: i32,
    size_px: i32,
    scale: f32,
) {
    if let Some(img) = icons.load_link_icon(link.icon, size_px.max(1) as u32) {
        let dx = x + (size_px - img.w as i32) / 2;
        let dy = y + (size_px - img.h as i32) / 2;
        blit_rgba_on_surface(surface, dx, dy, img.w, img.h, &img.rgba);
        return;
    }
    draw_app_icon(surface, icons, engine, link.icon, link.label, x, y, size_px, scale);
}

/// Apply an X11 SHAPE rounded-corner bounding mask (zero compositor needed).
/// When `radius_px <= 0`, clears any shape mask back to a full rectangle.
pub fn apply_rounded_shape_mask(
    conn: &RustConnection,
    win: Window,
    w: i32,
    h: i32,
    radius_px: i32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius_px.min(w / 2).min(h / 2);
    if r <= 0 {
        let full = [Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        }];
        let _ = conn.shape_rectangles(SO::SET, SK::BOUNDING, x11rb::protocol::xproto::ClipOrdering::YX_BANDED, win, 0, 0, &full);
        return;
    }
    let mut rects: Vec<Rectangle> = Vec::with_capacity((r as usize) * 2 + 1);
    let rf = r as f32;
    // Top curved rows
    for row in 0..r {
        let dy = rf - (row as f32 + 0.5);
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor() as i32;
        let rw = (w - 2 * dx).max(1);
        rects.push(Rectangle {
            x: dx as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    // Middle full-width band
    if h > 2 * r {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: (h - 2 * r) as u16,
        });
    }
    // Bottom curved rows
    for i in 0..r {
        let row = h - r + i;
        let dy = (i as f32 + 0.5) - 0.0;
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor() as i32;
        let rw = (w - 2 * dx).max(1);
        rects.push(Rectangle {
            x: dx as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = shape::rectangles(
        conn,
        SO::SET,
        SK::BOUNDING,
        x11rb::protocol::xproto::ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}
