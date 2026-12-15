//! Pure-math UI kernels: analytical signed distance fields (squircles, circles), exact
//! anti-aliased coverage, squircle scanline insets for X11 SHAPE masks, and an OKLCH
//! perceptual colour engine (Björn Ottosson's Oklab matrices, no external crates).
//!
//! Everything here is a pure function of its inputs (no X connection, no globals), so it is
//! cheap to unit-test and safe to call from any paint path.
//!
//! * **Squircles** are superellipse corners: the corner arc is the unit ball of the `L_n`
//!   norm instead of a circle. `n = 2` is the classic circular arc, `n = 4` (the default,
//!   [`SQUIRCLE_N`]) gives continuous curvature where the arc meets the straight edge, so
//!   rounded cards and pills never show the visible "kink" of a circular corner.
//! * **Coverage** is `0.5 - distance` clamped to `0..=1` at the pixel centre: fully inside
//!   pixels get exactly the fill colour, the one-pixel rim in between is blended, so curves
//!   stay crisp at 100 %, 150 % and 200 % without going soft.
//! * **OKLCH** is the cylindrical form of Oklab (L = perceived lightness `0..=1`, C = chroma,
//!   h = hue in degrees). Hover tints, borders and readable foregrounds are derived there,
//!   so extreme custom accents (neon yellow, pure black, hot pink) never turn muddy or
//!   invisible.
//!
//! Iron Rule #1: nothing here is ever used to round the NFUA 3x3 logo; `r <= 0` always
//! yields the exact sharp box.

use nfua_common_rs::shm_surface::ShmSurface;

/// RGB triple (`(r, g, b)`, 8 bit per channel).
pub type Rgb = (u8, u8, u8);

/// Default superellipse exponent: continuous-curvature squircle corners.
pub const SQUIRCLE_N: f32 = 4.0;

/// Floating window contour shared by the WM and client-painted borders.
/// An exponent above two gives zero curvature at the straight-edge joins.
pub const WINDOW_N: f32 = 3.10;

/// Maximum logical window corner radius (`0.0..=23.6` lpx) supported across SSD & CSD frames.
pub const MAX_WINDOW_RADIUS_LPX: f32 = 23.6;

/// 4x4 ordered Bayer matrix for smooth 8-bit shadow dithering with zero banding.
const BAYER_4X4: [u8; 16] = [
    0, 8, 2, 10,
    12, 4, 14, 6,
    3, 11, 1, 9,
    15, 7, 13, 5,
];

/// T91 3-layer Gaussian outer drop-shadow parameters (`[ambient, mid, contact]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct T91ShadowParams {
    pub sigma1_lpx: f32,
    pub dy1_lpx: f32,
    pub amp1: f32,
    pub sigma2_lpx: f32,
    pub dy2_lpx: f32,
    pub amp2: f32,
    pub sigma0_lpx: f32,
    pub amp0: f32,
}

impl T91ShadowParams {
    pub const ACTIVE: Self = Self {
        sigma1_lpx: 3.4,
        dy1_lpx: 2.6,
        amp1: 0.16,
        sigma2_lpx: 1.1,
        dy2_lpx: 0.7,
        amp2: 0.13,
        sigma0_lpx: 0.65,
        amp0: 0.08,
    };

    pub const INACTIVE: Self = Self {
        sigma1_lpx: 2.4,
        dy1_lpx: 1.4,
        amp1: 0.09,
        sigma2_lpx: 0.85,
        dy2_lpx: 0.5,
        amp2: 0.07,
        sigma0_lpx: 0.65,
        amp0: 0.04,
    };

    #[inline]
    pub const fn for_focus(active: bool) -> Self {
        if active { Self::ACTIVE } else { Self::INACTIVE }
    }
}

/// T91 outer shadow pads `(left, right, top, bottom)` in physical pixels for `scale` (`12/8/16 lpx`).
#[inline]
pub fn t91_shadow_pads(scale: f32) -> (i32, i32, i32, i32) {
    let s = scale.max(1.0);
    let side = (12.0 * s).round() as i32;
    let top = (8.0 * s).round() as i32;
    let bottom = (16.0 * s).round() as i32;
    (side.max(4), side.max(4), top.max(4), bottom.max(6))
}

/// T91 outer edge fade span in physical pixels (`(3 * scale).max(2)`), guaranteeing literal `0`
/// alpha at the outermost strip boundary (`edge_min == 255` over `#FFFFFF`).
#[inline]
pub fn t91_edge_fade_px(scale: f32) -> i32 {
    (3.0 * scale.max(1.0)).round().max(2.0) as i32
}

