//! 1:1 Pixel-Perfect NFUA OS Taskbar Glyph & Emblem Renderers.
//!
//! Matches Python Beta 1.3 (`startlogo.py`, `glyphs.py`, `taskview_icon.py`, `icons/net/wired.svg`,
//! and `tasks.py` R25 `.wall-dot`) at 100–200% HiDPI:
//! - NFUA 3×3 Start logo: strict 90° sharp corners (`rx=0` always), exact 1:4:1 whole-pixel grid
//!   plus `dialogs::draw_nfua_logo_3x3` for brand/dialog rendering.
//! - Search magnifier: circle top-left, diagonal handle down-right, 1 logical px stroke (2px @ 200%).
//! - Task View: exact 40px grid stacked cards (`BACK=(13,8,35,26)`, `FRONT=(6,14,28,32)`), front clears back.
//! - Network: exact `wired.svg` monitor top-right + RJ45 plug bottom-left, plus Wi-Fi/disconnected/airplane.
//! - Volume: exact `glyphs.py` outline speaker body + outline cone + 3 curved sound waves (40% dim inactive) or X.
//! - Action Center bubble: rounded outline rectangle + lower-right speech tail + 3×5 pixel unread digits inside.
//! - R25 Taskbar Wall orange dot badge: crisp circular amber dot (`#f59e0b` dark / `#b45309` light) with
//!   1 logical px bar-bg border ring at top-right (`margin_top=4`, `margin_end=5`).

use std::collections::HashSet;

use nfua_common_rs::dialogs;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::config::BarEdge;

pub type Rgb = (u8, u8, u8);

