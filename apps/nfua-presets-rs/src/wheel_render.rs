//! Esports Luxury Dark Titanium / Obsidian radial preset wheel renderer + strict 90° sharp 3×3
//! Start button renderer.
//!
//! Shared by both the resident XShape radial popup wheel and the Configurator's live preview
//! (`WheelPreview`) and Start button pattern designer (`StartTab`).

use std::f32::consts::PI;

use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Point,
    RadialGradient, SpreadMode, Stroke, StrokeDash, Transform,
};

use crate::model::{
    parse_rgb, shade_for_bar, start_button_size, wheel_subtitle, worst_bar_contrast, LogoPattern,
    Preset,
};

/// Pixel style of everything this module rasterises: `hard_pixel` turns tiny-skia
/// antialiasing off (system font smoothing off, or the Classic style), `classic` also
/// squares off rounded boxes and snaps their borders to whole device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelStyle {
    pub hard_pixel: bool,
    pub classic: bool,
}

impl PixelStyle {
    /// Read the user's current font smoothing and UI style.
    pub fn from_system() -> Self {
        use nfua_common_rs::theme::{self, FontSmoothing, UiStyle};
        let classic = theme::effective_ui_style("presets") == UiStyle::Classic;
        let smooth_off = theme::font_smoothing() == FontSmoothing::Off;
        Self {
            hard_pixel: smooth_off || classic,
            classic,
        }
    }
}

thread_local! {
    static PIXEL_STYLE: std::cell::Cell<Option<PixelStyle>> = const { std::cell::Cell::new(None) };
}

/// Current pixel style (read once per thread from the user's settings, see
/// [`set_pixel_style`] to refresh after a theme change).
pub fn pixel_style() -> PixelStyle {
    PIXEL_STYLE.with(|c| {
        if let Some(st) = c.get() {
            return st;
        }
        #[cfg(test)]
        let st = PixelStyle {
            hard_pixel: false,
            classic: false,
        };
        #[cfg(not(test))]
        let st = PixelStyle::from_system();
        c.set(Some(st));
        st
    })
}

/// Override the pixel style for this thread (theme change, tests).
pub fn set_pixel_style(st: PixelStyle) {
    PIXEL_STYLE.with(|c| c.set(Some(st)));
}

/// Antialiasing flag for every tiny-skia paint in this module.
#[inline]
fn antialias() -> bool {
    !pixel_style().hard_pixel
}

pub const R_IN: f32 = 47.0;
pub const R_BLADE_IN: f32 = 56.0;
pub const R_BLADE_OUT: f32 = 158.0;
pub const R_RIM: f32 = 164.5;
pub const R_CHASSIS: f32 = 175.0;
pub const R_OUT: f32 = R_CHASSIS;
pub const MARGIN: f32 = 5.0;
pub const OUTER_BOUND: f32 = R_OUT + MARGIN; // 180.0
pub const SIDE_LOGICAL: f32 = 2.0 * OUTER_BOUND; // 360.0 (720px at 200% HiDPI)
pub const GAP_DEG: f32 = 4.0;

/// Logical hit bounds for the center hub's compact customize pill (`⚙ Edit`).
pub const EDIT_PILL_W: f32 = 46.0;
pub const EDIT_PILL_H: f32 = 22.0;
pub const EDIT_PILL_CY: f32 = 23.0;

/// Label of the hub's customize pill.
pub fn edit_pill_label() -> &'static str {
    i18n::tr("Edit")
}

pub fn edit_pill_w_logical(text: &mut Option<TextEngine>, scale: f32) -> f32 {
    let label = edit_pill_label();
    let elpx = 6.6 * PT_TO_PX;
    let sc = scale.max(0.5);
    let lw = text
        .as_mut()
        .map(|e| e.measure_width(label, elpx, sc, FontRole::UiBold) as f32 / sc)
        .unwrap_or(24.0);
    (16.5 + lw + 6.5).clamp(EDIT_PILL_W, 68.0)
}

const PT_TO_PX: f32 = 96.0 / 72.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverTarget {
    None,
    Centre,
    EditBtn,
    Slice(usize),
}

pub fn slice_angles(n: usize, i: usize) -> (f32, f32) {
    let nf = n.max(1) as f32;
    let span = 360.0 / nf;
    let rot = if n == 3 { 60.0 } else { 0.0 };
    let start = 90.0 + rot - span * 0.5 - (i as f32) * span;
    (start, span)
}

pub fn index_for_angle(n: usize, ang_deg: f32) -> usize {
    let nf = n.max(1) as f32;
    let span = 360.0 / nf;
    let rot = if n == 3 { 60.0 } else { 0.0 };
    let rel = (90.0 + rot + span * 0.5 - ang_deg).rem_euclid(360.0);
    ((rel / span).floor() as usize) % n.max(1)
}

pub fn luma(rgb: (u8, u8, u8)) -> f32 {
    0.2126 * (rgb.0 as f32 / 255.0)
        + 0.7152 * (rgb.1 as f32 / 255.0)
        + 0.0722 * (rgb.2 as f32 / 255.0)
}

pub fn mix_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let m = |x: u8, y: u8| -> u8 {
        ((x as f32) + ((y as f32) - (x as f32)) * t).clamp(0.0, 255.0) as u8
    };
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