/// Smooth C1 outer-edge fade multiplier `[0.0, 1.0]` at integer distance `dist_from_outer >= 0`
/// from the strip's free outer boundary (`0` -> literal `0.0`, `>= fade_px` -> `1.0`).
#[inline]
pub fn t91_edge_fade_factor(dist_from_outer: i32, fade_px: i32) -> f32 {
    if dist_from_outer <= 0 {
        return 0.0;
    }
    if fade_px <= 1 || dist_from_outer >= fade_px {
        return 1.0;
    }
    let t = (dist_from_outer as f32 / fade_px as f32).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Exact horizontal half-width at height `dy` of the superellipse `|x|^n + |y|^n = rad^n`.
#[inline]
pub fn superellipse_dx(rad: f32, dy: f32, n: f32) -> f32 {
    if rad <= 0.0 {
        return 0.0;
    }
    let dy = dy.abs();
    if dy <= 0.0 {
        return rad;
    }
    if dy >= rad {
        return 0.0;
    }
    if n == 2.0 {
        (rad * rad - dy * dy).max(0.0).sqrt()
    } else if n == 4.0 {
        let (r2, d2) = (rad * rad, dy * dy);
        (r2 * r2 - d2 * d2).max(0.0).sqrt().sqrt()
    } else {
        (rad.powf(n) - dy.powf(n)).max(0.0).powf(1.0 / n)
    }
}

/// Shared G2 window box SDF (`WINDOW_N = 3.10`, `r <= 0.0` is crisp `90°` sharp).
#[inline]
pub fn g2_window_sdf(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let (hx, hy) = (w * 0.5, h * 0.5);
    sdf_squircle_box(px, py, hx, hy, hx, hy, r, WINDOW_N)
}

/// Shared G2 upper-left corner SDF (`WINDOW_N = 3.10`) in canonical `(px, py)` corner coords.
#[inline]
pub fn g2_corner_sdf(px: f32, py: f32, r: f32) -> f32 {
    if r <= 0.0 || px >= r || py >= r {
        return -px.min(py);
    }
    sdf_squircle_box(px, py, r, r, r, r, r, WINDOW_N)
}

/// Sub-pixel integrated outer coverage of the G2 window corner at canonical `(ux, uy)` for
/// continuous radius `r` (`0.0..=23.6 * scale`). Folding about `x = y` keeps mirrors exact.
#[inline]
pub fn g2_outer_coverage(ux: i32, uy: i32, r: f32, distance: f32) -> f32 {
    if r <= 0.0 {
        return if ux >= 0 && uy >= 0 { 1.0 } else { 0.0 };
    }
    if distance.abs() > std::f32::consts::FRAC_1_SQRT_2 || (ux.max(uy) as f32) >= r {
        return aa_coverage(distance);
    }
    let u = r - ux.max(uy) as f32;
    let v = r - uy.min(ux) as f32;
    let mut area = 0.0f32;
    for i in 0..8 {
        let offset = (u - (i as f32 + 0.5) / 8.0).max(0.0);
        let span = superellipse_dx(r, offset, WINDOW_N);
        area += (span - v + 1.0).clamp(0.0, 1.0);
    }
    area / 8.0
}

/// Evaluate the T91 3-layer analytical Gaussian outer drop shadow alpha at `(lx, ly)` in window
/// coordinates (`[0..w] x [0..h]` with G2 corner radius `r`).
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn t91_shadow_alpha(
    lx: f32,
    ly: f32,
    w: f32,
    h: f32,
    r: f32,
    scale: f32,
    active: bool,
    edge_fade_factor: f32,
) -> f32 {
    if edge_fade_factor <= 0.0 {
        return 0.0;
    }
    let p = T91ShadowParams::for_focus(active);
    let s = scale.max(1.0);
    let d0 = g2_window_sdf(lx, ly, w, h, r).max(0.0);
    let d1 = g2_window_sdf(lx, ly - p.dy1_lpx * s, w, h, r).max(0.0);
    let d2 = g2_window_sdf(lx, ly - p.dy2_lpx * s, w, h, r).max(0.0);
    let s1 = p.sigma1_lpx * s;
    let s2 = p.sigma2_lpx * s;
    let s0 = p.sigma0_lpx * s;
    let a1 = p.amp1 * (-d1 * d1 / (2.0 * s1 * s1)).exp();
    let a2 = p.amp2 * (-d2 * d2 / (2.0 * s2 * s2)).exp();
    let a0 = p.amp0 * (-d0 * d0 / (2.0 * s0 * s0)).exp();
    let raw = 1.0 - (1.0 - a1) * (1.0 - a2) * (1.0 - a0);
    (raw * edge_fade_factor).clamp(0.0, 1.0)
}

/// Blend T91 shadow `alpha` over `bg` at screen/strip pixel `(px, py)` with 4x4 Bayer dithering.
/// Leaves `bg` bit-identical whenever `alpha <= 0.0005` (`edge_min == 255` over `#FFFFFF`).
#[inline]
pub fn t91_apply_shadow_rgb(bg: Rgb, alpha: f32, px: i32, py: i32) -> Rgb {
    if alpha <= 0.0005 {
        return bg;
    }
    let keep = (1.0 - alpha).clamp(0.0, 1.0);
    let bayer = BAYER_4X4[(((py & 3) * 4 + (px & 3)) as usize) & 15] as f32;
    let dither = (bayer - 7.5) * (1.0 / 16.0) * (alpha * 4.0).min(1.0);
    let ch = |v: u8| ((f32::from(v) * keep + dither).round().clamp(0.0, 255.0)) as u8;
    (ch(bg.0), ch(bg.1), ch(bg.2))
}

/// WCAG 2.x AA contrast for normal text.
pub const WCAG_AA: f32 = 4.5;

// -------------------------------------------------------------------------------------------------
// Analytical SDF primitives
// -------------------------------------------------------------------------------------------------

/// `(a^n + b^n)^(1/n)` for non-negative `a`, `b`, with exact fast paths for `n = 2` and `n = 4`.
#[inline]
fn ln_norm(a: f32, b: f32, n: f32) -> f32 {
    if n == 2.0 {
        a.hypot(b)
    } else if n == 4.0 {
        let (a2, b2) = (a * a, b * b);
        (a2 * a2 + b2 * b2).sqrt().sqrt()
    } else {
        (a.powf(n) + b.powf(n)).powf(1.0 / n)
    }
}

/// Signed distance from `(px, py)` to a box centred on `(cx, cy)` with half extents
/// `(hx, hy)` whose corners are superellipse arcs of radius `r` and exponent `n`
/// (negative inside, positive outside, in pixels).
///
/// * `r <= 0.0` is the exact sharp box (Iron Rule #1 / Classic geometry).
/// * `n = 2.0` is the exact circular rounded box.
/// * `n > 2.0` uses the first-order distance `(‖q‖ₙ - r) / |∇‖q‖ₙ|`, which is exact on the
///   straight edges and on the curve itself (the zero set), and within a small fraction of
///   a pixel across the anti-aliased rim. Deep inside the arc the gradient correction fades
///   out, keeping the field continuous and monotonic.
#[allow(clippy::too_many_arguments)]
pub fn sdf_squircle_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32, n: f32) -> f32 {
    let (hx, hy) = (hx.max(0.0), hy.max(0.0));
    let (ax, ay) = ((px - cx).abs(), (py - cy).abs());
    let r = r.min(hx).min(hy);
    if r <= 0.0 {
        let (qx, qy) = (ax - hx, ay - hy);
        return qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0);
    }
    let n = if n.is_finite() && n >= 1.0 { n } else { SQUIRCLE_N };
    let (qx, qy) = (ax - (hx - r), ay - (hy - r));
    if qx > 0.0 && qy > 0.0 {
        let norm = ln_norm(qx, qy, n);
        // Gradient of the L_n norm: ((qx/N)^(n-1), (qy/N)^(n-1)); its length is 1 for n = 2.
        let g = if n == 2.0 {
            1.0
        } else {
            let (u, v) = (qx / norm, qy / norm);
            let e = n - 1.0;
            let (gu, gv) = if n == 4.0 { (u * u * u, v * v * v) } else { (u.powf(e), v.powf(e)) };
            gu.hypot(gv).max(1e-6)
        };
        // Fade the gradient correction in from the arc centre (where the direction is
        // undefined and the straight branches have |∇| = 1) to the curve, so the field stays
        // continuous and monotonic inside while being first-order exact on the rim.
        let w = (norm / r).min(1.0);
        (norm - r) / (1.0 + (g - 1.0) * w)
    } else {
        qx.max(qy) - r
    }
}

