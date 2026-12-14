//! Crisp anti-aliased SDF vector icons matching all 13 `assets/slots.json` slots
//! of Disk Cleanup, plus user-assigned PNG slot overrides via `nfua_common_rs::assets`.
//!
//! Icons live re-tint cleanly when switching Dark <-> Light mode.

use std::collections::HashMap;

use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::{self, IconPixmap};

use crate::theme::Rgb;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleanupIcon {
    App,       // cleanup.app (broom)
    Drive,     // cleanup.drive (hard drive)
    Trash,     // cleanup.trash (recycle bin / delete)
    Files,     // cleanup.files (document)
    Pictures,  // cleanup.pictures (image)
    Web,       // cleanup.web (globe)
    Crash,     // cleanup.crash (bug)
    Code,      // cleanup.code (</>)
    Package,   // cleanup.package (3D box)
    Shield,    // cleanup.shield (shield)
    Programs,  // cleanup.programs (apps 2x2)
    Snapshots, // cleanup.snapshots (history clock)
    Warning,   // cleanup.warning (triangle !)
}

impl CleanupIcon {
    pub fn slot_id(self) -> &'static str {
        match self {
            Self::App => "cleanup.app",
            Self::Drive => "cleanup.drive",
            Self::Trash => "cleanup.trash",
            Self::Files => "cleanup.files",
            Self::Pictures => "cleanup.pictures",
            Self::Web => "cleanup.web",
            Self::Crash => "cleanup.crash",
            Self::Code => "cleanup.code",
            Self::Package => "cleanup.package",
            Self::Shield => "cleanup.shield",
            Self::Programs => "cleanup.programs",
            Self::Snapshots => "cleanup.snapshots",
            Self::Warning => "cleanup.warning",
        }
    }

    pub fn for_category(cid: &str) -> Self {
        match cid {
            "trash" => Self::Trash,
            "thumbnails" => Self::Pictures,
            "temp" | "shell-logs" | "fontcache" | "journal" => Self::Files,
            "crash-user" | "crash-system" | "coredumps" => Self::Crash,
            "devcaches" | "shadercache" => Self::Code,
            "apt" | "snaps" | "flatpak" | "kernels" => Self::Package,
            s if s.starts_with("browser-") => Self::Web,
            _ => Self::Files,
        }
    }
}

pub struct IconCache {
    cache: HashMap<(CleanupIcon, u32, Rgb), IconPixmap>,
}

impl IconCache {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    pub fn get(&mut self, kind: CleanupIcon, size_px: u32, tint: Rgb) -> &IconPixmap {
        let px = size_px.max(12);
        let key = (kind, px, tint);
        if !self.cache.contains_key(&key) {
            let pm = self
                .try_slot_png(kind, px, tint)
                .unwrap_or_else(|| render_vector_icon(kind, px, tint));
            self.cache.insert(key, pm);
        }
        self.cache.get(&key).expect("inserted icon")
    }

    fn try_slot_png(&self, kind: CleanupIcon, size_px: u32, tint: Rgb) -> Option<IconPixmap> {
        let resolved = assets::resolve_slot_png(kind.slot_id(), size_px, kind != CleanupIcon::Warning)?;
        let mut pm = icon_loader::decode_icon_file(&resolved.path, size_px)?;
        if resolved.tint {
            for px in pm.rgba.as_chunks_mut::<4>().0 {
                let a = px[3];
                if a > 0 {
                    px[0] = ((tint.0 as u16 * a as u16 + 127) / 255) as u8;
                    px[1] = ((tint.1 as u16 * a as u16 + 127) / 255) as u8;
                    px[2] = ((tint.2 as u16 * a as u16 + 127) / 255) as u8;
                }
            }
        }
        Some(pm)
    }
}

// --------------------------------------------------------------------------- Crisp SDF Canvas (24x24 grid)

struct Canvas {
    size: u32,
    s: f32,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(size: u32) -> Self {
        Self {
            size,
            s: size as f32 / 24.0,
            rgba: vec![0u8; (size as usize) * (size as usize) * 4],
        }
    }