pub fn push_arc(
    pb: &mut PathBuilder,
    cx: f32,
    cy: f32,
    r: f32,
    start_deg: f32,
    span_deg: f32,
    move_first: bool,
) {
    let steps = ((span_deg.abs() / 4.0).ceil() as usize).max(8);
    for s in 0..=steps {
        let deg = start_deg + span_deg * (s as f32 / steps as f32);
        let rad = deg * PI / 180.0;
        let x = cx + r * rad.cos();
        let y = cy - r * rad.sin();
        if s == 0 && move_first {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
}

/// Draw the built-in preset glyphs as crisp vector paths (`top_speed`, `gauge`, `arrow_undo`,
/// `flash`, `sparkle`).
pub fn draw_preset_icon(
    pm: &mut Pixmap,
    icon: &str,
    cx: f32,
    cy: f32,
    sz: f32,
    fg: (u8, u8, u8),
) {
    let mut paint = Paint::default();
    paint.set_color_rgba8(fg.0, fg.1, fg.2, 255);
    paint.anti_alias = antialias();
    let r = sz * 0.42;
    let sw = (sz * 0.095).max(1.5);
    let stroke = Stroke {
        width: sw,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    match icon {
        "presets.maxfps" => {
            // `top_speed`: open speedometer dial (~220 deg) + inner tick marks + needle
            let dc_y = cy + r * 0.14;
            let rad = r * 0.92;
            let mut pb = PathBuilder::new();
            push_arc(&mut pb, cx, dc_y, rad, 210.0, -240.0, true);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            // Radial tick marks around inside of dial
            let tick_st = Stroke {
                width: (sw * 0.8).max(1.2),
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            for deg in [195.0f32, 160.0, 125.0, 90.0, 55.0, 20.0, -15.0] {
                let a = deg * PI / 180.0;
                let r1 = rad * 0.78;
                let r2 = rad * 0.60;
                let mut tb = PathBuilder::new();
                tb.move_to(cx + r1 * a.cos(), dc_y - r1 * a.sin());
                tb.line_to(cx + r2 * a.cos(), dc_y - r2 * a.sin());
                if let Some(p) = tb.finish() {
                    pm.stroke_path(&p, &paint, &tick_st, Transform::identity(), None);
                }
            }
            // Needle pointing up-right (~50 deg)
            let na = 50.0f32 * PI / 180.0;
            let mut nb = PathBuilder::new();
            nb.move_to(cx, dc_y);
            nb.line_to(cx + rad * 0.62 * na.cos(), dc_y - rad * 0.62 * na.sin());
            if let Some(p) = nb.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            if let Some(dot) = PathBuilder::from_circle(cx, dc_y, sw * 0.9) {
                pm.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
        "presets.smooth" => {
            // `gauge`: circular outer ring + inner gauge arc + teardrop needle
            let rad = r * 0.92;
            if let Some(outer) = PathBuilder::from_circle(cx, cy, rad) {
                pm.stroke_path(&outer, &paint, &stroke, Transform::identity(), None);
            }
            let inner_r = rad * 0.68;
            let mut pb = PathBuilder::new();
            push_arc(&mut pb, cx, cy, inner_r, 205.0, -230.0, true);
            if let Some(p) = pb.finish() {
                let st2 = Stroke {
                    width: (sw * 0.78).max(1.2),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                };
                pm.stroke_path(&p, &paint, &st2, Transform::identity(), None);
            }
            // Teardrop needle pointing up-right (~55 deg)
            let na = 55.0f32 * PI / 180.0;
            let mut nb = PathBuilder::new();
            nb.move_to(cx - rad * 0.10 * na.cos(), cy + rad * 0.10 * na.sin());
            nb.line_to(cx + rad * 0.56 * na.cos(), cy - rad * 0.56 * na.sin());
            if let Some(p) = nb.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            if let Some(dot) = PathBuilder::from_circle(cx, cy + rad * 0.08, sw * 0.95) {
                pm.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
        "presets.normal" => {
            // `arrow_undo`: horizontal top bar with '<' arrowhead on left,
            // smooth right-hand arc curving down-left
            let top_y = cy - r * 0.42;
            let left_x = cx - r * 0.62;
            let arc_cx = cx + r * 0.08;
            let arc_cy = cy + r * 0.08;
            let arc_r = r * 0.50;
            let mut pb = PathBuilder::new();
            pb.move_to(left_x, top_y);
            pb.line_to(arc_cx, top_y);
            push_arc(&mut pb, arc_cx, arc_cy, arc_r, 90.0, -135.0, false);
            pb.line_to(cx - r * 0.34, cy + r * 0.84);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            // Arrowhead at (left_x, top_y)
            let ah = r * 0.34;
            let mut ab = PathBuilder::new();
            ab.move_to(left_x + ah, top_y - ah);
            ab.line_to(left_x, top_y);
            ab.line_to(left_x + ah, top_y + ah);
            if let Some(p) = ab.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
        }
        "presets.beauty" => {
            // 4-point sparkle + small secondary star
            let mut draw_star = |sx: f32, sy: f32, sr: f32| {
                let mut pb = PathBuilder::new();
                let inner = sr * 0.28;
                for k in 0..8 {
                    let rad = (k as f32) * PI / 4.0;
                    let rr = if k % 2 == 0 { sr } else { inner };
                    let x = sx + rr * rad.cos();
                    let y = sy + rr * rad.sin();
                    if k == 0 {
                        pb.move_to(x, y);
                    } else {
                        pb.line_to(x, y);
                    }
                }
                pb.close();
                if let Some(p) = pb.finish() {
                    pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
                }
            };
            draw_star(cx - r * 0.18, cy - r * 0.10, r * 0.72);
            draw_star(cx + r * 0.52, cy + r * 0.42, r * 0.36);
        }
        _ => {
            // `flash`: lightning bolt
            let mut pb = PathBuilder::new();
            pb.move_to(cx + r * 0.15, cy - r);
            pb.line_to(cx - r * 0.55, cy + r * 0.08);
            pb.line_to(cx - r * 0.02, cy + r * 0.08);
            pb.line_to(cx - r * 0.18, cy + r);
            pb.line_to(cx + r * 0.55, cy - r * 0.08);
            pb.line_to(cx + r * 0.02, cy - r * 0.08);
            pb.close();
            if let Some(p) = pb.finish() {
                pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
    }
}

fn inside_blade(n: usize, i: usize, x: f32, y: f32) -> bool {
    let r = (x * x + y * y).sqrt();
    if r < R_BLADE_IN + 2.5 || r > R_BLADE_OUT - 2.5 {
        return false;
    }
    let (start, span) = slice_angles(n, i);
    let b_start = start + GAP_DEG * 0.5;
    let b_span = span - GAP_DEG;
    let ang = (-y).atan2(x).to_degrees();
    let rel = (ang - b_start).rem_euclid(360.0);
    if !(0.0..=b_span).contains(&rel) {
        return false;
    }
    if n > 1 {
        for edge in [b_start, b_start + b_span] {
            let e = edge * PI / 180.0;
            if (-x * e.sin() - y * e.cos()).abs() < 2.5 && (x * e.cos() - y * e.sin()) > 0.0 {
                return false;
            }
        }
    }
    true
}

fn room_in_blade(n: usize, i: usize, ax: f32, y0: f32, y1: f32) -> Option<(f32, f32)> {
    let mut lo = -R_BLADE_OUT;
    let mut hi = R_BLADE_OUT;
    for y in [y0, (y0 + y1) * 0.5, y1] {
        if !inside_blade(n, i, ax, y) {
            return None;
        }
        let mut l = ax;
        while l - 0.5 > -R_BLADE_OUT && inside_blade(n, i, l - 0.5, y) {
            l -= 0.5;
        }
        let mut r = ax;
        while r + 0.5 < R_BLADE_OUT && inside_blade(n, i, r + 0.5, y) {
            r += 0.5;
        }
        lo = lo.max(l);
        hi = hi.min(r);
    }
    Some((lo, hi))
}

/// Dynamically size a blade subtitle pill (single-line at full or gently-scaled font,
/// or clean 2-line split on `" · "` when a localized FPS+V-Sync string exceeds blade width)
/// so the localized subtitle never truncates with `"..."`.
fn plan_sub_pill_fit(
    text: &mut Option<TextEngine>,
    raw: &str,
    base_lpx: f32,
    eff_scale: f32,
    role: FontRole,
    avail_pill_w: f32,
) -> (Vec<String>, f32, f32) {
    let Some(eng) = text.as_mut() else {
        return (vec![raw.to_string()], base_lpx, 5.5);
    };
    let fits_single = |eng: &mut TextEngine, s: &str, lpx: f32, pad_x_l: f32| -> bool {
        let tw_l = eng.measure_width(s, lpx, eff_scale, role) as f32 / eff_scale;
        tw_l + 2.0 * pad_x_l <= avail_pill_w
    };
    for &(scale_f, pad_x_l) in &[
        (1.00f32, 5.5f32),
        (1.00, 4.0),
        (0.92, 4.0),
        (0.85, 3.8),
        (0.80, 3.5),
    ] {
        let lpx = base_lpx * scale_f;
        if fits_single(eng, raw, lpx, pad_x_l) {
            return (vec![raw.to_string()], lpx, pad_x_l);
        }
    }
    if let Some((a, b)) = raw.split_once(" · ") {
        for &(scale_f, pad_x_l) in &[(0.96f32, 5.0f32), (0.88, 4.5), (0.80, 4.0)] {
            let lpx = base_lpx * scale_f;
            if fits_single(eng, a, lpx, pad_x_l) && fits_single(eng, b, lpx, pad_x_l) {
                return (vec![a.to_string(), b.to_string()], lpx, pad_x_l);
            }
        }
        return (vec![a.to_string(), b.to_string()], base_lpx * 0.80, 4.0);
    }
    (vec![raw.to_string()], base_lpx * 0.76, 3.5)
}

fn blit_icon_onto_pixmap(pm: &mut Pixmap, rgba: &[u8], iw: u32, ih: u32, dx: i32, dy: i32) {
    let pm_w = pm.width();
    let pw = pm_w as i32;
    let ph = pm.height() as i32;
    if (rgba.len() as u64) < u64::from(iw) * u64::from(ih) * 4 {
        return;
    }
    let dst = pm.data_mut();
    for sy in 0..ih as i32 {
        let ty = dy + sy;
        if ty < 0 || ty >= ph {
            continue;
        }
        for sx in 0..iw as i32 {
            let tx = dx + sx;
            if tx < 0 || tx >= pw {
                continue;
            }
            let si = ((sy as u32 * iw + sx as u32) * 4) as usize;
            let a = rgba[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = ((ty as u32 * pm_w + tx as u32) * 4) as usize;
            if a == 255 {
                dst[di] = rgba[si];
                dst[di + 1] = rgba[si + 1];
                dst[di + 2] = rgba[si + 2];
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = ((rgba[si] as u32 * a + dst[di] as u32 * inv + 127) / 255) as u8;
                dst[di + 1] =
                    ((rgba[si + 1] as u32 * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                dst[di + 2] =
                    ((rgba[si + 2] as u32 * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

/// Base matte obsidian sector body (`#12161E`).
pub const OBSIDIAN_IDLE: (u8, u8, u8) = (18, 22, 30);
/// Outer circular wheel chassis matte obsidian (`#090C12`).
pub const OBSIDIAN_CHASSIS: (u8, u8, u8) = (9, 12, 18);
/// Clean Frost/Emerald luminous neon accent for light/restore (`Normal`) presets.
pub const FROST_EMERALD: (u8, u8, u8) = (46, 230, 160);
/// Green-cyan "live" dot of the `ACTIVE` badge and the hub status line.
pub const ACTIVE_DOT: (u8, u8, u8) = (46, 230, 160);
/// Logical height of the `ACTIVE` badge row inside the active blade.
pub const PILL_H: f32 = 13.5;
const PILL_GAP: f32 = 4.5;

/// Effective luminous neon rim color for a preset.
/// Light/white presets resolve to Clean Frost/Emerald for `Normal` or Cool Ice Frost otherwise.
pub fn effective_rim_rgb(preset: &Preset) -> (u8, u8, u8) {
    let col = parse_rgb(&preset.colour);
    if luma(col) > 0.85 {
        if preset.restore {
            FROST_EMERALD
        } else {
            (206, 228, 250)
        }
    } else {
        col
    }
}

/// Matte obsidian sector fill: `#12161E` when idle, subtle tinted glow when active,
/// and richer luminous surface tint when hovered.
pub fn blade_fill(rim: (u8, u8, u8), hot: bool, active: bool) -> (u8, u8, u8) {
    if hot {
        mix_rgb((24, 30, 42), rim, 0.22)
    } else if active {
        mix_rgb(OBSIDIAN_IDLE, rim, 0.085)
    } else {
        OBSIDIAN_IDLE
    }
}

/// Colour that marks the active blade in the hub and on the minimal indicator.
#[allow(dead_code)]
pub fn active_tint(colour: &str) -> (u8, u8, u8) {
    let col = parse_rgb(colour);
    if luma(col) > 0.85 {
        FROST_EMERALD
    } else {
        mix_rgb(col, (255, 255, 255), 0.32)
    }
}

/// Bold swept pointer dart on the hub perimeter pointing outward toward the active slice
/// (never overlaps center hub text, Edit pill, or blade labels/ACTIVE badge).
pub const ARROW_TIP: f32 = R_IN + 11.5;   // 58.5 lpx
pub const ARROW_BASE: f32 = R_IN - 10.5;  // 36.5 lpx (22.0 lpx long)
pub const ARROW_NOTCH: f32 = R_IN - 3.5;  // 43.5 lpx (7.0 lpx swept notch)
pub const ARROW_HALF: f32 = 10.5;         // 21.0 lpx wingspan

/// Build a smooth CNC-chamfered split arc sector path with rounded inner/outer corners.
fn build_rounded_blade_path(
    cx: f32,
    cy: f32,
    r0: f32,
    r1: f32,
    start_deg: f32,
    span_deg: f32,
    corner_r: f32,
) -> Option<Path> {
    let cr = corner_r.min((r1 - r0) * 0.28).max(1.0);
    let d_out = (cr / r1).to_degrees().min(span_deg * 0.25);
    let d_in = (cr / r0).to_degrees().min(span_deg * 0.25);
    let a0 = start_deg;
    let a1 = start_deg + span_deg;

    let pt = |r: f32, deg: f32| -> (f32, f32) {
        let rad = deg * PI / 180.0;
        (cx + r * rad.cos(), cy - r * rad.sin())
    };

    let mut pb = PathBuilder::new();
    let (sx, sy) = pt(r1, a0 + d_out);
    pb.move_to(sx, sy);
    push_arc(&mut pb, cx, cy, r1, a0 + d_out, span_deg - 2.0 * d_out, false);

    let (c1x, c1y) = pt(r1, a1);
    let (e1x, e1y) = pt(r1 - cr, a1);
    pb.quad_to(c1x, c1y, e1x, e1y);

    let (e2x, e2y) = pt(r0 + cr, a1);
    pb.line_to(e2x, e2y);

    let (c2x, c2y) = pt(r0, a1);
    let (i1x, i1y) = pt(r0, a1 - d_in);
    pb.quad_to(c2x, c2y, i1x, i1y);

    push_arc(&mut pb, cx, cy, r0, a1 - d_in, -(span_deg - 2.0 * d_in), false);

    let (c3x, c3y) = pt(r0, a0);
    let (e3x, e3y) = pt(r0 + cr, a0);
    pb.quad_to(c3x, c3y, e3x, e3y);

    let (e4x, e4y) = pt(r1 - cr, a0);
    pb.line_to(e4x, e4y);

    let (c4x, c4y) = pt(r1, a0);
    pb.quad_to(c4x, c4y, sx, sy);
    pb.close();
    pb.finish()
}

/// Draw a tiny crisp vector gear icon centered at `(cx, cy)` with radius `r`.
fn draw_gear_icon(pm: &mut Pixmap, cx: f32, cy: f32, r: f32, col: (u8, u8, u8)) {
    let mut paint = Paint::default();
    paint.set_color_rgba8(col.0, col.1, col.2, 255);
    paint.anti_alias = antialias();
    let ring_r = r * 0.62;
    let sw = (r * 0.28).max(1.1);
    if let Some(p) = PathBuilder::from_circle(cx, cy, ring_r) {
        pm.stroke_path(
            &p,
            &paint,
            &Stroke {
                width: sw,
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }
    let tooth_st = Stroke {
        width: (r * 0.30).max(1.2),
        line_cap: LineCap::Round,
        ..Stroke::default()
    };
    for k in 0..6 {
        let a = (k as f32) * PI / 3.0;
        let mut pb = PathBuilder::new();
        pb.move_to(cx + r * 0.72 * a.cos(), cy + r * 0.72 * a.sin());
        pb.line_to(cx + r * a.cos(), cy + r * a.sin());
        if let Some(p) = pb.finish() {
            pm.stroke_path(&p, &paint, &tooth_st, Transform::identity(), None);
        }
    }
}

pub struct WheelRenderOpts<'a> {
    pub presets: &'a [Preset],
    pub active: Option<&'a str>,
    pub hover: HoverTarget,
    pub pressed: Option<HoverTarget>,
    pub selected_id: Option<&'a str>,
    pub under_bgra: Option<&'a [u8]>,
    pub bg_rgb: (u8, u8, u8),
    pub light_preview: bool,
    pub show_edit_btn: bool,
    pub hz: Option<u32>,
    pub vrr: bool,
    pub target_side_px: u32,
}

/// Render the redesigned radial wheel into RGBA8 bytes (`w × h`) with anti-aliased
/// transparent corners outside `R_CHASSIS` (ideal for crisp standalone 200% PNG previews).
#[allow(dead_code)]
pub fn render_wheel_rgba_preview(
    text: &mut Option<TextEngine>,
    icons: &mut IconLoader,
    opts: &WheelRenderOpts<'_>,
) -> (Vec<u8>, u32, u32) {
    let side = opts.target_side_px.max(32);
    let mut surf = ShmSurface::new_offscreen(side, side);
    let preview_opts = WheelRenderOpts {
        presets: opts.presets,
        active: opts.active,
        hover: opts.hover,
        pressed: opts.pressed,
        selected_id: opts.selected_id,
        under_bgra: opts.under_bgra,
        bg_rgb: OBSIDIAN_CHASSIS,
        light_preview: opts.light_preview,
        show_edit_btn: opts.show_edit_btn,
        hz: opts.hz,
        vrr: opts.vrr,
        target_side_px: side,
    };
    render_wheel_into_surface(&mut surf, 0, 0, text, icons, &preview_opts);
    let eff_scale = side as f32 / SIDE_LOGICAL;
    let r_mask = (R_CHASSIS - 0.6) * eff_scale;
    let ctr = (side as f32) * 0.5;
    let src = surf.pixels();
    let mut rgba = vec![0u8; (side as usize) * (side as usize) * 4];
    for py in 0..side {
        let dy = py as f32 + 0.5 - ctr;
        for px in 0..side {
            let dx = px as f32 + 0.5 - ctr;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r_mask + 0.5 - dist).clamp(0.0, 1.0);
            let i = ((py * side + px) * 4) as usize;
            if cov <= 0.001 {
                rgba[i..i + 4].fill(0);
            } else {
                let a = (cov * 255.0).round() as u8;
                rgba[i] = src[i + 2];
                rgba[i + 1] = src[i + 1];
                rgba[i + 2] = src[i];
                rgba[i + 3] = a;
            }
        }
    }
    (rgba, side, side)
}

/// Render the Esports Luxury Obsidian radial wheel directly into a `ShmSurface` at `(dst_x, dst_y)`
/// with size `opts.target_side_px × opts.target_side_px`.
#[allow(clippy::too_many_arguments)]
pub fn render_wheel_into_surface(
    surface: &mut ShmSurface,
    dst_x: i32,
    dst_y: i32,
    text: &mut Option<TextEngine>,
    icons: &mut IconLoader,
    opts: &WheelRenderOpts<'_>,
) {
    let side = opts.target_side_px.max(32);
    let Some(mut pm) = Pixmap::new(side, side) else {
        return;
    };
    let eff_scale = side as f32 / SIDE_LOGICAL;
    let s = |v: f32| v * eff_scale;
    let ctr = (side as f32) * 0.5;
    let n = opts.presets.len();

    // 1. Background: screen-under capture (popup) or card bg (preview)
    if let Some(src) = opts.under_bgra {
        let dst = pm.data_mut();
        for (d, sp) in dst
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0.iter())
        {
            d[0] = sp[2];
            d[1] = sp[1];
            d[2] = sp[0];
            d[3] = 255;
        }
    } else {
        pm.fill(Color::from_rgba8(
            opts.bg_rgb.0,
            opts.bg_rgb.1,
            opts.bg_rgb.2,
            255,
        ));
    }

    // 1b. Sleek circular matte obsidian wheel chassis (clean boundary for XShape & previews)
    let chassis_r = if opts.under_bgra.is_some() {
        s(R_CHASSIS + 2.0)
    } else {
        // Subtle ambient shadow behind circular chassis in Light/Dark preview cards
        let shadows: &[(f32, u8)] = if opts.light_preview {
            &[(R_CHASSIS + 4.0, 14), (R_CHASSIS + 1.8, 32)]
        } else {
            &[(R_CHASSIS + 4.5, 22), (R_CHASSIS + 2.0, 50)]
        };
        for &(sr, sa) in shadows {
            if let Some(sh) = PathBuilder::from_circle(ctr, ctr, s(sr)) {
                let mut sp = Paint::default();
                sp.set_color_rgba8(0, 0, 0, sa);
                sp.anti_alias = antialias();
                pm.fill_path(&sh, &sp, FillRule::Winding, Transform::identity(), None);
            }
        }
        s(R_CHASSIS)
    };
    if let Some(ch_circle) = PathBuilder::from_circle(ctr, ctr, chassis_r) {
        if let Some(shader) = RadialGradient::new(
            Point::from_xy(ctr, ctr),
            Point::from_xy(ctr, ctr),
            chassis_r.max(1.0),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(14, 18, 26, 255)),
                GradientStop::new(0.75, Color::from_rgba8(10, 13, 20, 255)),
                GradientStop::new(1.0, Color::from_rgba8(OBSIDIAN_CHASSIS.0, OBSIDIAN_CHASSIS.1, OBSIDIAN_CHASSIS.2, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            let paint = Paint {
                shader,
                anti_alias: antialias(),
                ..Paint::default()
            };
            pm.fill_path(&ch_circle, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    // Crisp brushed titanium outer bezel ring just inside XShape boundary
    if let Some(bezel) = PathBuilder::from_circle(ctr, ctr, s(R_CHASSIS - 2.0)) {
        let mut bp = Paint::default();
        bp.set_color_rgba8(44, 56, 78, 195);
        bp.anti_alias = antialias();
        pm.stroke_path(
            &bezel,
            &bp,
            &Stroke {
                width: s(1.1).max(1.0),
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }

    let active_idx = opts
        .active
        .and_then(|aid| opts.presets.iter().position(|p| p.id == aid));

    // 2. Draw matte obsidian sectors + radial neon inner glow + vivid outer neon rim arcs
    for (i, pr) in opts.presets.iter().enumerate() {
        let (start, span) = slice_angles(n, i);
        let b_start = start + GAP_DEG * 0.5;
        let b_span = (span - GAP_DEG).max(6.0);
        let mid_rad = (start + span * 0.5) * PI / 180.0;
        let hot = opts.hover == HoverTarget::Slice(i);
        let is_pressed = opts.pressed == Some(HoverTarget::Slice(i));
        let is_active = opts.active == Some(pr.id.as_str());
        let is_selected = opts.selected_id == Some(pr.id.as_str());

        let rim_rgb = effective_rim_rgb(pr);
        let base_fill = blade_fill(rim_rgb, hot || is_pressed, is_active);
        let fill = if is_pressed {
            mix_rgb(base_fill, rim_rgb, 0.24)
        } else {
            base_fill
        };

        // Keep every slice's inner arc, outer arc, and outer neon rim 100% mathematically
        // concentric around (ctr, ctr) at exact R_BLADE_IN / R_BLADE_OUT / R_RIM with zero
        // radial pop-out step between slices; hover is expressed via richer luminous intensity.
        let b_cx = ctr;
        let b_cy = ctr;

        // Blade body with rounded CNC paddle corners
        if let Some(path) = build_rounded_blade_path(
            b_cx,
            b_cy,
            s(R_BLADE_IN),
            s(R_BLADE_OUT),
            b_start,
            b_span,
            s(5.5),
        ) {
            let mut paint = Paint::default();
            paint.set_color_rgba8(fill.0, fill.1, fill.2, 255);
            paint.anti_alias = antialias();
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);

            // Soft neon backlight bloom radiating inward from the outer rim into the obsidian sector
            let rim_pt_x = b_cx + s(R_BLADE_OUT * 0.98) * mid_rad.cos();
            let rim_pt_y = b_cy - s(R_BLADE_OUT * 0.98) * mid_rad.sin();
            let glow_peak_a = if is_pressed {
                138u8
            } else if hot {
                98u8
            } else if is_active {
                48u8
            } else {
                14u8
            };
            if let Some(shader) = RadialGradient::new(
                Point::from_xy(rim_pt_x, rim_pt_y),
                Point::from_xy(rim_pt_x, rim_pt_y),
                s(114.0).max(8.0),
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(rim_rgb.0, rim_rgb.1, rim_rgb.2, glow_peak_a)),
                    GradientStop::new(0.55, Color::from_rgba8(rim_rgb.0, rim_rgb.1, rim_rgb.2, glow_peak_a / 3)),
                    GradientStop::new(1.0, Color::from_rgba8(rim_rgb.0, rim_rgb.1, rim_rgb.2, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                let gpaint = Paint {
                    shader,
                    anti_alias: antialias(),
                    ..Paint::default()
                };
                pm.fill_path(&path, &gpaint, FillRule::Winding, Transform::identity(), None);
            }

            // Crisp sector hairline border
            let (b_col, b_alpha, b_w) = if is_pressed {
                (mix_rgb(rim_rgb, (255, 255, 255), 0.78), 255u8, 2.4)
            } else if hot {
                (mix_rgb(rim_rgb, (255, 255, 255), 0.56), 255u8, 1.85)
            } else if is_active {
                (mix_rgb(rim_rgb, (255, 255, 255), 0.20), 165u8, 1.2)
            } else if is_selected {
                (mix_rgb(rim_rgb, (255, 255, 255), 0.45), 185u8, 1.3)
            } else {
                ((44, 55, 74), 210u8, 1.0)
            };
            let mut border = Paint::default();
            border.set_color_rgba8(b_col.0, b_col.1, b_col.2, b_alpha);
            border.anti_alias = antialias();
            pm.stroke_path(
                &path,
                &border,
                &Stroke {
                    width: s(b_w).max(1.0),
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }

        // Vivid luminous neon outer rim arc (identical R_RIM across all slices)
        let rim_w = if is_pressed {
            5.2
        } else if hot {
            4.6
        } else if is_active {
            3.8
        } else {
            3.0
        };
        let cap_pad = ((rim_w * 0.5) / R_RIM).to_degrees() + 0.8;
        let r_start = b_start + cap_pad;
        let r_span = (b_span - 2.0 * cap_pad).max(2.0);
        let mut rpb = PathBuilder::new();
        push_arc(&mut rpb, b_cx, b_cy, s(R_RIM), r_start, r_span, true);
        if let Some(rpath) = rpb.finish() {
            let glows: &[(f32, u8)] = if hot {
                &[(15.5, 32), (10.5, 68), (6.4, 132)]
            } else if is_active {
                &[(12.0, 22), (8.0, 46), (5.2, 92)]
            } else {
                &[(7.0, 16), (4.5, 32)]
            };
            for &(gw, ga) in glows {
                let mut gp = Paint::default();
                gp.set_color_rgba8(rim_rgb.0, rim_rgb.1, rim_rgb.2, ga);
                gp.anti_alias = antialias();
                pm.stroke_path(
                    &rpath,
                    &gp,
                    &Stroke {
                        width: s(gw),
                        line_cap: LineCap::Round,
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
            let mut rp = Paint::default();
            rp.set_color_rgba8(
                rim_rgb.0,
                rim_rgb.1,
                rim_rgb.2,
                if hot || is_active { 255 } else { 224 },
            );
            rp.anti_alias = antialias();
            pm.stroke_path(
                &rpath,
                &rp,
                &Stroke {
                    width: s(rim_w),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
            // Bright white-hot inner neon filament along the arc core
            let (core_mix, core_a, core_w) = if hot {
                (0.78, 255u8, 1.6)
            } else if is_active {
                (0.58, 215, 1.3)
            } else {
                (0.45, 75, 1.1)
            };
            let core_col = mix_rgb(rim_rgb, (255, 255, 255), core_mix);
            let mut cp = Paint::default();
            cp.set_color_rgba8(core_col.0, core_col.1, core_col.2, core_a);
            cp.anti_alias = antialias();
            pm.stroke_path(
                &rpath,
                &cp,
                &Stroke {
                    width: s(core_w).max(1.0),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }

        // Dashed outer selection indicator (Configurator WheelPreview only)
        if !hot && is_selected {
            let r_sel = s(R_RIM + 5.8);
            let mut spb = PathBuilder::new();
            push_arc(
                &mut spb,
                ctr,
                ctr,
                r_sel,
                b_start + 1.8,
                (b_span - 3.6).max(2.0),
                true,
            );
            if let Some(spath) = spb.finish() {
                let mut sp = Paint::default();
                let sc = mix_rgb(rim_rgb, (255, 255, 255), 0.72);
                sp.set_color_rgba8(sc.0, sc.1, sc.2, 210);
                sp.anti_alias = antialias();
                let dash = StrokeDash::new(vec![s(5.5), s(4.0)], 0.0);
                pm.stroke_path(
                    &spath,
                    &sp,
                    &Stroke {
                        width: s(1.6).max(1.2),
                        line_cap: LineCap::Round,
                        dash,
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
        }
    }

    // 3. Sleek dark titanium center hub + minimal active wedge indicator
    let hot_centre = opts.hover == HoverTarget::Centre;
    let hot_edit = opts.hover == HoverTarget::EditBtn;
    if let Some(circle) = PathBuilder::from_circle(ctr, ctr, s(R_IN)) {
        if let Some(shader) = RadialGradient::new(
            Point::from_xy(ctr, ctr),
            Point::from_xy(ctr, ctr),
            s(R_IN).max(4.0),
            if hot_centre {
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(32, 40, 56, 255)),
                    GradientStop::new(1.0, Color::from_rgba8(20, 25, 35, 255)),
                ]
            } else {
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(21, 27, 38, 255)),
                    GradientStop::new(1.0, Color::from_rgba8(12, 15, 22, 255)),
                ]
            },
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            let hp = Paint {
                shader,
                anti_alias: antialias(),
                ..Paint::default()
            };
            pm.fill_path(&circle, &hp, FillRule::Winding, Transform::identity(), None);
        }

        let mut hb = Paint::default();
        hb.set_color_rgba8(82, 102, 136, if hot_centre { 220 } else { 115 });
        hb.anti_alias = antialias();
        pm.stroke_path(
            &circle,
            &hb,
            &Stroke {
                width: s(1.2).max(1.0),
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }
    if let Some(inner_c) = PathBuilder::from_circle(ctr, ctr, s(R_IN - 4.0)) {
        let mut hb2 = Paint::default();
        hb2.set_color_rgba8(255, 255, 255, 18);
        hb2.anti_alias = antialias();
        pm.stroke_path(
            &inner_c,
            &hb2,
            &Stroke {
                width: s(0.9),
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }

    // Bold directional pointer dart: aims at the hovered slice (or active slice when not hovering),
    // with a full-sector glowing hub rim arc, crisp 1.5 lpx dark outline, and 4-pass neon outer halo.
    let ptr_idx = match opts.hover {
        HoverTarget::Slice(i) if i < n => Some(i),
        _ => active_idx,
    };
    if let Some(idx) = ptr_idx {
        let tint = effective_rim_rgb(&opts.presets[idx]);
        let (p_start, p_span) = slice_angles(n, idx);
        let p_mid_deg = p_start + p_span * 0.5;
        let p_mid = p_mid_deg * PI / 180.0;

        // Luminous hub perimeter arc spanning the full active sector (minus spoke margin)
        let b_start = p_start + GAP_DEG * 0.5;
        let b_span = (p_span - GAP_DEG).max(6.0);
        let arc_pad = 3.0_f32.min(b_span * 0.25);
        let arc_start = b_start + arc_pad;
        let arc_span = (b_span - 2.0 * arc_pad).max(4.0);
        let mut hpb = PathBuilder::new();
        push_arc(&mut hpb, ctr, ctr, s(R_IN - 0.5), arc_start, arc_span, true);
        if let Some(hpath) = hpb.finish() {
            for &(aw, aa) in &[(7.5f32, 42u8), (4.5, 105)] {
                let mut gp = Paint::default();
                gp.set_color_rgba8(tint.0, tint.1, tint.2, aa);
                gp.anti_alias = antialias();
                pm.stroke_path(
                    &hpath,
                    &gp,
                    &Stroke {
                        width: s(aw),
                        line_cap: LineCap::Round,
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
            let mut ap = Paint::default();
            ap.set_color_rgba8(tint.0, tint.1, tint.2, 245);
            ap.anti_alias = antialias();
            pm.stroke_path(
                &hpath,
                &ap,
                &Stroke {
                    width: s(2.4),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
            let hot_arc = mix_rgb(tint, (255, 255, 255), 0.55);
            let mut fp = Paint::default();
            fp.set_color_rgba8(hot_arc.0, hot_arc.1, hot_arc.2, 185);
            fp.anti_alias = antialias();
            pm.stroke_path(
                &hpath,
                &fp,
                &Stroke {
                    width: s(1.0).max(1.0),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }

        // Bold swept dart/chevron pointer (~23.5 lpx long, notched tail) straddling the hub rim
        let ux = p_mid.cos();
        let uy = -p_mid.sin();
        let px = -uy;
        let py = ux;
        let mut pb = PathBuilder::new();
        pb.move_to(ctr + s(ARROW_TIP) * ux, ctr + s(ARROW_TIP) * uy);
        pb.line_to(
            ctr + s(ARROW_BASE) * ux + s(ARROW_HALF) * px,
            ctr + s(ARROW_BASE) * uy + s(ARROW_HALF) * py,
        );
        pb.line_to(ctr + s(ARROW_NOTCH) * ux, ctr + s(ARROW_NOTCH) * uy);
        pb.line_to(
            ctr + s(ARROW_BASE) * ux - s(ARROW_HALF) * px,
            ctr + s(ARROW_BASE) * uy - s(ARROW_HALF) * py,
        );
        pb.close();
        if let Some(dart) = pb.finish() {
            // Multi-pass vivid slice-colored neon outer glow halo
            let inner_neon = mix_rgb(tint, (255, 255, 255), 0.16);
            for &(gw, ga, col) in &[
                (14.5f32, 22u8, tint),
                (10.5, 48, tint),
                (7.2, 96, tint),
                (4.8, 175, inner_neon),
            ] {
                let mut gp = Paint::default();
                gp.set_color_rgba8(col.0, col.1, col.2, ga);
                gp.anti_alias = antialias();
                pm.stroke_path(
                    &dart,
                    &gp,
                    &Stroke {
                        width: s(gw),
                        line_join: LineJoin::Round,
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
            // Crisp 1.5 lpx visible near-black outline (3.0 lpx centered stroke; inner half covered by fill)
            let mut kp = Paint::default();
            kp.set_color_rgba8(8, 10, 14, 245);
            kp.anti_alias = antialias();
            pm.stroke_path(
                &dart,
                &kp,
                &Stroke {
                    width: s(3.0),
                    line_join: LineJoin::Miter,
                    miter_limit: 5.0,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
            // Pure-white (#FFFFFF) swept dart body
            let mut wp = Paint::default();
            wp.set_color_rgba8(255, 255, 255, 255);
            wp.anti_alias = antialias();
            pm.fill_path(&dart, &wp, FillRule::Winding, Transform::identity(), None);
        }
    }

    // Compact settings gear icon inside the hub's bottom Edit pill (when enabled)
    let edit_pill_w_l = if opts.show_edit_btn {
        edit_pill_w_logical(text, eff_scale)
    } else {
        EDIT_PILL_W
    };
    if opts.show_edit_btn {
        let ew = s(edit_pill_w_l);
        let eh = s(EDIT_PILL_H);
        let ex = ctr - ew * 0.5;
        let ey = ctr + s(EDIT_PILL_CY) - eh * 0.5;
        let er = eh * 0.5;
        let k = er * 0.552_284_8;
        let mut pb = PathBuilder::new();
        pb.move_to(ex + er, ey);
        pb.line_to(ex + ew - er, ey);
        pb.cubic_to(ex + ew - er + k, ey, ex + ew, ey + er - k, ex + ew, ey + er);
        pb.cubic_to(ex + ew, ey + er + k, ex + ew - er + k, ey + eh, ex + ew - er, ey + eh);
        pb.line_to(ex + er, ey + eh);
        pb.cubic_to(ex + er - k, ey + eh, ex, ey + er + k, ex, ey + er);
        pb.cubic_to(ex, ey + er - k, ex + er - k, ey, ex + er, ey);
        pb.close();
        if let Some(ep) = pb.finish() {
            let pressed_edit = opts.pressed == Some(HoverTarget::EditBtn);
            let mut fp = Paint::default();
            if pressed_edit {
                fp.set_color_rgba8(44, 62, 94, 255);
            } else if hot_edit {
                fp.set_color_rgba8(32, 44, 66, 255);
            } else {
                fp.set_color_rgba8(19, 25, 36, 255);
            }
            fp.anti_alias = antialias();
            pm.fill_path(&ep, &fp, FillRule::Winding, Transform::identity(), None);

            let mut bp = Paint::default();
            if pressed_edit {
                bp.set_color_rgba8(56, 189, 248, 255);
            } else if hot_edit {
                bp.set_color_rgba8(56, 189, 248, 220);
            } else {
                bp.set_color_rgba8(48, 62, 86, 190);
            }
            bp.anti_alias = antialias();
            pm.stroke_path(
                &ep,
                &bp,
                &Stroke {
                    width: s(1.0).max(1.0),
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }
        draw_gear_icon(
            &mut pm,
            ex + s(10.0),
            ey + eh * 0.5,
            s(4.2),
            if hot_edit { (255, 255, 255) } else { (148, 168, 198) },
        );
    }

    // 4. Precompute blade layouts + draw crisp icons onto pixmap
    let name_lpx = if n <= 4 { 8.1 } else { 7.4 } * PT_TO_PX;
    let sub_lpx = if n <= 4 { 6.0 } else { 5.6 } * PT_TO_PX;
    let hub_lpx = 8.6 * PT_TO_PX;

    #[derive(Clone)]
    struct LabelRow {
        is_title: bool,
        text: String,
        lpx: f32,
        role: FontRole,
        col: (u8, u8, u8),
        y0: f32,
        y1: f32,
        l: f32,
        r: f32,
    }
    struct SubPill {
        cx: f32,
        y0: f32,
        h: f32,
        l: f32,
        r: f32,
        max_w: f32,
        rim: (u8, u8, u8),
        lines: Vec<String>,
        use_lpx: f32,
        pad_x_l: f32,
    }
    struct BladeLayout {
        pill: Option<(f32, f32)>,
        sub_pill: Option<SubPill>,
        ox: f32,
        oy: f32,
        icon_cx: f32,
        icon_y0: f32,
        isz: f32,
        rim_rgb: (u8, u8, u8),
        show_text: bool,
        rows: Vec<LabelRow>,
    }

    let mut layouts: Vec<BladeLayout> = Vec::with_capacity(n);
    for (i, pr) in opts.presets.iter().enumerate() {
        let (start, span) = slice_angles(n, i);
        let mid_rad = (start + span * 0.5) * PI / 180.0;
        let hot = opts.hover == HoverTarget::Slice(i);
        let is_active = active_idx == Some(i);
        let rim_rgb = effective_rim_rgb(pr);

        let fg = if hot || is_active {
            (250, 252, 255)
        } else {
            (236, 242, 250)
        };
        let sub_fg = if hot || is_active {
            (226, 234, 246)
        } else {
            (172, 186, 208)
        };
        let icon_fg = if hot || is_active {
            mix_rgb(rim_rgb, (255, 255, 255), 0.55)
        } else {
            (204, 216, 234)
        };
        let ox = 0.0;
        let oy = 0.0;

        let rr = (R_BLADE_IN + R_BLADE_OUT) * 0.5 + if n <= 4 { 3.5 } else { 9.0 };
        let ax = rr * mid_rad.cos();
        let ay = -rr * mid_rad.sin();
        let isz = if !pr.show_text {
            30.0
        } else if n <= 4 {
            21.0
        } else {
            18.0
        };
        let num_prefix = format!("{} · ", i + 1);
        let sub_txt = wheel_subtitle(pr, opts.hz, opts.vrr);
        let mut sub_pill_h = if n <= 4 { 16.5 } else { 14.5 };

        type LabelItem = (bool, String, f32, FontRole, (u8, u8, u8));
        type RowLayout = (Vec<(f32, f32)>, Vec<(f32, f32)>, f32);
        let mut raw_items: Vec<LabelItem> = if pr.show_text {
            vec![
                (true, i18n::tr_dyn(&pr.name).into_owned(), name_lpx, FontRole::UiBold, fg),
                (false, sub_txt, sub_lpx, FontRole::UiRegular, sub_fg),
            ]
        } else {
            Vec::new()
        };

        let compute_rows = |items: &[LabelItem], pill_h: f32, eng: &mut Option<TextEngine>| -> RowLayout {
            let hs: Vec<f32> = items
                .iter()
                .map(|(is_title, _, lpx, role, _)| {
                    if !*is_title {
                        return pill_h;
                    }
                    if let Some(e) = eng.as_mut() {
                        let (_, _, lh) = e.line_metrics(*lpx, eff_scale, *role);
                        lh as f32 / eff_scale
                    } else {
                        lpx * 1.25
                    }
                })
                .collect();
            let gap_icon_title = if hs.is_empty() { 0.0 } else { 4.5 };
            let gap_title_sub = if hs.len() > 1 { 4.5 } else { 0.0 };
            let block = isz + gap_icon_title + gap_title_sub + hs.iter().sum::<f32>();
            let mut y = ay - block * 0.5 + if is_active { 2.0 } else { 0.0 };
            let mut rows = vec![(y, y + isz)];
            y += isz + gap_icon_title;
            for (idx, h) in hs.into_iter().enumerate() {
                rows.push((y, y + h));
                y += h + if idx == 0 { gap_title_sub } else { 0.0 };
            }
            let raw_rooms: Vec<(f32, f32)> = rows
                .iter()
                .map(|&(a, b)| room_in_blade(n, i, ax, a, b).unwrap_or((ax - 28.0, ax + 28.0)))
                .collect();
            // Compute ONE shared centerline X biased toward the subtitle/title widest safe center.
            let col_cx = if raw_rooms.len() > 1 {
                let mut acc = 0.0f32;
                let mut wsum = 0.0f32;
                for (ri, &(l, r)) in raw_rooms.iter().enumerate() {
                    let w = if ri >= 2 { 2.0 } else if ri == 1 { 1.4 } else { 0.8 };
                    acc += ((l + r) * 0.5) * w;
                    wsum += w;
                }
                let avg = acc / wsum;
                let max_l = raw_rooms[1..].iter().map(|&(l, _)| l).fold(f32::NEG_INFINITY, f32::max);
                let min_r = raw_rooms[1..].iter().map(|&(_, r)| r).fold(f32::INFINITY, f32::min);
                if min_r > max_l + 20.0 {
                    avg.clamp(max_l + 10.0, min_r - 10.0)
                } else {
                    avg
                }
            } else {
                (raw_rooms[0].0 + raw_rooms[0].1) * 0.5
            };
            (rows, raw_rooms, col_cx)
        };

        let (mut rows_y, mut rooms, mut col_cx) = compute_rows(&raw_items, sub_pill_h, text);
        // Only wrap long titles when wider than blade room; keep subtitle pill single-line & crisp.
        let mut split = Vec::new();
        for (idx, (is_title, txt, lpx, role, c)) in raw_items.iter().enumerate() {
            let (l, r) = rooms[idx + 1];
            let measure_str = if *is_title {
                format!("{num_prefix}{txt}")
            } else {
                txt.clone()
            };
            let w_logical = text
                .as_mut()
                .map(|e| e.measure_width(&measure_str, *lpx, eff_scale, *role) as f32 / eff_scale)
                .unwrap_or(measure_str.len() as f32 * 6.0);
            if *is_title && w_logical > (r - l - 2.0) && txt.contains(' ') {
                let words: Vec<&str> = txt.split(' ').collect();
                let mut best_k = 1usize;
                let mut best_diff = usize::MAX;
                for k in 1..words.len() {
                    let a = words[..k].join(" ").len();
                    let b = words[k..].join(" ").len();
                    let diff = a.abs_diff(b);
                    if diff < best_diff {
                        best_diff = diff;
                        best_k = k;
                    }
                }
                let first = words[..best_k].join(" ");
                let rest = words[best_k..].join(" ");
                split.push((true, first, *lpx, *role, *c));
                split.push((false, rest, *lpx, *role, *c));
            } else {
                split.push((*is_title, txt.clone(), *lpx, *role, *c));
            }
        }
        if split.len() != raw_items.len() {
            raw_items = split;
            let res = compute_rows(&raw_items, sub_pill_h, text);
            rows_y = res.0;
            rooms = res.1;
            col_cx = res.2;
        }

        // Fit subtitle pill dynamically to the localized FPS+V-Sync string so long UK/EU
        // strings (e.g. "Без обмеження · V-Sync вимк.") never truncate with "...".
        let mut sub_pill_plan: Option<(Vec<String>, f32, f32)> = None;
        if let Some((last_is_title, last_txt, last_lpx, last_role, _)) = raw_items.last() {
            if !*last_is_title {
                let last_idx = raw_items.len();
                let (sy0, sy1) = rows_y[last_idx];
                let (pl, pr) = room_in_blade(n, i, ax, sy0 + 2.5, sy1 - 2.5)
                    .unwrap_or(rooms[last_idx]);
                let avail_pill_w = (pr - pl).max(36.0);
                let plan = plan_sub_pill_fit(
                    text,
                    last_txt,
                    *last_lpx,
                    eff_scale,
                    *last_role,
                    avail_pill_w,
                );
                if plan.0.len() > 1 {
                    let line_h = text
                        .as_mut()
                        .map(|e| e.line_metrics(plan.1, eff_scale, *last_role).2 as f32 / eff_scale)
                        .unwrap_or(plan.1 * 1.2);
                    sub_pill_h = (line_h * plan.0.len() as f32 + 5.5).max(if n <= 4 { 24.5 } else { 21.5 });
                    let res = compute_rows(&raw_items, sub_pill_h, text);
                    rows_y = res.0;
                    rooms = res.1;
                    col_cx = res.2;
                }
                sub_pill_plan = Some(plan);
            }
        }

        let icon_cx = col_cx;
        let icon_y0 = rows_y[0].0;
        let pill = if is_active {
            let y1 = icon_y0 - PILL_GAP;
            let y0 = y1 - PILL_H;
            Some((y0, col_cx))
        } else {
            None
        };

        // Draw icon into pixmap
        let isz_px = s(isz).round() as u32;
        let icon_px_x = (ctr + s(ox + icon_cx) - s(isz) * 0.5).round() as i32;
        let icon_px_y = (ctr + s(oy + icon_y0)).round() as i32;
        let mut drew_file = false;
        if let Some(ref fpath) = pr.icon_file {
            let expanded = if let Some(rest) = fpath.strip_prefix("~/") {
                nfua_common_rs::paths::home_dir()
                    .join(rest)
                    .to_string_lossy()
                    .to_string()
            } else {
                fpath.clone()
            };
            let loaded = if crate::model::icon_file_loadable(std::path::Path::new(&expanded)) {
                icons.load(&expanded, isz_px.max(16))
            } else {
                None
            };
            if let Some(ic) = loaded {
                let bx = icon_px_x + (isz_px as i32 - ic.w as i32) / 2;
                let by = icon_px_y + (isz_px as i32 - ic.h as i32) / 2;
                blit_icon_onto_pixmap(&mut pm, &ic.rgba, ic.w, ic.h, bx, by);
                drew_file = true;
            }
        }
        if !drew_file {
            draw_preset_icon(
                &mut pm,
                &pr.icon,
                ctr + s(ox + icon_cx),
                ctr + s(oy + icon_y0 + isz * 0.5),
                s(isz),
                icon_fg,
            );
        }

        let mut lrows = Vec::new();
        let mut sub_pill = None;
        let total_items = raw_items.len();
        for (idx, (is_title, txt, lpx, role, c)) in raw_items.into_iter().enumerate() {
            let (y0, y1) = rows_y[idx + 1];
            let (l, r) = rooms[idx + 1];
            if idx + 1 == total_items && !is_title {
                let (pl, pr) = room_in_blade(n, i, ax, y0 + 2.5, y1 - 2.5).unwrap_or((l, r));
                let avail_w = (pr - pl).max(36.0);
                let safe_cx = col_cx.clamp(pl + 18.0, (pr - 18.0).max(pl + 18.0));
                let (lines, use_lpx, pad_x_l) = sub_pill_plan
                    .take()
                    .unwrap_or_else(|| (vec![txt.clone()], lpx, 5.5));
                sub_pill = Some(SubPill {
                    cx: safe_cx,
                    y0,
                    h: y1 - y0,
                    l: pl,
                    r: pr,
                    max_w: avail_w,
                    rim: rim_rgb,
                    lines,
                    use_lpx,
                    pad_x_l,
                });
            }
            // Keep title/row bounded tightly to actual blade walls [l+2, r-2] while centered at col_cx.
            let half = ((col_cx - l).min(r - col_cx) - 2.0).max(16.0);
            let full_w = (r - l - 4.0).max(32.0);
            let (row_l, row_r) = if (is_title || idx + 1 == total_items) && full_w > 2.0 * half {
                // Allow slightly wider clamped fit inside actual blade bounds so long titles
                // and pill subtitles never truncate prematurely!
                (l + 2.0, r - 2.0)
            } else {
                ((col_cx - half).max(l + 2.0), (col_cx + half).min(r - 2.0))
            };
            lrows.push(LabelRow {
                is_title,
                text: txt,
                lpx,
                role,
                col: c,
                y0,
                y1,
                l: row_l,
                r: row_r,
            });
        }

        layouts.push(BladeLayout {
            pill,
            sub_pill,
            ox,
            oy,
            icon_cx,
            icon_y0,
            isz,
            rim_rgb,
            show_text: pr.show_text,
            rows: lrows,
        });
    }

    // 5. Blit tiny-skia RGBA pixmap into ShmSurface BGRA at (dst_x, dst_y)
    let surf_w = surface.width();
    let sw = surf_w as i32;
    let sh = surface.height() as i32;
    let src_data = pm.data();
    let dst_data = surface.pixels_mut();
    for sy in 0..side as i32 {
        let ty = dst_y + sy;
        if ty < 0 || ty >= sh {
            continue;
        }
        for sx in 0..side as i32 {
            let tx = dst_x + sx;
            if tx < 0 || tx >= sw {
                continue;
            }
            let si = ((sy as u32 * side + sx as u32) * 4) as usize;
            let di = ((ty as u32 * surf_w + tx as u32) * 4) as usize;
            dst_data[di] = src_data[si + 2];
            dst_data[di + 1] = src_data[si + 1];
            dst_data[di + 2] = src_data[si];
            dst_data[di + 3] = 255;
        }
    }

    // 6. Crisp FreeType labels, clean pill subtitles, ACTIVE badge & center hub
    if let Some(eng) = text.as_mut() {
        for (i, lay) in layouts.iter().enumerate() {
            if !lay.show_text {
                let num_s = format!("{}", i + 1);
                let nw = eng.measure_width(&num_s, sub_lpx, eff_scale, FontRole::UiBold);
                let (asc, _desc, lh) = eng.line_metrics(sub_lpx, eff_scale, FontRole::UiBold);
                let tx = dst_x + (ctr + s(lay.ox + lay.icon_cx) - s(lay.isz) * 0.5).round() as i32 - nw - s(4.0).round() as i32;
                let ty = dst_y + (ctr + s(lay.oy + lay.icon_y0 + lay.isz * 0.5)).round() as i32 - lh / 2 + asc;
                surface.draw_text(
                    eng,
                    tx,
                    ty,
                    dst_x + side as i32,
                    &num_s,
                    sub_lpx,
                    eff_scale,
                    FontRole::UiBold,
                    mix_rgb(lay.rim_rgb, (255, 255, 255), 0.45),
                );
                continue;
            }
            let total_rows = lay.rows.len();
            for (ridx, row) in lay.rows.iter().enumerate() {
                let bx = dst_x + (ctr + s(lay.ox + row.l)).round() as i32;
                let bw = s(row.r - row.l).round() as i32;
                let by = dst_y + (ctr + s(lay.oy + row.y0)).round() as i32;
                let bh = s(row.y1 - row.y0).round() as i32;
                if row.is_title {
                    let num_s = format!("{}", i + 1);
                    let dot_s = " · ";
                    let mut use_lpx = row.lpx;
                    let mut nw = eng.measure_width(&num_s, use_lpx, eff_scale, row.role);
                    let mut dw = eng.measure_width(dot_s, use_lpx, eff_scale, row.role);
                    let mut avail = (bw - nw - dw).max(s(8.0).round() as i32);
                    if eng.measure_width(&row.text, use_lpx, eff_scale, row.role) > avail {
                        let smaller = row.lpx * 0.86;
                        let snw = eng.measure_width(&num_s, smaller, eff_scale, row.role);
                        let sdw = eng.measure_width(dot_s, smaller, eff_scale, row.role);
                        let sav = (bw - snw - sdw).max(s(8.0).round() as i32);
                        if eng.measure_width(&row.text, smaller, eff_scale, row.role) <= sav
                            || (sav - eng.measure_width(&row.text, smaller, eff_scale, row.role))
                                > (avail - eng.measure_width(&row.text, use_lpx, eff_scale, row.role))
                        {
                            use_lpx = smaller;
                            nw = snw;
                            dw = sdw;
                            avail = sav;
                        }
                    }
                    let t_baseline = eng.optical_baseline_y(by, bh, use_lpx, eff_scale, row.role);
                    let nm = eng.elide_right(&row.text, avail, use_lpx, eff_scale, row.role);
                    let tw = nw + dw + eng.measure_width(&nm, use_lpx, eff_scale, row.role);
                    // Prefer the unified column centerline (icon_cx), gently clamped inside [bx, bx + bw - tw].
                    let col_x = dst_x + (ctr + s(lay.ox + lay.icon_cx)).round() as i32;
                    let x0 = (col_x - tw / 2).clamp(bx, (bx + bw - tw).max(bx));
                    let num_col = mix_rgb(lay.rim_rgb, (255, 255, 255), 0.48);
                    let dot_col = (110, 128, 154);
                    surface.draw_text(
                        eng,
                        x0,
                        t_baseline,
                        bx + bw + 4,
                        &num_s,
                        use_lpx,
                        eff_scale,
                        row.role,
                        num_col,
                    );
                    surface.draw_text(
                        eng,
                        x0 + nw,
                        t_baseline,
                        bx + bw + 4,
                        dot_s,
                        use_lpx,
                        eff_scale,
                        row.role,
                        dot_col,
                    );
                    surface.draw_text(
                        eng,
                        x0 + nw + dw,
                        t_baseline,
                        bx + bw + 4,
                        &nm,
                        use_lpx,
                        eff_scale,
                        row.role,
                        row.col,
                    );
                } else if ridx + 1 == total_rows {
                    if let Some(ref sp) = lay.sub_pill {
                        let (pcx, py0, ph_l, max_pw_l, rim) = (sp.cx, sp.y0, sp.h, sp.max_w, sp.rim);
                        let pad_x = s(sp.pad_x_l).round() as i32;
                        let max_pw = s(max_pw_l).round() as i32;
                        let max_tw = (max_pw - 2 * pad_x).max(s(12.0).round() as i32);
                        let use_lpx = sp.use_lpx;
                        let (p_asc, _p_desc, p_lh) = eng.line_metrics(use_lpx, eff_scale, row.role);
                        let shown_lines: Vec<String> = sp
                            .lines
                            .iter()
                            .map(|ln| eng.elide_right(ln, max_tw, use_lpx, eff_scale, row.role))
                            .collect();
                        let max_line_w = shown_lines
                            .iter()
                            .map(|ln| eng.measure_width(ln, use_lpx, eff_scale, row.role))
                            .max()
                            .unwrap_or(0);
                        let pw = (max_line_w + 2 * pad_x).min(max_pw);
                        let ph = s(ph_l).round() as i32;
                        let pill_bx = dst_x + (ctr + s(lay.ox + sp.l)).round() as i32;
                        let pill_bw = s(sp.r - sp.l).round() as i32;
                        let col_x = dst_x + (ctr + s(lay.ox + pcx)).round() as i32;
                        let px0 = (col_x - pw / 2).clamp(pill_bx, (pill_bx + pill_bw - pw).max(pill_bx));
                        let py0_px = dst_y + (ctr + s(lay.oy + py0)).round() as i32;
                        let is_lit = opts.hover == HoverTarget::Slice(i) || active_idx == Some(i);
                        let p_bg = if is_lit { (14, 18, 28) } else { (10, 13, 20) };
                        let p_bd = mix_rgb((42, 52, 70), rim, if is_lit { 0.52 } else { 0.24 });
                        let pill_rad = if shown_lines.len() > 1 {
                            s(7.5).min(ph as f32 * 0.45)
                        } else {
                            ph as f32 * 0.5
                        };
                        draw_rounded_box(
                            surface,
                            px0,
                            py0_px,
                            pw,
                            ph,
                            pill_rad,
                            p_bg,
                            Some(p_bd),
                            s(1.0).max(1.0),
                        );
                        let line_gap = if shown_lines.len() > 1 { s(1.0).round() as i32 } else { 0 };
                        let total_th = p_lh * shown_lines.len() as i32
                            + line_gap * (shown_lines.len().saturating_sub(1)) as i32;
                        let mut cur_y = py0_px + (ph - total_th) / 2;
                        for ln in &shown_lines {
                            let ltw = eng.measure_width(ln, use_lpx, eff_scale, row.role);
                            let tx = px0 + (pw - ltw) / 2;
                            let base_y = if shown_lines.len() == 1 {
                                eng.optical_baseline_y(py0_px, ph, use_lpx, eff_scale, row.role)
                            } else {
                                cur_y + p_asc
                            };
                            surface.draw_text(
                                eng,
                                tx,
                                base_y,
                                px0 + pw,
                                ln,
                                use_lpx,
                                eff_scale,
                                row.role,
                                row.col,
                            );
                            cur_y += p_lh + line_gap;
                        }
                    }
                } else {
                    let use_lpx = if eng.measure_width(&row.text, row.lpx, eff_scale, row.role) > bw {
                        row.lpx * 0.86
                    } else {
                        row.lpx
                    };
                    let r_baseline = eng.optical_baseline_y(by, bh, use_lpx, eff_scale, row.role);
                    let elided = eng.elide_right(&row.text, bw, use_lpx, eff_scale, row.role);
                    let tw = eng.measure_width(&elided, use_lpx, eff_scale, row.role);
                    let x0 = bx + (bw - tw) / 2;
                    surface.draw_text(
                        eng,
                        x0,
                        r_baseline,
                        bx + bw + 4,
                        &elided,
                        use_lpx,
                        eff_scale,
                        row.role,
                        row.col,
                    );
                }
            }
        }

        // ACTIVE badge: dark pill, glowing emerald live dot, crisp label.
        for lay in &layouts {
            let Some((py0, pcx)) = lay.pill else { continue };
            let label = i18n::tr("ACTIVE");
            let plpx = 6.6 * PT_TO_PX;
            let lw = eng.measure_width(label, plpx, eff_scale, FontRole::UiBold);
            let dot_r = s(2.5);
            let pad = s(5.0);
            let gap = s(4.0);
            let pw = (pad + dot_r * 2.0 + gap + lw as f32 + pad).round() as i32;
            let ph = s(PILL_H).round() as i32;
            let px0 = dst_x + (ctr + s(lay.ox + pcx)).round() as i32 - pw / 2;
            let py0 = dst_y + (ctr + s(lay.oy + py0)).round() as i32;
            draw_rounded_box(
                surface,
                px0,
                py0,
                pw,
                ph,
                ph as f32 * 0.5,
                (10, 14, 20),
                Some(mix_rgb(ACTIVE_DOT, (24, 34, 48), 0.35)),
                s(1.0).max(1.0),
            );
            let dcx = px0 as f32 + pad + dot_r;
            let dcy = py0 as f32 + ph as f32 * 0.5;
            draw_glow_dot(surface, dcx, dcy, dot_r, ACTIVE_DOT);
            let active_base = eng.optical_baseline_y(py0, ph, plpx, eff_scale, FontRole::UiBold);
            surface.draw_text(
                eng,
                (dcx + dot_r + gap).round() as i32,
                active_base,
                px0 + pw + 4,
                label,
                plpx,
                eff_scale,
                FontRole::UiBold,
                (236, 253, 245),
            );
        }

        // Center hub: active profile line, "× ESC" hint, and optional "Edit" button text
        let hub_fg = if hot_centre {
            (255, 255, 255)
        } else {
            (236, 242, 252)
        };
        let hub_txt = i18n::tr("× ESC");
        let tw = eng.measure_width(hub_txt, hub_lpx, eff_scale, FontRole::UiBold);
        let (asc, _desc, lh) = eng.line_metrics(hub_lpx, eff_scale, FontRole::UiBold);
        let status = active_idx.map(|i| &opts.presets[i]);
        let cy_base = if opts.show_edit_btn { -4.0 } else { 0.0 };
        let esc_top = if status.is_some() {
            dst_y + (ctr + s(cy_base + 1.0)).round() as i32
        } else {
            dst_y + (ctr + s(cy_base)).round() as i32 - lh / 2
        };
        if let Some(pr) = status {
            let tint = mix_rgb(effective_rim_rgb(pr), (255, 255, 255), 0.42);
            let st_lpx = 7.0 * PT_TO_PX;
            let (_, _, slh) = eng.line_metrics(st_lpx, eff_scale, FontRole::UiBold);
            let max_w = s(2.0 * (R_IN - 12.0)).round() as i32;
            let dot_r = s(2.1);
            let dw = (dot_r * 2.0 + s(3.2)).round() as i32;
            let pname = i18n::tr_dyn(&pr.name);
            let nm = eng.elide_right(&pname, (max_w - dw).max(8), st_lpx, eff_scale, FontRole::UiBold);
            let nw = eng.measure_width(&nm, st_lpx, eff_scale, FontRole::UiBold);
            let x0 = dst_x + ctr.round() as i32 - (dw + nw) / 2;
            let top = dst_y + (ctr + s(cy_base - 1.5)).round() as i32 - slh;
            draw_glow_dot(
                surface,
                x0 as f32 + dot_r,
                top as f32 + slh as f32 * 0.5,
                dot_r,
                ACTIVE_DOT,
            );
            let st_base = eng.optical_baseline_y(top, slh, st_lpx, eff_scale, FontRole::UiBold);
            surface.draw_text(
                eng,
                x0 + dw,
                st_base,
                dst_x + side as i32,
                &nm,
                st_lpx,
                eff_scale,
                FontRole::UiBold,
                tint,
            );
        }
        surface.draw_text(
            eng,
            dst_x + ctr.round() as i32 - tw / 2,
            esc_top + asc,
            dst_x + side as i32,
            hub_txt,
            hub_lpx,
            eff_scale,
            FontRole::UiBold,
            hub_fg,
        );

        if opts.show_edit_btn {
            let edit_lbl = edit_pill_label();
            let mut elpx = 6.6 * PT_TO_PX;
            let ex0 = dst_x + (ctr - s(edit_pill_w_l) * 0.5 + s(16.5)).round() as i32;
            let clip_r = dst_x + (ctr + s(edit_pill_w_l) * 0.5 - s(3.5)).round() as i32;
            let avail = (clip_r - ex0).max(8);
            if eng.measure_width(edit_lbl, elpx, eff_scale, FontRole::UiBold) > avail {
                elpx = 5.4 * PT_TO_PX;
            }
            let shown = eng.elide_right(edit_lbl, avail, elpx, eff_scale, FontRole::UiBold);
            let ey0 = dst_y + (ctr + s(EDIT_PILL_CY) - s(EDIT_PILL_H) * 0.5).round() as i32;
            let eph = s(EDIT_PILL_H).round() as i32;
            let edit_base = eng.optical_baseline_y(ey0, eph, elpx, eff_scale, FontRole::UiBold);
            surface.draw_text(
                eng,
                ex0,
                edit_base,
                clip_r + 2,
                &shown,
                elpx,
                eff_scale,
                FontRole::UiBold,
                if hot_edit { (255, 255, 255) } else { (168, 184, 208) },
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Strict 90° Sharp 3×3 Start Button Previews, Thumbnails & Tile Painter Cells
// ---------------------------------------------------------------------------

pub fn square_spec_rgb(
    spec: &str,
    light_bar: bool,
    off_mode: &str,
    accent: (u8, u8, u8),
) -> Option<(u8, u8, u8)> {
    match spec {
        "base" | "ink" => Some(if light_bar { (0, 0, 0) } else { (255, 255, 255) }),
        "accent" => Some(accent),
        "off" => {
            if off_mode == "dark" {
                Some((0x3a, 0x3a, 0x3a))
            } else {
                None
            }
        }
        other => Some(parse_rgb(other)),
    }
}

/// Draw a strict 90° sharp-corner 20×20 logical px 3×3 pattern thumbnail onto `surface`.
pub fn draw_pattern_thumb(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    pat: &LogoPattern,
    accent: (u8, u8, u8),
) {
    let sz = size_px.max(12) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    // Dark background tile (sharp 90° corners!)
    pm.fill(Color::from_rgba8(0x14, 0x17, 0x1f, 255));
    // Optional glow halo
    if let Some(ref g) = pat.glow {
        if g.strength > 0 {
            let col = if g.colour == "accent" {
                accent
            } else {
                parse_rgb(&g.colour)
            };
            let alpha = ((g.strength as f32 / 120.0).min(0.75) * 255.0) as u8;
            let c = sz as f32 * 0.5;
            if let Some(shader) = RadialGradient::new(
                Point::from_xy(c, c),
                Point::from_xy(c, c),
                sz as f32 * 0.55,
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(col.0, col.1, col.2, alpha)),
                    GradientStop::new(1.0, Color::from_rgba8(col.0, col.1, col.2, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                let paint = Paint {
                    shader,
                    ..Paint::default()
                };
                if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, sz as f32, sz as f32) {
                    pm.fill_rect(rect, &paint, Transform::identity(), None);
                }
            }
        }
    }
    // Blit background + glow onto ShmSurface
    blit_pixmap_to_surface(surface, &pm, x, y);

    // Draw strict 90° sharp 3×3 squares directly on ShmSurface
    let gap = (size_px / 18).max(1);
    let cell = ((size_px * 65 / 100 - 2 * gap) / 3).max(2);
    let total = 3 * cell + 2 * gap;
    let x0 = x + (size_px - total) / 2;
    let y0 = y + (size_px - total) / 2;
    for (i, spec) in pat.squares.iter().enumerate() {
        let Some(col) = square_spec_rgb(spec, false, &pat.off, accent) else {
            continue;
        };
        let r = (i / 3) as i32;
        let c = (i % 3) as i32;
        surface.fill_rect(x0 + c * (cell + gap), y0 + r * (cell + gap), cell, cell, col);
    }
}

/// Draw a Start button preview (Classic/Modern × Small/Medium/Large × Dark/Light) with strict 90°
/// sharp-corner 3×3 logo squares, radial glow, and low-contrast handling.
#[allow(clippy::too_many_arguments)]
pub fn draw_start_button_preview(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    pat: &LogoPattern,
    style: &str,
    bar: &str,
    light_bar: bool,
    scale: f32,
    glow_scale: f32,
    low_contrast: &str,
    accent: (u8, u8, u8),
) {
    let (logo_l, bw_l, bh_l) = start_button_size(style, bar);
    let w = (bw_l as f32 * scale).round() as u32;
    let h = (bh_l as f32 * scale).round() as u32;
    let Some(mut pm) = Pixmap::new(w.max(4), h.max(4)) else {
        return;
    };
    let bar_rgb = if light_bar {
        (0xe6u8, 0xe6, 0xe6)
    } else {
        (0x10u8, 0x10, 0x10)
    };
    pm.fill(Color::from_rgba8(bar_rgb.0, bar_rgb.1, bar_rgb.2, 255));

    if let Some(ref g) = pat.glow {
        if g.strength > 0 && glow_scale > 0.0 {
            let col = if g.colour == "accent" {
                accent
            } else {
                parse_rgb(&g.colour)
            };
            let wf = w as f32;
            let hf = h as f32;
            let rad = (wf * wf + hf * hf).sqrt() * 0.5 * (g.size as f32 / 100.0);
            let alpha = (((g.strength as f32 / 100.0) * glow_scale).clamp(0.0, 1.0) * 255.0) as u8;
            if let Some(shader) = RadialGradient::new(
                Point::from_xy(wf * 0.5, hf * 0.5),
                Point::from_xy(wf * 0.5, hf * 0.5),
                rad.max(1.0),
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(col.0, col.1, col.2, alpha)),
                    GradientStop::new(1.0, Color::from_rgba8(col.0, col.1, col.2, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                let paint = Paint {
                    shader,
                    ..Paint::default()
                };
                if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, wf, hf) {
                    pm.fill_rect(rect, &paint, Transform::identity(), None);
                }
            }
        }
    }
    blit_pixmap_to_surface(surface, &pm, x, y);

    // Strict 90° sharp 3×3 squares (exact starttab.py `draw_button` math)
    let dn = (logo_l as f32 * scale).round() as i32;
    let u = dn as f32 / 16.0;
    let m = (u.round() as i32).max(1);
    let sq = ((4.0 * u).round() as i32).max(1);
    let gap = ((dn - 2 * m - 3 * sq) / 2).max(1);
    let x0 = x + (w as i32 - dn) / 2;
    let y0 = y + (h as i32 - dn) / 2;
    let ink = if light_bar { (0, 0, 0) } else { (255, 255, 255) };

    for (i, spec) in pat.squares.iter().enumerate() {
        let Some(mut col) = square_spec_rgb(spec, light_bar, &pat.off, accent) else {
            continue;
        };
        let r = (i / 3) as i32;
        let c = (i % 3) as i32;
        let sx = x0 + m + c * (sq + gap);
        let sy = y0 + m + r * (sq + gap);
        let low = !matches!(spec.as_str(), "ink" | "base")
            && worst_bar_contrast(col, light_bar) < 1.8;
        if low && low_contrast == "shade" {
            col = shade_for_bar(col, light_bar);
        }
        if low && low_contrast == "outline" && sq >= 4 {
            surface.fill_rect(sx, sy, sq, sq, ink);
            surface.fill_rect(sx + 1, sy + 1, sq - 2, sq - 2, col);
        } else {
            surface.fill_rect(sx, sy, sq, sq, col);
        }
    }
}

/// Render a strict 90° sharp-corner 3×3 logo or full Start button into RGBA8 bytes + (w, h)
/// for headless CLI `--logo-render` without needing an X11 display.
#[allow(clippy::too_many_arguments)]
pub fn render_logo_rgba(
    pat: &LogoPattern,
    size_logical: u32,
    scale: f32,
    light_bar: bool,
    button: bool,
    style: &str,
    bar_size: &str,
    phase: f32,
    low_contrast: &str,
    accent: (u8, u8, u8),
) -> (Vec<u8>, u32, u32) {
    let (logo_l, bw_l, bh_l) = start_button_size(style, bar_size);
    let (w, h, dn) = if button {
        let l = if size_logical > 0 {
            size_logical
        } else {
            logo_l
        };
        (
            ((bw_l as f32 * scale).round() as u32).max(4),
            ((bh_l as f32 * scale).round() as u32).max(4),
            ((l as f32 * scale).round() as i32).max(4),
        )
    } else {
        let px = ((size_logical.max(8) as f32 * scale).round() as u32).max(8);
        (px, px, px as i32)
    };

    let mut rgba = vec![0u8; (w * h * 4) as usize];
    if button {
        let mut pm = Pixmap::new(w, h).unwrap_or_else(|| Pixmap::new(4, 4).unwrap());
        let bar_rgb = if light_bar {
            (0xe6u8, 0xe6, 0xe6)
        } else {
            (0x10u8, 0x10, 0x10)
        };
        pm.fill(Color::from_rgba8(bar_rgb.0, bar_rgb.1, bar_rgb.2, 255));
        let glow_scale = match pat.anim.as_str() {
            "pulse" | "breathe" => 0.45 + 0.55 * (0.5 - 0.5 * (phase * 2.0 * PI).cos()),
            _ => 1.0,
        };
        if let Some(ref g) = pat.glow {
            if g.strength > 0 && glow_scale > 0.0 {
                let col = if g.colour == "accent" {
                    accent
                } else {
                    parse_rgb(&g.colour)
                };
                let wf = w as f32;
                let hf = h as f32;
                let rad = (wf * wf + hf * hf).sqrt() * 0.5 * (g.size as f32 / 100.0);
                let alpha =
                    (((g.strength as f32 / 100.0) * glow_scale).clamp(0.0, 1.0) * 255.0) as u8;
                if let Some(shader) = RadialGradient::new(
                    Point::from_xy(wf * 0.5, hf * 0.5),
                    Point::from_xy(wf * 0.5, hf * 0.5),
                    rad.max(1.0),
                    vec![
                        GradientStop::new(0.0, Color::from_rgba8(col.0, col.1, col.2, alpha)),
                        GradientStop::new(1.0, Color::from_rgba8(col.0, col.1, col.2, 0)),
                    ],
                    SpreadMode::Pad,
                    Transform::identity(),
                ) {
                    let paint = Paint {
                        shader,
                        ..Paint::default()
                    };
                    if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, wf, hf) {
                        pm.fill_rect(rect, &paint, Transform::identity(), None);
                    }
                }
            }
        }
        // Unpremultiply pm into rgba (bg is opaque alpha=255 so premul == straight)
        rgba.copy_from_slice(pm.data());
    }

    let u = dn as f32 / 16.0;
    let m = (u.round() as i32).max(1);
    let sq = ((4.0 * u).round() as i32).max(1);
    let gap = ((dn - 2 * m - 3 * sq) / 2).max(1);
    let x0 = (w as i32 - dn) / 2;
    let y0 = (h as i32 - dn) / 2;
    let ink = if light_bar { (0, 0, 0) } else { (255, 255, 255) };

    let fill_rect = |buf: &mut [u8], rx: i32, ry: i32, rw: i32, rh: i32, col: (u8, u8, u8)| {
        let x1 = rx.max(0).min(w as i32);
        let y1 = ry.max(0).min(h as i32);
        let x2 = (rx + rw).max(0).min(w as i32);
        let y2 = (ry + rh).max(0).min(h as i32);
        for py in y1..y2 {
            for px in x1..x2 {
                let k = ((py as u32 * w + px as u32) * 4) as usize;
                buf[k] = col.0;
                buf[k + 1] = col.1;
                buf[k + 2] = col.2;
                buf[k + 3] = 255;
            }
        }
    };

    for (i, spec) in pat.squares.iter().enumerate() {
        let Some(mut col) = square_spec_rgb(spec, light_bar, &pat.off, accent) else {
            continue;
        };
        let r = (i / 3) as i32;
        let c = (i % 3) as i32;
        let sx = x0 + m + c * (sq + gap);
        let sy = y0 + m + r * (sq + gap);
        let low = !matches!(spec.as_str(), "ink" | "base")
            && worst_bar_contrast(col, light_bar) < 1.8;
        if low && low_contrast == "shade" {
            col = shade_for_bar(col, light_bar);
        }
        if low && low_contrast == "outline" && sq >= 4 {
            fill_rect(&mut rgba, sx, sy, sq, sq, ink);
            fill_rect(&mut rgba, sx + 1, sy + 1, sq - 2, sq - 2, col);
        } else {
            fill_rect(&mut rgba, sx, sy, sq, sq, col);
        }
    }
    (rgba, w, h)
}

/// Draw one 48×48 logical px sharp 90° square of the Start button 3×3 Tile Painter (`LogoCell`).
#[allow(clippy::too_many_arguments)]
pub fn draw_logo_cell(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    spec: &str,
    off_mode: &str,
    enabled: bool,
    hovered: bool,
    theme_fg: (u8, u8, u8),
    bg: (u8, u8, u8),
    accent: (u8, u8, u8),
    scale: f32,
) {
    let pad = (1.5 * scale).round() as i32;
    let rx = x + pad;
    let ry = y + pad;
    let rw = (sz - 2 * pad).max(4);
    let rh = rw;
    let blend = |c: (u8, u8, u8)| -> (u8, u8, u8) {
        if enabled {
            c
        } else {
            mix_rgb(bg, c, 0.55)
        }
    };
    let bw = (1.0 * scale).round().max(1.0) as i32;

    if spec == "off" && off_mode != "dark" {
        // Dashed border + center X
        let pen = mix_rgb(bg, theme_fg, if enabled { 0.48 } else { 0.28 });
        let step = (4.0 * scale).round().max(3.0) as i32;
        let mut px = rx;
        while px < rx + rw {
            let seg = (step / 2).min(rx + rw - px);
            surface.fill_rect(px, ry, seg, bw, pen);
            surface.fill_rect(px, ry + rh - bw, seg, bw, pen);
            px += step;
        }
        let mut py = ry;
        while py < ry + rh {
            let seg = (step / 2).min(ry + rh - py);
            surface.fill_rect(rx, py, bw, seg, pen);
            surface.fill_rect(rx + rw - bw, py, bw, seg, pen);
            py += step;
        }
        let xpad = (rw as f32 * 0.36).round() as i32;
        surface.draw_x_mark(rx, ry, rw, rh, xpad, (1.5 * scale).round().max(1.0) as i32, pen);
    } else if spec == "ink" {
        // Split white / black diagonal tile
        let w_col = blend((255, 255, 255));
        let b_col = blend((24, 24, 24));
        surface.fill_rect(rx, ry, rw, rh, w_col);
        for dy in 0..rh {
            let start_x = rw - 1 - dy;
            if start_x < rw {
                surface.fill_rect(rx + start_x, ry + dy, rw - start_x, 1, b_col);
            }
        }
        surface.stroke_rect(rx, ry, rw, rh, bw, (128, 128, 128));
    } else if spec == "base" {
        let fill = blend((208, 214, 224));
        surface.fill_rect(rx, ry, rw, rh, fill);
        surface.stroke_rect(rx, ry, rw, rh, bw, (128, 128, 128));
        // Center dot
        let dot_r = (3.0 * scale).round().max(2.0) as i32;
        let cx = rx + rw / 2;
        let cy = ry + rh / 2;
        let dot_col = blend((90, 98, 112));
        for dy in -dot_r..=dot_r {
            for dx in -dot_r..=dot_r {
                if dx * dx + dy * dy <= dot_r * dot_r {
                    surface.fill_rect(cx + dx, cy + dy, 1, 1, dot_col);
                }
            }
        }
    } else {
        let raw = square_spec_rgb(spec, false, off_mode, accent).unwrap_or(accent);
        let fill = blend(raw);
        surface.fill_rect(rx, ry, rw, rh, fill);
        let border = if luma(raw) < 0.35 {
            (255, 255, 255)
        } else {
            (85, 85, 85)
        };
        surface.stroke_rect(rx, ry, rw, rh, bw, border);
        if spec == "accent" {
            let inset = (4.0 * scale).round() as i32;
            let ib = (1.5 * scale).round().max(1.0) as i32;
            surface.stroke_rect(
                rx + inset,
                ry + inset,
                (rw - 2 * inset).max(2),
                (rh - 2 * inset).max(2),
                ib,
                mix_rgb(fill, (255, 255, 255), 0.67),
            );
        }
    }
    if hovered && enabled {
        surface.stroke_rect(x, y, sz, sz, (1.5 * scale).round().max(1.0) as i32, accent);
    }
}

pub fn blit_pixmap_to_surface(surface: &mut ShmSurface, pm: &Pixmap, dst_x: i32, dst_y: i32) {
    let pm_w = pm.width();
    let surf_w = surface.width();
    let pw = pm_w as i32;
    let ph = pm.height() as i32;
    let sw = surf_w as i32;
    let sh = surface.height() as i32;
    let src = pm.data();
    let dst = surface.pixels_mut();
    for sy in 0..ph {
        let ty = dst_y + sy;
        if ty < 0 || ty >= sh {
            continue;
        }
        for sx in 0..pw {
            let tx = dst_x + sx;
            if tx < 0 || tx >= sw {
                continue;
            }
            let si = ((sy as u32 * pm_w + sx as u32) * 4) as usize;
            let di = ((ty as u32 * surf_w + tx as u32) * 4) as usize;
            let a = src[si + 3] as u32;
            if a == 255 {
                dst[di] = src[si + 2];
                dst[di + 1] = src[si + 1];
                dst[di + 2] = src[si];
                dst[di + 3] = 255;
            } else if a > 0 {
                // tiny-skia uses premultiplied RGBA
                let inv = 255 - a;
                let r = (src[si] as u32 + (dst[di + 2] as u32 * inv + 127) / 255).min(255) as u8;
                let g =
                    (src[si + 1] as u32 + (dst[di + 1] as u32 * inv + 127) / 255).min(255) as u8;
                let b = (src[si + 2] as u32 + (dst[di] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di] = b;
                dst[di + 1] = g;
                dst[di + 2] = r;
                dst[di + 3] = 255;
            }
        }
    }
}

/// Draw a rounded rectangle fill + optional 1px border using tiny-skia onto `surface`.
#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_box(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    fill: (u8, u8, u8),
    border: Option<(u8, u8, u8)>,
    border_w: f32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    if pixel_style().classic {
        // Classic: strict 90° corners and whole-pixel borders (`border_w` is already in
        // device px, i.e. `logical * scale`), no rasteriser at all.
        surface.fill_rect(x, y, w, h, fill);
        if let Some(bc) = border {
            let bw = border_w.round().max(1.0) as i32;
            let bw = bw.min(w / 2).min(h / 2).max(1);
            surface.fill_rect(x, y, w, bw, bc);
            surface.fill_rect(x, y + h - bw, w, bw, bc);
            surface.fill_rect(x, y + bw, bw, (h - 2 * bw).max(0), bc);
            surface.fill_rect(x + w - bw, y + bw, bw, (h - 2 * bw).max(0), bc);
        }
        return;
    }
    let Some(mut pm) = Pixmap::new(w as u32, h as u32) else {
        return;
    };
    let r = radius.min(w as f32 * 0.5).min(h as f32 * 0.5).max(0.0);
    let border_w = if pixel_style().hard_pixel { border_w.round().max(1.0) } else { border_w };
    let build_rr = |inset: f32| -> Option<tiny_skia::Path> {
        let x0 = inset;
        let y0 = inset;
        let x1 = w as f32 - inset;
        let y1 = h as f32 - inset;
        let cr = (r - inset).max(0.0);
        let k = cr * 0.552_284_8;
        let mut pb = PathBuilder::new();
        pb.move_to(x0 + cr, y0);
        pb.line_to(x1 - cr, y0);
        if cr > 0.1 {
            pb.cubic_to(x1 - cr + k, y0, x1, y0 + cr - k, x1, y0 + cr);
        }
        pb.line_to(x1, y1 - cr);
        if cr > 0.1 {
            pb.cubic_to(x1, y1 - cr + k, x1 - cr + k, y1, x1 - cr, y1);
        }
        pb.line_to(x0 + cr, y1);
        if cr > 0.1 {
            pb.cubic_to(x0 + cr - k, y1, x0, y1 - cr + k, x0, y1 - cr);
        }
        pb.line_to(x0, y0 + cr);
        if cr > 0.1 {
            pb.cubic_to(x0, y0 + cr - k, x0 + cr - k, y0, x0 + cr, y0);
        }
        pb.close();
        pb.finish()
    };
    if let Some(path) = build_rr(0.0) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(fill.0, fill.1, fill.2, 255);
        paint.anti_alias = antialias();
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if let Some(bc) = border {
        if let Some(path) = build_rr(border_w * 0.5) {
            let mut bp = Paint::default();
            bp.set_color_rgba8(bc.0, bc.1, bc.2, 255);
            bp.anti_alias = antialias();
            pm.stroke_path(
                &path,
                &bp,
                &Stroke {
                    width: border_w.max(1.0),
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }
    }
    blit_pixmap_to_surface(surface, &pm, x, y);
}

/// Draw an antialiased filled circle (for preset colour swatches) onto `surface`.
pub fn draw_circle(
    surface: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    fill: (u8, u8, u8),
    border: Option<(u8, u8, u8)>,
) {
    let sz = (radius * 2.0 + 4.0).ceil() as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let c = sz as f32 * 0.5;
    if let Some(path) = PathBuilder::from_circle(c, c, radius) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(fill.0, fill.1, fill.2, 255);
        paint.anti_alias = antialias();
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        if let Some(bc) = border {
            let mut bp = Paint::default();
            bp.set_color_rgba8(bc.0, bc.1, bc.2, 255);
            bp.anti_alias = antialias();
            pm.stroke_path(
                &path,
                &bp,
                &Stroke {
                    width: 1.0,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }
    }
    blit_pixmap_to_surface(
        surface,
        &pm,
        (cx - c).round() as i32,
        (cy - c).round() as i32,
    );
}

/// A small dot with a soft halo (the `ACTIVE` badge's live light).
fn draw_glow_dot(surface: &mut ShmSurface, cx: f32, cy: f32, r: f32, col: (u8, u8, u8)) {
    let sz = (r * 6.0 + 4.0).ceil() as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let c = sz as f32 * 0.5;
    for &(rr, a) in &[(r * 2.6, 40u8), (r * 1.8, 90), (r, 255)] {
        if let Some(path) = PathBuilder::from_circle(c, c, rr) {
            let mut paint = Paint::default();
            paint.set_color_rgba8(col.0, col.1, col.2, a);
            paint.anti_alias = antialias();
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    blit_pixmap_to_surface(surface, &pm, (cx - c).round() as i32, (cy - c).round() as i32);
}

#[cfg(test)]
mod chaos_tests {
    use super::*;

    fn distinct_colours(surf: &ShmSurface) -> std::collections::BTreeSet<(u8, u8, u8)> {
        surf.pixels().as_chunks::<4>().0.iter().map(|p| (p[0], p[1], p[2])).collect()
    }

    #[test]
    fn classic_rounded_box_is_square_with_whole_pixel_border() {
        set_pixel_style(PixelStyle { hard_pixel: true, classic: true });
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let mut surf = ShmSurface::new_offscreen(40, 30);
            surf.fill_rect(0, 0, 40, 30, (0, 0, 0));
            draw_rounded_box(&mut surf, 5, 5, 30, 20, 6.0 * scale, (10, 20, 30), Some((200, 100, 50)), scale);
            let cols = distinct_colours(&surf);
            assert_eq!(cols.len(), 3, "no blended pixels at scale {scale}: {cols:?}");
            // 90° corner: the very corner pixel carries the border colour.
            let px = &surf.pixels()[(5 * 40 + 5) * 4..(5 * 40 + 5) * 4 + 3];
            assert_eq!((px[2], px[1], px[0]), (200, 100, 50), "scale {scale}");
            // Border is `scale.round().max(1)` px thick.
            let bw = scale.round().max(1.0) as usize;
            let inner = &surf.pixels()[((5 + bw) * 40 + 20) * 4..((5 + bw) * 40 + 20) * 4 + 3];
            assert_eq!((inner[2], inner[1], inner[0]), (10, 20, 30), "scale {scale}");
        }
        set_pixel_style(PixelStyle { hard_pixel: false, classic: false });
    }

    #[test]
    fn hard_pixel_circle_has_no_antialiased_edge() {
        set_pixel_style(PixelStyle { hard_pixel: true, classic: false });
        let mut surf = ShmSurface::new_offscreen(32, 32);
        surf.fill_rect(0, 0, 32, 32, (0, 0, 0));
        draw_circle(&mut surf, 16.0, 16.0, 9.3, (250, 250, 250), None);
        assert_eq!(distinct_colours(&surf).len(), 2);
        set_pixel_style(PixelStyle { hard_pixel: false, classic: false });
        let mut soft = ShmSurface::new_offscreen(32, 32);
        soft.fill_rect(0, 0, 32, 32, (0, 0, 0));
        draw_circle(&mut soft, 16.0, 16.0, 9.3, (250, 250, 250), None);
        assert!(distinct_colours(&soft).len() > 2, "smooth mode keeps antialiasing");
    }

    #[test]
    fn test_blit_icon_ignores_short_buffers_and_offscreen() {
        let mut pm = Pixmap::new(8, 8).expect("pixmap");
        // Claims 4x4 but carries only one pixel: must not index out of bounds.
        blit_icon_onto_pixmap(&mut pm, &[255, 0, 0, 255], 4, 4, 0, 0);
        assert!(pm.data().iter().all(|&b| b == 0));
        let red = [255u8, 0, 0, 255].repeat(16);
        blit_icon_onto_pixmap(&mut pm, &red, 4, 4, -100, 50);
        assert!(pm.data().iter().all(|&b| b == 0), "fully off-pixmap blit is a no-op");
        blit_icon_onto_pixmap(&mut pm, &red, 4, 4, 6, 6);
        assert_eq!(&pm.data()[(7 * 8 + 7) * 4..(7 * 8 + 7) * 4 + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn test_obsidian_blade_fill_uses_matte_obsidian_and_subtle_tint() {
        let crimson = (255, 55, 75);
        assert_eq!(blade_fill(crimson, false, false), OBSIDIAN_IDLE, "idle sector stays #12161E obsidian");
        let active = blade_fill(crimson, false, true);
        let hover = blade_fill(crimson, true, false);
        assert!(active.0 > OBSIDIAN_IDLE.0 && active.0 < 60, "active has subtle crimson tint, not flat bright red: {active:?}");
        assert!(hover.0 > active.0 && hover.0 < 80, "hover has slightly stronger subtle tint: {hover:?}");
    }

    #[test]
    fn test_bold_active_pointer_dart_geometry_and_clearance() {
        const {
            let len = ARROW_TIP - ARROW_BASE;
            assert!(len >= 22.0 && len <= 26.0, "bold swept dart (~22-26 lpx long)");
            assert!(ARROW_NOTCH > ARROW_BASE + 4.0 && ARROW_NOTCH < R_IN, "notched tail straddles hub rim");
            assert!(ARROW_HALF >= 10.0 && ARROW_HALF <= 13.0, "bold wingspan");
            assert!(
                ARROW_BASE > EDIT_PILL_CY + EDIT_PILL_H * 0.5 + 2.0,
                "dart tail stays clear of center Edit pill"
            );
            assert!(
                ARROW_TIP < R_BLADE_IN + 3.5,
                "dart tip stays clear of blade labels, subtitle pills, and ACTIVE pill"
            );
        }
        assert_eq!(active_tint("#ffffff"), FROST_EMERALD);
        let defs = crate::model::default_presets();
        assert_eq!(effective_rim_rgb(&defs[0]), (255, 55, 75));
        assert_eq!(effective_rim_rgb(&defs[1]), (168, 85, 247));
        assert_eq!(effective_rim_rgb(&defs[2]), FROST_EMERALD);
    }

    #[test]
    fn test_concentric_moat_is_uniform_when_hovered() {
        let defs = crate::model::default_presets();
        let mut text = None;
        let mut icons = IconLoader::new();
        let side = (SIDE_LOGICAL * 2.0).round() as u32;
        let opts = WheelRenderOpts {
            presets: &defs,
            active: Some("max-fps"),
            hover: HoverTarget::Slice(1),
            pressed: None,
            selected_id: None,
            under_bgra: None,
            bg_rgb: (11, 16, 24),
            light_preview: false,
            show_edit_btn: false,
            hz: Some(160),
            vrr: false,
            target_side_px: side,
        };
        let (rgba, w, _h) = render_wheel_rgba_preview(&mut text, &mut icons, &opts);
        let ctr = w as f32 * 0.5;
        let scale = w as f32 / SIDE_LOGICAL;
        // Sample mid-moat ring at r = (R_IN + R_BLADE_IN) * 0.5 = 51.5 lpx away from the
        // 30-deg pointer arrow (at 55 deg / 5 deg in Slice 1, and 270 deg in Slice 2).
        let r_moat = ((R_IN + R_BLADE_IN) * 0.5) * scale;
        for deg in [55.0f32, 5.0, 270.0] {
            let rad = deg * PI / 180.0;
            let px = (ctr + r_moat * rad.cos()).round() as u32;
            let py = (ctr - r_moat * rad.sin()).round() as u32;
            let idx = ((py * w + px) * 4) as usize;
            assert!(
                rgba[idx] < 24 && rgba[idx + 1] < 28 && rgba[idx + 2] < 36,
                "mid-moat at {deg} deg must remain dark obsidian chassis, got ({}, {}, {})",
                rgba[idx],
                rgba[idx + 1],
                rgba[idx + 2]
            );
        }
        // Just outside R_BLADE_IN (58.5 lpx) at hovered Slice 1 (55 deg) and idle Slice 2 (270 deg),
        // the blade body must already be present at identical concentric radius.
        let r_blade = (R_BLADE_IN + 2.5) * scale;
        for deg in [55.0f32, 270.0] {
            let rad = deg * PI / 180.0;
            let px = (ctr + r_blade * rad.cos()).round() as u32;
            let py = (ctr - r_blade * rad.sin()).round() as u32;
            let idx = ((py * w + px) * 4) as usize;
            assert!(
                rgba[idx] > 14 || rgba[idx + 2] > 24,
                "blade body must start at uniform R_BLADE_IN at {deg} deg, got ({}, {}, {})",
                rgba[idx],
                rgba[idx + 1],
                rgba[idx + 2]
            );
        }
        // Verify zero radial pop-out step at the 12-o'clock seam: peak outer rim radius at
        // 84 deg (hovered Slice 1) and 96 deg (active Slice 0) must both match R_RIM (164.5 lpx).
        for deg in [84.0f32, 96.0] {
            let rad = deg * PI / 180.0;
            let mut best_r = 0.0f32;
            let mut best_sum = 0u32;
            for r_step in 1600..=1700 {
                let r = (r_step as f32 / 10.0) * scale;
                let px = (ctr + r * rad.cos()).round() as u32;
                let py = (ctr - r * rad.sin()).round() as u32;
                let idx = ((py * w + px) * 4) as usize;
                let sum = rgba[idx] as u32 + rgba[idx + 1] as u32 + rgba[idx + 2] as u32;
                if sum > best_sum {
                    best_sum = sum;
                    best_r = r_step as f32 / 10.0;
                }
            }
            assert!(
                (best_r - R_RIM).abs() <= 1.0,
                "outer neon rim at {deg} deg must align at R_RIM={R_RIM}, peaked at {best_r}"
            );
        }
    }

    #[test]
    fn test_render_wheel_200_percent_preview_and_optional_export() {
        let defs = crate::model::default_presets();
        let mut text = TextEngine::new(None);
        let mut icons = IconLoader::new();
        let side = (SIDE_LOGICAL * 2.0).round() as u32;
        let opts = WheelRenderOpts {
            presets: &defs,
            active: Some("max-fps"),
            hover: HoverTarget::Slice(1),
            pressed: None,
            selected_id: None,
            under_bgra: None,
            bg_rgb: (11, 16, 24),
            light_preview: false,
            show_edit_btn: true,
            hz: Some(160),
            vrr: false,
            target_side_px: side,
        };
        let (rgba, w, h) = render_wheel_rgba_preview(&mut text, &mut icons, &opts);
        assert_eq!((w, h), (720, 720));
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        // Corner pixels outside R_CHASSIS must be fully transparent (zero dark square corners!)
        assert_eq!(rgba[3], 0, "top-left corner must be transparent");
        assert_eq!(rgba[((w - 1) * 4 + 3) as usize], 0, "top-right corner must be transparent");
        // Center hub pixel must be opaque dark obsidian
        let ci = (((h / 2) * w + (w / 2)) * 4) as usize;
        assert_eq!(rgba[ci + 3], 255);
        assert!(rgba[ci] < 40 && rgba[ci + 1] < 45 && rgba[ci + 2] < 60);

        if let Ok(out_path) = std::env::var("NFUA_PRESETS_WHEEL_PREVIEW_PNG") {
            if !out_path.is_empty() {
                let p = std::path::Path::new(&out_path);
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let file = std::fs::File::create(p).expect("create preview png");
                let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                let mut wr = enc.write_header().expect("png header");
                wr.write_image_data(&rgba).expect("write preview png");
            }
        }
    }

    #[test]
    fn test_sub_pill_fits_uk_and_en_without_truncation() {
        let mut text = TextEngine::new(None);
        let sub_lpx = 6.0 * PT_TO_PX;
        let samples = [
            "Uncapped · V-Sync Off",
            "160 FPS · V-Sync On",
            "Restore Settings",
            "Без обмеження · V-Sync вимк.",
            "160 FPS · V-Sync увімк.",
            "Відновити параметри",
        ];
        // Realistic 3-slice blade horizontal span (~98 lpx) at both 100% and 200% scale.
        for scale in [1.0f32, 2.0f32] {
            let avail_w = 96.0f32;
            for s in samples {
                let (lines, use_lpx, pad_x_l) =
                    plan_sub_pill_fit(&mut text, s, sub_lpx, scale, FontRole::UiRegular, avail_w);
                assert!(!lines.is_empty());
                if let Some(eng) = text.as_mut() {
                    let max_tw = ((avail_w - 2.0 * pad_x_l) * scale).round() as i32;
                    for ln in &lines {
                        let elided = eng.elide_right(ln, max_tw, use_lpx, scale, FontRole::UiRegular);
                        assert_eq!(
                            elided, *ln,
                            "scale={scale} sample={s:?} line={ln:?} truncated to {elided:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn edit_pill_label_fits_in_en_and_uk_at_every_scale() {
        let mut text = TextEngine::new(None);
        if text.is_none() {
            return;
        }
        for code in ["en", "uk"] {
            let _g = crate::test_locale_guard(code);
            let label = edit_pill_label();
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                let pill_w = edit_pill_w_logical(&mut text, scale);
                // Same span the hub painter gives the label (16.5 lpx icon side, 3.5 lpx end).
                let avail = ((pill_w - 20.0) * scale).round() as i32;
                let eng = text.as_mut().unwrap();
                let fit = [6.6, 5.4].iter().any(|&pt| {
                    eng.elide_right(label, avail, pt * PT_TO_PX, scale, FontRole::UiBold) == label
                });
                assert!(fit, "{code} {label:?} clipped at scale {scale} (pill {pill_w} lpx)");
            }
        }
    }
}