/// Signed distance from `(px, py)` to the circle of radius `r` centred on `(cx, cy)`.
#[inline]
pub fn sdf_circle(px: f32, py: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (px - cx).hypot(py - cy) - r
}

/// Pixel coverage of a shape whose signed distance at the pixel centre is `dist`:
/// `1.0` fully inside, `0.0` fully outside, linear across the one-pixel rim.
#[inline]
pub fn aa_coverage(dist: f32) -> f32 {
    (0.5 - dist).clamp(0.0, 1.0)
}

/// Pixels cut from the start of a corner scanline of a squircle mask.
///
/// `dy` is the vertical distance from the scanline's pixel centre to the corner arc's
/// centre row (`r - row - 0.5` for row `row` counted from the curved edge); a pixel stays
/// when its centre lies inside the curve. With `n = 2.0` this is bit-identical to the
/// circular `nfua_common_rs::window_geom::rounded_shape_rects` scanlines, so SHAPE masks and
/// painted fills share one geometry. Pure arithmetic: a whole `r`-row corner takes well
/// under the 2 µs budget of a resize.
pub fn squircle_inset_x(dy: f32, r: f32, n: f32) -> i32 {
    if r <= 0.0 {
        return 0;
    }
    let dy = dy.abs();
    let dx = if dy >= r {
        0.0
    } else if n == 2.0 {
        (r * r - dy * dy).max(0.0).sqrt()
    } else {
        let n = if n.is_finite() && n >= 1.0 { n } else { SQUIRCLE_N };
        if n == 4.0 {
            let (r2, d2) = (r * r, dy * dy);
            (r2 * r2 - d2 * d2).max(0.0).sqrt().sqrt()
        } else {
            (r.powf(n) - dy.powf(n)).max(0.0).powf(1.0 / n)
        }
    };
    (r - dx - 0.5).ceil().max(0.0) as i32
}

// -------------------------------------------------------------------------------------------------
// Anti-aliased squircle fill / stroke on ShmSurface
// -------------------------------------------------------------------------------------------------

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
    let mix = |d: u8, s: u8| (f32::from(d) + (f32::from(s) - f32::from(d)) * alpha).round().clamp(0.0, 255.0) as u8;
    buf[idx] = mix(buf[idx], col.2);
    buf[idx + 1] = mix(buf[idx + 1], col.1);
    buf[idx + 2] = mix(buf[idx + 2], col.0);
    buf[idx + 3] = 255;
}

/// Continue an existing rectangular client border around the four corners using the shared
/// concentric G2 window curve (`WINDOW_N = 3.10`). The WM clips the exterior and blends the
/// outer rim, so only the inner edge needs coverage here. Never repaint the rest of the client.
pub fn paint_csd_corners(surf: &mut ShmSurface, radius: i32, border: i32, color: Rgb) {
    paint_csd_corners_f(surf, radius.max(0) as f32, border, color);
}

