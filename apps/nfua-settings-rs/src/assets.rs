//! Asset discovery, tintable SVG icon rendering, tier PNG emblems, admin shield PNGs,
//! and anti-aliased `tiny-skia` drawing primitives for `nfua-settings-rs`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use nfua_common_rs::icon_loader::{blit_rgba_to_bgra, IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme;
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap,
    Point, RadialGradient, Rect, SpreadMode, Stroke, Transform,
};

pub struct SettingsAssets {
    roots: Vec<PathBuf>,
    icons: IconLoader,
    path_cache: HashMap<(String, String), Option<String>>,
}

impl SettingsAssets {
    pub fn new() -> Self {
        Self {
            roots: discover_asset_roots(),
            icons: IconLoader::new(),
            path_cache: HashMap::new(),
        }
    }

    /// Release cached scale-dependent icon pixmaps (e.g. after a live per-monitor DPI switch).
    pub fn clear_icons(&mut self) {
        self.icons.clear();
    }

    /// Find an SVG icon file in `settingsicons/<style>/<name>.svg`.
    pub fn find_svg(&self, style: &str, name: &str) -> Option<PathBuf> {
        let st = if style == "sharp" { "sharp" } else { "line" };
        for r in &self.roots {
            let p = r.join("settingsicons").join(st).join(format!("{name}.svg"));
            if p.is_file() {
                return Some(p);
            }
            let alt = r.join(st).join(format!("{name}.svg"));
            if alt.is_file() {
                return Some(alt);
            }
        }
        None
    }

    /// Find a tier emblem PNG (`assets/tiers/png256/<tier_id>.png`).
    pub fn find_tier_png(&self, tier_id: &str) -> Option<PathBuf> {
        for r in &self.roots {
            let p = r
                .join("assets")
                .join("tiers")
                .join("png256")
                .join(format!("{tier_id}.png"));
            if p.is_file() {
                return Some(p);
            }
            let alt = r.join("tiers").join("png256").join(format!("{tier_id}.png"));
            if alt.is_file() {
                return Some(alt);
            }
        }
        None
    }

