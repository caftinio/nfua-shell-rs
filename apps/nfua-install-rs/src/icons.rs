//! Crisp 1:1 icon resolver & rounded-rect / procedural vector glyph primitives for `nfua-install-rs`.
//!
//! Resolves:
//! 1. NFUA App Installer tab icons (`tab-browse-apps`, `tab-updates`, `tab-components`, `tab-history`)
//! 2. Runtime 48x48 (`96px` @ 2x) app icons from local `.desktop` files, hicolor/pixmap themes,
//!    `/var/cache/swcatalog/icons`, Flatpak AppStream caches, and `~/.cache/nfua/install/icons/`
//! 3. Crisp procedural vector fallbacks (document/fonts tile, 3D package box, gamepad, shield,
//!    magnifying glass, warning triangle, checkmark, rounded cards & pills).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

pub struct AppIcons {
    loader: IconLoader,
    app_cache: HashMap<(String, u32), Option<IconPixmap>>,
}

impl AppIcons {
    pub fn new() -> Self {
        Self {
            loader: IconLoader::new(),
            app_cache: HashMap::new(),
        }
    }

    /// Resolve and cache a real 48x48 (`px` physical) application icon.
    pub fn app_icon(
        &mut self,
        pkg_id: &str,
        hint: &str,
        flathub_id: Option<&str>,
        px: u32,
    ) -> Option<&IconPixmap> {
        let cache_key = (
            format!("{pkg_id}|{hint}|{}", flathub_id.unwrap_or("")),
            px,
        );
        if !self.app_cache.contains_key(&cache_key) {
            let loaded = self.resolve_app_icon(pkg_id, hint, flathub_id, px);
            self.app_cache.insert(cache_key.clone(), loaded);
        }
        self.app_cache.get(&cache_key).and_then(Option::as_ref)
    }