/// Continuous-radius variant of [`paint_csd_corners`] (`radius` in physical px).
pub fn paint_csd_corners_f(surf: &mut ShmSurface, radius: f32, border: i32, color: Rgb) {
    let (w, h) = (surf.width() as i32, surf.height() as i32);
    let rf = radius.min((w.min(h) / 2) as f32).max(0.0);
    let r = rf.ceil() as i32;
    if rf <= border as f32 || border <= 0 {
        return;
    }
    let bf = border as f32;
    let buf = surf.pixels_mut();
    for y in border..r {
        for x in border..r {
            let sd_outer = g2_corner_sdf(x as f32 + 0.5, y as f32 + 0.5, rf);
            let d = sd_outer + bf;
            if d > -0.5 {
                let border_cov = aa_coverage(-d);
                for row in [y, h - 1 - y] {
                    for col in [x, w - 1 - x] {
                        blend_px(buf, (row * w + col) as usize * 4, color, border_cov);
                    }
                }
            }
        }
    }
}

/// Clip `(x, y, w, h)` to the surface: `(x0, y0, x1, y1)` or `None` when nothing is visible.
fn clip(surf: &ShmSurface, x: i32, y: i32, w: i32, h: i32) -> Option<(i32, i32, i32, i32)> {
    let (sw, sh) = (surf.width() as i32, surf.height() as i32);
    let (x0, y0, x1, y1) = (x.max(0), y.max(0), (x + w).min(sw), (y + h).min(sh));
    (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
}

/// Anti-aliased filled squircle box (`r` physical px, exponent `n`). `r <= 0` is a plain
/// sharp rectangle; the radius is clamped to half the short side.
///
/// Rows between the corners are flat span fills; only the `2r` corner rows evaluate the
/// distance field.
#[allow(clippy::too_many_arguments)]
pub fn fill_squircle_rect(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r: i32, n: f32, col: Rgb) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 {
        surf.fill_rect(x, y, w, h, col);
        return;
    }
    let Some((x0, y0, x1, y1)) = clip(surf, x, y, w, h) else { return };
    let (hx, hy) = (w as f32 * 0.5, h as f32 * 0.5);
    let (cx, cy) = (x as f32 + hx, y as f32 + hy);
    let rf = r as f32;
    let stride = surf.width() as usize;
    let mut flat_rows = Vec::new();
    {
        let buf = surf.pixels_mut();
        for py in y0..y1 {
            if py >= y + r && py < y + h - r {
                flat_rows.push(py);
                continue;
            }
            let fy = py as f32 + 0.5;
            let row = py as usize * stride;
            for px in x0..x1 {
                let d = sdf_squircle_box(px as f32 + 0.5, fy, cx, cy, hx, hy, rf, n);
                blend_px(buf, (row + px as usize) * 4, col, aa_coverage(d));
            }
        }
    }
    if let (Some(&a), Some(&b)) = (flat_rows.first(), flat_rows.last()) {
        surf.fill_rect(x0, a, x1 - x0, b - a + 1, col);
    }
}

/// Anti-aliased squircle border of `thickness` px drawn inside the box edge.
#[allow(clippy::too_many_arguments)]
pub fn stroke_squircle_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    thickness: i32,
    n: f32,
    col: Rgb,
) {
    if w <= 0 || h <= 0 || thickness <= 0 {
        return;
    }
    let r = r.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 {
        surf.stroke_rect(x, y, w, h, thickness, col);
        return;
    }
    let Some((x0, y0, x1, y1)) = clip(surf, x, y, w, h) else { return };
    let (hx, hy) = (w as f32 * 0.5, h as f32 * 0.5);
    let (cx, cy) = (x as f32 + hx, y as f32 + hy);
    let (rf, t) = (r as f32, thickness as f32);
    // Beyond `band` px from the left / right edge (outside corner rows) coverage is zero.
    let band = r.max(thickness + 1);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let row = py as usize * stride;
        let mut px_at = |px: i32| {
            let d = sdf_squircle_box(px as f32 + 0.5, fy, cx, cy, hx, hy, rf, n);
            let cov = aa_coverage(d).min(aa_coverage(-d - t));
            blend_px(buf, (row + px as usize) * 4, col, cov);
        };
        if py < y + band || py >= y + h - band {
            (x0..x1).for_each(&mut px_at);
        } else {
            (x0..(x + band).min(x1)).for_each(&mut px_at);
            ((x + w - band).max(x0).max((x + band).min(x1))..x1).for_each(&mut px_at);
        }
    }
}

/// Anti-aliased filled circle (traffic-light dots, radio knobs).
pub fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, col: Rgb) {
    if r <= 0.0 {
        return;
    }
    let reach = r.ceil() as i32 + 1;
    let (bx, by) = (cx.floor() as i32 - reach, cy.floor() as i32 - reach);
    let Some((x0, y0, x1, y1)) = clip(surf, bx, by, 2 * reach + 2, 2 * reach + 2) else { return };
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        for px in x0..x1 {
            let d = sdf_circle(px as f32 + 0.5, py as f32 + 0.5, cx, cy, r);
            blend_px(buf, (py as usize * stride + px as usize) * 4, col, aa_coverage(d));
        }
    }
}

// -------------------------------------------------------------------------------------------------
// OKLCH perceptual colour engine
// -------------------------------------------------------------------------------------------------