#[derive(Clone, PartialEq, Eq)]
pub struct IconRgba {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Blitting & Primitives
// ---------------------------------------------------------------------------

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
                dst[doff + 1] = (src[soff + 1] as u32 + (dst[doff + 1] as u32 * inv + 127) / 255)
                    .min(255) as u8;
                dst[doff + 2] =
                    (src[soff] as u32 + (dst[doff + 2] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

pub fn blit_straight_rgba_alpha(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    img: &IconRgba,
    opacity: f32,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let op_scale = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
    for iy in 0..img.h as i32 {
        let dy = y + iy;
        if dy < 0 || dy >= sh {
            continue;
        }
        for ix in 0..img.w as i32 {
            let dx = x + ix;
            if dx < 0 || dx >= sw {
                continue;
            }
            let soff = ((iy as u32 * img.w + ix as u32) as usize) * 4;
            let raw_a = img.rgba[soff + 3] as u32;
            let a = (raw_a * op_scale + 127) / 255;
            if a == 0 {
                continue;
            }
            let doff = ((dy * sw + dx) as usize) * 4;
            if a == 255 {
                dst[doff] = img.rgba[soff + 2];
                dst[doff + 1] = img.rgba[soff + 1];
                dst[doff + 2] = img.rgba[soff];
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] =
                    ((img.rgba[soff + 2] as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                dst[doff + 1] = ((img.rgba[soff + 1] as u32 * a + dst[doff + 1] as u32 * inv + 127)
                    / 255) as u8;
                dst[doff + 2] =
                    ((img.rgba[soff] as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

pub fn scale_rgba(src: &[u8], sw: u32, sh: u32, target: u32) -> IconRgba {
    if sw == target && sh == target {
        return IconRgba {
            w: target,
            h: target,
            rgba: src.to_vec(),
        };
    }
    let mut out = vec![0u8; (target as usize) * (target as usize) * 4];
    let sx = sw as f32 / target as f32;
    let sy = sh as f32 / target as f32;
    for dy in 0..target {
        let fy = ((dy as f32 + 0.5) * sy - 0.5).clamp(0.0, (sh.saturating_sub(1)) as f32);
        let y0 = fy.floor() as u32;
        let y1 = (y0 + 1).min(sh.saturating_sub(1));
        let wy = fy - y0 as f32;
        for dx in 0..target {
            let fx = ((dx as f32 + 0.5) * sx - 0.5).clamp(0.0, (sw.saturating_sub(1)) as f32);
            let x0 = fx.floor() as u32;
            let x1 = (x0 + 1).min(sw.saturating_sub(1));
            let wx = fx - x0 as f32;
            let s = |x: u32, y: u32| -> [f32; 4] {
                let o = ((y * sw + x) as usize) * 4;
                [
                    src[o] as f32,
                    src[o + 1] as f32,
                    src[o + 2] as f32,
                    src[o + 3] as f32,
                ]
            };
            let p00 = s(x0, y0);
            let p10 = s(x1, y0);
            let p01 = s(x0, y1);
            let p11 = s(x1, y1);
            let doff = ((dy * target + dx) as usize) * 4;
            for c in 0..4 {
                let top = p00[c] * (1.0 - wx) + p10[c] * wx;
                let bot = p01[c] * (1.0 - wx) + p11[c] * wx;
                out[doff + c] = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    IconRgba {
        w: target,
        h: target,
        rgba: out,
    }
}

/// Physical size of one tray icon (16 logical px) at `scale`: shared by the bar slots and the
/// overflow flyout grid so an item never changes size when it moves between them.
pub fn tray_icon_px(scale: f32) -> u32 {
    (16.0 * scale).round().max(16.0) as u32
}

/// Pixels at or below this alpha count as empty margin when measuring an icon's content.
const ICON_MARGIN_ALPHA: u8 = 16;

/// Largest enlargement [`fit_icon_content`] applies to the content, so a deliberately tiny glyph
/// (a status dot) is not blown up into a blob.
pub const ICON_MAX_CONTENT_ZOOM: f32 = 1.5;

/// Scale a tray icon to exactly `target`×`target`, first cropping the transparent margin the
/// app baked around its artwork, so a padded pixmap (e.g. a 13 px glyph on a 16 px canvas)
/// fills the slot like an edge-to-edge one.
///
/// The same amount is cut from every side (the smallest of the four margins), so the artwork
/// keeps its own centring and aspect, and the crop never zooms the content more than
/// [`ICON_MAX_CONTENT_ZOOM`]. Non-square canvases are centred on a square first.
pub fn fit_icon_content(ic: &IconRgba, target: u32) -> IconRgba {
    let target = target.max(1);
    let (w, h) = (ic.w, ic.h);
    if w == 0 || h == 0 || ic.rgba.len() < (w as usize) * (h as usize) * 4 {
        return IconRgba {
            w: target,
            h: target,
            rgba: vec![0; (target as usize) * (target as usize) * 4],
        };
    }
    // Opaque bounding box.
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0u32, 0u32);
    for y in 0..h {
        for x in 0..w {
            if ic.rgba[((y * w + x) as usize) * 4 + 3] > ICON_MARGIN_ALPHA {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x1 <= x0 || y1 <= y0 {
        return scale_rgba(&ic.rgba, w, h, target);
    }
    // Square canvas of side `side` with the source centred on it, then an equal crop all round.
    let side = w.max(h);
    let (ox, oy) = ((side - w) / 2, (side - h) / 2);
    let margin = (x0 + ox)
        .min(y0 + oy)
        .min(side - (x1 + ox))
        .min(side - (y1 + oy));
    let min_side = ((side as f32 / ICON_MAX_CONTENT_ZOOM).ceil() as u32).clamp(1, side);
    let margin = margin.min((side - min_side) / 2);
    let crop = side - 2 * margin;
    if margin == 0 && w == h {
        return scale_rgba(&ic.rgba, w, h, target);
    }
    let mut sq = vec![0u8; (crop as usize) * (crop as usize) * 4];
    for cy in 0..crop {
        let sy = (cy + margin) as i64 - oy as i64;
        if sy < 0 || sy >= h as i64 {
            continue;
        }
        for cx in 0..crop {
            let sx = (cx + margin) as i64 - ox as i64;
            if sx < 0 || sx >= w as i64 {
                continue;
            }
            let s = ((sy as usize) * (w as usize) + sx as usize) * 4;
            let d = ((cy * crop + cx) as usize) * 4;
            sq[d..d + 4].copy_from_slice(&ic.rgba[s..s + 4]);
        }
    }
    scale_rgba(&sq, crop, crop, target)
}

#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_tile(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    fill: Rgb,
    border: Option<Rgb>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut pm) = tiny_skia::Pixmap::new(w as u32, h as u32) else {
        surf.fill_rect(x, y, w, h, fill);
        return;
    };
    let r = radius.min(w as f32 * 0.5).min(h as f32 * 0.5);
    let wf = w as f32;
    let hf = h as f32;
    let k = 0.552_284_8 * r;
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(r, 0.0);
    pb.line_to(wf - r, 0.0);
    pb.cubic_to(wf - r + k, 0.0, wf, r - k, wf, r);
    pb.line_to(wf, hf - r);
    pb.cubic_to(wf, hf - r + k, wf - r + k, hf, wf - r, hf);
    pb.line_to(r, hf);
    pb.cubic_to(r - k, hf, 0.0, hf - r + k, 0.0, hf - r);
    pb.line_to(0.0, r);
    pb.cubic_to(0.0, r - k, r - k, 0.0, r, 0.0);
    pb.close();
    if let Some(path) = pb.finish() {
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
        if let Some(bc) = border {
            let mut sp = tiny_skia::Paint::default();
            sp.set_color_rgba8(bc.0, bc.1, bc.2, 255);
            sp.anti_alias = true;
            let stroke = tiny_skia::Stroke {
                width: 1.5,
                ..Default::default()
            };
            pm.stroke_path(
                &path,
                &sp,
                &stroke,
                tiny_skia::Transform::identity(),
                None,
            );
        }
    }
    blit_premul_pixmap(surf, x, y, &pm);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_centered_v(
    surf: &mut ShmSurface,
    eng: &mut Option<TextEngine>,
    x: i32,
    by: i32,
    bh: i32,
    max_x: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) {
    if let Some(ref mut e) = eng {
        let elided = e.elide_right(text, (max_x - x).max(12), logical_px, scale, role);
        let baseline = e.optical_baseline_y(by, bh, logical_px, scale, role);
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
        let elided = e.elide_right(text, (bw - 2).max(10), logical_px, scale, role);
        let tw = e.measure_width(&elided, logical_px, scale, role);
        let tx = bx + (bw - tw) / 2;
        let baseline = e.optical_baseline_y(by, bh, logical_px, scale, role);
        surf.draw_text(
            e,
            tx,
            baseline,
            bx + bw,
            &elided,
            logical_px,
            scale,
            role,
            color,
        );
    }
}

// ---------------------------------------------------------------------------
// 1. NFUA 3×3 Start Logo (Strict 90° Sharp Corners, rx=0 ALWAYS!)
// ---------------------------------------------------------------------------

pub fn logo_grid_geometry(n: i32) -> (i32, i32, i32) {
    let n = n.max(8);
    let u = n as f64 / 16.0;
    let mut best_err = f64::MAX;
    let mut best = (1, (n - 4) / 3, 1);
    for s in 1..=(n / 3) {
        for g in 1..n {
            let rest = n - 3 * s - 2 * g;
            if rest < 0 {
                break;
            }
            let m = rest / 2;
            let extra = rest % 2;
            let err = (s as f64 - 4.0 * u).abs() / 2.0
                + (g as f64 - u).abs()
                + (m as f64 + extra as f64 / 2.0 - u).abs()
                + 0.3 * extra as f64;
            if err < best_err - 1e-6 {
                best_err = err;
                best = (m, s, g);
            }
        }
    }
    best
}

fn logo_pattern_mask(name: &str) -> [bool; 9] {
    let bits = match name {
        "plus" => "010111010",
        "crosshair" => "010101010",
        "x" => "101010101",
        "corners" => "101000101",
        "ring" => "111101111",
        "centre" => "000010000",
        _ => "111111111",
    };
    let mut out = [true; 9];
    for (i, ch) in bits.chars().take(9).enumerate() {
        out[i] = ch == '1';
    }
    out
}

/// Paint Python `glow.py` smooth elliptical neon glow (`exp(-2.6*r^2)*(1-r^2)^1.5`)
/// inside `bounds` (`[x, y, w, h]`), fading cleanly to 0 at the button edges.
pub fn draw_start_glow(
    surf: &mut ShmSurface,
    bounds: [i32; 4],
    color: Rgb,
    strength: u8,
) {
    let peak = (strength.min(100) as f32) / 100.0;
    if peak <= 0.005 {
        return;
    }
    let [bx, by, bw, bh] = bounds;
    if bw < 4 || bh < 4 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let cx = bx as f32 + bw as f32 * 0.5;
    let cy = by as f32 + bh as f32 * 0.5;
    let rx = (bw as f32 * 0.5).max(1.0);
    let ry = (bh as f32 * 0.5).max(1.0);
    let y0 = by.max(0);
    let y1 = (by + bh).min(sh);
    let x0 = bx.max(0);
    let x1 = (bx + bw).min(sw);
    for py in y0..y1 {
        let dy = (py as f32 + 0.5 - cy) / ry;
        let dy2 = dy * dy;
        if dy2 >= 1.0 {
            continue;
        }
        for px in x0..x1 {
            let dx = (px as f32 + 0.5 - cx) / rx;
            let r2 = dx * dx + dy2;
            if r2 >= 1.0 {
                continue;
            }
            // Exact glow.py falloff(r) = exp(-2.6 * r^2) * (1 - r^2)^1.5
            let f = (-2.6 * r2).exp() * (1.0 - r2).powf(1.5);
            let a = (peak * f * 255.0).round().clamp(0.0, 255.0) as u32;
            if a == 0 {
                continue;
            }
            let inv = 255 - a;
            let off = ((py * sw + px) as usize) * 4;
            dst[off] = ((color.2 as u32 * a + dst[off] as u32 * inv + 127) / 255) as u8;
            dst[off + 1] = ((color.1 as u32 * a + dst[off + 1] as u32 * inv + 127) / 255) as u8;
            dst[off + 2] = ((color.0 as u32 * a + dst[off + 2] as u32 * inv + 127) / 255) as u8;
            dst[off + 3] = 255;
        }
    }
}

/// Draw crisp unlocked-taskbar dotted grip handle (matches Python `icons/grip.png`).
pub fn draw_grip_dots(surf: &mut ShmSurface, rect: [i32; 4], vertical_bar: bool, scale: f32, col: Rgb) {
    let [x, y, w, h] = rect;
    let dot = (1.5 * scale).round().max(1.0) as i32;
    let step = (4.0 * scale).round().max(3.0) as i32;
    let count = 5i32;
    let span = (count - 1) * step + dot;
    if vertical_bar {
        let sx = x + (w - span) / 2;
        let cy = y + (h - dot) / 2;
        for i in 0..count {
            surf.fill_rect(sx + i * step, cy, dot, dot, col);
        }
    } else {
        let cx = x + (w - dot) / 2;
        let sy = y + (h - span) / 2;
        for i in 0..count {
            surf.fill_rect(cx, sy + i * step, dot, dot, col);
        }
    }
}

pub const LOGO_MIN_CONTRAST: f64 = 1.8;

/// Paint one strict-90° Start logo square, applying `low_contrast` (`"outline"`, `"lift"`,
/// or `"as_is"`) whenever a coloured square falls below `LOGO_MIN_CONTRAST` against `bar_bg`.
#[allow(clippy::too_many_arguments)]
fn paint_start_logo_square(
    surf: &mut ShmSurface,
    rx: i32,
    ry: i32,
    sq: i32,
    col: Rgb,
    ink: Rgb,
    bar_bg: Rgb,
    low_contrast: &str,
) {
    let low = col != ink
        && nfua_common_rs::theme::contrast_ratio_rgb(col, bar_bg) < LOGO_MIN_CONTRAST;
    if !low {
        surf.fill_rect(rx, ry, sq, sq, col);
        return;
    }
    match low_contrast {
        "as_is" | "as-is" => {
            surf.fill_rect(rx, ry, sq, sq, col);
        }
        "lift" | "shade" => {
            let lifted = nfua_common_rs::theme::ensure_visible_on_bg(col, bar_bg, LOGO_MIN_CONTRAST);
            surf.fill_rect(rx, ry, sq, sq, lifted);
        }
        _ => {
            // "outline" (default): 1 px sharp-corner ink frame around the low-contrast square.
            if sq >= 4 {
                surf.fill_rect(rx, ry, sq, sq, ink);
                surf.fill_rect(rx + 1, ry + 1, sq - 2, sq - 2, col);
            } else {
                let lifted =
                    nfua_common_rs::theme::ensure_visible_on_bg(col, bar_bg, LOGO_MIN_CONTRAST);
                surf.fill_rect(rx, ry, sq, sq, lifted);
            }
        }
    }
}

#[allow(dead_code, clippy::too_many_arguments)]
pub fn draw_start_logo(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    size_px: i32,
    ink: Rgb,
    pattern: &str,
    colours: &str,
    active_states: &HashSet<String>,
    glow: Option<(Rgb, u8, [i32; 4])>,
) {
    let dark = nfua_common_rs::theme::relative_luminance_rgb(ink) > 0.35;
    let bar_bg: Rgb = if dark { (0x10, 0x10, 0x10) } else { (0xcc, 0xcc, 0xcc) };
    draw_start_logo_with_options(
        surf,
        cx,
        cy,
        size_px,
        ink,
        (0x00, 0x78, 0xd7),
        dark,
        bar_bg,
        "outline",
        pattern,
        colours,
        active_states,
        None,
        glow,
    );
}

/// Draw the 3×3 Start logo with an optional dynamic `LogoPattern` rule layer (priority 60,
/// between Game Mode (50) and Mic/Camera/Clock-ringing (80+)).
/// Strictly preserves 90° sharp corners (`rx=0`) on EVERY square!
#[allow(dead_code, clippy::too_many_arguments)]
pub fn draw_start_logo_with_rule(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    size_px: i32,
    ink: Rgb,
    accent: Rgb,
    dark: bool,
    pattern: &str,
    colours: &str,
    active_states: &HashSet<String>,
    rule_pattern: Option<&crate::logo_patterns::LogoPattern>,
    glow: Option<(Rgb, u8, [i32; 4])>,
) {
    let bar_bg: Rgb = if dark { (0x10, 0x10, 0x10) } else { (0xcc, 0xcc, 0xcc) };
    draw_start_logo_with_options(
        surf,
        cx,
        cy,
        size_px,
        ink,
        accent,
        dark,
        bar_bg,
        "outline",
        pattern,
        colours,
        active_states,
        rule_pattern,
        glow,
    );
}

/// Draw the 3×3 Start logo with full contrast-guard options (`bar_bg` + `low_contrast`:
/// `"outline"`, `"lift"`, or `"as_is"`). Strictly preserves 90° sharp corners (`rx=0`)!
#[allow(clippy::too_many_arguments)]
pub fn draw_start_logo_with_options(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    size_px: i32,
    ink: Rgb,
    accent: Rgb,
    dark: bool,
    bar_bg: Rgb,
    low_contrast: &str,
    pattern: &str,
    colours: &str,
    active_states: &HashSet<String>,
    rule_pattern: Option<&crate::logo_patterns::LogoPattern>,
    glow: Option<(Rgb, u8, [i32; 4])>,
) {
    if let Some((gc, strength, bounds)) = glow {
        draw_start_glow(surf, bounds, gc, strength);
    }

    // Canonical NFUA brand emblem via shared dialogs::draw_nfua_logo_3x3 (strict 90° sharp corners!)
    // Skip shortcut if low_contrast protection needs to outline/lift against a matching custom bar bg.
    let nfua_needs_guard = low_contrast != "as_is"
        && low_contrast != "as-is"
        && (nfua_common_rs::theme::contrast_ratio_rgb(dialogs::NFUA_LOGO_BLUE, bar_bg)
            < LOGO_MIN_CONTRAST
            || nfua_common_rs::theme::contrast_ratio_rgb(dialogs::NFUA_LOGO_YELLOW, bar_bg)
                < LOGO_MIN_CONTRAST);
    if rule_pattern.is_none()
        && colours == "nfua"
        && pattern == "all"
        && active_states.is_empty()
        && !nfua_needs_guard
    {
        let x0 = cx - size_px / 2;
        let y0 = cy - size_px / 2;
        dialogs::draw_nfua_logo_3x3(surf, x0, y0, size_px);
        return;
    }

    let (m, sq, gap) = logo_grid_geometry(size_px);
    let x0 = cx - size_px / 2;
    let y0 = cy - size_px / 2;
    let off_col: Rgb = if dark { (0x44, 0x44, 0x44) } else { (0x90, 0x90, 0x90) };

    let mut squares: [Option<Rgb>; 9] = [None; 9];
    let mask = logo_pattern_mask(pattern);
    for i in 0..9 {
        if !mask[i] {
            continue;
        }
        let c = match colours {
            "nfua" => {
                if i == 4 {
                    dialogs::NFUA_LOGO_YELLOW
                } else {
                    dialogs::NFUA_LOGO_BLUE
                }
            }
            "esports" => {
                if i == 4 {
                    (0x38, 0xbd, 0xf8)
                } else {
                    (0x00, 0x78, 0xd7)
                }
            }
            "ua-dual" => {
                if i < 6 {
                    (0x00, 0x78, 0xff)
                } else {
                    (0xff, 0xd5, 0x00)
                }
            }
            "ua-left-flag" => match i {
                3 => (0x00, 0x78, 0xff),
                6 => (0xff, 0xd5, 0x00),
                _ => ink,
            },
            _ => ink,
        };
        squares[i] = Some(c);
    }

    if active_states.contains("game") {
        let green = (0x2b, 0xd9, 0x4a);
        squares = [
            None,
            Some(green),
            None,
            Some(green),
            None,
            Some(green),
            None,
            Some(green),
            None,
        ];
    }

    let safe_accent = nfua_common_rs::theme::ensure_visible_on_bg(
        accent,
        bar_bg,
        3.5,
    );

    // Rule layer (priority 60, above Game Mode 50, below Mic/Camera 80+)
    if let Some(rp) = rule_pattern {
        for i in 0..9 {
            match rp.squares[i] {
                crate::logo_patterns::SquareSpec::Base => {}
                crate::logo_patterns::SquareSpec::Ink => squares[i] = Some(ink),
                crate::logo_patterns::SquareSpec::Accent => squares[i] = Some(safe_accent),
                crate::logo_patterns::SquareSpec::Off => {
                    squares[i] = if rp.off_dark { Some(off_col) } else { None };
                }
                crate::logo_patterns::SquareSpec::Color(c) => squares[i] = Some(c),
            }
        }
    }

    if active_states.contains("mic") {
        squares[4] = Some((0xe8, 0x22, 0x2b));
    }
    if active_states.contains("camera") {
        squares[3] = Some((0x00, 0x80, 0x80));
        squares[5] = Some((0x00, 0x80, 0x80));
    }
    if active_states.contains("clock-ringing") {
        squares = [Some(safe_accent); 9];
    }

    // Strict 90° sharp corners (rx=0): exact integer pixel rectangles!
    for r in 0..3 {
        for c in 0..3 {
            if let Some(col) = squares[r * 3 + c] {
                let rx = x0 + m + c as i32 * (sq + gap);
                let ry = y0 + m + r as i32 * (sq + gap);
                paint_start_logo_square(surf, rx, ry, sq, col, ink, bar_bg, low_contrast);
            }
        }
    }
}

/// Remote-Active Security Alert palette for the Start button 3×3 NFUA emblem.
pub const REMOTE_ACTIVE_OUTER_RGB: Rgb = (0xef, 0x44, 0x44);
pub const REMOTE_ACTIVE_OUTER_HOVER_RGB: Rgb = (0xff, 0x4d, 0x4d);
pub const REMOTE_ACTIVE_CENTER_RGB: Rgb = (0xff, 0xd7, 0x00);

/// Render the Start button in unmistakable Remote-Active Security Alert mode:
/// - Subtle crimson red (`0xEF4444`) radial glow behind the Start button
/// - 8 outer NFUA 3×3 squares in vivid crimson red (`0xEF4444`, `#FF4D4D` on hover)
/// - Center NFUA square in bright gold (`0xFFD700`) for maximum contrast & brand identity
/// - 100% strict 90° sharp corners (`rx=0`) on every square and the edge accent bar
/// - Crisp 2 logical-px red accent bar along the Start button edge, DPI-scaled cleanly across
///   100%/125%/150%/175%/200%.
#[allow(clippy::too_many_arguments)]
pub fn draw_remote_active_start_button(
    surf: &mut ShmSurface,
    start_rect: [i32; 4],
    size_px: i32,
    scale: f32,
    hovered: bool,
    dark: bool,
    bar_bg: Rgb,
    ink: Rgb,
    low_contrast: &str,
    glow_bounds: [i32; 4],
    edge: crate::config::BarEdge,
) {
    let outer_rgb = if hovered {
        REMOTE_ACTIVE_OUTER_HOVER_RGB
    } else {
        REMOTE_ACTIVE_OUTER_RGB
    };
    let glow_strength: u8 = if dark {
        if hovered { 68 } else { 52 }
    } else if hovered {
        34
    } else {
        24
    };
    draw_start_glow(surf, glow_bounds, REMOTE_ACTIVE_OUTER_RGB, glow_strength);

    let [sx, sy, sw, sh] = start_rect;
    let cx = sx + sw / 2;
    let cy = sy + sh / 2;
    let (m, sq, gap) = logo_grid_geometry(size_px);
    let x0 = cx - size_px / 2;
    let y0 = cy - size_px / 2;

    // Strict 90° sharp corners (rx=0): exact integer pixel rectangles!
    for r in 0..3 {
        for c in 0..3 {
            let col = if r == 1 && c == 1 {
                REMOTE_ACTIVE_CENTER_RGB
            } else {
                outer_rgb
            };
            let rx = x0 + m + c * (sq + gap);
            let ry = y0 + m + r * (sq + gap);
            paint_start_logo_square(surf, rx, ry, sq, col, ink, bar_bg, low_contrast);
        }
    }

    // Crisp 2 logical-px red accent underline/bar (strict 90° sharp pixels, DPI-scaled).
    let bar_t = (2.0 * scale).round().max(2.0) as i32;
    let inset = (4.0 * scale).round().max(2.0) as i32;
    match edge {
        crate::config::BarEdge::Bottom => {
            let bw = (sw - inset * 2).max(4);
            let bx = sx + (sw - bw) / 2;
            surf.fill_rect(bx, sy + sh - bar_t, bw, bar_t, outer_rgb);
        }
        crate::config::BarEdge::Top => {
            let bw = (sw - inset * 2).max(4);
            let bx = sx + (sw - bw) / 2;
            surf.fill_rect(bx, sy, bw, bar_t, outer_rgb);
        }
        crate::config::BarEdge::Left => {
            let bh = (sh - inset * 2).max(4);
            let by = sy + (sh - bh) / 2;
            surf.fill_rect(sx, by, bar_t, bh, outer_rgb);
        }
        crate::config::BarEdge::Right => {
            let bh = (sh - inset * 2).max(4);
            let by = sy + (sh - bh) / 2;
            surf.fill_rect(sx + sw - bar_t, by, bar_t, bh, outer_rgb);
        }
    }
}

/// Draw the Safely Remove Hardware icon (USB plug + eject mark) on whole pixels, no smoothing.
pub fn draw_usb_eject_icon(surf: &mut ShmSurface, cx: i32, cy: i32, size_px: i32, ink: Rgb) {
    let s = size_px.max(12);
    let (x0, y0) = (cx - s / 2, cy - s / 2);
    // 14 x 14 unit grid; neighbouring parts share their rounded edges at every scale.
    let g = |u: i32| (u * s + 7) / 14;
    let mut bar = |l: i32, t: i32, r: i32, b: i32| {
        surf.fill_rect(x0 + g(l), y0 + g(t), g(r) - g(l), g(b) - g(t), ink);
    };
    // Plug with its two contacts
    bar(1, 0, 8, 1);
    bar(1, 1, 2, 4);
    bar(7, 1, 8, 4);
    bar(3, 2, 4, 3);
    bar(5, 2, 6, 3);
    // Housing, open at the lower right where the eject mark sits
    bar(0, 4, 9, 5);
    bar(0, 5, 1, 12);
    bar(8, 5, 9, 7);
    bar(1, 11, 6, 12);
    // Eject mark
    bar(8, 12, 14, 13);
    let (left, right, top, bottom) = (g(8), g(14), g(8), g(11));
    let rows = (bottom - top).max(1);
    for i in 0..rows {
        let inset = (right - left) * (rows - 1 - i) / (2 * rows);
        surf.fill_rect(x0 + left + inset, y0 + top + i, right - left - 2 * inset, 1, ink);
    }
}

// ---------------------------------------------------------------------------
// 2. Search Magnifier (Exact `glyphs.py` surface_magnifier: circle top-left, handle down-right)
// ---------------------------------------------------------------------------

pub fn glyph_height(scale: f32) -> i32 {
    (16.0 * scale * 7.0 / 8.0).round().max(8.0) as i32
}

pub fn draw_magnifier_glyph(surf: &mut ShmSurface, cx: i32, cy: i32, box_px: i32, h_px: i32, ink: Rgb) {
    let px = box_px.max(12) as u32;
    let h = h_px.min(px as i32) as f32;
    let Some(mut pm) = tiny_skia::Pixmap::new(px, px) else {
        return;
    };
    let lw = (h / 14.0).max(1.0);
    let off = (px as f32 - h) / 2.0;
    let r = ((h - lw) * 0.34).max(2.0);
    let ccx = off + r + lw / 2.0;
    let ccy = ccx;

    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(ink.0, ink.1, ink.2, 255);
    paint.anti_alias = true;
    let stroke = tiny_skia::Stroke {
        width: lw,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };
    if let Some(circle) = tiny_skia::PathBuilder::from_circle(ccx, ccy, r) {
        pm.stroke_path(
            &circle,
            &paint,
            &stroke,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    let k = r / std::f32::consts::SQRT_2;
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(ccx + k, ccy + k);
    pb.line_to(off + h - lw / 2.0, off + h - lw / 2.0);
    if let Some(line) = pb.finish() {
        pm.stroke_path(&line, &paint, &stroke, tiny_skia::Transform::identity(), None);
    }
    blit_premul_pixmap(surf, cx - (px as i32) / 2, cy - (px as i32) / 2, &pm);
}

// ---------------------------------------------------------------------------
// 3. Task View Glyph (Exact `taskview_icon.py` 40px Grid, Front Clears Back!)
// ---------------------------------------------------------------------------

pub fn draw_taskview_glyph(surf: &mut ShmSurface, cx: i32, cy: i32, size_px: i32, ink: Rgb) {
    let px = size_px.max(12) as usize;
    let k = px as f32 / 40.0;
    let scale_box = |b: (i32, i32, i32, i32)| -> (i32, i32, i32, i32) {
        (
            (b.0 as f32 * k).round() as i32,
            (b.1 as f32 * k).round() as i32,
            (b.2 as f32 * k).round() as i32,
            (b.3 as f32 * k).round() as i32,
        )
    };
    let back = scale_box((13, 8, 35, 26));
    let front = scale_box((6, 14, 28, 32));
    let s = (2.0 * k).round().max(1.0) as i32;

    let mut on = vec![0u8; px * px];
    let outline = |buf: &mut [u8], b: (i32, i32, i32, i32)| {
        let (x0, y0, x1, y1) = b;
        for y in y0.max(0)..y1.min(px as i32) {
            for x in x0.max(0)..x1.min(px as i32) {
                if x < x0 + s || x >= x1 - s || y < y0 + s || y >= y1 - s {
                    buf[y as usize * px + x as usize] = 1;
                }
            }
        }
    };
    outline(&mut on, back);
    // Front window clears the card behind it
    let (fx0, fy0, fx1, fy1) = front;
    for y in fy0.max(0)..fy1.min(px as i32) {
        for x in fx0.max(0)..fx1.min(px as i32) {
            on[y as usize * px + x as usize] = 0;
        }
    }
    outline(&mut on, front);

    let ox = cx - (px as i32) / 2;
    let oy = cy - (px as i32) / 2;
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let dst = surf.pixels_mut();
    for y in 0..px as i32 {
        let dy = oy + y;
        if dy < 0 || dy >= sh {
            continue;
        }
        for x in 0..px as i32 {
            if on[y as usize * px + x as usize] != 0 {
                let dx = ox + x;
                if dx >= 0 && dx < sw {
                    let off = ((dy * sw + dx) as usize) * 4;
                    dst[off] = ink.2;
                    dst[off + 1] = ink.1;
                    dst[off + 2] = ink.0;
                    dst[off + 3] = 255;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Tray Chevron (Up / Down / Left / Right)
// ---------------------------------------------------------------------------

pub fn draw_chevron_glyph(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    scale: f32,
    edge: BarEdge,
    ink: Rgb,
) {
    let mut w = (14.0 * scale).round().max(10.0) as u32;
    let mut h = (8.0 * scale).round().max(6.0) as u32;
    if edge.is_vertical() {
        std::mem::swap(&mut w, &mut h);
    }
    let Some(mut pm) = tiny_skia::Pixmap::new(w, h) else {
        return;
    };
    let wf = w as f32;
    let hf = h as f32;
    let lw = (w.max(h) as f32 / 14.0).max(1.2);
    let (long_s, short_s) = if edge.is_vertical() { (hf, wf) } else { (wf, hf) };
    let arm = ((long_s - lw) / 2.0).min(short_s - lw).max(2.0);
    let mcx = wf / 2.0;
    let mcy = hf / 2.0;

    let mut pb = tiny_skia::PathBuilder::new();
    match edge {
        BarEdge::Bottom => {
            let (yt, yb) = (mcy - arm / 2.0, mcy + arm / 2.0);
            pb.move_to(mcx - arm, yb);
            pb.line_to(mcx, yt);
            pb.line_to(mcx + arm, yb);
        }
        BarEdge::Top => {
            let (yt, yb) = (mcy - arm / 2.0, mcy + arm / 2.0);
            pb.move_to(mcx - arm, yt);
            pb.line_to(mcx, yb);
            pb.line_to(mcx + arm, yt);
        }
        BarEdge::Left => {
            let (xl, xr) = (mcx - arm / 2.0, mcx + arm / 2.0);
            pb.move_to(xl, mcy - arm);
            pb.line_to(xr, mcy);
            pb.line_to(xl, mcy + arm);
        }
        BarEdge::Right => {
            let (xl, xr) = (mcx - arm / 2.0, mcx + arm / 2.0);
            pb.move_to(xr, mcy - arm);
            pb.line_to(xl, mcy);
            pb.line_to(xr, mcy + arm);
        }
    }
    if let Some(path) = pb.finish() {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(ink.0, ink.1, ink.2, 255);
        paint.anti_alias = true;
        let stroke = tiny_skia::Stroke {
            width: lw,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(
            &path,
            &paint,
            &stroke,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    blit_premul_pixmap(surf, cx - (w as i32) / 2, cy - (h as i32) / 2, &pm);
}

// ---------------------------------------------------------------------------
// 5. Network Glyph (Exact `wired.svg`: Monitor top-right + RJ45 Plug bottom-left)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetKind {
    Wired,
    Wifi(u8),
    Disconnected,
    Airplane,
}

pub fn draw_network_glyph(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    h_px: i32,
    kind: NetKind,
    ink: Rgb,
    dark: bool,
) {
    let sz = (h_px + 4).max(16) as u32;
    let szi = sz as i32;
    let Some(mut pm) = tiny_skia::Pixmap::new(sz, sz) else {
        return;
    };
    let sf = sz as f32;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(ink.0, ink.1, ink.2, 255);
    paint.anti_alias = true;

    // Hard-pixel integer rectangle helper (zero fractional anti-alias blur at 100%-200%).
    let fill_px = |pm: &mut tiny_skia::Pixmap, x0: i32, y0: i32, w: i32, h: i32, col: Rgb| {
        if w <= 0 || h <= 0 {
            return;
        }
        let pw = pm.width() as i32;
        let ph = pm.height() as i32;
        let rx0 = x0.max(0);
        let ry0 = y0.max(0);
        let rx1 = (x0 + w).min(pw);
        let ry1 = (y0 + h).min(ph);
        if rx1 <= rx0 || ry1 <= ry0 {
            return;
        }
        let data = pm.data_mut();
        for y in ry0..ry1 {
            for x in rx0..rx1 {
                let off = ((y * pw + x) as usize) * 4;
                data[off] = col.0;
                data[off + 1] = col.1;
                data[off + 2] = col.2;
                data[off + 3] = 255;
            }
        }
    };
    let clear_px = |pm: &mut tiny_skia::Pixmap, x0: i32, y0: i32, w: i32, h: i32| {
        if w <= 0 || h <= 0 {
            return;
        }
        let pw = pm.width() as i32;
        let ph = pm.height() as i32;
        let rx0 = x0.max(0);
        let ry0 = y0.max(0);
        let rx1 = (x0 + w).min(pw);
        let ry1 = (y0 + h).min(ph);
        if rx1 <= rx0 || ry1 <= ry0 {
            return;
        }
        let data = pm.data_mut();
        for y in ry0..ry1 {
            for x in rx0..rx1 {
                let off = ((y * pw + x) as usize) * 4;
                data[off] = 0;
                data[off + 1] = 0;
                data[off + 2] = 0;
                data[off + 3] = 0;
            }
        }
    };

    match kind {
        NetKind::Wifi(level) => {
            let h = h_px as f32;
            let lw = if szi < 24 { 1.45 } else { (h / 13.0).round().max(2.0) };
            let y0 = ((sf - h) / 2.0).floor();
            let mcx = (sf / 2.0).floor() + if sz % 2 == 1 { 0.5 } else { 0.0 };
            let dot_r = (lw * 0.85).max(1.35);
            let base = (y0 + h - dot_r).round();
            let r_max = (base - (y0 + lw / 2.0)).max(3.0);

            if let Some(dot) = tiny_skia::PathBuilder::from_circle(mcx, base, dot_r) {
                pm.fill_path(
                    &dot,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    tiny_skia::Transform::identity(),
                    None,
                );
            }
            let stroke = tiny_skia::Stroke {
                width: lw,
                line_cap: tiny_skia::LineCap::Round,
                ..Default::default()
            };
            for i in 1..=3 {
                let r = (r_max * (i as f32) / 3.0).round().max(2.5);
                let a_alpha = if i <= level.max(1) as i32 { 255u8 } else { 102u8 };
                let mut ap = tiny_skia::Paint::default();
                ap.set_color_rgba8(ink.0, ink.1, ink.2, a_alpha);
                ap.anti_alias = true;
                let mut pb = tiny_skia::PathBuilder::new();
                let steps = 20;
                for st in 0..=steps {
                    let deg = 225.0 + 90.0 * (st as f32 / steps as f32);
                    let rad = deg.to_radians();
                    let ax = mcx + r * rad.cos();
                    let ay = base + r * rad.sin();
                    if st == 0 {
                        pb.move_to(ax, ay);
                    } else {
                        pb.line_to(ax, ay);
                    }
                }
                if let Some(p) = pb.finish() {
                    pm.stroke_path(&p, &ap, &stroke, tiny_skia::Transform::identity(), None);
                }
            }
        }
        NetKind::Airplane => {
            // Crisp horizontal right-pointing airplane silhouette on an integer-aligned centerline,
            // clearly legible at 100% (18 px) through 200% (32 px).
            let t_body = (sf / 9.0).round().max(2.0) as i32; // 2 px @ 100%, 4 px @ 200%
            let cy_top = (szi - t_body) / 2;
            let cy_mid = cy_top as f32 + (t_body as f32) * 0.5;
            let x_tail = (sf * 0.08).round() as i32;
            let x_nose = szi - (sf * 0.06).round() as i32;
            let wing_x_front = (sf * 0.64).round() as i32;
            let wing_x_back = (sf * 0.42).round() as i32;
            let wing_x_tip_front = (sf * 0.46).round() as i32;
            let wing_x_tip_back = (sf * 0.30).round() as i32;
            let wing_y_top = (sf * 0.08).round() as i32;
            let wing_y_bot = szi - wing_y_top;
            let tail_x_back = x_tail;
            let tail_x_front = (sf * 0.25).round() as i32;
            let tail_y_top = (sf * 0.24).round() as i32;
            let tail_y_bot = szi - tail_y_top;

            // Fuselage bar (strictly pixel-snapped horizontal bar + tapered nose)
            let nose_len = (sf * 0.14).round().max(2.0) as i32;
            fill_px(&mut pm, x_tail + 1, cy_top, (x_nose - nose_len - (x_tail + 1)).max(2), t_body, ink);
            // Tapered nose & swept wings + tail fin rendered crisp with exact symmetry
            let mut pb = tiny_skia::PathBuilder::new();
            // Nose cone
            pb.move_to((x_nose - nose_len) as f32, cy_top as f32);
            pb.line_to(x_nose as f32, cy_mid);
            pb.line_to((x_nose - nose_len) as f32, (cy_top + t_body) as f32);
            pb.close();
            // Upper swept wing
            pb.move_to(wing_x_front as f32, cy_top as f32);
            pb.line_to(wing_x_tip_front as f32, wing_y_top as f32);
            pb.line_to(wing_x_tip_back as f32, wing_y_top as f32);
            pb.line_to(wing_x_back as f32, cy_top as f32);
            pb.close();
            // Lower swept wing (exact mirror)
            pb.move_to(wing_x_front as f32, (cy_top + t_body) as f32);
            pb.line_to(wing_x_tip_front as f32, wing_y_bot as f32);
            pb.line_to(wing_x_tip_back as f32, wing_y_bot as f32);
            pb.line_to(wing_x_back as f32, (cy_top + t_body) as f32);
            pb.close();
            // Upper tail fin
            pb.move_to(tail_x_front as f32, cy_top as f32);
            pb.line_to((tail_x_back + 2) as f32, tail_y_top as f32);
            pb.line_to(tail_x_back as f32, tail_y_top as f32);
            pb.line_to((tail_x_back + 1) as f32, cy_top as f32);
            pb.close();
            // Lower tail fin (exact mirror)
            pb.move_to(tail_x_front as f32, (cy_top + t_body) as f32);
            pb.line_to((tail_x_back + 2) as f32, tail_y_bot as f32);
            pb.line_to(tail_x_back as f32, tail_y_bot as f32);
            pb.line_to((tail_x_back + 1) as f32, (cy_top + t_body) as f32);
            pb.close();
            if let Some(p) = pb.finish() {
                let mut hp = tiny_skia::Paint::default();
                hp.set_color_rgba8(ink.0, ink.1, ink.2, 255);
                hp.anti_alias = sz >= 24;
                pm.fill_path(
                    &p,
                    &hp,
                    tiny_skia::FillRule::Winding,
                    tiny_skia::Transform::identity(),
                    None,
                );
            }
        }
        NetKind::Wired | NetKind::Disconnected => {
            // Hard-pixel integer geometry matching `icons/net/wired.svg` (Monitor top-right +
            // RJ45 Ethernet plug bottom-left): zero fractional anti-alias blur at 100%-200%.
            let t = (sf / 15.0).round().max(1.0) as i32; // 1 px @ 100%/125%, 2 px @ 150%-200%
            let tp = if szi >= 30 { 2 } else { 1 };

            // RJ45 Ethernet plug (bottom-left) with guaranteed symmetric pins & dead-center cord
            let plug_x0 = (sf * 0.04).round().max(1.0) as i32;
            let plug_y0 = (sf * 0.48).round() as i32;
            let plug_h = ((sf * 0.34).round() as i32).max(3 * t + 2);
            let min_plug_w = 2 * t + 2 * tp + 3;
            let mut plug_w = ((sf * 0.34).round() as i32).max(min_plug_w);
            if (plug_w - t) % 2 != 0 {
                plug_w += 1;
            }
            let plug_x1 = plug_x0 + plug_w;
            let plug_y1 = (plug_y0 + plug_h).min(szi - 2 * t);
            let cord_x = plug_x0 + (plug_w - t) / 2;
            let cord_y1 = (szi - (sf * 0.03).round() as i32).min(szi);

            // Monitor (top-right) with clean separation gap around the plug
            let mon_x0 = (sf * 0.29).round() as i32;
            let mon_y0 = (sf * 0.08).round().max(1.0) as i32;
            let mon_x1 = (szi - (sf * 0.04).round().max(1.0) as i32).max(mon_x0 + 6 * t);
            let mon_y1 = (sf * 0.65).round() as i32;
            let gap = t.max(1);

            // Monitor top, right, partial left (above plug), partial bottom (right of plug)
            fill_px(&mut pm, mon_x0, mon_y0, mon_x1 - mon_x0, t, ink);
            fill_px(&mut pm, mon_x1 - t, mon_y0, t, mon_y1 - mon_y0, ink);
            let mon_left_y1 = (plug_y0 - gap).max(mon_y0 + t);
            fill_px(&mut pm, mon_x0, mon_y0, t, mon_left_y1 - mon_y0, ink);
            let mon_bot_x0 = (plug_x1 + gap).min(mon_x1 - t);
            fill_px(&mut pm, mon_bot_x0, mon_y1 - t, mon_x1 - mon_bot_x0, t, ink);

            // Monitor neck & foot (centered on monitor)
            let neck_x = mon_x0 + (mon_x1 - mon_x0 - t) / 2;
            let foot_y = (sf * 0.84).round().min(sf - t as f32) as i32;
            fill_px(&mut pm, neck_x, mon_y1, t, (foot_y - mon_y1).max(t), ink);
            let mut foot_w = ((sf * 0.30).round() as i32).max(3 * t);
            if (foot_w - t) % 2 != 0 {
                foot_w += 1;
            }
            let foot_x0 = neck_x - (foot_w - t) / 2;
            fill_px(&mut pm, foot_x0, foot_y, foot_w, t, ink);

            // RJ45 plug frame
            fill_px(&mut pm, plug_x0, plug_y0, plug_w, t, ink);
            fill_px(&mut pm, plug_x0, plug_y1 - t, plug_w, t, ink);
            fill_px(&mut pm, plug_x0, plug_y0, t, plug_y1 - plug_y0, ink);
            fill_px(&mut pm, plug_x1 - t, plug_y0, t, plug_y1 - plug_y0, ink);

            // Two symmetric RJ45 pins hanging from plug top
            let pin_span = plug_w - 2 * t;
            let side_gap = ((pin_span - 2 * tp) / 3).max(1);
            let pin1_x = plug_x0 + t + side_gap;
            let pin2_x = plug_x1 - t - side_gap - tp;
            let pin_h = ((plug_y1 - plug_y0 - 2 * t) / 2).max(1);
            fill_px(&mut pm, pin1_x, plug_y0 + t, tp, pin_h, ink);
            fill_px(&mut pm, pin2_x, plug_y0 + t, tp, pin_h, ink);

            // Bottom Ethernet cable cord (dead center)
            fill_px(&mut pm, cord_x, plug_y1, t, (cord_y1 - plug_y1).max(t), ink);

            if kind == NetKind::Disconnected {
                let off_col: Rgb = if dark { (0xff, 0x5a, 0x4f) } else { (0xc4, 0x23, 0x1a) };
                // Crisp pixel-snapped red X in bottom-right with 1px knockout clearance
                let x_sz = ((sf * 0.36).round() as i32).max(5);
                let bx0 = szi - x_sz;
                let by0 = szi - x_sz;
                clear_px(&mut pm, bx0 - 1, by0 - 1, x_sz + 2, x_sz + 2);
                let arm = t.max(1);
                for i in 0..x_sz {
                    fill_px(&mut pm, bx0 + i, by0 + i, arm, arm, off_col);
                    fill_px(&mut pm, bx0 + (x_sz - 1 - i), by0 + i, arm, arm, off_col);
                }
            }
        }
    }

    blit_premul_pixmap(surf, cx - (sz as i32) / 2, cy - (sz as i32) / 2, &pm);
}

/// Red slash over a muted app's icon (top left to bottom right), with a rim in the background
/// colour so it stays readable on any icon.
pub fn draw_mute_slash(surf: &mut ShmSurface, x: i32, y: i32, size: i32, red: Rgb, rim: Rgb) {
    let size = size.max(8);
    let Some(mut pm) = tiny_skia::Pixmap::new(size as u32, size as u32) else {
        return;
    };
    let s = size as f32;
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(s * 0.12, s * 0.12);
    pb.line_to(s * 0.88, s * 0.88);
    let Some(path) = pb.finish() else { return };
    let w = (s / 10.0).max(1.5);
    for (col, width) in [(rim, w * 2.2), (red, w)] {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(col.0, col.1, col.2, 255);
        paint.anti_alias = true;
        let stroke = tiny_skia::Stroke {
            width,
            ..Default::default()
        };
        pm.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
    }
    blit_premul_pixmap(surf, x, y, &pm);
}

/// Microphone: capsule, holder arc and stand, stroked in `ink` inside a `box_px` square centred
/// on (`cx`, `cy`). Muted adds the red slash of the speaker glyph, rimmed in `rim`.
#[allow(clippy::too_many_arguments)]
pub fn draw_mic_glyph(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    box_px: i32,
    ink: Rgb,
    muted: bool,
    red: Rgb,
    rim: Rgb,
) {
    let size = box_px.max(10);
    let Some(mut pm) = tiny_skia::Pixmap::new(size as u32, size as u32) else {
        return;
    };
    let s = size as f32;
    let lw = (s / 12.0).max(1.25);
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(ink.0, ink.1, ink.2, 255);
    paint.anti_alias = true;
    // Capsule
    let (cw, ch) = (s * 0.30, s * 0.50);
    let (cx0, cy0) = ((s - cw) / 2.0, s * 0.08);
    if let Some(r) = tiny_skia::Rect::from_xywh(cx0, cy0, cw, ch) {
        let mut pb = tiny_skia::PathBuilder::new();
        let rad = cw / 2.0;
        pb.move_to(r.left(), r.top() + rad);
        pb.quad_to(r.left(), r.top(), r.left() + rad, r.top());
        pb.quad_to(r.right(), r.top(), r.right(), r.top() + rad);
        pb.line_to(r.right(), r.bottom() - rad);
        pb.quad_to(r.right(), r.bottom(), r.left() + rad, r.bottom());
        pb.quad_to(r.left(), r.bottom(), r.left(), r.bottom() - rad);
        pb.close();
        if let Some(path) = pb.finish() {
            pm.fill_path(&path, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
        }
    }
    // Holder arc, stem and foot
    let mut pb = tiny_skia::PathBuilder::new();
    let (al, ar, at) = (s * 0.22, s * 0.78, s * 0.40);
    let ab = s * 0.70;
    pb.move_to(al, at);
    pb.cubic_to(al, ab + s * 0.02, ar, ab + s * 0.02, ar, at);
    pb.move_to(s / 2.0, ab);
    pb.line_to(s / 2.0, s * 0.88);
    pb.move_to(s * 0.32, s * 0.90);
    pb.line_to(s * 0.68, s * 0.90);
    if let Some(path) = pb.finish() {
        let stroke = tiny_skia::Stroke {
            width: lw,
            line_cap: tiny_skia::LineCap::Round,
            ..Default::default()
        };
        pm.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
    }
    let (x, y) = (cx - size / 2, cy - size / 2);
    blit_premul_pixmap(surf, x, y, &pm);
    if muted {
        draw_mute_slash(surf, x, y, size, red, rim);
    }
}

// ---------------------------------------------------------------------------
// 6. Volume Speaker Glyph (Exact `glyphs.py` surface_volume: Outline Speaker + Waves / X)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn draw_speaker_glyph(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    box_px: i32,
    h_px: i32,
    level: u8,
    muted: bool,
    ink: Rgb,
) {
    let px = box_px.max(14) as u32;
    let h = h_px.min(px as i32) as f32;
    let Some(mut pm) = tiny_skia::Pixmap::new(px, px) else {
        return;
    };

    let lw = (h / 14.0).max(1.0);
    let t = lw.round().max(1.0);
    let wave_w = (h * 0.62).round();
    let spk_w = (h * 0.46).round();
    let total = spk_w + wave_w;
    let x0 = ((px as f32 - total) / 2.0).floor();
    let y0 = ((px as f32 - h) / 2.0).floor();
    let body_h = (h * 0.36).round().max(t * 2.0 + 2.0);
    let body_w = (spk_w * 0.38).round().max(2.0 * t + 1.0);
    let mcy = y0 + h / 2.0;
    let by = (mcy - body_h / 2.0).round();
    let cone_x = x0 + body_w - t;
    let cx1 = x0 + spk_w;

    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(ink.0, ink.1, ink.2, 255);
    paint.anti_alias = true;

    // Outline speaker body (even-odd)
    let mut bpb = tiny_skia::PathBuilder::new();
    if let Some(outer) = tiny_skia::Rect::from_xywh(x0, by, body_w, body_h) {
        bpb.push_rect(outer);
    }
    if body_w > 2.0 * t && body_h > 2.0 * t {
        if let Some(inner) =
            tiny_skia::Rect::from_xywh(x0 + t, by + t, body_w - 2.0 * t, body_h - 2.0 * t)
        {
            bpb.push_rect(inner);
        }
    }
    if let Some(p) = bpb.finish() {
        pm.fill_path(
            &p,
            &paint,
            tiny_skia::FillRule::EvenOdd,
            tiny_skia::Transform::identity(),
            None,
        );
    }

    // Outline speaker cone (even-odd) + straight vertical mouth edge
    let mut cpb = tiny_skia::PathBuilder::new();
    cpb.move_to(cone_x, by);
    cpb.line_to(cx1, y0);
    cpb.line_to(cx1, y0 + h);
    cpb.line_to(cone_x, by + body_h);
    cpb.close();
    cpb.move_to(cone_x + t, by + t);
    cpb.line_to(cx1 - t, y0 + 2.0 * t);
    cpb.line_to(cx1 - t, y0 + h - 2.0 * t);
    cpb.line_to(cone_x + t, by + body_h - t);
    cpb.close();
    if let Some(p) = cpb.finish() {
        pm.fill_path(
            &p,
            &paint,
            tiny_skia::FillRule::EvenOdd,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    if let Some(mouth) = tiny_skia::Rect::from_xywh(cx1 - t, y0, t, h) {
        pm.fill_rect(mouth, &paint, tiny_skia::Transform::identity(), None);
    }

    let stroke = tiny_skia::Stroke {
        width: lw,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };

    if muted {
        let d = (wave_w * 0.48).max(3.0);
        let mx = x0 + spk_w + wave_w * 0.55;
        let mut xpb = tiny_skia::PathBuilder::new();
        xpb.move_to(mx - d / 2.0, mcy - d / 2.0);
        xpb.line_to(mx + d / 2.0, mcy + d / 2.0);
        xpb.move_to(mx + d / 2.0, mcy - d / 2.0);
        xpb.line_to(mx - d / 2.0, mcy + d / 2.0);
        if let Some(p) = xpb.finish() {
            pm.stroke_path(&p, &paint, &stroke, tiny_skia::Transform::identity(), None);
        }
    } else {
        let lit: usize = if level == 0 {
            0
        } else if level < 34 {
            1
        } else if level < 67 {
            2
        } else {
            3
        };
        let wx = x0 + spk_w + t.max(1.0);
        let a_rad = 44.0f32.to_radians();
        let radii = [wave_w * 0.38, wave_w * 0.68, wave_w * 0.98];
        for (i, r) in radii.iter().enumerate() {
            let alpha = if i < lit { 255u8 } else { 102u8 };
            let mut wp = tiny_skia::Paint::default();
            wp.set_color_rgba8(ink.0, ink.1, ink.2, alpha);
            wp.anti_alias = true;
            let rad = (r - lw / 2.0)
                .min((h / 2.0 - lw / 2.0) / a_rad.sin().max(0.2))
                .max(1.0);
            let acx = wx - r * 0.45;
            let mut pb = tiny_skia::PathBuilder::new();
            let steps = 12;
            for st in 0..=steps {
                let ang = -a_rad + 2.0 * a_rad * (st as f32 / steps as f32);
                let px_a = acx + rad * ang.cos();
                let py_a = mcy + rad * ang.sin();
                if st == 0 {
                    pb.move_to(px_a, py_a);
                } else {
                    pb.line_to(px_a, py_a);
                }
            }
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &wp, &stroke, tiny_skia::Transform::identity(), None);
            }
        }
    }

    blit_premul_pixmap(surf, cx - (px as i32) / 2, cy - (px as i32) / 2, &pm);
}

// ---------------------------------------------------------------------------
// 7. Action Center Speech Bubble (Exact `glyphs.py` surface_bubble + 3×5 Digits Inside!)
// ---------------------------------------------------------------------------

fn pixel_digit(ch: char) -> [&'static str; 5] {
    match ch {
        '0' => ["###", "#.#", "#.#", "#.#", "###"],
        '1' => [".#.", "##.", ".#.", ".#.", "###"],
        '2' => ["###", "..#", "###", "#..", "###"],
        '3' => ["###", "..#", "###", "..#", "###"],
        '4' => ["#.#", "#.#", "###", "..#", "..#"],
        '5' => ["###", "#..", "###", "..#", "###"],
        '6' => ["###", "#..", "###", "#.#", "###"],
        '7' => ["###", "..#", ".#.", ".#.", ".#."],
        '8' => ["###", "#.#", "###", "#.#", "###"],
        '9' => ["###", "#.#", "###", "..#", "###"],
        '+' => ["...", ".#.", "###", ".#.", "..."],
        _ => ["...", "...", "...", "...", "..."],
    }
}

pub fn draw_ac_bubble_glyph(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    box_px: i32,
    h_px: i32,
    ink: Rgb,
    unread: u32,
) {
    let px = box_px.max(16) as u32;
    let h = h_px.min(px as i32);
    let Some(mut pm) = tiny_skia::Pixmap::new(px, px) else {
        return;
    };
    let lw = (h as f32 / 14.0).max(1.0);
    let t = lw.round().max(1.0) as i32;
    let w = h + (h % 2);
    let x0 = (px as i32 - w) / 2;
    let y0 = (px as i32 - h) / 2;
    let body_h = (h as f32 * 0.78).round() as i32;

    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(ink.0, ink.1, ink.2, 255);
    paint.anti_alias = true;

    // Rounded outline frame
    let inset = t as f32 / 2.0;
    let rx = x0 as f32 + inset;
    let ry = y0 as f32 + inset;
    let rw = w as f32 - t as f32;
    let rh = body_h as f32 - t as f32;
    let r = (lw * 0.65).min(2.0).min(rw / 2.0).min(rh / 2.0);
    let k = 0.552_284_8 * r;
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(rx + r, ry);
    pb.line_to(rx + rw - r, ry);
    pb.cubic_to(rx + rw - r + k, ry, rx + rw, ry + r - k, rx + rw, ry + r);
    pb.line_to(rx + rw, ry + rh - r);
    pb.cubic_to(
        rx + rw,
        ry + rh - r + k,
        rx + rw - r + k,
        ry + rh,
        rx + rw - r,
        ry + rh,
    );
    pb.line_to(rx + r, ry + rh);
    pb.cubic_to(rx + r - k, ry + rh, rx, ry + rh - r + k, rx, ry + rh - r);
    pb.line_to(rx, ry + r);
    pb.cubic_to(rx, ry + r - k, rx + r - k, ry, rx + r, ry);
    pb.close();
    if let Some(p) = pb.finish() {
        let stroke = tiny_skia::Stroke {
            width: t as f32,
            ..Default::default()
        };
        pm.stroke_path(&p, &paint, &stroke, tiny_skia::Transform::identity(), None);
    }

    // Speech tail on lower-right + interior punch-out
    let tx = (x0 + w - (w as f32 * 0.28).round() as i32) as f32;
    let tail = (h - body_h + t) as f32;
    let tf = t as f32;
    let byf = (y0 + body_h) as f32;
    let mut tpb = tiny_skia::PathBuilder::new();
    tpb.move_to(tx - tail - tf, byf - tf);
    tpb.line_to(tx, byf - tf);
    tpb.line_to(tx, (y0 + h) as f32);
    tpb.close();
    if let Some(p) = tpb.finish() {
        pm.fill_path(
            &p,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    let mut cpb = tiny_skia::PathBuilder::new();
    cpb.move_to(tx - tail + tf, byf - tf);
    cpb.line_to(tx - tf, byf - tf);
    cpb.line_to(tx - tf, (y0 + h) as f32 - 2.0 * tf);
    cpb.close();
    if let Some(p) = cpb.finish() {
        let clear_p = tiny_skia::Paint {
            blend_mode: tiny_skia::BlendMode::Clear,
            ..Default::default()
        };
        pm.fill_path(
            &p,
            &clear_p,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }

    // Unread count as crisp 3×5 pixel digits INSIDE the bubble (exact glyphs.py!)
    if unread > 0 {
        let text = if unread <= 9 {
            unread.to_string()
        } else {
            "9+".to_string()
        };
        let cell = ((body_h - 4 * t) / 5).max(1);
        let fw = text.len() as i32 * 3 * cell + (text.len() as i32 - 1) * cell;
        let fx = x0 + (w - fw) / 2;
        let fy = y0 + (body_h - 5 * cell) / 2;
        for (i, ch) in text.chars().enumerate() {
            let rows = pixel_digit(ch);
            for (ry_i, row) in rows.iter().enumerate() {
                for (rx_i, c) in row.chars().enumerate() {
                    if c == '#' {
                        if let Some(rect) = tiny_skia::Rect::from_xywh(
                            (fx + i as i32 * 4 * cell + rx_i as i32 * cell) as f32,
                            (fy + ry_i as i32 * cell) as f32,
                            cell as f32,
                            cell as f32,
                        ) {
                            pm.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                        }
                    }
                }
            }
        }
    }

    blit_premul_pixmap(surf, cx - (px as i32) / 2, cy - (px as i32) / 2, &pm);
}

// ---------------------------------------------------------------------------
// 8. R25 Hidden-Process Wall Crisp Orange Dot Badge (1:1 with tasks.py `.wall-dot`)
// ---------------------------------------------------------------------------

/// Draw the signature R25 orange/amber dot badge at the top-right corner of a withdrawn task button.
///
/// Matches Python Beta 1.3 `tasks.py` (`wall_dot`: 8×8 logical = 16×16 physical px at 200%,
/// `margin_top=4`, `margin_end=5`, `#f59e0b` dark / `#b45309` light fill with 1 logical px bar_bg ring).
pub fn draw_wall_dot(
    surf: &mut ShmSurface,
    btn_rect: [i32; 4],
    scale: f32,
    dot_fill: Rgb,
    ring_bg: Rgb,
) -> [i32; 4] {
    let p = |l: f32| (l * scale).round() as i32;
    let outer = p(8.0).max(8);
    let border = p(1.0).max(1);
    let mt = p(4.0);
    let me = p(5.0);
    let dx = btn_rect[0] + btn_rect[2] - outer - me;
    let dy = btn_rect[1] + mt;

    if let Some(mut pm) = tiny_skia::Pixmap::new(outer as u32, outer as u32) {
        let half = outer as f32 * 0.5;
        if let Some(ring_path) = tiny_skia::PathBuilder::from_circle(half, half, half) {
            let mut rp = tiny_skia::Paint::default();
            rp.set_color_rgba8(ring_bg.0, ring_bg.1, ring_bg.2, 255);
            rp.anti_alias = true;
            pm.fill_path(
                &ring_path,
                &rp,
                tiny_skia::FillRule::Winding,
                tiny_skia::Transform::identity(),
                None,
            );
        }
        let inner_r = (half - border as f32).max(2.0);
        if let Some(dot_path) = tiny_skia::PathBuilder::from_circle(half, half, inner_r) {
            let mut dp = tiny_skia::Paint::default();
            dp.set_color_rgba8(dot_fill.0, dot_fill.1, dot_fill.2, 255);
            dp.anti_alias = true;
            pm.fill_path(
                &dot_path,
                &dp,
                tiny_skia::FillRule::Winding,
                tiny_skia::Transform::identity(),
                None,
            );
        }
        blit_premul_pixmap(surf, dx, dy, &pm);
    }

    [dx, dy, outer, outer]
}

#[cfg(test)]
mod net_glyph_tests {
    use super::*;

    #[test]
    fn wired_glyph_has_zero_antialiased_blur_pixels_at_all_scales() {
        let bg: Rgb = (0x10, 0x10, 0x10);
        let ink: Rgb = (0xff, 0xff, 0xff);
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let gh = glyph_height(scale);
            let mut surf = ShmSurface::new_offscreen(64, 64);
            surf.fill_rect(0, 0, 64, 64, bg);
            draw_network_glyph(&mut surf, 32, 32, gh, NetKind::Wired, ink, true);
            let px = surf.pixels();
            let mut lit = 0usize;
            for chunk in px.as_chunks::<4>().0 {
                let rgb = (chunk[2], chunk[1], chunk[0]);
                assert!(
                    rgb == bg || rgb == ink,
                    "wired glyph at scale={scale} (gh={gh}) produced blurry intermediate pixel {rgb:?}"
                );
                if rgb == ink {
                    lit += 1;
                }
            }
            assert!(lit >= 30, "wired glyph at scale={scale} drew too few pixels: {lit}");
        }

        // Optional visual inspection sheet when NFUA_DUMP_NET_GLYPHS is set
        if let Ok(out_path) = std::env::var("NFUA_DUMP_NET_GLYPHS") {
            let scales = [1.0f32, 1.25, 1.5, 1.75, 2.0];
            let kinds = [
                NetKind::Wired,
                NetKind::Disconnected,
                NetKind::Wifi(4),
                NetKind::Airplane,
            ];
            let cell = 44i32;
            let w = (scales.len() as i32) * cell;
            let h = (kinds.len() as i32) * cell;
            let mut sheet = ShmSurface::new_offscreen(w as u32, h as u32);
            sheet.fill_rect(0, 0, w, h, (0x14, 0x14, 0x14));
            for (r, &kind) in kinds.iter().enumerate() {
                for (c, &sc) in scales.iter().enumerate() {
                    let cx = c as i32 * cell + cell / 2;
                    let cy = r as i32 * cell + cell / 2;
                    draw_network_glyph(&mut sheet, cx, cy, glyph_height(sc), kind, ink, true);
                }
            }
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            for px in sheet.pixels().as_chunks::<4>().0 {
                ppm.push(px[2]);
                ppm.push(px[1]);
                ppm.push(px[0]);
            }
            let _ = std::fs::write(&out_path, ppm);
        }
    }
}