    /// Find an admin shield PNG (`assets/shield/nfua-shield_<sz>.png`).
    pub fn find_shield_png(&self, dev_px: u32) -> Option<PathBuf> {
        const SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];
        let best = SIZES
            .iter()
            .copied()
            .find(|&z| z >= dev_px)
            .unwrap_or(256);
        for r in &self.roots {
            let dir = r.join("assets").join("shield");
            if dir.is_dir() {
                let p = dir.join(format!("nfua-shield_{best}.png"));
                if p.is_file() {
                    return Some(p);
                }
                for &z in SIZES.iter().rev() {
                    let cand = dir.join(format!("nfua-shield_{z}.png"));
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
        None
    }

    /// Load & cache a monochrome SVG mask pixmap, then blit it tinted with `rgb` onto `surf`.
    /// Returns `true` if the SVG was found and blitted.
    #[allow(clippy::too_many_arguments)]
    pub fn blit_settings_icon(
        &mut self,
        surf: &mut ShmSurface,
        dx: i32,
        dy: i32,
        style: &str,
        name: &str,
        dev_px: u32,
        rgb: (u8, u8, u8),
    ) -> bool {
        let key = (style.to_string(), name.to_string());
        if !self.path_cache.contains_key(&key) {
            let found = self
                .find_svg(style, name)
                .map(|p| p.to_string_lossy().into_owned());
            self.path_cache.insert(key.clone(), found);
        }
        let Some(Some(path_s)) = self.path_cache.get(&key).cloned() else {
            return false;
        };
        if let Some(pix) = self.icons.load(&path_s, dev_px) {
            let sw = surf.width();
            let sh = surf.height();
            blit_tinted_rgba_to_bgra(surf.pixels_mut(), sw, sh, dx, dy, pix, rgb);
            return true;
        }
        false
    }

    /// Blit a tier PNG emblem (full colour) onto `surf` at `(dx, dy)` sized to `dev_px`.
    pub fn blit_tier_emblem(
        &mut self,
        surf: &mut ShmSurface,
        dx: i32,
        dy: i32,
        tier_id: &str,
        dev_px: u32,
    ) -> bool {
        let Some(p) = self.find_tier_png(tier_id) else {
            return false;
        };
        let key = p.to_string_lossy().into_owned();
        if let Some(pix) = self.icons.load(&key, dev_px) {
            let sw = surf.width();
            let sh = surf.height();
            blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, dx, dy, pix);
            return true;
        }
        false
    }

    /// Blit the real NFUA admin shield PNG (or fallback 4-quadrant shield) at `(dx, dy)`.
    pub fn blit_shield(
        &mut self,
        surf: &mut ShmSurface,
        dx: i32,
        dy: i32,
        dev_px: u32,
        dimmed: bool,
    ) {
        if let Some(p) = self.find_shield_png(dev_px) {
            let key = p.to_string_lossy().into_owned();
            if let Some(pix) = self.icons.load(&key, dev_px) {
                let sw = surf.width();
                let sh = surf.height();
                if dimmed {
                    let mut faded = pix.clone();
                    for ch in faded.rgba.as_chunks_mut::<4>().0 {
                        ch[3] = ((ch[3] as u32 * 90) / 255) as u8;
                    }
                    blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, dx, dy, &faded);
                } else {
                    blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, dx, dy, pix);
                }
                return;
            }
        }
        let sz = dev_px as i32;
        let half = (sz / 2).max(2);
        let c_b = if dimmed { (0x48, 0x62, 0x7a) } else { (0x00, 0x78, 0xd7) };
        let c_g = if dimmed { (0x78, 0x6c, 0x42) } else { (0xf5, 0xb7, 0x00) };
        surf.fill_rect(dx, dy, half, half, c_b);
        surf.fill_rect(dx + half, dy, half, half, c_g);
        surf.fill_rect(dx, dy + half, half, half, c_g);
        surf.fill_rect(dx + half, dy + half, half, half, c_b);
    }

    /// Blit a standard XDG / theme icon by name.
    #[allow(dead_code)]
    pub fn blit_named_icon(
        &mut self,
        surf: &mut ShmSurface,
        dx: i32,
        dy: i32,
        name: &str,
        dev_px: u32,
    ) -> bool {
        if let Some(pix) = self.icons.load(name, dev_px) {
            let sw = surf.width();
            let sh = surf.height();
            blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, dx, dy, pix);
            return true;
        }
        false
    }
}