#[inline]
fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn linear_to_srgb(c: f64) -> f64 {
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// Linear sRGB (`0..=1`) → Oklab `(L, a, b)`.
fn linear_to_oklab(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let l = 0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b;
    let m = 0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b;
    let s = 0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b;
    let (l, m, s) = (l.cbrt(), m.cbrt(), s.cbrt());
    (
        0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s,
        1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s,
        0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s,
    )
}

/// Oklab `(L, a, b)` → linear sRGB (may fall outside `0..=1` when out of gamut).
fn oklab_to_linear(lab_l: f64, a: f64, b: f64) -> (f64, f64, f64) {
    let l = lab_l + 0.396_337_777_4 * a + 0.215_803_757_3 * b;
    let m = lab_l - 0.105_561_345_8 * a - 0.063_854_172_8 * b;
    let s = lab_l - 0.089_484_177_5 * a - 1.291_485_548_0 * b;
    let (l, m, s) = (l * l * l, m * m * m, s * s * s);
    (
        4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
        -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
        -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s,
    )
}

fn lch_to_linear(l: f64, c: f64, h_deg: f64) -> (f64, f64, f64) {
    let h = h_deg.to_radians();
    oklab_to_linear(l, c * h.cos(), c * h.sin())
}

fn in_gamut((r, g, b): (f64, f64, f64)) -> bool {
    const EPS: f64 = 1e-5;
    (-EPS..=1.0 + EPS).contains(&r) && (-EPS..=1.0 + EPS).contains(&g) && (-EPS..=1.0 + EPS).contains(&b)
}

/// 8-bit sRGB → OKLCH `(L 0..=1, C >= 0, h degrees 0..360)`.
pub fn srgb_to_oklch(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let lin = |c: u8| srgb_to_linear(f64::from(c) / 255.0);
    let (l, a, bb) = linear_to_oklab(lin(r), lin(g), lin(b));
    let c = a.hypot(bb);
    let h = if c < 1e-7 { 0.0 } else { bb.atan2(a).to_degrees().rem_euclid(360.0) };
    (l as f32, c as f32, h as f32)
}

/// OKLCH → 8-bit sRGB with gamut clipping that keeps lightness and hue: chroma is reduced
/// (binary search) until the colour fits the sRGB cube, so an over-saturated request never
/// shifts hue or lightness the way per-channel clamping does.
pub fn oklch_to_srgb(l: f32, c: f32, h: f32) -> (u8, u8, u8) {
    let l = f64::from(l).clamp(0.0, 1.0);
    let c = f64::from(c).max(0.0);
    let h = f64::from(h);
    let mut lin = lch_to_linear(l, c, h);
    if !in_gamut(lin) {
        let (mut lo, mut hi) = (0.0, c);
        for _ in 0..28 {
            let mid = (lo + hi) * 0.5;
            if in_gamut(lch_to_linear(l, mid, h)) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lin = lch_to_linear(l, lo, h);
    }
    let to8 = |v: f64| (linear_to_srgb(v.clamp(0.0, 1.0)) * 255.0).round().clamp(0.0, 255.0) as u8;
    (to8(lin.0), to8(lin.1), to8(lin.2))
}

/// WCAG relative luminance of an 8-bit sRGB colour (`0..=1`).
pub fn relative_luminance((r, g, b): Rgb) -> f32 {
    let lin = |c: u8| srgb_to_linear(f64::from(c) / 255.0);
    (0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)) as f32
}

/// WCAG contrast ratio between two colours (`1.0..=21.0`).
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Perceptual distance (Euclidean ΔE in Oklab) between two colours; ~0.02 is just noticeable.
pub fn delta_e_ok(a: Rgb, b: Rgb) -> f32 {
    let lab = |c: Rgb| {
        let lin = |v: u8| srgb_to_linear(f64::from(v) / 255.0);
        linear_to_oklab(lin(c.0), lin(c.1), lin(c.2))
    };
    let (p, q) = (lab(a), lab(b));
    ((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2) + (p.2 - q.2).powi(2)).sqrt() as f32
}

/// Foreground for text / glyphs on `bg` that always meets WCAG AA (≥ 4.5 : 1).
///
/// Prefers a near-white or near-black ink lightly tinted with the background's own hue (it
/// reads as part of the theme rather than a pasted-on grey) and falls back to pure white or
/// black, whichever contrasts more. Pure white / black reach at least 4.58 : 1 on every
/// sRGB colour, so the guarantee holds for any accent: neon yellow, cyan, hot pink, black.
pub fn readable_fg_for(bg: Rgb) -> Rgb {
    let (_, c, h) = srgb_to_oklch(bg.0, bg.1, bg.2);
    let on_white = contrast_ratio(bg, (255, 255, 255));
    let on_black = contrast_ratio(bg, (0, 0, 0));
    let tint_c = (c * 0.25).min(0.03);
    let tinted = if on_white >= on_black { oklch_to_srgb(0.985, tint_c, h) } else { oklch_to_srgb(0.16, tint_c, h) };
    if contrast_ratio(bg, tinted) >= WCAG_AA + 0.2 {
        tinted
    } else if on_white >= on_black {
        (255, 255, 255)
    } else {
        (0, 0, 0)
    }
}

/// Step `l` by `step` towards lighter (`dir > 0`) or darker; flips direction when the step
/// would leave the usable range, so a hover on pure white / pure black still shows.
fn step_lightness(l: f32, step: f32, lighter: bool) -> f32 {
    let up = (l + step).min(0.99);
    let down = (l - step).max(0.0);
    if lighter {
        if l + step <= 0.985 { up } else { down }
    } else if l - step >= 0.03 {
        down
    } else {
        up
    }
}

/// Hover tint for a surface `bg` carrying the theme `accent`: a small, perceptually uniform
/// lightness step (lighter on dark themes, darker on light ones) with a touch of the accent's
/// hue. Works for any accent: grey accents only shift lightness, neon accents are capped in
/// chroma so the hover never glows or turns muddy.
pub fn derive_hover_tint(bg: Rgb, accent: Rgb, is_dark: bool) -> Rgb {
    let (bl, bc, bh) = srgb_to_oklch(bg.0, bg.1, bg.2);
    let (_, ac, ah) = srgb_to_oklch(accent.0, accent.1, accent.2);
    let l = step_lightness(bl, if is_dark { 0.07 } else { 0.055 }, is_dark);
    let (c, h) = if ac > 0.02 {
        (bc + (ac.min(0.12) - bc) * 0.3, ah)
    } else {
        (bc, bh)
    };
    oklch_to_srgb(l, c.max(0.0), h)
}

/// Hairline border for a surface `bg`: a clear lightness step away from the surface (lighter
/// on dark themes, darker on light ones) in the surface's own hue, so borders stay visible on
/// pure black and pure white and never vanish into saturated surfaces.
pub fn derive_border_for(bg: Rgb, is_dark: bool) -> Rgb {
    let (l, c, h) = srgb_to_oklch(bg.0, bg.1, bg.2);
    let l2 = step_lightness(l, if is_dark { 0.16 } else { 0.14 }, is_dark);
    oklch_to_srgb(l2, (c * 0.8).min(0.08), h)
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: f32 = SQUIRCLE_N;

    #[test]
    fn squircle_sdf_is_symmetric_in_both_axes() {
        let (cx, cy, hx, hy, r) = (50.0, 30.0, 40.0, 20.0, 12.0);
        for i in 0..40 {
            for j in 0..30 {
                let (dx, dy) = (i as f32 * 1.13, j as f32 * 0.97);
                let d = sdf_squircle_box(cx + dx, cy + dy, cx, cy, hx, hy, r, N);
                for (sx, sy) in [(-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
                    let e = sdf_squircle_box(cx + sx * dx, cy + sy * dy, cx, cy, hx, hy, r, N);
                    assert!((d - e).abs() < 1e-4, "({dx},{dy}) {d} vs {e}");
                }
            }
        }
    }

    #[test]
    fn squircle_sdf_grows_monotonically_along_rays() {
        let (cx, cy, hx, hy, r) = (0.0, 0.0, 30.0, 18.0, 10.0);
        for k in 0..32 {
            let a = k as f32 / 32.0 * std::f32::consts::TAU;
            let mut prev = f32::NEG_INFINITY;
            for s in 0..200 {
                let t = s as f32 * 0.25;
                let d = sdf_squircle_box(t * a.cos(), t * a.sin(), cx, cy, hx, hy, r, N);
                assert!(d >= prev - 1e-4, "angle {a}: {prev} -> {d} at t={t}");
                prev = d;
            }
        }
    }

    #[test]
    fn squircle_sdf_zero_set_and_edges_are_exact() {
        // Straight edges: exact distance.
        let d = sdf_squircle_box(0.0, -25.0, 0.0, 0.0, 40.0, 20.0, 8.0, N);
        assert!((d - 5.0).abs() < 1e-5);
        let d = sdf_squircle_box(0.0, 0.0, 0.0, 0.0, 40.0, 20.0, 8.0, N);
        assert!((d + 20.0).abs() < 1e-5);
        // A point on the superellipse corner has distance ~0.
        let r = 8.0f32;
        let (ccx, ccy) = (32.0f32, 12.0f32);
        for k in 1..9 {
            let t = k as f32 / 10.0 * std::f32::consts::FRAC_PI_2;
            let (c, s) = (t.cos(), t.sin());
            let px = ccx + r * c.signum() * c.abs().powf(2.0 / N);
            let py = ccy + r * s.signum() * s.abs().powf(2.0 / N);
            let d = sdf_squircle_box(px, py, 0.0, 0.0, 40.0, 20.0, r, N);
            assert!(d.abs() < 1e-3, "{d}");
        }
        // n = 2 reproduces the circular rounded box; r = 0 the sharp box.
        let circ = 32.0f32.hypot(12.0);
        let d = sdf_squircle_box(32.0 + 10.0, 12.0 + 10.0, 0.0, 0.0, 40.0, 20.0, 8.0, 2.0);
        assert!((d - (200.0f32.sqrt() - 8.0)).abs() < 1e-4, "{d} {circ}");
        let d = sdf_squircle_box(43.0, 24.0, 0.0, 0.0, 40.0, 20.0, 0.0, N);
        assert!((d - 5.0).abs() < 1e-5);
    }

    #[test]
    fn squircle_is_fuller_than_the_circle_with_the_same_radius() {
        // At 45 degrees into the corner the squircle still covers what the circle cuts.
        let p = (32.0 + 6.2, 12.0 + 6.2);
        let sq = sdf_squircle_box(p.0, p.1, 0.0, 0.0, 40.0, 20.0, 8.0, N);
        let ci = sdf_squircle_box(p.0, p.1, 0.0, 0.0, 40.0, 20.0, 8.0, 2.0);
        assert!(sq < 0.0 && ci > 0.0, "squircle {sq}, circle {ci}");
    }

    #[test]
    fn coverage_is_clamped_and_linear_across_the_rim() {
        assert_eq!(aa_coverage(-3.0), 1.0);
        assert_eq!(aa_coverage(3.0), 0.0);
        assert_eq!(aa_coverage(0.0), 0.5);
        assert!((aa_coverage(0.25) - 0.25).abs() < 1e-6);
        assert!((sdf_circle(3.0, 4.0, 0.0, 0.0, 5.0)).abs() < 1e-6);
    }

    #[test]
    fn squircle_insets_match_circular_scanlines_and_shrink_down_the_corner() {
        // n = 2 is bit-identical to the circular SHAPE scanlines of the common crate.
        for r in [3i32, 8, 14, 28] {
            let rects = nfua_common_rs::window_geom::rounded_shape_rects(200, 120, r);
            for row in 0..r {
                let inset = squircle_inset_x(r as f32 - (row as f32 + 0.5), r as f32, 2.0);
                assert_eq!(inset, rects[row as usize].x as i32, "r={r} row={row}");
            }
        }
        // Squircle insets: non-increasing towards the straight edge, never deeper than the circle.
        let r = 16.0;
        let mut prev = i32::MAX;
        for row in 0..16 {
            let dy = r - (row as f32 + 0.5);
            let s = squircle_inset_x(dy, r, N);
            assert!(s <= prev);
            assert!(s <= squircle_inset_x(dy, r, 2.0));
            prev = s;
        }
        assert_eq!(squircle_inset_x(0.5, r, N), 0);
        assert_eq!(squircle_inset_x(3.0, 0.0, N), 0);
    }

    fn px(s: &ShmSurface, x: i32, y: i32) -> Rgb {
        let i = ((y as usize) * (s.width() as usize) + x as usize) * 4;
        let p = s.pixels();
        (p[i + 2], p[i + 1], p[i])
    }

    #[test]
    fn squircle_fill_is_crisp_symmetric_and_sharp_at_zero_radius() {
        let (bg, fg) = ((10, 20, 30), (240, 200, 40));
        let mut s = ShmSurface::new_offscreen(80, 50);
        s.clear(bg);
        fill_squircle_rect(&mut s, 5, 5, 70, 40, 14, N, fg);
        assert_eq!(px(&s, 5, 5), bg, "corner cut");
        assert_eq!(px(&s, 40, 5), fg, "top edge solid");
        assert_eq!(px(&s, 40, 25), fg, "interior solid");
        for y in 0..50 {
            for x in 0..80 {
                assert_eq!(px(&s, x, y), px(&s, 79 - x, y), "x mirror {x},{y}");
                assert_eq!(px(&s, x, y), px(&s, x, 49 - y), "y mirror {x},{y}");
            }
        }
        let mut sharp = ShmSurface::new_offscreen(20, 20);
        sharp.clear(bg);
        fill_squircle_rect(&mut sharp, 2, 2, 16, 16, 0, N, fg);
        assert_eq!(px(&sharp, 2, 2), fg, "r = 0 keeps the 90 degree corner");
        assert_eq!(px(&sharp, 1, 1), bg);
    }

    #[test]
    fn squircle_stroke_draws_only_the_rim() {
        let (bg, fg) = ((0, 0, 0), (255, 255, 255));
        let mut s = ShmSurface::new_offscreen(100, 40);
        s.clear(bg);
        stroke_squircle_rect(&mut s, 0, 0, 100, 40, 20, 2, N, fg);
        assert_eq!(px(&s, 50, 0), fg);
        assert_eq!(px(&s, 50, 1), fg);
        assert_eq!(px(&s, 50, 20), bg, "interior untouched");
        assert_eq!(px(&s, 0, 0), bg, "outside the corner untouched");
    }

    #[test]
    fn oklch_round_trips_every_channel_ramp_and_extremes() {
        let mut samples: Vec<Rgb> = vec![(0, 0, 0), (255, 255, 255), (255, 255, 0), (0, 255, 255), (255, 0, 102), (0, 120, 215)];
        for v in (0..=255u8).step_by(15) {
            samples.extend([(v, 0, 0), (0, v, 0), (0, 0, v), (v, v, v), (v, 255 - v, v.wrapping_mul(7))]);
        }
        for c in samples {
            let (l, ch, h) = srgb_to_oklch(c.0, c.1, c.2);
            let back = oklch_to_srgb(l, ch, h);
            let err = |a: u8, b: u8| (i32::from(a) - i32::from(b)).abs();
            assert!(err(c.0, back.0) <= 1 && err(c.1, back.1) <= 1 && err(c.2, back.2) <= 1, "{c:?} -> {back:?}");
        }
        let (l, c, _) = srgb_to_oklch(255, 255, 255);
        assert!((l - 1.0).abs() < 1e-3 && c < 1e-3);
        let (l, _, _) = srgb_to_oklch(0, 0, 0);
        assert!(l.abs() < 1e-6);
    }

    #[test]
    fn gamut_clipping_keeps_lightness_and_hue() {
        // A wildly over-saturated request lands inside sRGB with the same L and h.
        let (l, h) = (0.7, 140.0);
        let out = oklch_to_srgb(l, 0.9, h);
        let (l2, _, h2) = srgb_to_oklch(out.0, out.1, out.2);
        assert!((l2 - l).abs() < 0.01, "lightness {l2}");
        assert!((h2 - h).abs() < 2.0, "hue {h2}");
    }

    #[test]
    fn readable_foreground_meets_wcag_aa_on_extreme_colours() {
        for bg in [(0, 0, 0), (255, 255, 255), (255, 255, 0), (0, 255, 255), (255, 0, 102), (118, 118, 118), (0, 120, 215)] {
            let fg = readable_fg_for(bg);
            let cr = contrast_ratio(bg, fg);
            assert!(cr >= WCAG_AA, "{bg:?} -> {fg:?}: {cr}");
        }
        // Exhaustive-ish sweep of the cube.
        for r in (0..=255).step_by(17) {
            for g in (0..=255).step_by(17) {
                for b in (0..=255).step_by(17) {
                    let bg = (r as u8, g as u8, b as u8);
                    assert!(contrast_ratio(bg, readable_fg_for(bg)) >= WCAG_AA, "{bg:?}");
                }
            }
        }
        assert!((contrast_ratio((0, 0, 0), (255, 255, 255)) - 21.0).abs() < 0.01);
    }

    #[test]
    fn hover_and_border_stay_visible_on_extreme_surfaces_and_accents() {
        let accents = [(255, 255, 0), (0, 0, 0), (255, 0, 102), (0, 255, 255), (128, 128, 128)];
        for (bg, dark) in [((0, 0, 0), true), ((18, 22, 30), true), ((255, 255, 255), false), ((243, 243, 243), false)] {
            for acc in accents {
                let hov = derive_hover_tint(bg, acc, dark);
                assert!(delta_e_ok(bg, hov) >= 0.04, "hover {bg:?}/{acc:?} -> {hov:?}");
                // Hover is a subtle surface: text on it stays readable.
                assert!(contrast_ratio(hov, readable_fg_for(hov)) >= WCAG_AA);
                // Chroma stays tame: never a neon glow.
                let (_, c, _) = srgb_to_oklch(hov.0, hov.1, hov.2);
                assert!(c <= 0.06, "hover chroma {c} for {acc:?}");
            }
            let border = derive_border_for(bg, dark);
            assert!(delta_e_ok(bg, border) >= 0.1, "border {bg:?} -> {border:?}");
        }
        // Lighter on dark, darker on light.
        let (lb, _, _) = srgb_to_oklch(18, 22, 30);
        let h = derive_hover_tint((18, 22, 30), (0, 120, 215), true);
        assert!(srgb_to_oklch(h.0, h.1, h.2).0 > lb);
        let h = derive_hover_tint((250, 250, 250), (0, 120, 215), false);
        assert!(srgb_to_oklch(h.0, h.1, h.2).0 < srgb_to_oklch(250, 250, 250).0);
    }

    #[test]
    fn t91_shadow_edge_fade_reaches_zero_and_g2_supports_23_6_lpx() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let r = MAX_WINDOW_RADIUS_LPX * scale;
            let (pl, pr, pt, pb) = t91_shadow_pads(scale);
            assert!(pl >= 12 && pr >= 12 && pt >= 8 && pb >= 16);
            let fade = t91_edge_fade_px(scale);
            assert!(fade >= 2);
            assert_eq!(t91_edge_fade_factor(0, fade), 0.0);
            assert_eq!(
                t91_shadow_alpha(-pl as f32 + 0.5, 200.0, 800.0, 600.0, r, scale, true, t91_edge_fade_factor(0, fade)),
                0.0
            );
            assert_eq!(t91_apply_shadow_rgb((255, 255, 255), 0.0, 0, 0), (255, 255, 255));
            let near = t91_shadow_alpha(400.0, 600.5, 800.0, 600.0, r, scale, true, 1.0);
            let far = t91_shadow_alpha(400.0, 600.5 + 8.0 * scale, 800.0, 600.0, r, scale, true, 1.0);
            assert!(near > far && near <= 0.36 && far > 0.0, "scale={scale}: near={near} far={far}");
            let inactive = t91_shadow_alpha(400.0, 600.5, 800.0, 600.0, r, scale, false, 1.0);
            assert!(inactive > 0.0 && inactive < near);
            // G2 SDF at r = 23.6 * scale stays continuous at straight edge join and 90 deg at r=0.
            let sd_join = g2_corner_sdf(r + 0.5, 0.5, r);
            assert!((sd_join + 0.5).abs() < 1e-4, "scale={scale} sd_join={sd_join}");
            assert!((g2_corner_sdf(0.5, 0.5, 0.0) + 0.5).abs() < 1e-5);
        }
        // Concentric paint_csd_corners produces symmetric AA inner border.
        let mut s = ShmSurface::new_offscreen(120, 80);
        s.clear((240, 240, 240));
        s.stroke_rect(0, 0, 120, 80, 2, (30, 40, 50));
        paint_csd_corners_f(&mut s, 47.2, 2, (30, 40, 50));
        assert_eq!(px(&s, 2, 2), px(&s, 117, 2));
        assert_eq!(px(&s, 2, 2), px(&s, 2, 77));
        assert_ne!(px(&s, 2, 2), (240, 240, 240));
    }
}