    fn resolve_app_icon(
        &mut self,
        pkg_id: &str,
        hint: &str,
        flathub_id: Option<&str>,
        px: u32,
    ) -> Option<IconPixmap> {
        if hint == "classic-web-fonts" {
            return None;
        }
        let mut cands: Vec<String> = Vec::new();
        for raw in [flathub_id.unwrap_or(""), pkg_id, hint] {
            if !raw.is_empty() && !cands.iter().any(|c| c == raw) {
                cands.push(raw.to_string());
            }
            if let Some(stem) = raw.strip_suffix("-installer") {
                if !stem.is_empty() && !cands.iter().any(|c| c == stem) {
                    cands.push(stem.to_string());
                }
            }
        }
        // Known archive -> icon name mappings
        let extra_alias = match hint {
            "chrome" => Some("google-chrome"),
            "obs" | "obs-studio" => Some("com.obsproject.Studio"),
            "discord" => Some("discord"),
            "steam" | "steam-installer" => Some("steam"),
            "vscode" => Some("code"),
            "firefox" => Some("firefox"),
            "vlc" => Some("vlc"),
            "mpv" => Some("mpv"),
            "gimp" => Some("gimp"),
            "inkscape" => Some("inkscape"),
            "krita" => Some("krita"),
            "blender" => Some("blender"),
            "kdenlive" => Some("kdenlive"),
            "libreoffice" => Some("libreoffice-startcenter"),
            "qbittorrent" => Some("qbittorrent"),
            "telegram" => Some("org.telegram.desktop"),
            "spotify" => Some("com.spotify.Client"),
            _ => None,
        };
        if let Some(al) = extra_alias {
            if !cands.iter().any(|c| c == al) {
                cands.push(al.to_string());
            }
        }

        // 1. Check ~/.cache/nfua/install/icons/ (already fetched PNG icons!)
        let cdir = paths::xdg_base(XdgKind::Cache).join("nfua/install/icons");
        if cdir.is_dir() {
            for c in &cands {
                let safe: String = c
                    .chars()
                    .map(|ch| if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') { ch } else { '_' })
                    .collect();
                for fname in [format!("{safe}_48.png"), format!("{safe}.png")] {
                    let p = cdir.join(fname);
                    if p.is_file() {
                        if let Some(pm) = icon_loader::decode_icon_file(&p, px) {
                            return Some(pm);
                        }
                    }
                }
            }
        }

        // 2. Fast direct IconLoader lookup for candidates first (O(1) per theme dir!)
        for name in &cands {
            if let Some(pm) = self.loader.load(name, px) {
                return Some(pm.clone());
            }
        }

        // 3. O(1) targeted .desktop Icon= lookup (never scans all system .desktop files!)
        if let Some(ic) = lookup_desktop_icon_direct(&cands) {
            let p = Path::new(&ic);
            if p.is_absolute() && p.is_file() {
                if let Some(pm) = icon_loader::decode_icon_file(p, px) {
                    return Some(pm);
                }
            }
            if let Some(pm) = self.loader.load(&ic, px) {
                return Some(pm.clone());
            }
        }

        None
    }
}

/// Ordered candidate asset roots checked for App Installer SVG/PNG icons.
#[allow(dead_code)]
pub fn assets_root_candidates() -> Vec<PathBuf> {
    crate::catalog::install_data_roots()
}

/// Search an explicit list of candidate asset roots for `icons/tabs/png-full` or `icons/tabs/svg`.
#[allow(dead_code)]
pub fn find_assets_root_in(candidates: &[PathBuf]) -> Option<PathBuf> {
    for c in candidates {
        if c.join("icons/tabs/png-full").is_dir() || c.join("icons/tabs/svg").is_dir() {
            return Some(c.clone());
        }
    }
    None
}

fn lookup_desktop_icon_direct(cands: &[String]) -> Option<String> {
    let xdg_data = paths::xdg_base(XdgKind::Data);
    let dirs = [
        xdg_data.join("applications"),
        xdg_data.join("flatpak/exports/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
    ];
    for d in dirs {
        if !d.is_dir() {
            continue;
        }
        for c in cands {
            let path = d.join(format!("{c}.desktop"));
            if !path.is_file() {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path) {
                let mut in_entry = false;
                for ln in raw.lines() {
                    let tr = ln.trim();
                    if tr.starts_with('[') {
                        in_entry = tr == "[Desktop Entry]";
                        continue;
                    }
                    if in_entry {
                        if let Some(ic) = tr.strip_prefix("Icon=") {
                            let val = ic.trim().to_string();
                            if !val.is_empty() {
                                return Some(val);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Crisp Pixel / Rounded-Rect / Procedural Vector Drawing Primitives
// ---------------------------------------------------------------------------

/// Blend a single BGRA pixel with alpha `a` (0..=255).
#[inline]
pub fn blend_px(surf: &mut ShmSurface, x: i32, y: i32, rgb: (u8, u8, u8), a: u8) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h || a == 0 {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    let px = surf.pixels_mut();
    if a == 255 {
        px[idx] = rgb.2;
        px[idx + 1] = rgb.1;
        px[idx + 2] = rgb.0;
        px[idx + 3] = 255;
    } else {
        let af = a as u32;
        let inv = 255 - af;
        px[idx] = ((rgb.2 as u32 * af + px[idx] as u32 * inv + 127) / 255) as u8;
        px[idx + 1] = ((rgb.1 as u32 * af + px[idx + 1] as u32 * inv + 127) / 255) as u8;
        px[idx + 2] = ((rgb.0 as u32 * af + px[idx + 2] as u32 * inv + 127) / 255) as u8;
        px[idx + 3] = 255;
    }
}

/// Fill a smooth antialiased rounded rectangle (`radius` in physical pixels).
pub fn fill_rounded_rect(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r: i32, rgb: (u8, u8, u8)) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r.min(w / 2).min(h / 2).max(0);
    if r == 0 {
        surf.fill_rect(x, y, w, h, rgb);
        return;
    }
    // Interior solid rectangles (fast path)
    surf.fill_rect(x + r, y, w - 2 * r, h, rgb);
    surf.fill_rect(x, y + r, r, h - 2 * r, rgb);
    surf.fill_rect(x + w - r, y + r, r, h - 2 * r, rgb);

    let rf = r as f32;
    for dy in 0..r {
        for dx in 0..r {
            let cx = rf - (dx as f32 + 0.5);
            let cy = rf - (dy as f32 + 0.5);
            let dist = (cx * cx + cy * cy).sqrt();
            if dist <= rf + 0.5 {
                let cov = (rf + 0.5 - dist).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u8;
                blend_px(surf, x + dx, y + dy, rgb, a);
                blend_px(surf, x + w - 1 - dx, y + dy, rgb, a);
                blend_px(surf, x + dx, y + h - 1 - dy, rgb, a);
                blend_px(surf, x + w - 1 - dx, y + h - 1 - dy, rgb, a);
            }
        }
    }
}

/// Stroke an antialiased rounded rectangle outline (`thickness` in physical pixels).
pub fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    rect: (i32, i32, i32, i32),
    r: i32,
    thickness: i32,
    rgb: (u8, u8, u8),
) {
    let (x, y, w, h) = rect;
    if w <= 0 || h <= 0 || thickness <= 0 {
        return;
    }
    let r = r.min(w / 2).min(h / 2).max(0);
    if r == 0 {
        surf.stroke_rect(x, y, w, h, thickness, rgb);
        return;
    }
    // Straight edges
    surf.fill_rect(x + r, y, w - 2 * r, thickness, rgb);
    surf.fill_rect(x + r, y + h - thickness, w - 2 * r, thickness, rgb);
    surf.fill_rect(x, y + r, thickness, h - 2 * r, rgb);
    surf.fill_rect(x + w - thickness, y + r, thickness, h - 2 * r, rgb);

    let r_out = r as f32;
    let r_in = (r - thickness).max(0) as f32;
    for dy in 0..r {
        for dx in 0..r {
            let cx = r_out - (dx as f32 + 0.5);
            let cy = r_out - (dy as f32 + 0.5);
            let dist = (cx * cx + cy * cy).sqrt();
            if dist <= r_out + 0.5 && dist >= r_in - 0.5 {
                let c_out = (r_out + 0.5 - dist).clamp(0.0, 1.0);
                let c_in = (dist - (r_in - 0.5)).clamp(0.0, 1.0);
                let cov = c_out.min(c_in);
                let a = (cov * 255.0).round() as u8;
                blend_px(surf, x + dx, y + dy, rgb, a);
                blend_px(surf, x + w - 1 - dx, y + dy, rgb, a);
                blend_px(surf, x + dx, y + h - 1 - dy, rgb, a);
                blend_px(surf, x + w - 1 - dx, y + h - 1 - dy, rgb, a);
            }
        }
    }
}

/// Fill a smooth antialiased rounded rectangle (`radius` in physical pixels) clipped vertically to `[clip_y0, clip_y1)`.
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    rgb: (u8, u8, u8),
    clip_y0: i32,
    clip_y1: i32,
) {
    if w <= 0 || h <= 0 || y + h <= clip_y0 || y >= clip_y1 {
        return;
    }
    if y >= clip_y0 && y + h <= clip_y1 {
        fill_rounded_rect(surf, x, y, w, h, r, rgb);
        return;
    }
    let r = r.min(w / 2).min(h / 2).max(0);
    let fill_band = |surf: &mut ShmSurface, bx: i32, by: i32, bw: i32, bh: i32| {
        let y0 = by.max(clip_y0);
        let y1 = (by + bh).min(clip_y1);
        if y1 > y0 && bw > 0 {
            surf.fill_rect(bx, y0, bw, y1 - y0, rgb);
        }
    };
    if r == 0 {
        fill_band(surf, x, y, w, h);
        return;
    }
    fill_band(surf, x + r, y, w - 2 * r, h);
    fill_band(surf, x, y + r, r, h - 2 * r);
    fill_band(surf, x + w - r, y + r, r, h - 2 * r);

    let rf = r as f32;
    for dy in 0..r {
        let top_y = y + dy;
        let bot_y = y + h - 1 - dy;
        let draw_top = top_y >= clip_y0 && top_y < clip_y1;
        let draw_bot = bot_y >= clip_y0 && bot_y < clip_y1;
        if !draw_top && !draw_bot {
            continue;
        }
        for dx in 0..r {
            let cx = rf - (dx as f32 + 0.5);
            let cy = rf - (dy as f32 + 0.5);
            let dist = (cx * cx + cy * cy).sqrt();
            if dist <= rf + 0.5 {
                let cov = (rf + 0.5 - dist).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u8;
                if draw_top {
                    blend_px(surf, x + dx, top_y, rgb, a);
                    blend_px(surf, x + w - 1 - dx, top_y, rgb, a);
                }
                if draw_bot {
                    blend_px(surf, x + dx, bot_y, rgb, a);
                    blend_px(surf, x + w - 1 - dx, bot_y, rgb, a);
                }
            }
        }
    }
}

/// Stroke an antialiased rounded rectangle outline clipped vertically to `[clip_y0, clip_y1)`.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    thickness: i32,
    rgb: (u8, u8, u8),
    clip_y0: i32,
    clip_y1: i32,
) {
    if w <= 0 || h <= 0 || thickness <= 0 || y + h <= clip_y0 || y >= clip_y1 {
        return;
    }
    if y >= clip_y0 && y + h <= clip_y1 {
        stroke_rounded_rect(surf, (x, y, w, h), r, thickness, rgb);
        return;
    }
    let r = r.min(w / 2).min(h / 2).max(0);
    let fill_band = |surf: &mut ShmSurface, bx: i32, by: i32, bw: i32, bh: i32| {
        let y0 = by.max(clip_y0);
        let y1 = (by + bh).min(clip_y1);
        if y1 > y0 && bw > 0 {
            surf.fill_rect(bx, y0, bw, y1 - y0, rgb);
        }
    };
    fill_band(surf, x + r, y, w - 2 * r, thickness);
    fill_band(surf, x + r, y + h - thickness, w - 2 * r, thickness);
    fill_band(surf, x, y + r, thickness, h - 2 * r);
    fill_band(surf, x + w - thickness, y + r, thickness, h - 2 * r);

    if r == 0 {
        return;
    }
    let r_out = r as f32;
    let r_in = (r - thickness).max(0) as f32;
    for dy in 0..r {
        let top_y = y + dy;
        let bot_y = y + h - 1 - dy;
        let draw_top = top_y >= clip_y0 && top_y < clip_y1;
        let draw_bot = bot_y >= clip_y0 && bot_y < clip_y1;
        if !draw_top && !draw_bot {
            continue;
        }
        for dx in 0..r {
            let cx = r_out - (dx as f32 + 0.5);
            let cy = r_out - (dy as f32 + 0.5);
            let dist = (cx * cx + cy * cy).sqrt();
            if dist <= r_out + 0.5 && dist >= r_in - 0.5 {
                let c_out = (r_out + 0.5 - dist).clamp(0.0, 1.0);
                let c_in = (dist - (r_in - 0.5)).clamp(0.0, 1.0);
                let cov = c_out.min(c_in);
                let a = (cov * 255.0).round() as u8;
                if draw_top {
                    blend_px(surf, x + dx, top_y, rgb, a);
                    blend_px(surf, x + w - 1 - dx, top_y, rgb, a);
                }
                if draw_bot {
                    blend_px(surf, x + dx, bot_y, rgb, a);
                    blend_px(surf, x + w - 1 - dx, bot_y, rgb, a);
                }
            }
        }
    }
}

/// Draw a crisp antialiased checkmark icon.
pub fn draw_check_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: (u8, u8, u8)) {
    let sf = size as f32;
    let st = (sf * 0.145).max(1.5);
    draw_line(
        surf,
        x as f32 + sf * 0.18,
        y as f32 + sf * 0.54,
        x as f32 + sf * 0.41,
        y as f32 + sf * 0.78,
        st,
        rgb,
    );
    draw_line(
        surf,
        x as f32 + sf * 0.41,
        y as f32 + sf * 0.78,
        x as f32 + sf * 0.84,
        y as f32 + sf * 0.25,
        st,
        rgb,
    );
}

/// Draw a crisp 2x2 cards grid icon with strict 90-degree sharp corners (rx=0).
pub fn draw_grid_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: (u8, u8, u8)) {
    let gap = (size / 6).max(2);
    let cell = ((size - gap) / 2).max(2);
    let grid = cell * 2 + gap;
    let ox = x + (size - grid) / 2;
    let oy = y + (size - grid) / 2;
    surf.fill_rect(ox, oy, cell, cell, rgb);
    surf.fill_rect(ox + cell + gap, oy, cell, cell, rgb);
    surf.fill_rect(ox, oy + cell + gap, cell, cell, rgb);
    surf.fill_rect(ox + cell + gap, oy + cell + gap, cell, cell, rgb);
}

/// Draw a crisp 3-row compact list icon (for the List view switcher).
pub fn draw_list_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: (u8, u8, u8)) {
    let bar_h = (size / 6).max(2);
    let step = ((size - bar_h) / 2).max(bar_h + 1);
    let dot_w = bar_h;
    let line_x = x + dot_w + (size / 6).max(2);
    let line_w = (x + size - line_x).max(3);
    for row in 0..3 {
        let ry = y + row * step;
        surf.fill_rect(x, ry, dot_w, bar_h, rgb);
        surf.fill_rect(line_x, ry, line_w, bar_h, rgb);
    }
}

/// Draw an antialiased line segment.
pub fn draw_line(surf: &mut ShmSurface, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, rgb: (u8, u8, u8)) {
    let min_x = (x0.min(x1) - width - 1.0).floor() as i32;
    let max_x = (x0.max(x1) + width + 1.0).ceil() as i32;
    let min_y = (y0.min(y1) - width - 1.0).floor() as i32;
    let max_y = (y0.max(y1) + width + 1.0).ceil() as i32;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;
    let hw = width * 0.5;
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let pxf = px as f32 + 0.5;
            let pyf = py as f32 + 0.5;
            let t = if len2 > 0.0001 {
                (((pxf - x0) * dx + (pyf - y0) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = x0 + t * dx;
            let cy = y0 + t * dy;
            let dist = ((pxf - cx) * (pxf - cx) + (pyf - cy) * (pyf - cy)).sqrt();
            let cov = (hw + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Draw a crisp search magnifying glass icon.
pub fn draw_search_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: (u8, u8, u8)) {
    let sf = size as f32;
    let cx = x as f32 + sf * 0.42;
    let cy = y as f32 + sf * 0.42;
    let r = sf * 0.28;
    let stroke = (sf * 0.09).max(1.4);
    for py in y..y + size {
        for px in x..x + size {
            let dx = px as f32 + 0.5 - cx;
            let dy = py as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let d = (dist - r).abs();
            if d < stroke * 0.5 + 0.5 {
                let cov = (stroke * 0.5 + 0.5 - d).clamp(0.0, 1.0);
                blend_px(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
    let off = r * 0.72;
    draw_line(
        surf,
        cx + off,
        cy + off,
        x as f32 + sf * 0.86,
        y as f32 + sf * 0.86,
        stroke * 1.15,
        rgb,
    );
}

/// Draw a crisp outline shield icon (for polkit-protected buttons).
pub fn draw_shield_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: (u8, u8, u8)) {
    let sf = size as f32;
    let stroke = (sf * 0.085).max(1.3);
    let top_x = x as f32 + sf * 0.5;
    let top_y = y as f32 + sf * 0.10;
    let lx = x as f32 + sf * 0.16;
    let rx = x as f32 + sf * 0.84;
    let shoulder_y = y as f32 + sf * 0.24;
    let mid_y = y as f32 + sf * 0.56;
    let bot_y = y as f32 + sf * 0.90;
    draw_line(surf, top_x, top_y, lx, shoulder_y, stroke, rgb);
    draw_line(surf, top_x, top_y, rx, shoulder_y, stroke, rgb);
    draw_line(surf, lx, shoulder_y, lx, mid_y, stroke, rgb);
    draw_line(surf, rx, shoulder_y, rx, mid_y, stroke, rgb);
    draw_line(surf, lx, mid_y, top_x, bot_y, stroke, rgb);
    draw_line(surf, rx, mid_y, top_x, bot_y, stroke, rgb);
}

/// Draw a crisp isometric package cube icon (used for Components in NFUA Extras).
pub fn draw_cube_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: (u8, u8, u8)) {
    let sf = size as f32;
    let st = (sf * 0.075).max(1.4);
    let cx = x as f32 + sf * 0.50;
    let ty = y as f32 + sf * 0.12;
    let ulx = x as f32 + sf * 0.16;
    let urx = x as f32 + sf * 0.84;
    let uy = y as f32 + sf * 0.30;
    let my = y as f32 + sf * 0.48;
    let ly = y as f32 + sf * 0.70;
    let by = y as f32 + sf * 0.88;
    // Outer hexagon
    draw_line(surf, cx, ty, urx, uy, st, rgb);
    draw_line(surf, urx, uy, urx, ly, st, rgb);
    draw_line(surf, urx, ly, cx, by, st, rgb);
    draw_line(surf, cx, by, ulx, ly, st, rgb);
    draw_line(surf, ulx, ly, ulx, uy, st, rgb);
    draw_line(surf, ulx, uy, cx, ty, st, rgb);
    // Inner Y
    draw_line(surf, ulx, uy, cx, my, st, rgb);
    draw_line(surf, urx, uy, cx, my, st, rgb);
    draw_line(surf, cx, my, cx, by, st, rgb);
}

pub type CheckboxColors = ((u8, u8, u8), (u8, u8, u8), (u8, u8, u8));

/// Draw a crisp modern rounded checkbox (matching NFUA theme box_bg/box_border + accent tick).
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    checked: bool,
    colors: CheckboxColors,
) {
    let (box_bg, box_bdr, accent) = colors;
    let b = (size / 13).max(1);
    let r = (size as f32 * 0.24).round() as i32;
    if checked {
        fill_rounded_rect(surf, x, y, size, size, r, accent);
        let sf = size as f32;
        let st = (sf * 0.145).max(1.6);
        let ink = nfua_common_rs::theme::contrast_ink(accent);
        draw_line(surf, x as f32 + sf * 0.22, y as f32 + sf * 0.52, x as f32 + sf * 0.43, y as f32 + sf * 0.74, st, ink);
        draw_line(surf, x as f32 + sf * 0.43, y as f32 + sf * 0.74, x as f32 + sf * 0.80, y as f32 + sf * 0.28, st, ink);
    } else {
        fill_rounded_rect(surf, x, y, size, size, r, box_bg);
        stroke_rounded_rect(surf, (x, y, size, size), r, b, box_bdr);
    }
}

/// Draw a crisp procedural (`size` physical) fallback app icon by category & hint.
pub fn draw_procedural_app_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    category: &str,
    hint: &str,
) {
    let r = (size as f32 * 0.22).round() as i32;
    let sf = size as f32;
    let st = (sf * 0.07).max(1.2);
    if hint == "classic-web-fonts" || category == "office" {
        fill_rounded_rect(surf, x, y, size, size, r, (52, 84, 240));
        // Document glyph inside
        let dx = x + (sf * 0.24) as i32;
        let dy = y + (sf * 0.20) as i32;
        let dw = (sf * 0.52) as i32;
        let dh = (sf * 0.60) as i32;
        stroke_rounded_rect(surf, (dx, dy, dw, dh), (sf * 0.06) as i32, (st.round() as i32).max(1), (255, 255, 255));
        for row in 0..3 {
            let ly = dy + (dh as f32 * (0.28 + row as f32 * 0.22)) as i32;
            let lw = if row == 2 { (dw as f32 * 0.48) as i32 } else { (dw as f32 * 0.66) as i32 };
            surf.fill_rect(dx + (dw as f32 * 0.17) as i32, ly, lw, ((st * 0.9).round() as i32).max(1), (255, 255, 255));
        }
        return;
    }
    if hint == "steam" || hint == "steam-installer" {
        // Golden stacked package boxes (matches Python Steam fallback when steam icon is absent)
        let bx = x + (sf * 0.16) as i32;
        let by = y + (sf * 0.14) as i32;
        let bs = (sf * 0.68) as i32;
        fill_rounded_rect(surf, bx, by, bs, bs, (sf * 0.12) as i32, (198, 148, 66));
        draw_cube_icon(surf, bx + (bs as f32 * 0.12) as i32, by + (bs as f32 * 0.12) as i32, (bs as f32 * 0.76) as i32, (255, 242, 205));
        return;
    }
    let bg = match category {
        "gaming" => (22, 130, 92),
        "video" => (178, 54, 72),
        "graphics" => (134, 68, 214),
        "internet" => (14, 122, 212),
        _ => (62, 104, 152),
    };
    fill_rounded_rect(surf, x, y, size, size, r, bg);
    draw_cube_icon(
        surf,
        x + (sf * 0.16) as i32,
        y + (sf * 0.16) as i32,
        (sf * 0.68) as i32,
        (255, 255, 255),
    );
}

// ---------------------------------------------------------------------------
// Crisp C6 Titanium Neon `tiny-skia` Vector Sidebar Icons
// ---------------------------------------------------------------------------

/// Navigation rail & section header vector icon kinds (replaces old glossy raster icons).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarIconKind {
    /// 2x2 rounded-tile grid (top-right tile accent-highlighted when active).
    Apps,
    /// Circular dual-arrow refresh / update ring.
    Updates,
    /// Strict 90-degree sharp-corner 3x3 NFUA modular grid with popped-out top-right tile.
    Extras,
    /// History clock with counterclockwise arrow.
    SourcesHistory,
}

/// Composite a premultiplied RGBA `tiny_skia::Pixmap` onto an X11 BGRA `ShmSurface`.
pub fn blit_premul_pixmap(surf: &mut ShmSurface, x: i32, y: i32, pm: &Pixmap) {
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
                dst[doff] = (src[soff + 2] as u32 + (dst[doff] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 1] = (src[soff + 1] as u32 + (dst[doff + 1] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 2] = (src[soff] as u32 + (dst[doff + 2] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

/// Append a smooth circular arc from `start_deg` to `end_deg` (clockwise in screen coords)
/// decomposed into exact cubic Bezier segments (each <= 45 deg).
fn append_arc(pb: &mut PathBuilder, cx: f32, cy: f32, r: f32, start_deg: f32, end_deg: f32) {
    let total = (end_deg - start_deg).to_radians();
    let segs = ((total.abs() / std::f32::consts::FRAC_PI_4).ceil() as usize).max(1);
    let step = total / segs as f32;
    let mut a0 = start_deg.to_radians();
    pb.move_to(cx + r * a0.cos(), cy + r * a0.sin());
    for _ in 0..segs {
        let a1 = a0 + step;
        let alpha = (4.0 / 3.0) * (step * 0.25).tan();
        let (s0, c0) = a0.sin_cos();
        let (s1, c1) = a1.sin_cos();
        let x0 = cx + r * c0;
        let y0 = cy + r * s0;
        let x3 = cx + r * c1;
        let y3 = cy + r * s1;
        let x1 = x0 - alpha * r * s0;
        let y1 = y0 + alpha * r * c0;
        let x2 = x3 + alpha * r * s1;
        let y2 = y3 - alpha * r * c1;
        pb.cubic_to(x1, y1, x2, y2, x3, y3);
        a0 = a1;
    }
}

/// Draw a crisp C6 Titanium Neon anti-aliased `tiny-skia` vector sidebar icon (`20x20` logical grid).
/// Draw a crisp Lucide / SF-Symbols-grade anti-aliased `tiny-skia` vector sidebar icon
/// (`16x16` logical optical box, uniform `1.5 lpx` stroke weight, round caps/joins).
///
/// - `ink`: foreground stroke/fill color (e.g. bright `accent` when active, `text` on hover, `muted` inactive).
/// - `accent`: visible accent color used to highlight active detail accents (e.g. top-right tile).
/// - `active`: whether this tab is currently selected.
#[allow(clippy::too_many_arguments)]
pub fn draw_sidebar_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    kind: SidebarIconKind,
    ink: (u8, u8, u8),
    accent: (u8, u8, u8),
    active: bool,
) {
    if size <= 4 {
        return;
    }

    let Some(mut pm) = Pixmap::new(size as u32, size as u32) else {
        return;
    };
    let unit = size as f32 / 16.0;
    let sw = (1.5 * unit).max(1.25);
    let tf = Transform::identity();
    let cx = 8.0 * unit;
    let cy = 8.0 * unit;

    let mut stroke_paint = Paint::default();
    stroke_paint.set_color_rgba8(ink.0, ink.1, ink.2, 255);
    stroke_paint.anti_alias = true;

    let stroke = Stroke {
        width: sw,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };

    match kind {
        SidebarIconKind::Apps => {
            // Razor-sharp 90-degree 2x2 square grid (rx=0, 1.5 lpx stroke, 2.5 lpx gap, miter joins).
            let gap = 2.5 * unit;
            let margin = 1.5 * unit;
            let tile_w = (16.0 * unit - 2.0 * margin - gap) * 0.5;
            let tiles = [
                (margin, margin, false),
                (margin + tile_w + gap, margin, true),
                (margin, margin + tile_w + gap, false),
                (margin + tile_w + gap, margin + tile_w + gap, false),
            ];
            let sharp_stroke = Stroke {
                width: sw,
                line_cap: LineCap::Square,
                line_join: LineJoin::Miter,
                ..Default::default()
            };
            let mut tr_fill = Paint::default();
            tr_fill.set_color_rgba8(accent.0, accent.1, accent.2, 72);
            tr_fill.anti_alias = true;

            let mut tr_stroke = Paint::default();
            tr_stroke.set_color_rgba8(accent.0, accent.1, accent.2, 255);
            tr_stroke.anti_alias = true;

            for (tx, ty, is_tr) in tiles {
                if let Some(rect) = tiny_skia::Rect::from_xywh(tx, ty, tile_w, tile_w) {
                    let path = PathBuilder::from_rect(rect);
                    if is_tr && active {
                        pm.fill_path(&path, &tr_fill, FillRule::Winding, tf, None);
                        pm.stroke_path(&path, &tr_stroke, &sharp_stroke, tf, None);
                    } else {
                        pm.stroke_path(&path, &stroke_paint, &sharp_stroke, tf, None);
                    }
                }
            }
        }
        SidebarIconKind::Updates => {
            // True mathematical circular arcs (r = 6.2 lpx, 1.5 lpx stroke, 35 deg gaps)
            // with crisp, symmetric, tangent 45 deg open-V arrowheads (3.2 lpx arms).
            let rad = 6.2 * unit;
            let wing_len = 3.2 * unit;
            let half_angle = 45.0_f32.to_radians();

            let mut draw_cw_arrow_arc = |start_deg: f32, end_deg: f32| {
                let mut pb = PathBuilder::new();
                append_arc(&mut pb, cx, cy, rad, start_deg, end_deg);
                if let Some(p) = pb.finish() {
                    pm.stroke_path(&p, &stroke_paint, &stroke, tf, None);
                }
                let th = end_deg.to_radians();
                let (st, ct) = th.sin_cos();
                let tip_x = cx + rad * ct;
                let tip_y = cy + rad * st;
                // Backward tangent opposite clockwise motion: (sin(th), -cos(th))
                let bx = st;
                let by = -ct;
                let (sa, ca) = half_angle.sin_cos();
                let w1x = tip_x + wing_len * (bx * ca - by * sa);
                let w1y = tip_y + wing_len * (bx * sa + by * ca);
                let w2x = tip_x + wing_len * (bx * ca + by * sa);
                let w2y = tip_y + wing_len * (-bx * sa + by * ca);
                let mut apb = PathBuilder::new();
                apb.move_to(w1x, w1y);
                apb.line_to(tip_x, tip_y);
                apb.line_to(w2x, w2y);
                if let Some(p) = apb.finish() {
                    pm.stroke_path(&p, &stroke_paint, &stroke, tf, None);
                }
            };

            draw_cw_arrow_arc(-145.0, 0.0);
            draw_cw_arrow_arc(35.0, 180.0);
        }
        SidebarIconKind::Extras => {
            // Sleek 4-point sparkle vector icon (1.5 lpx uniform stroke, centered at (cx, cy)).
            let r_out = 6.5 * unit;
            let r_in = 1.65 * unit;
            let cp = 0.45 * unit;
            let mut pb = PathBuilder::new();
            pb.move_to(cx, cy - r_out);
            pb.cubic_to(cx + cp, cy - r_in, cx + r_in, cy - cp, cx + r_out, cy);
            pb.cubic_to(cx + r_in, cy + cp, cx + cp, cy + r_in, cx, cy + r_out);
            pb.cubic_to(cx - cp, cy + r_in, cx - r_in, cy + cp, cx - r_out, cy);
            pb.cubic_to(cx - r_in, cy - cp, cx - cp, cy - r_in, cx, cy - r_out);
            pb.close();
            if let Some(path) = pb.finish() {
                if active {
                    let mut fill = Paint::default();
                    fill.set_color_rgba8(accent.0, accent.1, accent.2, 64);
                    fill.anti_alias = true;
                    pm.fill_path(&path, &fill, FillRule::Winding, tf, None);
                }
                pm.stroke_path(&path, &stroke_paint, &stroke, tf, None);
            }
        }
        SidebarIconKind::SourcesHistory => {
            // True circular 290 deg counter-clockwise arc (r = 6.2 lpx, 1.5 lpx stroke)
            // with crisp 45 deg open-V arrowhead at top-left + dead-centered clock hands (12:00 + 4:00).
            let rad = 6.2 * unit;
            let start_deg = -145.0_f32;
            let end_deg = 145.0_f32;

            let mut pb = PathBuilder::new();
            append_arc(&mut pb, cx, cy, rad, start_deg, end_deg);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &stroke_paint, &stroke, tf, None);
            }

            // Counterclockwise arrowhead at `start_deg`.
            let th = start_deg.to_radians();
            let (st, ct) = th.sin_cos();
            let tip_x = cx + rad * ct;
            let tip_y = cy + rad * st;
            let bx = -st;
            let by = ct;
            let wing_len = 3.2 * unit;
            let (sa, ca) = 45.0_f32.to_radians().sin_cos();
            let w1x = tip_x + wing_len * (bx * ca - by * sa);
            let w1y = tip_y + wing_len * (bx * sa + by * ca);
            let w2x = tip_x + wing_len * (bx * ca + by * sa);
            let w2y = tip_y + wing_len * (-bx * sa + by * ca);

            let mut apb = PathBuilder::new();
            apb.move_to(w1x, w1y);
            apb.line_to(tip_x, tip_y);
            apb.line_to(w2x, w2y);
            if let Some(p) = apb.finish() {
                pm.stroke_path(&p, &stroke_paint, &stroke, tf, None);
            }

            // Dead-centered clock hands: 12:00 -> (cx, cy) -> 4:00.
            let mut hpb = PathBuilder::new();
            hpb.move_to(cx, cy - 3.4 * unit);
            hpb.line_to(cx, cy);
            hpb.line_to(cx + 2.6 * unit, cy + 1.5 * unit);
            if let Some(p) = hpb.finish() {
                pm.stroke_path(&p, &stroke_paint, &stroke, tf, None);
            }
        }
    }

    blit_premul_pixmap(surf, x, y, &pm);
}

/// Crisp anti-aliased circling progress spinner (subtle full ring track + bright 250° arc
/// rotated by `angle_deg` clockwise).
pub fn draw_spinner_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    fg: (u8, u8, u8),
    angle_deg: f32,
) {
    let sz = size.max(10) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;
    let stroke_w = (s * 0.16).clamp(1.6, 3.6);
    let rad = (s * 0.5 - stroke_w * 0.65 - 0.5).max(2.0);

    let stroke = Stroke {
        width: stroke_w,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    // Subtle full ring track so the spinner reads as a crisp circle at a glance.
    let mut track_paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    track_paint.set_color_rgba8(fg.0, fg.1, fg.2, 64);
    if let Some(track) = PathBuilder::from_circle(cx, cy, rad) {
        pm.stroke_path(&track, &track_paint, &stroke, Transform::identity(), None);
    }

    // Bright rotating 250° arc.
    let mut arc_paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    arc_paint.set_color_rgba8(fg.0, fg.1, fg.2, 255);
    let start_deg = angle_deg % 360.0;
    let mut pb = PathBuilder::new();
    append_arc(&mut pb, cx, cy, rad, start_deg, start_deg + 245.0);
    if let Some(arc) = pb.finish() {
        pm.stroke_path(&arc, &arc_paint, &stroke, Transform::identity(), None);
    }

    blit_premul_pixmap(surf, x, y, &pm);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_icons_render_bounded_and_centered_across_scales() {
        let kinds = [
            SidebarIconKind::Apps,
            SidebarIconKind::Updates,
            SidebarIconKind::Extras,
            SidebarIconKind::SourcesHistory,
        ];
        // 16 lpx @ 100%, 125%, 150%, 200%
        for &sz in &[16, 20, 24, 32] {
            for &kind in &kinds {
                for &active in &[false, true] {
                    let mut surf = ShmSurface::new_offscreen(64, 64);
                    surf.clear((0, 0, 0));
                    let ox = 16;
                    let oy = 16;
                    draw_sidebar_icon(&mut surf, ox, oy, sz, kind, (240, 240, 240), (56, 189, 248), active);

                    let mut min_x = 64i32;
                    let mut max_x = -1i32;
                    let mut min_y = 64i32;
                    let mut max_y = -1i32;
                    let mut lit = 0usize;
                    let data = surf.pixels();
                    for py in 0..64 {
                        for px in 0..64 {
                            let idx = (py * 64 + px) * 4;
                            let (b, g, r) = (data[idx], data[idx + 1], data[idx + 2]);
                            if r > 0 || g > 0 || b > 0 {
                                lit += 1;
                                min_x = min_x.min(px as i32);
                                max_x = max_x.max(px as i32);
                                min_y = min_y.min(py as i32);
                                max_y = max_y.max(py as i32);
                            }
                        }
                    }

                    assert!(lit > 0, "{kind:?} at sz={sz} active={active} rendered no ink");
                    assert!(
                        min_x >= ox && max_x < ox + sz && min_y >= oy && max_y < oy + sz,
                        "{kind:?} at sz={sz} clipped outside [{ox}..{})x[{oy}..{}): ({min_x}..={max_x})x({min_y}..={max_y})",
                        ox + sz,
                        oy + sz,
                    );
                    let cx_ink = (min_x + max_x) as f32 * 0.5;
                    let cy_ink = (min_y + max_y) as f32 * 0.5;
                    let cx_box = ox as f32 + (sz - 1) as f32 * 0.5;
                    let cy_box = oy as f32 + (sz - 1) as f32 * 0.5;
                    assert!(
                        (cx_ink - cx_box).abs() <= 2.5 && (cy_ink - cy_box).abs() <= 2.5,
                        "{kind:?} at sz={sz} off-center: ink=({cx_ink},{cy_ink}) box=({cx_box},{cy_box})"
                    );
                }
            }
        }
    }
}
