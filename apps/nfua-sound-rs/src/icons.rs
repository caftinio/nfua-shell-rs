//! Crisp anti-aliased vector device icons on the exact 32x32 unit grid from `nfua-sound/icons.py`.
//!
//! Renders speakers, headphones, headset, HDMI monitor, digital (S/PDIF), line out/in jacks,
//! microphone, telephone, app icon (speaker with waves), status badges (default green checkmark,
//! disabled grey down arrow, unplugged red down arrow), and the Levels tab speaker/muted glyph.

use std::collections::HashMap;

use nfua_common_rs::icon_loader::IconPixmap;

use crate::theme::Rgb;

const GREY_D: Rgb = (0x3c, 0x3f, 0x44);
const GREY: Rgb = (0x6b, 0x70, 0x78);
const GREY_L: Rgb = (0xb9, 0xbe, 0xc6);
const CONE: Rgb = (0x2a, 0x2c, 0x30);
const BLUE: Rgb = (0x1e, 0x88, 0xe5);
const HDMI_BLUE: Rgb = (0x4a, 0xa3, 0xf0);
const GREEN: Rgb = (0x2e, 0x9a, 0x38);
const RED: Rgb = (0xe8, 0x11, 0x23);
const GOLD: Rgb = (0xc9, 0xa2, 0x27);
const GREY_DIS: Rgb = (0x7a, 0x7a, 0x7a);
const WHITE: Rgb = (0xff, 0xff, 0xff);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BadgeKind {
    None,
    Default,
    Disabled,
    Unplugged,
}

impl BadgeKind {
    pub fn from_status(status: &str) -> Self {
        match status {
            "Default Device" => Self::Default,
            "Disabled" => Self::Disabled,
            "Not plugged in" => Self::Unplugged,
            _ => Self::None,
        }
    }
}

#[derive(Default)]
pub struct SoundIconCache {
    devices: HashMap<(String, u32, BadgeKind), IconPixmap>,
    speakers: HashMap<(u32, Rgb, bool), IconPixmap>,
}

impl SoundIconCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.devices.clear();
        self.speakers.clear();
    }

    pub fn device(&mut self, name: &str, size: u32, status: &str) -> &IconPixmap {
        let badge = BadgeKind::from_status(status);
        let key = (name.to_string(), size.max(16), badge);
        self.devices
            .entry(key)
            .or_insert_with(|| render_device_icon(name, size.max(16), badge))
    }

    pub fn speaker_glyph(&mut self, size: u32, color: Rgb, muted: bool) -> &IconPixmap {
        let key = (size.max(12), color, muted);
        self.speakers
            .entry(key)
            .or_insert_with(|| render_speaker_glyph(size.max(12), color, muted))
    }
}

/// Premultiplied/straight RGBA canvas on a 32x32 virtual coordinate grid.
struct Canvas {
    size: u32,
    s: f32,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(size: u32) -> Self {
        Self {
            size,
            s: size as f32 / 32.0,
            rgba: vec![0u8; (size as usize) * (size as usize) * 4],
        }
    }

    fn into_pixmap(self) -> IconPixmap {
        IconPixmap {
            w: self.size,
            h: self.size,
            rgba: self.rgba,
        }
    }