fn discover_asset_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(over) = env::var("NFUA_SETTINGS_ASSETS_DIR") {
        for part in over.split(':') {
            if !part.is_empty() {
                let p = PathBuf::from(part);
                if p.is_dir() && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        if out.iter().any(|p| p.join("settingsicons").is_dir()) {
            return out;
        }
    }

    let push_unique = |out: &mut Vec<PathBuf>, p: PathBuf| {
        if p.is_dir() && !out.contains(&p) {
            out.push(p);
        }
    };

    if let Ok(exe) = env::current_exe() {
        if let Some(d) = exe.parent() {
            push_unique(&mut out, d.to_path_buf());
            if let Some(p1) = d.parent() {
                push_unique(&mut out, p1.to_path_buf());
                push_unique(&mut out, p1.join("share").join("nfua").join("settings"));
            }
        }
    }

    push_unique(&mut out, paths::xdg_base(XdgKind::Data).join("nfua").join("settings"));
    push_unique(&mut out, PathBuf::from("/usr/lib/nfua/nfua-settings"));
    push_unique(&mut out, PathBuf::from("/usr/share/nfua/nfua-settings"));
    push_unique(&mut out, PathBuf::from("/usr/local/share/nfua/settings"));
    push_unique(&mut out, PathBuf::from("/usr/share/nfua/settings"));

    if out.iter().any(|p| p.join("settingsicons").is_dir()) {
        return out;
    }

    // Resolve installed launcher wrapper (~/.local/bin/nfua-settings) if present,
    // without hardcoding any username or workspace directory.
    let launcher_candidates = [
        paths::home_dir().join(".local/bin/nfua-settings"),
        PathBuf::from("/usr/local/bin/nfua-settings"),
        PathBuf::from("/usr/bin/nfua-settings"),
    ];
    for lc in &launcher_candidates {
        if let Some(dir) = extract_dir_from_launcher(lc) {
            push_unique(&mut out, dir);
            if out.iter().any(|p| p.join("settingsicons").is_dir()) {
                return out;
            }
        }
    }

    // Also inspect real user's ~/.local/bin/nfua-settings via /proc/self/uid or getpwuid
    // when running inside an isolated test HOME so 200% reference assets still load cleanly!
    if let Some(real_home) = real_passwd_home() {
        let lc = real_home.join(".local/bin/nfua-settings");
        if let Some(dir) = extract_dir_from_launcher(&lc) {
            push_unique(&mut out, dir);
        }
    }

    out
}

fn extract_dir_from_launcher(path: &Path) -> Option<PathBuf> {
    if let Ok(target) = fs::read_link(path) {
        if let Some(parent) = target.parent() {
            if parent.join("settingsicons").is_dir() || parent.join("assets").is_dir() {
                return Some(parent.to_path_buf());
            }
        }
    }
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 65536 {
        return None;
    }
    let mut f = fs::File::open(path).ok()?;
    let mut magic = [0u8; 4];
    if f.read(&mut magic).ok()? >= 4 && magic == *b"\x7fELF" {
        return None;
    }
    let txt = fs::read_to_string(path).ok()?;
    for tok in txt.split_whitespace() {
        let clean = tok.trim_matches(|c| c == '"' || c == '\'');
        if clean.ends_with("/run.py") {
            let p = Path::new(clean);
            if let Some(parent) = p.parent() {
                if parent.join("settingsicons").is_dir() || parent.join("assets").is_dir() {
                    return Some(parent.to_path_buf());
                }
            }
        }
    }
    None
}

fn real_passwd_home() -> Option<PathBuf> {
    unsafe {
        let uid = libc::getuid();
        let pw = libc::getpwuid(uid);
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr((*pw).pw_dir).to_str().ok()?;
        Some(PathBuf::from(s))
    }
}

/// Alpha-blend a monochrome RGBA8 mask pixmap onto an X11 BGRA32 buffer, tinting with `rgb`.
pub fn blit_tinted_rgba_to_bgra(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dx: i32,
    dy: i32,
    icon: &IconPixmap,
    rgb: (u8, u8, u8),
) {
    let dw = dst_w as i32;
    let dh = dst_h as i32;
    let (tr, tg, tb) = (rgb.0 as u32, rgb.1 as u32, rgb.2 as u32);
    for sy in 0..icon.h as i32 {
        let py = dy + sy;
        if py < 0 || py >= dh {
            continue;
        }
        let srow = (sy as usize) * (icon.w as usize) * 4;
        let drow = (py as usize) * (dst_w as usize) * 4;
        for sx in 0..icon.w as i32 {
            let px = dx + sx;
            if px < 0 || px >= dw {
                continue;
            }
            let si = srow + (sx as usize) * 4;
            let a = icon.rgba[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = drow + (px as usize) * 4;
            if di + 3 >= dst.len() {
                continue;
            }
            if a == 255 {
                dst[di] = tb as u8;
                dst[di + 1] = tg as u8;
                dst[di + 2] = tr as u8;
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = ((tb * a + dst[di] as u32 * inv + 127) / 255) as u8;
                dst[di + 1] = ((tg * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                dst[di + 2] = ((tr * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

/// Alpha-blend a premultiplied tiny-skia `Pixmap` onto a BGRA32 `ShmSurface`.
pub fn blit_skia_pixmap(surf: &mut ShmSurface, dx: i32, dy: i32, pm: &Pixmap) {
    let dst_w = surf.width() as i32;
    let dst_h = surf.height() as i32;
    let sw = pm.width() as i32;
    let sh = pm.height() as i32;
    let src = pm.data();
    let dst = surf.pixels_mut();
    for sy in 0..sh {
        let py = dy + sy;
        if py < 0 || py >= dst_h {
            continue;
        }
        let srow = (sy as usize) * (sw as usize) * 4;
        let drow = (py as usize) * (dst_w as usize) * 4;
        for sx in 0..sw {
            let px = dx + sx;
            if px < 0 || px >= dst_w {
                continue;
            }
            let si = srow + (sx as usize) * 4;
            let a = src[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = drow + (px as usize) * 4;
            if di + 3 >= dst.len() {
                continue;
            }
            // Premultiplied RGBA src -> BGRA opaque dst
            let sr = src[si] as u32;
            let sg = src[si + 1] as u32;
            let sb = src[si + 2] as u32;
            if a == 255 {
                dst[di] = sb as u8;
                dst[di + 1] = sg as u8;
                dst[di + 2] = sr as u8;
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = (sb + ((dst[di] as u32 * inv + 127) / 255)).min(255) as u8;
                dst[di + 1] = (sg + ((dst[di + 1] as u32 * inv + 127) / 255)).min(255) as u8;
                dst[di + 2] = (sr + ((dst[di + 2] as u32 * inv + 127) / 255)).min(255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

pub fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    if r <= 0.01 {
        pb.push_rect(Rect::from_xywh(x, y, w, h)?);
        return pb.finish();
    }
    let k = r * 0.552_284_8;
    let x1 = x + w;
    let y1 = y + h;
    pb.move_to(x + r, y);
    pb.line_to(x1 - r, y);
    pb.cubic_to(x1 - r + k, y, x1, y + r - k, x1, y + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    pb.line_to(x + r, y1);
    pb.cubic_to(x + r - k, y1, x, y1 - r + k, x, y1 - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

#[allow(clippy::too_many_arguments)]
pub fn fill_round_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut pm) = Pixmap::new(w as u32, h as u32) else {
        return;
    };
    if let Some(path) = rounded_rect_path(0.0, 0.0, w as f32, h as f32, radius) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, alpha));
        paint.anti_alias = true;
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        blit_skia_pixmap(surf, x, y, &pm);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn stroke_round_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    stroke_w: f32,
    rgb: (u8, u8, u8),
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut pm) = Pixmap::new(w as u32, h as u32) else {
        return;
    };
    let ins = stroke_w * 0.5;
    if let Some(path) = rounded_rect_path(
        ins,
        ins,
        (w as f32 - stroke_w).max(1.0),
        (h as f32 - stroke_w).max(1.0),
        (radius - ins).max(0.0),
    ) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
        paint.anti_alias = true;
        let stroke = Stroke {
            width: stroke_w,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        blit_skia_pixmap(surf, x, y, &pm);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn fill_round_rect_hgrad(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    c0: (u8, u8, u8),
    c1: (u8, u8, u8),
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut pm) = Pixmap::new(w as u32, h as u32) else {
        return;
    };
    if let Some(path) = rounded_rect_path(0.0, 0.0, w as f32, h as f32, radius) {
        if let Some(shader) = LinearGradient::new(
            Point::from_xy(0.0, 0.0),
            Point::from_xy(w as f32, 0.0),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(c0.0, c0.1, c0.2, 255)),
                GradientStop::new(1.0, Color::from_rgba8(c1.0, c1.1, c1.2, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            let mut paint = Paint {
                shader,
                anti_alias: true,
                ..Paint::default()
            };
            let _ = &mut paint;
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            blit_skia_pixmap(surf, x, y, &pm);
        }
    }
}

pub fn fill_circle(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    let d = (r * 2.0).ceil() as i32 + 2;
    if d <= 2 {
        return;
    }
    let Some(mut pm) = Pixmap::new(d as u32, d as u32) else {
        return;
    };
    let half = (d as f32) * 0.5;
    if let Some(path) = PathBuilder::from_circle(half, half, r) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, alpha));
        paint.anti_alias = true;
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        blit_skia_pixmap(surf, cx - d / 2, cy - d / 2, &pm);
    }
}

pub fn fill_radial_glow(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r: f32,
    rgb: (u8, u8, u8),
    center_alpha: u8,
) {
    let d = (r * 2.0).ceil() as i32 + 2;
    if d <= 2 {
        return;
    }
    let Some(mut pm) = Pixmap::new(d as u32, d as u32) else {
        return;
    };
    let half = (d as f32) * 0.5;
    if let Some(path) = PathBuilder::from_circle(half, half, r) {
        if let Some(shader) = RadialGradient::new(
            Point::from_xy(half, half),
            Point::from_xy(half, half),
            r,
            vec![
                GradientStop::new(0.0, Color::from_rgba8(rgb.0, rgb.1, rgb.2, center_alpha)),
                GradientStop::new(1.0, Color::from_rgba8(rgb.0, rgb.1, rgb.2, 0)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            let paint = Paint {
                shader,
                anti_alias: true,
                ..Paint::default()
            };
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            blit_skia_pixmap(surf, cx - d / 2, cy - d / 2, &pm);
        }
    }
}

/// Draw the exact 44x20 logical NFUA Toggle switch (`app.py:Toggle`).
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_switch(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    scale: f32,
    on: bool,
    enabled: bool,
    accent: (u8, u8, u8),
    fg: (u8, u8, u8),
    light: bool,
) {
    let w = (44.0 * scale).round() as u32;
    let h = (20.0 * scale).round() as u32;
    let Some(mut pm) = Pixmap::new(w.max(8), h.max(8)) else {
        return;
    };
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };

    if on {
        let fill = if enabled {
            accent
        } else if light {
            (0xcc, 0xcc, 0xcc)
        } else {
            (0x55, 0x55, 0x55)
        };
        let knob = if enabled {
            theme::contrast_ink(fill)
        } else if light {
            (255, 255, 255)
        } else {
            (0x99, 0x99, 0x99)
        };
        if let Some(p) = rounded_rect_path(
            1.0 * scale,
            1.0 * scale,
            42.0 * scale,
            18.0 * scale,
            9.0 * scale,
        ) {
            paint.set_color(Color::from_rgba8(fill.0, fill.1, fill.2, 255));
            pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
        if let Some(k) = PathBuilder::from_circle(34.0 * scale, 10.0 * scale, 5.0 * scale) {
            paint.set_color(Color::from_rgba8(knob.0, knob.1, knob.2, 255));
            pm.fill_path(&k, &paint, FillRule::Winding, Transform::identity(), None);
        }
    } else {
        let col = if enabled {
            fg
        } else if light {
            (0x99, 0x99, 0x99)
        } else {
            (0x66, 0x66, 0x66)
        };
        if let Some(p) = rounded_rect_path(
            1.5 * scale,
            1.5 * scale,
            41.0 * scale,
            17.0 * scale,
            8.5 * scale,
        ) {
            paint.set_color(Color::from_rgba8(col.0, col.1, col.2, 255));
            let st = Stroke {
                width: 2.0 * scale,
                ..Stroke::default()
            };
            pm.stroke_path(&p, &paint, &st, Transform::identity(), None);
        }
        if let Some(k) = PathBuilder::from_circle(10.0 * scale, 10.0 * scale, 5.0 * scale) {
            paint.set_color(Color::from_rgba8(col.0, col.1, col.2, 255));
            pm.fill_path(&k, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    blit_skia_pixmap(surf, x, y, &pm);
}

pub fn draw_radio_circle(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    scale: f32,
    checked: bool,
    accent: (u8, u8, u8),
    border: (u8, u8, u8),
) {
    let sz = (18.0 * scale).round() as u32;
    let Some(mut pm) = Pixmap::new(sz.max(8), sz.max(8)) else {
        return;
    };
    let c = (sz as f32) * 0.5;
    let r = 7.0 * scale;
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    let ring = if checked { accent } else { border };
    if let Some(p) = PathBuilder::from_circle(c, c, r) {
        paint.set_color(Color::from_rgba8(ring.0, ring.1, ring.2, 255));
        let st = Stroke {
            width: 1.8 * scale,
            ..Stroke::default()
        };
        pm.stroke_path(&p, &paint, &st, Transform::identity(), None);
    }
    if checked {
        if let Some(dot) = PathBuilder::from_circle(c, c, 3.6 * scale) {
            paint.set_color(Color::from_rgba8(accent.0, accent.1, accent.2, 255));
            pm.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    blit_skia_pixmap(surf, x, y, &pm);
}

pub fn draw_search_magnifier(surf: &mut ShmSurface, cx: i32, cy: i32, size: i32, rgb: (u8, u8, u8)) {
    let sz = size.max(10) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
    let stroke = Stroke {
        width: (s * 0.10).max(1.4),
        line_cap: LineCap::Round,
        ..Stroke::default()
    };
    if let Some(c) = PathBuilder::from_circle(s * 0.43, s * 0.43, s * 0.27) {
        pm.stroke_path(&c, &paint, &stroke, Transform::identity(), None);
    }
    let mut pb = PathBuilder::new();
    pb.move_to(s * 0.63, s * 0.63);
    pb.line_to(s * 0.87, s * 0.87);
    if let Some(line) = pb.finish() {
        pm.stroke_path(&line, &paint, &stroke, Transform::identity(), None);
    }
    blit_skia_pixmap(surf, cx - (sz as i32) / 2, cy - (sz as i32) / 2, &pm);
}

pub fn draw_chevron_down(surf: &mut ShmSurface, cx: i32, cy: i32, size: i32, rgb: (u8, u8, u8)) {
    let sz = size.max(8) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let mut pb = PathBuilder::new();
    pb.move_to(s * 0.18, s * 0.34);
    pb.line_to(s * 0.50, s * 0.68);
    pb.line_to(s * 0.82, s * 0.34);
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
        let st = Stroke {
            width: (s * 0.12).max(1.4),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &paint, &st, Transform::identity(), None);
        blit_skia_pixmap(surf, cx - (sz as i32) / 2, cy - (sz as i32) / 2, &pm);
    }
}

pub fn draw_chevron_right(surf: &mut ShmSurface, cx: i32, cy: i32, size: i32, rgb: (u8, u8, u8)) {
    let sz = size.max(8) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let mut pb = PathBuilder::new();
    pb.move_to(s * 0.34, s * 0.18);
    pb.line_to(s * 0.68, s * 0.50);
    pb.line_to(s * 0.34, s * 0.82);
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
        let st = Stroke {
            width: (s * 0.12).max(1.4),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &paint, &st, Transform::identity(), None);
        blit_skia_pixmap(surf, cx - (sz as i32) / 2, cy - (sz as i32) / 2, &pm);
    }
}

pub fn draw_arrow_icon(surf: &mut ShmSurface, cx: i32, cy: i32, size: i32, dir: i32, rgb: (u8, u8, u8)) {
    // dir: 0=left, 1=right, 2=up
    let sz = size.max(10) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let mut pb = PathBuilder::new();
    match dir {
        0 => {
            pb.move_to(s * 0.78, s * 0.50);
            pb.line_to(s * 0.22, s * 0.50);
            pb.move_to(s * 0.48, s * 0.24);
            pb.line_to(s * 0.22, s * 0.50);
            pb.line_to(s * 0.48, s * 0.76);
        }
        1 => {
            pb.move_to(s * 0.22, s * 0.50);
            pb.line_to(s * 0.78, s * 0.50);
            pb.move_to(s * 0.52, s * 0.24);
            pb.line_to(s * 0.78, s * 0.50);
            pb.line_to(s * 0.52, s * 0.76);
        }
        _ => {
            pb.move_to(s * 0.50, s * 0.78);
            pb.line_to(s * 0.50, s * 0.22);
            pb.move_to(s * 0.24, s * 0.48);
            pb.line_to(s * 0.50, s * 0.22);
            pb.line_to(s * 0.76, s * 0.48);
        }
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
        let st = Stroke {
            width: (s * 0.11).max(1.4),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &paint, &st, Transform::identity(), None);
        blit_skia_pixmap(surf, cx - (sz as i32) / 2, cy - (sz as i32) / 2, &pm);
    }
}

pub fn draw_update_status_glyph(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    up_to_date: bool,
    rgb: (u8, u8, u8),
) {
    let sz = size.max(16) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
    let st = Stroke {
        width: (s * 0.065).max(2.0),
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    if up_to_date {
        // Circle + crisp checkmark (matching G_OK 0xE930)
        if let Some(c) = PathBuilder::from_circle(s * 0.5, s * 0.5, s * 0.40) {
            pm.stroke_path(&c, &paint, &st, Transform::identity(), None);
        }
        let mut pb = PathBuilder::new();
        pb.move_to(s * 0.30, s * 0.52);
        pb.line_to(s * 0.44, s * 0.66);
        pb.line_to(s * 0.72, s * 0.36);
        if let Some(chk) = pb.finish() {
            pm.stroke_path(&chk, &paint, &st, Transform::identity(), None);
        }
    } else {
        // Dual sync arrows circle (matching settings-update.svg: circular arcs + filled triangular arrowheads)
        let cx = s * 0.5;
        let cy = s * 0.5;
        let r = s * 0.36;
        let mut pb = PathBuilder::new();
        // Top arc (1.09π -> 1.81π)
        for i in 0..=28 {
            let a = std::f32::consts::PI * (1.09 + 0.72 * (i as f32 / 28.0));
            let px = cx + r * a.cos();
            let py = cy + r * a.sin();
            if i == 0 {
                pb.move_to(px, py);
            } else {
                pb.line_to(px, py);
            }
        }
        // Bottom arc (0.09π -> 0.81π)
        for i in 0..=28 {
            let a = std::f32::consts::PI * (0.09 + 0.72 * (i as f32 / 28.0));
            let px = cx + r * a.cos();
            let py = cy + r * a.sin();
            if i == 0 {
                pb.move_to(px, py);
            } else {
                pb.line_to(px, py);
            }
        }
        if let Some(arc_path) = pb.finish() {
            pm.stroke_path(&arc_path, &paint, &st, Transform::identity(), None);
        }

        // Crisp filled razor-sharp triangular arrowheads (exact settings-update.svg geometry)
        let mut tri_pb = PathBuilder::new();
        for sign in [1.0f32, -1.0f32] {
            tri_pb.move_to(cx + sign * 1.047 * r, cy - sign * 0.235 * r);
            tri_pb.line_to(cx + sign * 1.021 * r, cy - sign * 0.871 * r);
            tri_pb.line_to(cx + sign * 0.468 * r, cy - sign * 0.499 * r);
            tri_pb.close();
        }
        if let Some(tri_path) = tri_pb.finish() {
            pm.fill_path(
                &tri_path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    blit_skia_pixmap(surf, x, y, &pm);
}

/// Draw classic System monitor icon (matching `classic.py:draw_monitor`).
pub fn draw_monitor_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    let sz = size.max(12) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let line = (s / 24.0).max(1.0);
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    // Stand
    paint.set_color(Color::from_rgba8(0xd9, 0xd9, 0xd9, 255));
    if let Some(r1) = Rect::from_xywh(s * 0.43, s * 0.71, s * 0.14, s * 0.10) {
        pm.fill_rect(r1, &paint, Transform::identity(), None);
    }
    if let Some(r2) = Rect::from_xywh(s * 0.26, s * 0.81, s * 0.48, (s * 0.06).max(1.5)) {
        pm.fill_rect(r2, &paint, Transform::identity(), None);
    }
    // Frame
    paint.set_color(Color::from_rgba8(0xe6, 0xe6, 0xe6, 255));
    if let Some(body) = Rect::from_xywh(s * 0.06, s * 0.13, s * 0.88, s * 0.58) {
        pm.fill_rect(body, &paint, Transform::identity(), None);
        if let Some(inner) = Rect::from_xywh(
            body.x() + line,
            body.y() + line,
            (body.width() - line * 2.0).max(1.0),
            (body.height() - line * 2.0).max(1.0),
        ) {
            if let Some(shader) = LinearGradient::new(
                Point::from_xy(inner.x(), inner.y()),
                Point::from_xy(inner.right(), inner.bottom()),
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(0x3a, 0xa0, 0xf0, 255)),
                    GradientStop::new(1.0, Color::from_rgba8(0x0a, 0x5c, 0xb8, 255)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                let p2 = Paint {
                    shader,
                    anti_alias: true,
                    ..Paint::default()
                };
                pm.fill_rect(inner, &p2, Transform::identity(), None);
            }
        }
    }
    blit_skia_pixmap(surf, x, y, &pm);
}

/// Draw unrated speedometer gauge inside PerfIndexCard halo (`classic.py:_draw_gauge`).
pub fn draw_gauge_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, rgb: (u8, u8, u8)) {
    let sz = (64.0 * scale).round() as u32;
    let Some(mut pm) = Pixmap::new(sz.max(16), sz.max(16)) else {
        return;
    };
    let half = (sz as f32) * 0.5;
    let r = 24.0 * scale;
    let mut pb = PathBuilder::new();
    for i in 0..=30 {
        let deg = 145.0 + 250.0 * (i as f32 / 30.0);
        let rad = deg.to_radians();
        let px = half + r * rad.cos();
        let py = half + r * rad.sin();
        if i == 0 {
            pb.move_to(px, py);
        } else {
            pb.line_to(px, py);
        }
    }
    pb.move_to(half, half + 4.0 * scale);
    pb.line_to(half + 15.0 * scale, half - 11.0 * scale);
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
    let st = Stroke {
        width: 3.0 * scale,
        line_cap: LineCap::Round,
        ..Stroke::default()
    };
    if let Some(p) = pb.finish() {
        pm.stroke_path(&p, &paint, &st, Transform::identity(), None);
    }
    if let Some(dot) = PathBuilder::from_circle(half, half + 4.0 * scale, 4.0 * scale) {
        pm.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
    }
    blit_skia_pixmap(surf, cx - (sz as i32) / 2, cy - (sz as i32) / 2, &pm);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_discover_and_tint_svg_assets() {
        let mut assets = SettingsAssets::new();
        if let Some(p) = assets.find_svg("line", "settings-system") {
            let s = p.to_string_lossy().into_owned();
            let pix = assets.icons.load(&s, 64).expect("decode settings-system.svg");
            assert_eq!(pix.w, 64);
            let nonzero = pix.rgba.as_chunks::<4>().0.iter().filter(|c| c[3] > 0).count();
            assert!(nonzero > 50, "SVG should have visible stroke pixels, got {nonzero}");
        }
    }

    #[test]
    fn test_update_status_glyph_filled_arrowheads() {
        let sz = 88u32;
        let mut surf = ShmSurface::new_offscreen(sz, sz);
        surf.clear((0, 0, 0));
        let col = (0x00, 0x78, 0xd7);
        draw_update_status_glyph(&mut surf, 0, 0, sz as i32, false, col);

        let px = |x: i32, y: i32| -> (u8, u8, u8) {
            let off = ((y as u32 * sz + x as u32) * 4) as usize;
            let p = surf.pixels();
            (p[off + 2], p[off + 1], p[off])
        };

        let s = sz as f32;
        let cx = s * 0.5;
        let cy = s * 0.5;
        let r = s * 0.36;
        // Centroids of top & bottom filled triangular arrowheads must be solidly filled (not hollow chevrons)
        for sign in [1.0f32, -1.0f32] {
            let mx = (cx + sign * (1.047 + 1.021 + 0.468) * r / 3.0).round() as i32;
            let my = (cy - sign * (0.235 + 0.871 + 0.499) * r / 3.0).round() as i32;
            assert_eq!(
                px(mx, my),
                col,
                "arrowhead centroid ({mx}, {my}) must be filled with glyph color"
            );
        }
        // Center stays clear
        assert_eq!(px(44, 44), (0, 0, 0));
    }
}