    fn into_pixmap(mut self) -> IconPixmap {
        // Convert straight alpha to premultiplied RGBA (expected by icon_loader::blit_rgba_to_bgra)
        for px in self.rgba.as_chunks_mut::<4>().0 {
            let a = px[3] as u32;
            px[0] = ((px[0] as u32 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u32 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u32 * a + 127) / 255) as u8;
        }
        IconPixmap {
            w: self.size,
            h: self.size,
            rgba: self.rgba,
        }
    }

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
        let blend = |sc: u8, dc: u8| -> u8 {
            ((sc as f32 * sa + dc as f32 * da * (1.0 - sa)) / out_a)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        self.rgba[off] = blend(rgb.0, self.rgba[off]);
        self.rgba[off + 1] = blend(rgb.1, self.rgba[off + 1]);
        self.rgba[off + 2] = blend(rgb.2, self.rgba[off + 2]);
        self.rgba[off + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn draw_sdf<F: Fn(f32, f32) -> f32>(&mut self, col: Rgb, sdf: F) {
        let inv_s = 1.0 / self.s;
        for py in 0..self.size as i32 {
            let uy = (py as f32 + 0.5) * inv_s;
            for px in 0..self.size as i32 {
                let ux = (px as f32 + 0.5) * inv_s;
                let d_px = sdf(ux, uy) * self.s;
                if d_px < 0.75 {
                    let cov = (0.5 - d_px).clamp(0.0, 1.0);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, w: f32, col: Rgb) {
        let hw = w * 0.5;
        self.draw_sdf(col, |x, y| sd_segment(x, y, x0, y0, x1, y1) - hw);
    }

    fn stroke_rrect(&mut self, rect: (f32, f32, f32, f32), r: f32, sw: f32, col: Rgb) {
        let (x, y, w, h) = rect;
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let hx = w * 0.5;
        let hy = h * 0.5;
        let rad = r.min(hx).min(hy);
        let hw = sw * 0.5;
        self.draw_sdf(col, |ux, uy| {
            sd_rounded_box(ux - cx, uy - cy, hx, hy, rad).abs() - hw
        });
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, col: Rgb) {
        self.draw_sdf(col, |ux, uy| ((ux - cx).hypot(uy - cy)) - r);
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, sw: f32, col: Rgb) {
        let hw = sw * 0.5;
        self.draw_sdf(col, |ux, uy| ((ux - cx).hypot(uy - cy) - r).abs() - hw);
    }
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

fn render_vector_icon(kind: CleanupIcon, size_px: u32, col: Rgb) -> IconPixmap {
    let mut c = Canvas::new(size_px);
    let sw = 1.55;
    match kind {
        CleanupIcon::App => {
            // Diagonal broom matching FluentSystemIcons broom (handle top-right to bristle fan bottom-left)
            c.line(20.5, 3.5, 12.2, 11.8, 1.65, col);
            // Collar bar perpendicular to handle
            c.line(9.2, 9.5, 14.5, 14.8, 1.65, col);
            // Bristle head trapezoid
            c.line(9.2, 9.5, 3.8, 12.8, 1.55, col);
            c.line(14.5, 14.8, 11.2, 20.2, 1.55, col);
            c.line(3.8, 12.8, 11.2, 20.2, 1.55, col);
            // Bristle notch inside bottom edge
            c.line(7.2, 16.2, 9.2, 14.2, 1.4, col);
        }
        CleanupIcon::Drive => {
            // Hard drive rectangle + bottom bay + LED dot
            c.stroke_rrect((3.0, 5.5, 18.0, 13.0), 2.2, sw, col);
            c.line(3.5, 14.0, 20.5, 14.0, 1.4, col);
            c.fill_circle(17.2, 16.3, 1.0, col);
            c.line(6.0, 16.3, 10.5, 16.3, 1.4, col);
        }
        CleanupIcon::Trash => {
            // Lid + handle + tapered bin + two vertical ribs
            c.line(4.5, 6.2, 19.5, 6.2, sw, col);
            c.stroke_rrect((9.0, 3.5, 6.0, 2.7), 1.0, 1.4, col);
            c.line(6.2, 6.4, 7.2, 19.6, sw, col);
            c.line(17.8, 6.4, 16.8, 19.6, sw, col);
            c.line(7.2, 19.6, 16.8, 19.6, sw, col);
            c.line(10.0, 9.8, 10.2, 16.6, 1.35, col);
            c.line(14.0, 9.8, 13.8, 16.6, 1.35, col);
        }
        CleanupIcon::Files => {
            // Document outline with folded top-right corner
            c.line(5.5, 3.2, 14.2, 3.2, sw, col);
            c.line(14.2, 3.2, 18.5, 7.5, sw, col);
            c.line(18.5, 7.5, 18.5, 20.8, sw, col);
            c.line(18.5, 20.8, 5.5, 20.8, sw, col);
            c.line(5.5, 20.8, 5.5, 3.2, sw, col);
            // Fold crease
            c.line(14.0, 3.4, 14.0, 7.6, 1.35, col);
            c.line(14.0, 7.6, 18.3, 7.6, 1.35, col);
        }
        CleanupIcon::Pictures => {
            // Rounded square photo frame + mountain peaks + sun dot
            c.stroke_rrect((3.4, 3.8, 17.2, 16.4), 2.2, sw, col);
            c.line(4.2, 18.6, 10.0, 12.6, 1.45, col);
            c.line(10.0, 12.6, 13.5, 15.8, 1.45, col);
            c.line(12.4, 14.8, 15.8, 11.4, 1.45, col);
            c.line(15.8, 11.4, 19.8, 17.4, 1.45, col);
            c.fill_circle(16.0, 8.0, 1.35, col);
        }
        CleanupIcon::Web => {
            // Globe: outer circle + equator + vertical axis + meridian arcs
            c.stroke_circle(12.0, 12.0, 8.6, sw, col);
            c.line(3.8, 12.0, 20.2, 12.0, 1.35, col);
            c.line(12.0, 3.6, 12.0, 20.4, 1.35, col);
            // Left & right curved meridians via ellipse stroke
            c.draw_sdf(col, |x, y| {
                let dx = (x - 12.0) / 4.2;
                let dy = (y - 12.0) / 8.5;
                let dist = (dx.hypot(dy) - 1.0).abs() * 4.8;
                dist - 0.65
            });
        }
        CleanupIcon::Crash => {
            // Bug icon: oval body + head + center spine + 6 legs
            c.stroke_rrect((7.2, 7.8, 9.6, 12.2), 4.8, sw, col);
            c.stroke_rrect((9.0, 4.4, 6.0, 4.2), 2.0, 1.4, col);
            c.line(12.0, 8.6, 12.0, 19.5, 1.3, col);
            c.line(7.2, 10.8, 3.6, 9.2, 1.4, col);
            c.line(7.0, 14.0, 3.4, 14.0, 1.4, col);
            c.line(7.6, 17.4, 4.0, 19.2, 1.4, col);
            c.line(16.8, 10.8, 20.4, 9.2, 1.4, col);
            c.line(17.0, 14.0, 20.6, 14.0, 1.4, col);
            c.line(16.4, 17.4, 20.0, 19.2, 1.4, col);
        }
        CleanupIcon::Code => {
            // `</>` crisp code icon
            c.line(8.0, 7.6, 3.6, 12.0, sw, col);
            c.line(3.6, 12.0, 8.0, 16.4, sw, col);
            c.line(16.0, 7.6, 20.4, 12.0, sw, col);
            c.line(20.4, 12.0, 16.0, 16.4, sw, col);
            c.line(13.8, 5.8, 10.2, 18.2, sw, col);
        }
        CleanupIcon::Package => {
            // Isometric 3D box
            c.line(12.0, 3.2, 20.0, 7.4, sw, col);
            c.line(20.0, 7.4, 20.0, 16.6, sw, col);
            c.line(20.0, 16.6, 12.0, 20.8, sw, col);
            c.line(12.0, 20.8, 4.0, 16.6, sw, col);
            c.line(4.0, 16.6, 4.0, 7.4, sw, col);
            c.line(4.0, 7.4, 12.0, 3.2, sw, col);
            c.line(4.2, 7.6, 12.0, 11.8, 1.4, col);
            c.line(19.8, 7.6, 12.0, 11.8, 1.4, col);
            c.line(12.0, 11.8, 12.0, 20.6, 1.4, col);
        }
        CleanupIcon::Shield => {
            // Classic outline shield (matching shot_py_dark.png "Clean up system files" button)
            c.line(12.0, 3.2, 19.2, 6.2, sw, col);
            c.line(12.0, 3.2, 4.8, 6.2, sw, col);
            c.line(4.8, 6.2, 4.8, 12.2, sw, col);
            c.line(19.2, 6.2, 19.2, 12.2, sw, col);
            c.line(4.8, 12.2, 7.4, 17.4, sw, col);
            c.line(19.2, 12.2, 16.6, 17.4, sw, col);
            c.line(7.4, 17.4, 12.0, 20.8, sw, col);
            c.line(16.6, 17.4, 12.0, 20.8, sw, col);
        }
        CleanupIcon::Programs => {
            // 2x2 apps grid (strict 90-degree sharp corners)
            c.stroke_rrect((3.5, 3.5, 7.4, 7.4), 0.0, sw, col);
            c.stroke_rrect((13.1, 3.5, 7.4, 7.4), 0.0, sw, col);
            c.stroke_rrect((3.5, 13.1, 7.4, 7.4), 0.0, sw, col);
            c.stroke_rrect((13.1, 13.1, 7.4, 7.4), 0.0, sw, col);
        }
        CleanupIcon::Snapshots => {
            // History clock circle + counter-clockwise arrow + clock hands
            c.stroke_circle(12.4, 12.2, 8.0, sw, col);
            c.line(12.4, 7.6, 12.4, 12.4, sw, col);
            c.line(12.4, 12.4, 16.0, 14.4, sw, col);
            // Arrow head at top-left
            c.line(4.2, 6.0, 4.2, 10.0, sw, col);
            c.line(4.2, 10.0, 8.2, 10.0, sw, col);
        }
        CleanupIcon::Warning => {
            // Warning triangle + exclamation mark
            c.line(12.0, 3.4, 21.0, 19.8, 1.75, col);
            c.line(21.0, 19.8, 3.0, 19.8, 1.75, col);
            c.line(3.0, 19.8, 12.0, 3.4, 1.75, col);
            c.line(12.0, 9.2, 12.0, 14.4, 1.75, col);
            c.fill_circle(12.0, 17.2, 1.05, col);
        }
    }
    c.into_pixmap()
}