    /// Porter-Duff source-over blend of `rgb` with fractional coverage `cov` in `[0, 1]`.
    #[inline]
    fn blend_px(&mut self, px: i32, py: i32, rgb: Rgb, cov: f32) {
        if px < 0 || py < 0 || px >= self.size as i32 || py >= self.size as i32 || cov <= 0.002 {
            return;
        }
        let sa = cov.clamp(0.0, 1.0);
        let off = ((py as usize) * (self.size as usize) + (px as usize)) * 4;
        let da = self.rgba[off + 3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 1e-5 {
            return;
        }
        let blend_c = |sc: u8, dc: u8| -> u8 {
            let v = (sc as f32 * sa + dc as f32 * da * (1.0 - sa)) / out_a;
            v.round().clamp(0.0, 255.0) as u8
        };
        self.rgba[off] = blend_c(rgb.0, self.rgba[off]);
        self.rgba[off + 1] = blend_c(rgb.1, self.rgba[off + 1]);
        self.rgba[off + 2] = blend_c(rgb.2, self.rgba[off + 2]);
        self.rgba[off + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn draw_sdf<F: Fn(f32, f32) -> f32>(&mut self, min_u: (f32, f32), max_u: (f32, f32), rgb: Rgb, sdf: F) {
        let px0 = ((min_u.0 * self.s).floor() as i32 - 2).max(0);
        let py0 = ((min_u.1 * self.s).floor() as i32 - 2).max(0);
        let px1 = ((max_u.0 * self.s).ceil() as i32 + 2).min(self.size as i32 - 1);
        let py1 = ((max_u.1 * self.s).ceil() as i32 + 2).min(self.size as i32 - 1);
        let inv_s = 1.0 / self.s;
        for py in py0..=py1 {
            let uy = (py as f32 + 0.5) * inv_s;
            for px in px0..=px1 {
                let ux = (px as f32 + 0.5) * inv_s;
                let d_px = sdf(ux, uy) * self.s;
                if d_px < 0.75 {
                    let cov = (0.5 - d_px).clamp(0.0, 1.0);
                    self.blend_px(px, py, rgb, cov);
                }
            }
        }
    }

    fn fill_rounded_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, fill: Rgb) {
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let hx = w * 0.5;
        let hy = h * 0.5;
        let rad = r.min(hx).min(hy);
        self.draw_sdf((x, y), (x + w, y + h), fill, |ux, uy| {
            sd_rounded_box(ux - cx, uy - cy, hx, hy, rad)
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_rounded_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, stroke_w: f32, col: Rgb) {
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let hx = w * 0.5;
        let hy = h * 0.5;
        let rad = r.min(hx).min(hy);
        let hw = stroke_w * 0.5;
        self.draw_sdf(
            (x - hw, y - hw),
            (x + w + hw, y + h + hw),
            col,
            |ux, uy| sd_rounded_box(ux - cx, uy - cy, hx, hy, rad).abs() - hw,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn rounded_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, fill: Rgb, stroke: Option<(Rgb, f32)>) {
        self.fill_rounded_rect(x, y, w, h, r, fill);
        if let Some((sc, sw)) = stroke {
            self.stroke_rounded_rect(x, y, w, h, r, sw, sc);
        }
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, fill: Rgb) {
        self.fill_rounded_rect(x, y, w, h, 0.0, fill);
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, fill: Rgb, stroke: Option<(Rgb, f32)>) {
        self.rounded_rect(x, y, w, h, 0.0, fill, stroke);
    }

    fn circle(&mut self, cx: f32, cy: f32, r: f32, fill: Option<Rgb>, stroke: Option<(Rgb, f32)>) {
        if let Some(f) = fill {
            self.draw_sdf((cx - r, cy - r), (cx + r, cy + r), f, |ux, uy| {
                ((ux - cx).hypot(uy - cy)) - r
            });
        }
        if let Some((sc, sw)) = stroke {
            let hw = sw * 0.5;
            self.draw_sdf((cx - r - hw, cy - r - hw), (cx + r + hw, cy + r + hw), sc, |ux, uy| {
                (((ux - cx).hypot(uy - cy)) - r).abs() - hw
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, stroke_w: f32, col: Rgb, round_cap: bool) {
        let hw = stroke_w * 0.5;
        let min_x = x0.min(x1) - hw;
        let min_y = y0.min(y1) - hw;
        let max_x = x0.max(x1) + hw;
        let max_y = y0.max(y1) + hw;
        self.draw_sdf((min_x, min_y), (max_x, max_y), col, |ux, uy| {
            if round_cap {
                sd_segment(ux, uy, x0, y0, x1, y1) - hw
            } else {
                sd_segment_flat(ux, uy, x0, y0, x1, y1, hw)
            }
        });
    }

    fn polyline(&mut self, pts: &[(f32, f32)], stroke_w: f32, col: Rgb) {
        if pts.len() < 2 {
            return;
        }
        let hw = stroke_w * 0.5;
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for &(x, y) in pts {
            min_x = min_x.min(x - hw);
            min_y = min_y.min(y - hw);
            max_x = max_x.max(x + hw);
            max_y = max_y.max(y + hw);
        }
        self.draw_sdf((min_x, min_y), (max_x, max_y), col, |ux, uy| {
            let mut d = f32::MAX;
            for seg in pts.windows(2) {
                d = d.min(sd_segment(ux, uy, seg[0].0, seg[0].1, seg[1].0, seg[1].1));
            }
            d - hw
        });
    }

    /// Stroke an elliptical arc matching Qt's `drawArc(QRectF(x, y, w, h), start_deg, span_deg)`
    /// where 0 deg = 3 o'clock and positive angles go counter-clockwise (upward in screen coords).
    #[allow(clippy::too_many_arguments)]
    fn stroke_arc(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        start_deg: f32,
        span_deg: f32,
        stroke_w: f32,
        col: Rgb,
        round_cap: bool,
    ) {
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let rx = w * 0.5;
        let ry = h * 0.5;
        let steps = ((span_deg.abs() / 4.0).ceil() as usize).clamp(8, 96);
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let deg = start_deg + span_deg * t;
            let rad = deg.to_radians();
            // Qt positive angle goes CCW -> screen Y decreases as sin(rad) increases
            pts.push((cx + rx * rad.cos(), cy - ry * rad.sin()));
        }
        if round_cap {
            self.polyline(&pts, stroke_w, col);
        } else {
            // Flat cap: draw polyline minus end caps by clipping to segment projections
            let hw = stroke_w * 0.5;
            self.draw_sdf((x - hw, y - hw), (x + w + hw, y + h + hw), col, |ux, uy| {
                let mut d = f32::MAX;
                for (i, seg) in pts.windows(2).enumerate() {
                    if i == 0 || i + 2 == pts.len() {
                        d = d.min(sd_segment_flat(ux, uy, seg[0].0, seg[0].1, seg[1].0, seg[1].1, hw));
                    } else {
                        d = d.min(sd_segment(ux, uy, seg[0].0, seg[0].1, seg[1].0, seg[1].1) - hw);
                    }
                }
                d
            });
        }
    }

    fn polygon(&mut self, pts: &[(f32, f32)], fill: Option<Rgb>, stroke: Option<(Rgb, f32)>) {
        if pts.len() < 3 {
            return;
        }
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for &(x, y) in pts {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        if let Some(f) = fill {
            self.draw_sdf((min_x, min_y), (max_x, max_y), f, |ux, uy| sd_polygon(ux, uy, pts));
        }
        if let Some((sc, sw)) = stroke {
            let hw = sw * 0.5;
            self.draw_sdf(
                (min_x - hw, min_y - hw),
                (max_x + hw, max_y + hw),
                sc,
                |ux, uy| sd_polygon(ux, uy, pts).abs() - hw,
            );
        }
    }
}

fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-8 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

fn sd_segment_flat(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, hw: f32) -> f32 {
    let bax = bx - ax;
    let bay = by - ay;
    let len = bax.hypot(bay);
    if len < 1e-6 {
        return (px - ax).hypot(py - ay) - hw;
    }
    let ux = bax / len;
    let uy = bay / len;
    let rx = px - (ax + bx) * 0.5;
    let ry = py - (ay + by) * 0.5;
    let lx = (rx * ux + ry * uy).abs() - len * 0.5;
    let ly = (-rx * uy + ry * ux).abs() - hw;
    lx.max(0.0).hypot(ly.max(0.0)) + lx.max(ly).min(0.0)
}

fn sd_polygon(px: f32, py: f32, pts: &[(f32, f32)]) -> f32 {
    let n = pts.len();
    let mut d = (px - pts[0].0) * (px - pts[0].0) + (py - pts[0].1) * (py - pts[0].1);
    let mut sign = 1.0f32;
    for i in 0..n {
        let j = if i == 0 { n - 1 } else { i - 1 };
        let ex = pts[j].0 - pts[i].0;
        let ey = pts[j].1 - pts[i].1;
        let wx = px - pts[i].0;
        let wy = py - pts[i].1;
        let denom = ex * ex + ey * ey;
        let t = if denom > 1e-8 {
            ((wx * ex + wy * ey) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let bx = wx - ex * t;
        let by = wy - ey * t;
        d = d.min(bx * bx + by * by);
        let c0 = py >= pts[i].1;
        let c1 = py < pts[j].1;
        let c2 = ex * wy > ey * wx;
        if (c0 && c1 && c2) || (!c0 && !c1 && !c2) {
            sign = -sign;
        }
    }
    sign * d.sqrt()
}

fn draw_speaker_box(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32) {
    c.rounded_rect(x, y, w, h, 1.5, GREY, Some((GREY_D, 0.8)));
    let r = w * 0.36;
    c.circle(x + w * 0.5, y + h * 0.66, r, Some(CONE), Some((GREY_L, 0.8)));
    c.circle(x + w * 0.5, y + h * 0.24, r * 0.45, Some(CONE), Some((GREY_L, 0.8)));
}

fn draw_waves(c: &mut Canvas, x: f32, y: f32, n: usize, color: Rgb) {
    for i in 0..n {
        let r = 3.5 + 3.5 * (i as f32);
        c.stroke_arc(x - r, y - r, 2.0 * r, 2.0 * r, -45.0, 90.0, 1.6, color, true);
    }
}

fn draw_base_icon(c: &mut Canvas, name: &str) {
    match name {
        "speakers" => {
            draw_speaker_box(c, 3.0, 5.0, 11.0, 22.0);
            draw_speaker_box(c, 18.0, 5.0, 11.0, 22.0);
        }
        "headphones" | "headset" => {
            c.stroke_arc(5.0, 4.0, 22.0, 24.0, 0.0, 180.0, 3.2, GREY_D, false);
            c.rounded_rect(3.0, 15.0, 7.0, 12.0, 2.5, GREY, Some((GREY_D, 0.8)));
            c.rounded_rect(22.0, 15.0, 7.0, 12.0, 2.5, GREY, Some((GREY_D, 0.8)));
            if name == "headset" {
                c.stroke_arc(6.0, 14.0, 14.0, 15.0, 180.0, 90.0, 1.6, GREY_D, true);
                c.circle(14.0, 28.5, 1.8, Some(GREY_D), None);
            }
        }
        "hdmi" => {
            c.rounded_rect(2.0, 5.0, 28.0, 18.0, 1.2, GREY_D, Some((GREY_D, 0.8)));
            c.fill_rect(4.0, 7.0, 24.0, 14.0, HDMI_BLUE);
            c.fill_rect(14.0, 23.0, 4.0, 4.0, GREY);
            c.fill_rounded_rect(9.0, 27.0, 14.0, 2.4, 1.0, GREY);
        }
        "digital" => {
            c.rounded_rect(4.0, 8.0, 24.0, 16.0, 2.0, GREY, Some((GREY_D, 0.8)));
            c.rect(10.0, 12.0, 12.0, 8.0, CONE, Some((GREY_D, 0.8)));
            c.circle(16.0, 16.0, 2.2, Some(RED), None);
        }
        "line" | "linein" => {
            c.rounded_rect(3.0, 13.0, 12.0, 6.0, 1.2, GREY_L, Some((GREY_D, 0.8)));
            c.rect(15.0, 14.5, 9.0, 3.0, GREY, Some((GREY_D, 0.8)));
            c.rect(24.0, 15.0, 4.0, 2.0, GOLD, Some((GREY_D, 0.8)));
            c.fill_rect(5.0, 13.0, 3.0, 6.0, if name == "line" { GREEN } else { BLUE });
            c.line(3.0, 16.0, 0.5, 16.0, 2.2, GREY_D, true);
        }
        "mic" => {
            c.rounded_rect(11.0, 2.0, 10.0, 17.0, 5.0, GREY, Some((GREY_D, 0.8)));
            for &yy in &[6.0f32, 9.0, 12.0] {
                c.line(12.5, yy, 19.5, yy, 0.7, GREY_L, true);
            }
            c.stroke_arc(7.5, 6.0, 17.0, 17.0, 180.0, 180.0, 1.8, GREY_D, true);
            c.line(16.0, 23.0, 16.0, 28.0, 1.8, GREY_D, true);
            c.line(11.0, 28.5, 21.0, 28.5, 1.8, GREY_D, true);
        }
        "phone" => {
            // Classic corded telephone handset curve approximated cleanly with polygon + base
            let mut pts = Vec::with_capacity(28);
            // Outer top cubic from (6,10) ctrl (6,4),(26,4) to (26,10)
            for i in 0..=12 {
                let t = i as f32 / 12.0;
                pts.push(cubic((6.0, 10.0), (6.0, 4.0), (26.0, 4.0), (26.0, 10.0), t));
            }
            pts.push((26.0, 14.0));
            pts.push((20.0, 14.0));
            pts.push((20.0, 11.0));
            // Inner cubic from (20,11) ctrl (18,9.5),(14,9.5) to (12,11)
            for i in 1..=8 {
                let t = i as f32 / 8.0;
                pts.push(cubic((20.0, 11.0), (18.0, 9.5), (14.0, 9.5), (12.0, 11.0), t));
            }
            pts.push((12.0, 14.0));
            pts.push((6.0, 14.0));
            c.polygon(&pts, Some(GREY), Some((GREY_D, 0.8)));
            c.rounded_rect(8.0, 16.0, 16.0, 12.0, 2.0, GREY, Some((GREY_D, 0.8)));
            for i in 0..3 {
                for j in 0..2 {
                    c.rect(
                        10.5 + (i as f32) * 4.0,
                        18.5 + (j as f32) * 4.0,
                        2.5,
                        2.5,
                        GREY_L,
                        Some((GREY_D, 0.5)),
                    );
                }
            }
        }
        "app" => {
            let poly = [
                (3.0, 12.0),
                (9.0, 12.0),
                (17.0, 5.0),
                (17.0, 27.0),
                (9.0, 20.0),
                (3.0, 20.0),
            ];
            c.polygon(&poly, Some(GREY_L), Some((GREY_D, 0.8)));
            draw_waves(c, 18.0, 16.0, 3, BLUE);
        }
        _ => {
            draw_speaker_box(c, 3.0, 5.0, 11.0, 22.0);
            draw_speaker_box(c, 18.0, 5.0, 11.0, 22.0);
        }
    }
}

fn cubic(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32), t: f32) -> (f32, f32) {
    let u = 1.0 - t;
    let x = u * u * u * p0.0 + 3.0 * u * u * t * p1.0 + 3.0 * u * t * t * p2.0 + t * t * t * p3.0;
    let y = u * u * u * p0.1 + 3.0 * u * u * t * p1.1 + 3.0 * u * t * t * p2.1 + t * t * t * p3.1;
    (x, y)
}

fn draw_badge(c: &mut Canvas, badge: BadgeKind) {
    let col = match badge {
        BadgeKind::None => return,
        BadgeKind::Default => GREEN,
        BadgeKind::Disabled => GREY_DIS,
        BadgeKind::Unplugged => RED,
    };
    c.circle(25.0, 25.0, 6.5, Some(col), Some((WHITE, 1.0)));
    match badge {
        BadgeKind::Default => {
            c.polyline(&[(21.8, 25.2), (24.2, 27.6), (28.4, 22.6)], 1.9, WHITE);
        }
        BadgeKind::Disabled | BadgeKind::Unplugged => {
            c.line(25.0, 21.5, 25.0, 28.2, 1.9, WHITE, true);
            c.polyline(&[(22.0, 25.5), (25.0, 28.5), (28.0, 25.5)], 1.9, WHITE);
        }
        BadgeKind::None => {}
    }
}

pub fn render_device_icon(name: &str, size: u32, badge: BadgeKind) -> IconPixmap {
    let mut c = Canvas::new(size);
    draw_base_icon(&mut c, name);
    draw_badge(&mut c, badge);
    c.into_pixmap()
}

pub fn render_speaker_glyph(size: u32, color: Rgb, muted: bool) -> IconPixmap {
    let mut c = Canvas::new(size);
    let poly = [
        (4.0, 12.0),
        (10.0, 12.0),
        (17.0, 6.0),
        (17.0, 26.0),
        (10.0, 20.0),
        (4.0, 20.0),
    ];
    c.polygon(&poly, None, Some((color, 1.4)));
    if muted {
        c.circle(24.0, 22.0, 5.5, None, Some((RED, 2.2)));
        c.line(20.2, 25.8, 27.8, 18.2, 2.2, RED, true);
    } else {
        draw_waves(&mut c, 18.0, 16.0, 2, color);
    }
    c.into_pixmap()
}

/// Convert an `IconPixmap` into EWMH `_NET_WM_ICON` ARGB32 u32 vector (`[w, h, argb...]`).
pub fn pixmap_to_net_wm_icon(pix: &IconPixmap) -> Vec<u32> {
    let mut out = Vec::with_capacity(2 + (pix.w as usize) * (pix.h as usize));
    out.push(pix.w);
    out.push(pix.h);
    for px in pix.rgba.as_chunks::<4>().0 {
        let a = px[3] as u32;
        let r = px[0] as u32;
        let g = px[1] as u32;
        let b = px[2] as u32;
        out.push((a << 24) | (r << 16) | (g << 8) | b);
    }
    out
}
