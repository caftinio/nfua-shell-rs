//! Crisp 200% HiDPI Desktop icon resolution & rendering (1:1 parity with Python `view.py`):
//! - Resolves NFUA Explorer icon PNGs (`this_pc`, `home`, `trash_empty`/`trash_full`,
//!   `folder`, `file_<ext>`, `file_exe`, `file`) and `.desktop` `Icon=` via `IconLoader`.
//! - Renders translucent selection/hover/drop frames (`SEL_FILL`, `SELHOT_FILL`, `HOT_FILL`,
//!   `DIM_FILL`) with crisp 1-logical-px border and dotted keyboard focus outline.
//! - Renders the exact cyan `#00b7c3` 45°-beveled shortcut arrow badge on `.desktop` launchers
//!   and symlinks (`s = round(icon_size * 0.34 * scale)`).
//! - Renders 3-pass `rgba(0, 0, 0, 150)` soft drop shadows at `(1, 1)`, `(2, 2)`, `(0, 2)`
//!   device pixels matching Python `view.py` pixel-for-pixel!

use std::cmp::Ordering as CmpOrdering;
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static VIDEO_THUMB_GEN: AtomicU64 = AtomicU64::new(0);
static PENDING_THUMB_JOBS: AtomicUsize = AtomicUsize::new(0);
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
static THUMB_WAKE_FD: OnceLock<Mutex<Option<Arc<File>>>> = OnceLock::new();

pub fn video_thumb_generation() -> u64 {
    VIDEO_THUMB_GEN.load(Ordering::Relaxed)
}

pub fn has_pending_thumb_work() -> bool {
    PENDING_THUMB_JOBS.load(Ordering::Relaxed) > 0
}

pub struct ThumbWakeGuard;

impl Drop for ThumbWakeGuard {
    fn drop(&mut self) {
        if let Some(m) = THUMB_WAKE_FD.get() {
            if let Ok(mut guard) = m.lock() {
                *guard = None;
            }
        }
    }
}

/// Register the daemon's non-blocking wake pipe write end so finished async
/// folder/video thumbnails wake `poll()` immediately even while idle.
pub fn install_thumb_wake(write_end: Option<Arc<File>>) -> ThumbWakeGuard {
    let m = THUMB_WAKE_FD.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = m.lock() {
        *guard = write_end;
    }
    ThumbWakeGuard
}

fn notify_thumb_ready() {
    VIDEO_THUMB_GEN.fetch_add(1, Ordering::Relaxed);
    if let Some(m) = THUMB_WAKE_FD.get() {
        if let Ok(guard) = m.lock() {
            if let Some(ref wf) = *guard {
                let _ = (&**wf).write(&[1u8]);
            }
        }
    }
}

struct PendingThumbGuard;

impl Drop for PendingThumbGuard {
    fn drop(&mut self) {
        PENDING_THUMB_JOBS.fetch_sub(1, Ordering::Relaxed);
    }
}

use nfua_common_rs::config;
use nfua_common_rs::filmstrip;
use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

// Exact colors from Python `view.py` (lines 131-135)
pub const SEL_FILL: ((u8, u8, u8), u8) = ((204, 232, 255), 77);
pub const SEL_EDGE: ((u8, u8, u8), u8) = ((153, 209, 255), 166);
pub const SELHOT_FILL: ((u8, u8, u8), u8) = ((204, 232, 255), 102);
pub const SELHOT_EDGE: ((u8, u8, u8), u8) = ((153, 209, 255), 204);
pub const HOT_FILL: ((u8, u8, u8), u8) = ((229, 243, 255), 38);
pub const HOT_EDGE: ((u8, u8, u8), u8) = ((229, 243, 255), 77);
pub const DIM_FILL: ((u8, u8, u8), u8) = ((217, 217, 217), 51);
pub const DIM_EDGE: ((u8, u8, u8), u8) = ((217, 217, 217), 102);
pub const BAND_FILL: ((u8, u8, u8), u8) = ((0, 120, 215), 102);
pub const BAND_EDGE: (u8, u8, u8) = (0, 120, 215);

/// Available discrete PNG sizes in NFUA Explorer's icon pack.
const PACK_SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];

/// Discover NFUA Explorer's icon directory cleanly (zero hardcoded personal paths).
pub fn discover_explorer_icons_dir() -> Option<PathBuf> {
    if let Ok(d) = env::var("NFUA_DESKTOP_EXPLORER") {
        let p = PathBuf::from(d).join("icons");
        if p.is_dir() {
            return Some(p);
        }
    }
    for cand in [
        paths::xdg_base(XdgKind::Data).join("nfua/explorer/icons"),
        PathBuf::from("/usr/share/nfua/explorer/icons"),
        PathBuf::from("/usr/local/share/nfua/explorer/icons"),
        PathBuf::from("/usr/share/nfua-explorer/icons"),
    ] {
        if cand.is_dir() {
            return Some(cand);
        }
    }
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().take(5) {
            let p = anc.join("nfua-explorer").join("icons");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    None
}

/// Read the Explorer's folder icon theme (`"classic"` or `"esports"`).
pub fn explorer_folder_style() -> String {
    let p = paths::app_dir(XdgKind::Config, "explorer")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("explorer"))
        .join("config.json");
    let raw = config::read(&p);
    let style = config::get_in(&raw, "folder_icons")
        .and_then(|v| v.as_str())
        .unwrap_or("esports");
    if style == "classic" {
        "classic".into()
    } else {
        "esports".into()
    }
}

/// Check whether Explorer's `folder_previews` setting is enabled (default `true` unless
/// explicitly set to `false` in `~/.config/nfua/explorer/config.json`).
pub fn explorer_folder_previews_enabled() -> bool {
    type CacheState = Option<(PathBuf, Option<SystemTime>, bool)>;
    static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    let p = paths::app_dir(XdgKind::Config, "explorer")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("explorer"))
        .join("config.json");
    let mtime = fs::metadata(&p).and_then(|m| m.modified()).ok();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((ref cp, cm, val)) = *guard {
            if cp == &p && cm == mtime {
                return val;
            }
        }
    }
    let raw = config::read(&p);
    let enabled = config::get_in(&raw, "folder_previews")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((p, mtime, enabled));
    }
    enabled
}

/// Check if the local freedesktop Trash has any items (`~/.local/share/Trash/files`).
pub fn local_trash_has_items() -> bool {
    let dir = paths::xdg_base(XdgKind::Data).join("Trash").join("files");
    if let Ok(mut rd) = fs::read_dir(&dir) {
        return rd.next().is_some();
    }
    false
}

/// Pick the best PNG size >= `target_px` (or largest available) from `PACK_SIZES`.
fn best_pack_file(dir: &Path, stem: &str, target_px: u32) -> Option<PathBuf> {
    // Prefer exact or smallest >= target_px
    for &sz in PACK_SIZES {
        if sz >= target_px {
            let p = dir.join(format!("{stem}_{sz}.png"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    // Fall back to largest smaller size
    for &sz in PACK_SIZES.iter().rev() {
        if sz < target_px {
            let p = dir.join(format!("{stem}_{sz}.png"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Resolve a named NFUA Explorer icon (`this_pc`, `home`, `folder`, `trash_empty`, `trash_full`,
/// `file_txt`, `file_exe`, `file`, etc.) to an absolute PNG path when available.
pub fn resolve_explorer_pack_icon(
    explorer_icons: Option<&Path>,
    folder_style: &str,
    stem: &str,
    target_px: u32,
) -> Option<PathBuf> {
    let root = explorer_icons?;
    if matches!(stem, "folder" | "home" | "folder_open" | "folder_media" | "zip_folder") {
        let fdir = root.join("folders").join(folder_style);
        if let Some(p) = best_pack_file(&fdir, stem, target_px) {
            return Some(p);
        }
        let classic = root.join("folders").join("classic");
        if let Some(p) = best_pack_file(&classic, stem, target_px) {
            return Some(p);
        }
    }
    best_pack_file(root, stem, target_px)
}

/// Map a file extension to the matching NFUA Explorer pack icon stem (`file_<ext>`).
pub fn file_pack_stem(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "text" => "file_txt",
        "md" | "markdown" => "file_md",
        "pdf" => "file_pdf",
        "mp3" | "wav" | "flac" | "ogg" | "opus" | "m4a" | "aac" | "wma" | "aiff" | "mid" => {
            "qa_music"
        }
        "rs" => "file_rs",
        "py" | "pyw" => "file_py",
        "js" | "mjs" | "cjs" => "file_js",
        "ts" | "tsx" => "file_ts",
        "json" => "file_json",
        "html" | "htm" => "file_html",
        "css" | "scss" => "file_css",
        "xml" => "file_xml",
        "yaml" | "yml" => "file_yaml",
        "toml" | "cfg" | "conf" => "file_cfg",
        "ini" => "file_ini",
        "log" => "file_log",
        "sh" | "bash" | "zsh" => "file_sh",
        "c" => "file_c",
        "h" | "hpp" => "file_h",
        "cpp" | "cc" | "cxx" => "file_cpp",
        "cs" => "file_cs",
        "go" => "file_go",
        "java" => "file_java",
        "jar" => "file_jar",
        "php" => "file_php",
        "sql" => "file_sql",
        "db" | "sqlite" | "sqlite3" => "file_db",
        "csv" => "file_csv",
        "doc" | "docx" | "odt" | "rtf" => "file_word",
        "xls" | "xlsx" | "ods" => "file_excel",
        "ppt" | "pptx" | "odp" => "file_ppt",
        "7z" => "file_7z",
        "rar" => "file_rar",
        "tar" | "gz" | "xz" | "bz2" | "zst" | "tgz" => "file_tar",
        "zip" => "zip_folder",
        "iso" | "img" => "disc_image",
        "exe" | "appimage" => "file_exe",
        "msi" => "file_msi",
        "bat" | "cmd" => "file_bat",
        "ps1" => "file_ps1",
        "dll" | "so" => "file_dll",
        "apk" => "file_apk",
        "deb" | "rpm" => "file_app",
        "psd" => "file_psd",
        "ttf" | "otf" | "woff" | "woff2" => "file_font",
        "epub" => "file_epub",
        "djvu" => "file_djvu",
        "srt" | "ass" | "vtt" => "file_sub",
        "torrent" => "file_torrent",
        "lnk" => "file_lnk",
        _ => "file",
    }
}

/// Blit an `IconPixmap` onto `surface` centered inside `(x, y, box_sz, box_sz)` with optional opacity (0..=255).
pub fn blit_icon_centered_alpha(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    box_sz: i32,
    icon: &IconPixmap,
    opacity: u8,
) {
    if opacity == 0 || icon.w == 0 || icon.h == 0 {
        return;
    }
    let dx0 = x + (box_sz - icon.w as i32) / 2;
    let dy0 = y + (box_sz - icon.h as i32) / 2;
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let dst = surface.pixels_mut();
    let stride = bw as usize;

    for sy in 0..icon.h as i32 {
        let py = dy0 + sy;
        if py < 0 || py >= bh {
            continue;
        }
        let srow = (sy as usize) * (icon.w as usize);
        let drow = (py as usize) * stride;
        for sx in 0..icon.w as i32 {
            let px = dx0 + sx;
            if px < 0 || px >= bw {
                continue;
            }
            let soff = (srow + sx as usize) * 4;
            let raw_a = icon.rgba[soff + 3] as u32;
            if raw_a == 0 {
                continue;
            }
            let a = if opacity == 255 {
                raw_a
            } else {
                (raw_a * opacity as u32 + 127) / 255
            };
            if a == 0 {
                continue;
            }
            let r = icon.rgba[soff] as u32;
            let g = icon.rgba[soff + 1] as u32;
            let b = icon.rgba[soff + 2] as u32;
            let doff = (drow + px as usize) * 4;
            if a >= 255 {
                dst[doff] = b as u8;
                dst[doff + 1] = g as u8;
                dst[doff + 2] = r as u8;
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] = ((b * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                dst[doff + 1] = ((g * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                dst[doff + 2] = ((r * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

/// Alpha-blended crisp border stroke (`thickness` pixels) matching Qt `drawRect` with alpha `QPen`.
/// [`ShmSurface::blend_rect`] with the same result, written so the compiler can vectorize it: selection
/// frames and the rubber band cover many pixels per frame.
pub fn blend_fill(surface: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8), alpha: u8) {
    let (sw, sh) = (surface.width() as i32, surface.height() as i32);
    let (x0, y0, x1, y1) = (x.clamp(0, sw), y.clamp(0, sh), (x + w).clamp(0, sw), (y + h).clamp(0, sh));
    if alpha == 0 || x0 >= x1 || y0 >= y1 {
        return;
    }
    // `255 * 255 + 127` still fits.
    let (a, inv) = (u16::from(alpha), u16::from(255 - alpha));
    let src = [u16::from(rgb.2) * a + 127, u16::from(rgb.1) * a + 127, u16::from(rgb.0) * a + 127, 255 * a + 127];
    let stride = sw as usize * 4;
    let rows = surface.pixels_mut().chunks_exact_mut(stride);
    for row in rows.skip(y0 as usize).take((y1 - y0) as usize) {
        for px in row[x0 as usize * 4..x1 as usize * 4].as_chunks_mut::<4>().0 {
            // The fourth byte stays 255: every surface here is opaque.
            for (d, s) in px.iter_mut().zip(src) {
                *d = ((s + u16::from(*d) * inv) / 255) as u8;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn blend_stroke_rect(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    thickness: i32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    let t = thickness.max(1);
    if w <= 0 || h <= 0 || alpha == 0 {
        return;
    }
    surface.blend_rect(x, y, w, t, rgb, alpha);
    if h > t {
        surface.blend_rect(x, y + h - t, w, t, rgb, alpha);
    }
    let mid_h = (h - 2 * t).max(0);
    if mid_h > 0 {
        surface.blend_rect(x, y + t, t, mid_h, rgb, alpha);
        if w > t {
            surface.blend_rect(x + w - t, y + t, t, mid_h, rgb, alpha);
        }
    }
}

/// Dotted focus border (`rgba(255, 255, 255, 220)`) for keyboard-focused icon cell.
pub fn draw_dotted_focus_rect(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
) {
    let t = scale.round().max(1.0) as i32;
    let step = (t * 2).max(2);
    let col = (255, 255, 255);
    let alpha = 220;
    let mut px = x;
    while px < x + w {
        let dw = t.min(x + w - px);
        surface.blend_rect(px, y, dw, t, col, alpha);
        surface.blend_rect(px, y + h - t, dw, t, col, alpha);
        px += step;
    }
    let mut py = y + step;
    while py < y + h - t {
        let dh = t.min(y + h - t - py);
        surface.blend_rect(x, py, t, dh, col, alpha);
        surface.blend_rect(x + w - t, py, t, dh, col, alpha);
        py += step;
    }
}

/// Draw the exact NFUA shortcut badge (1:1 with `view.py::_draw_arrow`):
/// cyan `#00b7c3` tile with top-left corner cut at 45° and crisp white up-right arrow
/// placed at the bottom-right corner of the icon box `(ix, iy, isz, isz)`.
pub fn draw_shortcut_arrow(
    surface: &mut ShmSurface,
    ix: i32,
    iy: i32,
    isz: i32,
    opacity: u8,
) {
    let s = ((isz as f32) * 0.34).round().max(9.0) as i32;
    let x0 = ix + isz - s;
    let y0 = iy + isz - s;
    let cut = ((s as f32) * 0.30).round().max(2.0) as i32;

    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let dst = surface.pixels_mut();
    let stride = bw as usize;

    let blend_px = |dst: &mut [u8], px: i32, py: i32, rgb: (u8, u8, u8), a_in: u8| {
        if px < 0 || py < 0 || px >= bw || py >= bh {
            return;
        }
        let a = if opacity == 255 {
            a_in as u32
        } else {
            (a_in as u32 * opacity as u32 + 127) / 255
        };
        if a == 0 {
            return;
        }
        let off = ((py as usize) * stride + px as usize) * 4;
        if a >= 255 {
            dst[off] = rgb.2;
            dst[off + 1] = rgb.1;
            dst[off + 2] = rgb.0;
            dst[off + 3] = 255;
        } else {
            let inv = 255 - a;
            dst[off] = ((rgb.2 as u32 * a + dst[off] as u32 * inv + 127) / 255) as u8;
            dst[off + 1] = ((rgb.1 as u32 * a + dst[off + 1] as u32 * inv + 127) / 255) as u8;
            dst[off + 2] = ((rgb.0 as u32 * a + dst[off + 2] as u32 * inv + 127) / 255) as u8;
            dst[off + 3] = 255;
        }
    };

    const CYAN: (u8, u8, u8) = (0x00, 0xb7, 0xc3);
    const WHITE: (u8, u8, u8) = (255, 255, 255);

    // 1. Cyan tile with 45-degree beveled top-left corner (`lx + ly >= cut`)
    for ly in 0..s {
        for lx in 0..s {
            let sum = lx + ly;
            if sum > cut {
                blend_px(dst, x0 + lx, y0 + ly, CYAN, 255);
            } else if sum == cut {
                blend_px(dst, x0 + lx, y0 + ly, CYAN, 180);
            }
        }
    }

    // 2. Crisp white diagonal shaft from (0.28*s, 0.74*s) to (0.66*s, 0.36*s)
    let sf = s as f32;
    let ax = sf * 0.28;
    let ay = sf * 0.74;
    let bx = sf * 0.66;
    let by = sf * 0.36;
    let half_w = (sf * 0.14).max(1.5) * 0.5;
    let abx = bx - ax;
    let aby = by - ay;
    let ab_len2 = abx * abx + aby * aby;

    // 3. White triangular arrowhead: (0.40, 0.26) -> (0.76, 0.26) -> (0.76, 0.62)
    let hx0 = sf * 0.40;
    let hx1 = sf * 0.76;
    let hy0 = sf * 0.26;
    let hy1 = sf * 0.62;

    for ly in 0..s {
        for lx in 0..s {
            let fx = lx as f32 + 0.5;
            let fy = ly as f32 + 0.5;
            // Inside upper-right triangle: fx <= hx1 && fy >= hy0 && (fx - hx0) >= (fy - hy0)
            let in_head = fx >= hx0 - 0.35
                && fx <= hx1 + 0.35
                && fy >= hy0 - 0.35
                && fy <= hy1 + 0.35
                && (fx - hx0) >= (fy - hy0) - 0.35;
            if in_head {
                blend_px(dst, x0 + lx, y0 + ly, WHITE, 255);
                continue;
            }
            if ab_len2 > 0.0 {
                let t = (((fx - ax) * abx + (fy - ay) * aby) / ab_len2).clamp(0.0, 1.0);
                let px = ax + t * abx;
                let py = ay + t * aby;
                let dist = ((fx - px) * (fx - px) + (fy - py) * (fy - py)).sqrt();
                if dist <= half_w {
                    blend_px(dst, x0 + lx, y0 + ly, WHITE, 255);
                } else if dist < half_w + 0.85 {
                    let aa = ((1.0 - (dist - half_w) / 0.85) * 255.0).round() as u8;
                    blend_px(dst, x0 + lx, y0 + ly, WHITE, aa);
                }
            }
        }
    }
}

/// Reusable scratch mask buffer for alpha-blended 3-pass soft drop shadows + ghost text!
pub struct LabelRasterScratch {
    buf: Vec<u8>,
    /// `(x, y, coverage)` of the inked pixels of the current line.
    ink: Vec<(i32, i32, u8)>,
}

impl LabelRasterScratch {
    pub fn new() -> Self {
        Self { buf: Vec::new(), ink: Vec::new() }
    }

    /// Draw a centered label line with exact Python `view.py` 3-pass `rgba(0,0,0,150)` drop shadow
    /// at device pixel offsets `(1, 1)`, `(2, 2)`, `(0, 2)` and white (or faded ghost) foreground!
    #[allow(clippy::too_many_arguments)]
    pub fn draw_shadowed_line(
        &mut self,
        surface: &mut ShmSurface,
        eng: &mut TextEngine,
        origin_x: i32,
        baseline_y: i32,
        max_clip_x: i32,
        text: &str,
        logical_px: f32,
        scale: f32,
        shadow: bool,
        fg_rgb: (u8, u8, u8),
        fg_alpha: u8,
    ) {
        if text.is_empty() {
            return;
        }
        let layout = eng.layout_line(text, logical_px, scale, FontRole::UiRegular);
        let pad = 4i32;
        let sw = (layout.width_phys + pad * 2).max(1) as u32;
        let asc = layout.ascent_phys.max(1);
        let desc = layout.descent_phys.max(1);
        let sh = (asc + desc + pad * 2).max(1) as u32;
        let need = (sw as usize) * (sh as usize) * 4;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        let scratch = &mut self.buf[..need];
        scratch.fill(0);

        // Rasterize white text onto black scratch -> channel 0 (blue) is exact 0..=255 glyph alpha!
        eng.draw_line_bgra(
            scratch,
            sw,
            sh,
            pad,
            pad + asc,
            sw as i32,
            text,
            logical_px,
            scale,
            FontRole::UiRegular,
            (255, 255, 255),
        );

        let bw = surface.width() as i32;
        let bh = surface.height() as i32;
        let clip_x = max_clip_x.min(bw);
        let dst = surface.pixels_mut();
        let dstride = bw as usize;
        let base_dx = origin_x - pad;
        let base_dy = baseline_y - (pad + asc);

        // Most of the box is empty: find the ink once, then paint only that in every pass.
        self.ink.clear();
        for (sy, row) in scratch.chunks_exact(sw as usize * 4).enumerate() {
            for (sx, px) in row.as_chunks::<4>().0.iter().enumerate() {
                if px[0] != 0 {
                    self.ink.push((sx as i32, sy as i32, px[0]));
                }
            }
        }
        let ink = &self.ink;
        let blit_pass = |dst: &mut [u8], ox: i32, oy: i32, col: (u8, u8, u8), alpha_mul: u32| {
            let dx0 = base_dx + ox;
            let dy0 = base_dy + oy;
            for &(sx, sy, mask) in ink {
                let (px, py) = (dx0 + sx, dy0 + sy);
                if px < 0 || px >= clip_x || py < 0 || py >= bh {
                    continue;
                }
                let a = (u32::from(mask) * alpha_mul + 127) / 255;
                if a == 0 {
                    continue;
                }
                let doff = (py as usize * dstride + px as usize) * 4;
                if a >= 255 {
                    dst[doff] = col.2;
                    dst[doff + 1] = col.1;
                    dst[doff + 2] = col.0;
                    dst[doff + 3] = 255;
                } else {
                    let inv = 255 - a;
                    dst[doff] = ((col.2 as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 1] =
                        ((col.1 as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 2] =
                        ((col.0 as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 3] = 255;
                }
            }
        };

        if shadow {
            for (ox, oy) in [(1, 1), (2, 2), (0, 2)] {
                blit_pass(dst, ox, oy, (0, 0, 0), 150);
            }
        }
        blit_pass(dst, 0, 0, fg_rgb, fg_alpha as u32);
    }
}

const COVER_NAMES: &[&str] = &["cover", "folder", "poster", "front", "thumb", "albumart"];
const FOLDER_SCAN_LOCAL: usize = 2000;
const FOLDER_SCAN_NET: usize = 300;
const FOLDER_SUBDIRS: usize = 4;

fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "webp"
            | "tif"
            | "tiff"
            | "ico"
            | "svg"
            | "heic"
            | "avif"
            | "jfif"
    )
}

pub(crate) fn is_video_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp4"
            | "mov"
            | "mkv"
            | "webm"
            | "avi"
            | "m4v"
            | "flv"
            | "wmv"
            | "mpeg"
            | "mpg"
            | "m2ts"
            | "3gp"
            | "vob"
    )
}

fn ext_of_name(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn natural_cmp(a: &str, b: &str) -> CmpOrdering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < ab.len() && ib < bb.len() {
        let ca = ab[ia];
        let cb = bb[ib];
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let sa = ia;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < bb.len() && bb[ib].is_ascii_digit() {
                ib += 1;
            }
            let na: u128 = a[sa..ia].parse().unwrap_or(0);
            let nb: u128 = b[sb..ib].parse().unwrap_or(0);
            match na.cmp(&nb) {
                CmpOrdering::Equal => {
                    let ord_len = (ia - sa).cmp(&(ib - sb));
                    if ord_len != CmpOrdering::Equal {
                        return ord_len;
                    }
                }
                other => return other,
            }
        } else {
            let la = ca.to_ascii_lowercase();
            let lb = cb.to_ascii_lowercase();
            if la != lb {
                return la.cmp(&lb);
            }
            ia += 1;
            ib += 1;
        }
    }
    ab.len().cmp(&bb.len())
}

fn is_network_mount(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string("/proc/self/mounts") else {
        return false;
    };
    let mut best_len = 0usize;
    let mut best_fs = String::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let _src = parts.next();
        let Some(mp_raw) = parts.next() else {
            continue;
        };
        let Some(fstype) = parts.next() else {
            continue;
        };
        let mp_decoded = mp_raw.replace("\\040", " ");
        let mp = PathBuf::from(mp_decoded);
        if path.starts_with(&mp) && mp.as_os_str().len() >= best_len {
            best_len = mp.as_os_str().len();
            best_fs = fstype.to_string();
        }
    }
    matches!(
        best_fs.as_str(),
        "cifs" | "smb3" | "nfs" | "nfs4" | "fuse.sshfs" | "autofs"
    )
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn file_mtime_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn thumbs_cache_dir() -> PathBuf {
    let dir = paths::xdg_base(XdgKind::Cache)
        .join("nfua")
        .join("desktop")
        .join("thumbs");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn thumb_cache_path(path: &Path, target_px: u32) -> PathBuf {
    let mtime = file_mtime_secs(path);
    let h = fnv1a64(path.to_string_lossy().as_bytes());
    thumbs_cache_dir().join(format!("{h:016x}_{mtime}_{target_px}.png"))
}

/// Cache file of a full-box filmstrip preview `strip_w` px wide (`vid4`: 4:3 strips filling
/// both full cell width and full icon height; older caches are never read again).
fn video_thumb_cache_path(path: &Path, strip_w: u32) -> PathBuf {
    let mtime = file_mtime_secs(path);
    let h = fnv1a64(path.to_string_lossy().as_bytes());
    thumbs_cache_dir().join(format!("vid4_{h:016x}_{mtime}_{strip_w}.png"))
}

/// Raster formats that get a real-pixel desktop preview (`svg` stays a square vector icon).
pub fn is_raster_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff"
    )
}

/// Preview box of a desktop image thumbnail: as wide as the icon cell (minus 6 px each side, never
/// narrower than the square icon) and exactly as tall as the icon. A 152 px cell with 96 px icons
/// gives a 140×96 box, so a 16:9 screenshot renders 140×79 instead of a 96×54 stamp.
pub fn image_thumb_box(cell_w_px: u32, icon_px: u32) -> (u32, u32) {
    (cell_w_px.saturating_sub(12).max(icon_px), icon_px)
}

/// Largest `w × h` with the aspect ratio of `src_w × src_h` that fits `max_w × max_h` (no
/// cropping; at least 1 px each way).
pub fn fit_into_box(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return (1, 1);
    }
    let s = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64);
    let w = ((src_w as f64 * s).round() as u32).clamp(1, max_w);
    let h = ((src_h as f64 * s).round() as u32).clamp(1, max_h);
    (w, h)
}

/// Area-average (box filter) resample of straight RGBA8 `sw × sh` to `dw × dh`: clean
/// downscaling of screenshots without the shimmer of point/bilinear sampling.
fn resample_rgba_area(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let (sw_u, sh_u, dw_u, dh_u) = (sw as usize, sh as usize, dw.max(1) as usize, dh.max(1) as usize);
    let mut out = vec![0u8; dw_u * dh_u * 4];
    if sw_u == 0 || sh_u == 0 || src.len() < sw_u * sh_u * 4 {
        return out;
    }
    for dy in 0..dh_u {
        let y0 = dy * sh_u / dh_u;
        let y1 = ((dy + 1) * sh_u / dh_u).max(y0 + 1).min(sh_u);
        for dx in 0..dw_u {
            let x0 = dx * sw_u / dw_u;
            let x1 = ((dx + 1) * sw_u / dw_u).max(x0 + 1).min(sw_u);
            // Alpha-weighted color so transparent pixels don't darken edges.
            let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for y in y0..y1 {
                let row = y * sw_u;
                for x in x0..x1 {
                    let o = (row + x) * 4;
                    let pa = src[o + 3] as u64;
                    r += src[o] as u64 * pa;
                    g += src[o + 1] as u64 * pa;
                    b += src[o + 2] as u64 * pa;
                    a += pa;
                    n += 1;
                }
            }
            let o = (dy * dw_u + dx) * 4;
            let ha = a / 2;
            if let (Some(cr), Some(cg), Some(cb)) = (
                (r + ha).checked_div(a),
                (g + ha).checked_div(a),
                (b + ha).checked_div(a),
            ) {
                out[o] = cr as u8;
                out[o + 1] = cg as u8;
                out[o + 2] = cb as u8;
            }
            out[o + 3] = ((a + n / 2) / n.max(1)) as u8;
        }
    }
    out
}

/// Decode `path` fitted into `max_w × max_h`: PNG natively (no gdk-pixbuf needed), everything
/// else (and PNGs the native decoder rejects) through gdk-pixbuf.
fn decode_image_thumb_box(path: &Path, ext: &str, max_w: u32, max_h: u32) -> Option<(u32, u32, Vec<u8>)> {
    if ext == "png" {
        if let Some(src) = fs::read(path).ok().and_then(|b| icon_loader::decode_png_bytes_native(&b)) {
            let (w, h) = fit_into_box(src.w, src.h, max_w, max_h);
            let rgba = if (w, h) == (src.w, src.h) {
                src.rgba
            } else {
                resample_rgba_area(&src.rgba, src.w, src.h, w, h)
            };
            return Some((w, h, rgba));
        }
    }
    crate::wallpaper::decode_thumbnail_rgba_box(path, max_w, max_h)
}

/// Cache file of a wide desktop image preview fitted into `max_w × max_h` (`img2`: the box is part
/// of the key, so the old square-fitted thumbnails are never read again).
fn image_thumb_cache_path(path: &Path, max_w: u32, max_h: u32) -> PathBuf {
    let mtime = file_mtime_secs(path);
    let h = fnv1a64(path.to_string_lossy().as_bytes());
    thumbs_cache_dir().join(format!("img2_{h:016x}_{mtime}_{max_w}x{max_h}.png"))
}

/// Decoded wide image previews keyed by cache file (path + mtime + box), `None` = undecodable.
type ImageThumbMap = std::collections::HashMap<PathBuf, Option<Arc<IconPixmap>>>;
static IMAGE_THUMBS: OnceLock<Mutex<ImageThumbMap>> = OnceLock::new();
const IMAGE_THUMBS_MAX: usize = 512;

/// Desktop image preview of `path` fitted (aspect kept, uncropped) into `max_w × max_h`, at its
/// real size: unlike `IconLoader` pixmaps it is not padded into a square canvas, so callers know
/// the exact rendered width/height. Decoded once to the disk cache, then kept in memory.
pub fn load_image_thumb(path: &Path, max_w: u32, max_h: u32) -> Option<Arc<IconPixmap>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !is_raster_image_ext(&ext) || max_w == 0 || max_h == 0 {
        return None;
    }
    let cache_p = image_thumb_cache_path(path, max_w, max_h);
    let map = IMAGE_THUMBS.get_or_init(|| Mutex::new(ImageThumbMap::new()));
    if let Some(hit) = map.lock().ok()?.get(&cache_p) {
        return hit.clone();
    }
    if !cache_p.is_file() {
        if let Some((tw, th, rgba)) = decode_image_thumb_box(path, &ext, max_w, max_h) {
            let _ = write_rgba_png(&cache_p, tw, th, &rgba);
        }
    }
    let pix = fs::read(&cache_p)
        .ok()
        .and_then(|b| icon_loader::decode_png_bytes_native(&b))
        .filter(|p| p.w > 0 && p.h > 0 && p.w <= max_w.max(16) && p.h <= max_h.max(16))
        .map(Arc::new);
    let mut m = map.lock().ok()?;
    if m.len() >= IMAGE_THUMBS_MAX {
        m.clear();
    }
    m.insert(cache_p, pix.clone());
    pix
}

/// Blit `icon` at its real size with its top-left at `(x, y)`, plus a 1 px translucent white
/// hairline just outside it so dark previews stay distinct on dark wallpapers.
pub fn blit_image_thumb_framed(surface: &mut ShmSurface, x: i32, y: i32, icon: &IconPixmap, opacity: u8) {
    if icon.w == 0 || icon.h == 0 || opacity == 0 {
        return;
    }
    let (w, h) = (icon.w as i32, icon.h as i32);
    // `blit_icon_centered_alpha` centers in a `box_sz` square; an exact-fit box makes it a plain blit.
    let side = w.max(h);
    blit_icon_centered_alpha(surface, x - (side - w) / 2, y - (side - h) / 2, side, icon, opacity);
    let a = ((IMAGE_FRAME_ALPHA as u32 * opacity as u32 + 127) / 255) as u8;
    let white = (255, 255, 255);
    blend_fill(surface, x - 1, y - 1, w + 2, 1, white, a);
    blend_fill(surface, x - 1, y + h, w + 2, 1, white, a);
    blend_fill(surface, x - 1, y, 1, h, white, a);
    blend_fill(surface, x + w, y, 1, h, white, a);
}

/// Alpha of the image-preview hairline frame (`rgba(255,255,255,48)`).
pub const IMAGE_FRAME_ALPHA: u8 = 48;

fn folder_preview_cache_path(dir: &Path, folder_style: &str, target_px: u32) -> (PathBuf, u64) {
    let mtime = file_mtime_secs(dir);
    let h = fnv1a64(dir.to_string_lossy().as_bytes());
    let style = if folder_style == "esports" {
        "esports"
    } else {
        "classic"
    };
    let p = thumbs_cache_dir().join(format!("folder_v1_{h:016x}_{mtime}_{style}_{target_px}.png"));
    (p, mtime)
}

fn write_rgba_png(out_path: &Path, w: u32, h: u32, rgba: &[u8]) -> bool {
    if w == 0 || h == 0 || rgba.len() < (w as usize) * (h as usize) * 4 {
        return false;
    }
    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = out_path.with_extension(format!("png.tmp.{}.{seq}", std::process::id()));
    let Ok(f) = fs::File::create(&tmp) else {
        return false;
    };
    let bw = std::io::BufWriter::new(f);
    let mut enc = png::Encoder::new(bw, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let Ok(mut writer) = enc.write_header() else {
        let _ = fs::remove_file(&tmp);
        return false;
    };
    if writer.write_image_data(rgba).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    drop(writer);
    if fs::rename(&tmp, out_path).is_ok() {
        true
    } else {
        let _ = fs::remove_file(&tmp);
        false
    }
}

/// Scan a folder for up to `max_pics` representative media files (cover/folder/poster first,
/// newest images next, largest non-sample video fallback, 1-level subfolder fallback; skips
/// hidden files and symlinks).
pub fn scan_folder_media_paths(dir: &Path, max_pics: usize) -> Vec<PathBuf> {
    scan_folder_media_inner(dir, max_pics, 1)
}

fn scan_folder_media_inner(dir: &Path, max_pics: usize, depth: usize) -> Vec<PathBuf> {
    if max_pics == 0 {
        return Vec::new();
    }
    let net = is_network_mount(dir);
    let cap = if net {
        FOLDER_SCAN_NET
    } else {
        FOLDER_SCAN_LOCAL
    };
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut covers: Vec<PathBuf> = Vec::new();
    let mut images: Vec<((i64, i64), String, PathBuf)> = Vec::new();
    let mut videos: Vec<(u64, PathBuf)> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();

    for ent in rd.flatten().take(cap) {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = ent.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let p = ent.path();
        if ft.is_dir() {
            if depth > 0 {
                subdirs.push(p);
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let ext = ext_of_name(&name);
        if is_image_ext(&ext) {
            let stem = name
                .rsplit_once('.')
                .map(|(s, _)| s.to_ascii_lowercase())
                .unwrap_or_default();
            if COVER_NAMES.contains(&stem.as_str()) {
                covers.push(p);
            } else {
                let mt = if net {
                    (0, 0)
                } else {
                    ent.metadata()
                        .map(|m| (m.mtime(), m.mtime_nsec()))
                        .unwrap_or((0, 0))
                };
                images.push((mt, name, p));
            }
        } else if is_video_ext(&ext) && !name.to_ascii_lowercase().contains("sample") {
            let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
            videos.push((sz, p));
        }
    }

    covers.sort();
    if net {
        images.sort_by(|a, b| natural_cmp(&a.1, &b.1).then_with(|| a.2.cmp(&b.2)));
    } else {
        images.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| natural_cmp(&a.1, &b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
    }

    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(c) = covers.into_iter().next() {
        out.push(c);
    }
    for (_, _, p) in images {
        if out.len() >= max_pics {
            break;
        }
        out.push(p);
    }
    if out.is_empty() && !videos.is_empty() {
        videos.sort_by_key(|(sz, _)| std::cmp::Reverse(*sz));
        if let Some((_, vp)) = videos.into_iter().next() {
            out.push(vp);
        }
    }
    if out.is_empty() && depth > 0 {
        subdirs.sort_by(|a, b| {
            let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
            natural_cmp(na, nb)
        });
        for sd in subdirs.into_iter().take(FOLDER_SUBDIRS) {
            let found = scan_folder_media_inner(&sd, 1, depth - 1);
            if !found.is_empty() {
                out.extend(found);
                break;
            }
        }
    }
    out.truncate(max_pics);
    out
}

/// Composite up to 3 content thumbnails onto the front face of a folder icon (1:1 parity
/// with Explorer's `compose_folder_preview`):
/// - Expands front flap color up to `8.0u` (preserving folder tab & corners)
/// - Stacks 1..=3 rounded (`classic`) or chamfered (`esports`) cards peeking up-and-right
/// - Bilinear aspect-fill scaling with crisp antialiased clip edges + subtle card rim border.
pub fn compose_folder_preview(
    base: &IconPixmap,
    pics: &[IconPixmap],
    folder_set: &str,
) -> IconPixmap {
    let mut out = base.clone();
    let n = pics.len().min(3);
    if n == 0 || out.w < 16 || out.h < 16 {
        return out;
    }
    let w = out.w as usize;
    let h = out.h as usize;
    let s = out.w.min(out.h) as f32;
    let u = s / 32.0;

    // 1. Sample front-panel fill color at (16u, 20u) and expand front panel upward to 8.0u
    let sx = ((16.0 * u).round() as usize).min(w - 1);
    let sy = ((20.0 * u).round() as usize).min(h - 1);
    let sidx = (sy * w + sx) * 4;
    let front_r = out.rgba[sidx];
    let front_g = out.rgba[sidx + 1];
    let front_b = out.rgba[sidx + 2];
    let front_a = out.rgba[sidx + 3];
    if front_a > 40 {
        let y0 = (8.0 * u).floor().max(0.0) as usize;
        let y1 = (11.0 * u).ceil().min(h as f32) as usize;
        for y in y0..y1 {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                if out.rgba[idx + 3] > 20 {
                    out.rgba[idx] = front_r;
                    out.rgba[idx + 1] = front_g;
                    out.rgba[idx + 2] = front_b;
                }
            }
        }
    }

    // 2. Stack up to 3 cards inside the front face (back-most up & right, front-most bottom & left)
    let face_x = 3.1 * u;
    let face_y = 9.1 * u;
    let face_w = 25.8 * u;
    let face_h = 17.8 * u;
    let step = 1.1 * u;
    let card_w = (face_w - (n - 1) as f32 * step).max(4.0);
    let card_h = (face_h - (n - 1) as f32 * step).max(4.0);
    let classic = folder_set != "esports";
    let corner_r = 1.0 * u;
    let cut_c = 1.6 * u;
    let border_w = (s / 256.0).clamp(1.0, 2.2);

    for i in (0..n).rev() {
        let card_x = face_x + (i as f32) * step;
        let card_y = face_y + ((n - 1 - i) as f32) * step;
        let img = &pics[i];
        if img.w == 0 || img.h == 0 {
            continue;
        }
        let scale_fill = (card_w / img.w as f32).max(card_h / img.h as f32);
        let scaled_w = img.w as f32 * scale_fill;
        let scaled_h = img.h as f32 * scale_fill;
        let off_x = card_x - (scaled_w - card_w) * 0.5;
        let off_y = card_y - (scaled_h - card_h) * 0.35;

        let x0 = (card_x.floor() as i32 - 1).max(0) as usize;
        let y0 = (card_y.floor() as i32 - 1).max(0) as usize;
        let x1 = ((card_x + card_w).ceil() as i32 + 1).min(w as i32) as usize;
        let y1 = ((card_y + card_h).ceil() as i32 + 1).min(h as i32) as usize;

        for py in y0..y1 {
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let sdf = if classic {
                    rounded_rect_sdf(fx, fy, card_x, card_y, card_w, card_h, corner_r)
                } else {
                    chamfer_rect_sdf(fx, fy, card_x, card_y, card_w, card_h, cut_c)
                };
                if sdf > 0.75 {
                    continue;
                }
                let cov = (0.5 - sdf).clamp(0.0, 1.0);
                if cov <= 0.001 {
                    continue;
                }

                let u_src = ((fx - off_x) / scale_fill).clamp(0.0, (img.w - 1) as f32);
                let v_src = ((fy - off_y) / scale_fill).clamp(0.0, (img.h - 1) as f32);
                let (mut sr, mut sg, mut sb, sa) = sample_bilinear(img, u_src, v_src);

                if sdf > -border_w {
                    let ba = 0.32_f32;
                    sr = (sr as f32 * (1.0 - ba)) as u8;
                    sg = (sg as f32 * (1.0 - ba)) as u8;
                    sb = (sb as f32 * (1.0 - ba)) as u8;
                }

                let eff_a = (sa as f32 / 255.0) * cov;
                let idx = (py * w + px) * 4;
                let dr = out.rgba[idx] as f32;
                let dg = out.rgba[idx + 1] as f32;
                let db = out.rgba[idx + 2] as f32;
                let da = out.rgba[idx + 3] as f32 / 255.0;
                let out_a = eff_a + da * (1.0 - eff_a);
                if out_a > 0.001 {
                    out.rgba[idx] = ((sr as f32 * eff_a + dr * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 1] = ((sg as f32 * eff_a + dg * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 2] = ((sb as f32 * eff_a + db * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    out
}

fn rounded_rect_sdf(px: f32, py: f32, rx: f32, ry: f32, rw: f32, rh: f32, rad: f32) -> f32 {
    let r = rad.min(rw * 0.5).min(rh * 0.5);
    let cx = rx + rw * 0.5;
    let cy = ry + rh * 0.5;
    let qx = (px - cx).abs() - (rw * 0.5 - r);
    let qy = (py - cy).abs() - (rh * 0.5 - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

fn chamfer_rect_sdf(px: f32, py: f32, rx: f32, ry: f32, rw: f32, rh: f32, cut: f32) -> f32 {
    let box_d = (rx - px)
        .max(px - (rx + rw))
        .max(ry - py)
        .max(py - (ry + rh));
    let diag = ((px - (rx + rw)) + (py - (ry + rh)) + cut) * std::f32::consts::FRAC_1_SQRT_2;
    box_d.max(diag)
}

fn sample_bilinear(img: &IconPixmap, u: f32, v: f32) -> (u8, u8, u8, u8) {
    let x0 = u.floor() as u32;
    let y0 = v.floor() as u32;
    let x1 = (x0 + 1).min(img.w - 1);
    let y1 = (y0 + 1).min(img.h - 1);
    let fx = u - x0 as f32;
    let fy = v - y0 as f32;
    let at = |x: u32, y: u32| -> [f32; 4] {
        let i = ((y * img.w + x) * 4) as usize;
        [
            img.rgba[i] as f32,
            img.rgba[i + 1] as f32,
            img.rgba[i + 2] as f32,
            img.rgba[i + 3] as f32,
        ]
    };
    let c00 = at(x0, y0);
    let c10 = at(x1, y0);
    let c01 = at(x0, y1);
    let c11 = at(x1, y1);
    let mut out = [0u8; 4];
    for k in 0..4 {
        let top = c00[k] * (1.0 - fx) + c10[k] * fx;
        let bot = c01[k] * (1.0 - fx) + c11[k] * fx;
        out[k] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
    }
    (out[0], out[1], out[2], out[3])
}

/// Synthesize a crisp classic yellow folder icon at `sz × sz` when no pack PNG is found.
pub fn synthesize_folder_base(sz: u32) -> IconPixmap {
    let s = sz.max(16);
    let mut rgba = vec![0u8; (s as usize) * (s as usize) * 4];
    let u = s as f32 / 32.0;
    for y in 0..s {
        for x in 0..s {
            let fx = x as f32 / u;
            let fy = y as f32 / u;
            let in_tab = (2.0..=13.5).contains(&fx) && (4.5..=8.5).contains(&fy);
            let in_back = (2.0..=30.0).contains(&fx) && (7.5..=28.0).contains(&fy);
            let in_front = (2.0..=30.0).contains(&fx) && (10.5..=28.0).contains(&fy);
            if !in_tab && !in_back {
                continue;
            }
            let idx = ((y * s + x) * 4) as usize;
            let (r, g, b) = if in_front {
                if fy < 11.4 {
                    (255, 224, 118)
                } else {
                    (246, 200, 74)
                }
            } else {
                (218, 165, 38)
            };
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    IconPixmap { w: s, h: s, rgba }
}

fn empty_folder_cache() -> &'static Mutex<HashSet<(PathBuf, u64)>> {
    static EMPTY_FOLDER_CACHE: OnceLock<Mutex<HashSet<(PathBuf, u64)>>> = OnceLock::new();
    EMPTY_FOLDER_CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn is_known_empty_folder(dir: &Path, dir_mtime: u64) -> bool {
    empty_folder_cache()
        .lock()
        .map(|g| g.contains(&(dir.to_path_buf(), dir_mtime)))
        .unwrap_or(false)
}

fn mark_empty_folder(dir: PathBuf, dir_mtime: u64) {
    if let Ok(mut g) = empty_folder_cache().lock() {
        if g.len() >= 1024 {
            g.clear();
        }
        g.insert((dir, dir_mtime));
    }
}

fn frame_luma_stats(pix: &IconPixmap) -> (f32, u8) {
    let (pixels, _) = pix.rgba.as_chunks::<4>();
    let mut min_y = u8::MAX;
    let mut max_y = 0u8;
    let mut sum_y: u64 = 0;
    let mut count: u64 = 0;
    for &[r, g, b, _] in pixels.iter().step_by(4) {
        let y = ((77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8) as u8;
        min_y = min_y.min(y);
        max_y = max_y.max(y);
        sum_y += y as u64;
        count += 1;
    }
    if count == 0 {
        return (0.0, 0);
    }
    (sum_y as f32 / count as f32, max_y.saturating_sub(min_y))
}

fn frame_is_mostly_dark_or_flat(pix: &IconPixmap) -> bool {
    let (mean_y, range_y) = frame_luma_stats(pix);
    mean_y < 14.0 || range_y < 18
}

fn decode_ffmpeg_frame(src: &Path, sz: u32, vf: &str) -> Option<IconPixmap> {
    ffmpeg_best_video_frame(src, vf, |b| icon_loader::decode_png_bytes(b, sz))
}

fn ffmpeg_best_video_frame(
    src: &Path,
    vf: &str,
    decode: impl Fn(&[u8]) -> Option<IconPixmap>,
) -> Option<IconPixmap> {
    const SEEKS: &[&str] = &[
        "00:01:00",
        "00:03:00",
        "00:00:15",
        "00:00:03",
        "00:00:01",
        "00:00:00",
    ];
    let mut best: Option<((u8, u32), IconPixmap)> = None;
    for &seek in SEEKS {
        let Some(bytes) = ffmpeg_frame_png_at(src, vf, seek) else {
            continue;
        };
        let Some(pix) = decode(&bytes) else {
            continue;
        };
        if !frame_is_mostly_dark_or_flat(&pix) {
            return Some(pix);
        }
        let (mean_y, range_y) = frame_luma_stats(&pix);
        let score = (range_y, mean_y as u32);
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, pix));
        }
    }
    best.map(|(_, pix)| pix)
}

/// One frame of `src` at `seek` through the filter `vf`, as PNG bytes.
/// Verifies `src` is a regular file (never blocking on FIFOs/devices) and enforces a strict timeout.
fn ffmpeg_frame_png_at(src: &Path, vf: &str, seek: &str) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::time::{Duration, Instant};

    // Guard against FIFOs, sockets, and devices before spawning ffmpeg.
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(src)
        .ok()?;
    if !f.metadata().ok()?.file_type().is_file() {
        return None;
    }
    drop(f);

    const MAX_THUMB_BYTES: usize = 16 * 1024 * 1024;
    const FFMPEG_TIMEOUT: Duration = Duration::from_secs(5);

    let run_ffmpeg = |seek: &str| -> Option<Vec<u8>> {
        let mut child = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-nostdin",
                "-protocol_whitelist",
                "file",
                "-ss",
                seek,
                "-i",
            ])
            .arg(src)
            .args([
                "-frames:v",
                "1",
                "-vf",
                vf,
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take()?;
        let fd = stdout.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        let deadline = Instant::now() + FFMPEG_TIMEOUT;
        let mut out = Vec::new();
        let mut buf = [0u8; 32 * 1024];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out.len() + n > MAX_THUMB_BYTES {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        let ok = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.success(),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
            }
        };
        if !ok || out.is_empty() {
            return None;
        }
        Some(out)
    };
    run_ffmpeg(seek)
}

fn decode_folder_media_thumb(path: &Path, decode_px: u32) -> Option<IconPixmap> {
    let sz = decode_px.clamp(64, 256);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if is_image_ext(&ext) {
        if ext != "svg" {
            if let Some((w, h, rgba)) = crate::wallpaper::decode_thumbnail_rgba(path, sz) {
                return Some(IconPixmap { w, h, rgba });
            }
        }
        if matches!(ext.as_str(), "png" | "svg") {
            return icon_loader::decode_icon_file(path, sz);
        }
        None
    } else if is_video_ext(&ext) {
        let vf = format!("scale={sz}:{sz}:force_original_aspect_ratio=decrease");
        decode_ffmpeg_frame(path, sz, &vf)
    } else {
        None
    }
}

enum ThumbJob {
    Video {
        src: PathBuf,
        out_path: PathBuf,
        /// Width of the widescreen filmstrip strip; its height follows from it.
        strip_w: u32,
    },
    Folder {
        dir: PathBuf,
        dir_mtime: u64,
        out_path: PathBuf,
        folder_style: String,
        target_px: u32,
        base_pack: Option<PathBuf>,
    },
}

fn run_thumb_job(job: ThumbJob) {
    let _pending = PendingThumbGuard;
    match job {
        ThumbJob::Video { src, out_path, strip_w } => {
            let g = filmstrip::geometry_for_width(strip_w);
            let vf = filmstrip::ffmpeg_frame_vf(&g);
            // Decoded at its own 16:9 size: a fit-into-square decode would pad it.
            let frame = ffmpeg_best_video_frame(&src, &vf, icon_loader::decode_png_bytes_native);
            if let Some(frame) = frame {
                let pix = filmstrip::compose(&frame, &g);
                if write_rgba_png(&out_path, pix.w, pix.h, &pix.rgba) {
                    notify_thumb_ready();
                }
            }
        }
        ThumbJob::Folder {
            dir,
            dir_mtime,
            out_path,
            folder_style,
            target_px,
            base_pack,
        } => {
            let sz = target_px.clamp(32, 512);
            let media_paths = scan_folder_media_paths(&dir, 3);
            if media_paths.is_empty() {
                mark_empty_folder(dir, dir_mtime);
                return;
            }
            let decode_sz = sz.clamp(128, 256);
            let mut pics: Vec<IconPixmap> = Vec::with_capacity(media_paths.len());
            for mp in media_paths {
                if let Some(p) = decode_folder_media_thumb(&mp, decode_sz) {
                    pics.push(p);
                }
            }
            if pics.is_empty() {
                mark_empty_folder(dir, dir_mtime);
                return;
            }
            let base = base_pack
                .as_deref()
                .and_then(|p| icon_loader::decode_icon_file(p, sz))
                .unwrap_or_else(|| synthesize_folder_base(sz));
            let comp = compose_folder_preview(&base, &pics, &folder_style);
            if write_rgba_png(&out_path, comp.w, comp.h, &comp.rgba) {
                notify_thumb_ready();
            }
        }
    }
}

fn enqueue_thumb_job(out_path: &Path, job: ThumbJob) {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let set = IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock() {
        if guard.len() >= 2048 {
            guard.clear();
        }
        if !guard.insert(out_path.to_path_buf()) {
            return;
        }
    }

    static POOL_TX: OnceLock<mpsc::Sender<ThumbJob>> = OnceLock::new();
    let tx = POOL_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ThumbJob>();
        let shared_rx = Arc::new(Mutex::new(rx));
        for wi in 0..2 {
            let rx_c = Arc::clone(&shared_rx);
            let _ = std::thread::Builder::new()
                .name(format!("nfua-desktop-thumb-{wi}"))
                .spawn(move || loop {
                    let job = {
                        let Ok(guard) = rx_c.lock() else {
                            break;
                        };
                        match guard.recv() {
                            Ok(j) => j,
                            Err(_) => break,
                        }
                    };
                    run_thumb_job(job);
                });
        }
        tx
    });

    PENDING_THUMB_JOBS.fetch_add(1, Ordering::Relaxed);
    if tx.send(job).is_err() {
        PENDING_THUMB_JOBS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn ensure_video_thumb_async(path: &Path, out_path: PathBuf, strip_w: u32) {
    let key = out_path.clone();
    enqueue_thumb_job(
        &key,
        ThumbJob::Video {
            src: path.to_path_buf(),
            out_path,
            strip_w,
        },
    );
}

fn ensure_folder_preview_async(
    dir: &Path,
    dir_mtime: u64,
    out_path: PathBuf,
    folder_style: &str,
    target_px: u32,
    base_pack: Option<PathBuf>,
) {
    let key = out_path.clone();
    enqueue_thumb_job(
        &key,
        ThumbJob::Folder {
            dir: dir.to_path_buf(),
            dir_mtime,
            out_path,
            folder_style: folder_style.to_string(),
            target_px,
            base_pack,
        },
    );
}

/// Resolve and load an icon into `IconLoader` (Explorer PNG pack first for built-ins/files/folders,
/// `.desktop` `Icon=` via `IconLoader` first for launchers, then fallback pack).
#[allow(clippy::too_many_arguments)]
pub fn load_desktop_icon<'a>(
    icons: &'a mut IconLoader,
    explorer_icons: Option<&Path>,
    folder_style: &str,
    trash_full: bool,
    thumbnails: bool,
    is_special: Option<&str>,
    is_dir: bool,
    launcher_icon: Option<&str>,
    launcher_is_link: bool,
    path: Option<&Path>,
    target_px: u32,
) -> Option<&'a IconPixmap> {
    load_desktop_icon_ex(
        icons,
        explorer_icons,
        folder_style,
        trash_full,
        thumbnails,
        is_special,
        is_dir,
        launcher_icon,
        launcher_is_link,
        path,
        target_px,
        None,
    )
}

/// `load_desktop_icon` with the width a video filmstrip preview may take: the grid passes the
/// full icon-cell width (see `filmstrip::strip_width_for_cell`), so a 16:9 frame is not cramped
/// into the square icon box. Every other icon ignores it.
#[allow(clippy::too_many_arguments)]
pub fn load_desktop_icon_ex<'a>(
    icons: &'a mut IconLoader,
    explorer_icons: Option<&Path>,
    folder_style: &str,
    trash_full: bool,
    thumbnails: bool,
    is_special: Option<&str>,
    is_dir: bool,
    launcher_icon: Option<&str>,
    launcher_is_link: bool,
    path: Option<&Path>,
    target_px: u32,
    video_strip_w: Option<u32>,
) -> Option<&'a IconPixmap> {
    if let Some(sp) = is_special {
        let stem = match sp {
            "::pc" => "this_pc",
            "::home" => "home",
            "::trash" => if trash_full { "trash_full" } else { "trash_empty" },
            "::network" => "network",
            "::control_panel" => "control_panel",
            _ => "folder",
        };
        if let Some(pack_p) = resolve_explorer_pack_icon(explorer_icons, folder_style, stem, target_px) {
            if let Some(s) = pack_p.to_str() {
                if icons.load(s, target_px).is_some() {
                    return icons.load(s, target_px);
                }
            }
        }
        let fallback = match sp {
            "::pc" => "nfua-explorer-this-pc",
            "::home" => "user-home",
            "::trash" => if trash_full { "user-trash-full" } else { "user-trash" },
            "::network" => "network-workgroup",
            "::control_panel" => "nfua-settings-control",
            _ => "folder",
        };
        return icons.load(fallback, target_px);
    }

    if let Some(lic) = launcher_icon {
        if !lic.is_empty() && icons.load(lic, target_px).is_some() {
            return icons.load(lic, target_px);
        }
        // Try stripping extension if theme icon had one
        if let Some((stem, _)) = lic.rsplit_once('.') {
            if !stem.is_empty() && !lic.starts_with('/') && icons.load(stem, target_px).is_some() {
                return icons.load(stem, target_px);
            }
        }
        let fb_stem = if launcher_is_link { "file" } else { "file_exe" };
        if let Some(pack_p) = resolve_explorer_pack_icon(explorer_icons, folder_style, fb_stem, target_px) {
            if let Some(s) = pack_p.to_str() {
                return icons.load(s, target_px);
            }
        }
        return None;
    }

    if is_dir {
        if thumbnails && explorer_folder_previews_enabled() {
            if let Some(dir) = path {
                let norm_style = if folder_style == "esports" {
                    "esports"
                } else {
                    "classic"
                };
                let (cache_p, dir_mtime) = folder_preview_cache_path(dir, norm_style, target_px);
                if cache_p.is_file() {
                    if let Some(s) = cache_p.to_str() {
                        if icons.load(s, target_px).is_some() {
                            return icons.load(s, target_px);
                        }
                    }
                } else if !is_known_empty_folder(dir, dir_mtime) {
                    let base_pack =
                        resolve_explorer_pack_icon(explorer_icons, norm_style, "folder", target_px);
                    ensure_folder_preview_async(
                        dir,
                        dir_mtime,
                        cache_p,
                        norm_style,
                        target_px,
                        base_pack,
                    );
                }
            }
        }
        if let Some(pack_p) = resolve_explorer_pack_icon(explorer_icons, folder_style, "folder", target_px) {
            if let Some(s) = pack_p.to_str() {
                return icons.load(s, target_px);
            }
        }
        return icons.load("folder", target_px);
    }

    if let Some(p) = path {
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if thumbnails {
            if matches!(ext.as_str(), "png" | "svg") {
                if let Some(s) = p.to_str() {
                    if icons.load(s, target_px).is_some() {
                        return icons.load(s, target_px);
                    }
                }
            } else if matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff"
            ) {
                let cache_p = thumb_cache_path(p, target_px);
                if !cache_p.is_file() {
                    if let Some((tw, th, rgba)) =
                        crate::wallpaper::decode_thumbnail_rgba(p, target_px)
                    {
                        let _ = write_rgba_png(&cache_p, tw, th, &rgba);
                    }
                }
                if cache_p.is_file() {
                    if let Some(s) = cache_p.to_str() {
                        if icons.load(s, target_px).is_some() {
                            return icons.load(s, target_px);
                        }
                    }
                }
            } else if is_video_ext(&ext) {
                // Widescreen filmstrip: as wide as the caller allows (the whole icon cell on the
                // desktop grid), else as wide as the square icon box.
                let strip_w = filmstrip::geometry_for_width(video_strip_w.unwrap_or(target_px)).w;
                let cache_p = video_thumb_cache_path(p, strip_w);
                if cache_p.is_file() {
                    if let Some(s) = cache_p.to_str() {
                        // Loaded at its own width: the fit-into-square decode keeps it 1:1.
                        if icons.load(s, strip_w).is_some() {
                            return icons.load(s, strip_w);
                        }
                    }
                } else {
                    ensure_video_thumb_async(p, cache_p, strip_w);
                }
            }
        }
        let stem = file_pack_stem(p);
        if stem == "file" {
            let media_theme = match ext.as_str() {
                e if is_video_ext(e) => Some("video-x-generic"),
                "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif" | "svg" | "tif" | "tiff" | "ico" => {
                    Some("image-x-generic")
                }
                "mp3" | "wav" | "flac" | "ogg" | "opus" | "m4a" | "aac" | "wma" => {
                    Some("audio-x-generic")
                }
                _ => None,
            };
            if let Some(mt) = media_theme {
                if icons.load(mt, target_px).is_some() {
                    return icons.load(mt, target_px);
                }
            }
        }
        if let Some(pack_p) = resolve_explorer_pack_icon(explorer_icons, folder_style, stem, target_px) {
            if let Some(s) = pack_p.to_str() {
                return icons.load(s, target_px);
            }
        }
    }
    icons.load("text-x-generic", target_px)
}

/// Pure-Rust vector fallback glyph (only used when neither Explorer pack nor XDG icons exist).
pub fn draw_fallback_glyph(
    surface: &mut ShmSurface,
    is_special: Option<&str>,
    is_dir: bool,
    is_launcher: bool,
    x: i32,
    y: i32,
    sz: i32,
) {
    let p = |frac: f32| ((sz as f32) * frac).round() as i32;
    if is_special == Some("::pc") {
        surface.fill_rect(x + p(0.08), y + p(0.12), p(0.84), p(0.58), (38, 44, 54));
        surface.stroke_rect(x + p(0.08), y + p(0.12), p(0.84), p(0.58), (sz / 24).max(2), (160, 178, 198));
        surface.fill_rect(x + p(0.14), y + p(0.18), p(0.72), p(0.46), (24, 128, 218));
        surface.fill_rect(x + p(0.42), y + p(0.70), p(0.16), p(0.12), (140, 152, 168));
        surface.fill_rect(x + p(0.28), y + p(0.82), p(0.44), p(0.08), (168, 180, 196));
    } else if is_special == Some("::trash") {
        surface.fill_rect(x + p(0.18), y + p(0.16), p(0.64), p(0.10), (176, 186, 198));
        surface.fill_rect(x + p(0.38), y + p(0.08), p(0.24), p(0.08), (150, 162, 174));
        surface.fill_rect(x + p(0.22), y + p(0.28), p(0.56), p(0.60), (206, 214, 224));
        surface.stroke_rect(x + p(0.22), y + p(0.28), p(0.56), p(0.60), (sz / 28).max(1), (124, 134, 146));
    } else if is_special == Some("::network") {
        surface.fill_rect(x + p(0.18), y + p(0.14), p(0.64), p(0.46), (24, 128, 218));
        surface.stroke_rect(x + p(0.18), y + p(0.14), p(0.64), p(0.46), (sz / 24).max(2), (160, 198, 232));
        surface.fill_rect(x + p(0.46), y + p(0.60), p(0.08), p(0.18), (160, 178, 198));
        surface.fill_rect(x + p(0.14), y + p(0.76), p(0.72), p(0.08), (160, 178, 198));
    } else if is_special == Some("::control_panel") {
        surface.fill_rect(x + p(0.10), y + p(0.16), p(0.80), p(0.68), (52, 64, 78));
        surface.stroke_rect(x + p(0.10), y + p(0.16), p(0.80), p(0.68), (sz / 24).max(2), (160, 178, 198));
        surface.fill_rect(x + p(0.20), y + p(0.32), p(0.60), p(0.08), (24, 148, 238));
        surface.fill_rect(x + p(0.20), y + p(0.54), p(0.60), p(0.08), (210, 220, 230));
    } else if is_special == Some("::home") || is_dir {
        surface.fill_rect(x + p(0.08), y + p(0.18), p(0.36), p(0.14), (214, 162, 36));
        surface.fill_rect(x + p(0.08), y + p(0.28), p(0.84), p(0.56), (244, 198, 72));
        surface.stroke_rect(x + p(0.08), y + p(0.28), p(0.84), p(0.56), (sz / 32).max(1), (186, 136, 20));
    } else if is_launcher {
        surface.fill_rect(x + p(0.12), y + p(0.12), p(0.76), p(0.76), (0, 120, 215));
        surface.stroke_rect(x + p(0.12), y + p(0.12), p(0.76), p(0.76), (sz / 24).max(2), (108, 192, 255));
        surface.fill_rect(x + p(0.32), y + p(0.32), p(0.36), p(0.36), (255, 255, 255));
    } else {
        surface.fill_rect(x + p(0.18), y + p(0.10), p(0.64), p(0.80), (242, 245, 248));
        surface.stroke_rect(x + p(0.18), y + p(0.10), p(0.64), p(0.80), (sz / 28).max(1), (140, 150, 162));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn solid_pixmap(w: u32, h: u32, r: u8, g: u8, b: u8) -> IconPixmap {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
        IconPixmap { w, h, rgba }
    }

    #[test]
    fn test_compose_folder_preview_produces_peeking_pixels() {
        let base = synthesize_folder_base(96);
        let pics = vec![
            solid_pixmap(64, 64, 24, 140, 240),
            solid_pixmap(64, 64, 235, 75, 45),
        ];

        let classic = compose_folder_preview(&base, &pics, "classic");
        let esports = compose_folder_preview(&base, &pics, "esports");
        assert_eq!((classic.w, classic.h), (96, 96));
        assert_eq!((esports.w, esports.h), (96, 96));
        assert_ne!(classic.rgba, base.rgba, "folder preview must differ from plain folder");
        assert_ne!(esports.rgba, base.rgba, "esports folder preview must differ from plain folder");
        assert_ne!(classic.rgba, esports.rgba, "classic rounded vs esports chamfered must differ");

        // Front-most card (pics[0] = blue) should be visible inside the folder face
        let cx = (classic.w as usize) / 2 - 4;
        let cy = (classic.h as usize) * 62 / 100;
        let idx = (cy * classic.w as usize + cx) * 4;
        assert!(
            classic.rgba[idx + 2] > 180 && classic.rgba[idx] < 80,
            "expected blue peeking cover thumbnail at ({cx},{cy}), got rgba=({},{},{},{})",
            classic.rgba[idx],
            classic.rgba[idx + 1],
            classic.rgba[idx + 2],
            classic.rgba[idx + 3]
        );
    }

    #[test]
    fn test_wide_image_thumb_box_fits_without_cropping() {
        // 200% desktop: 152 px cell, 96 px icons -> 140x96 preview box.
        let (bw, bh) = image_thumb_box(152, 96);
        assert_eq!((bw, bh), (140, 96));
        let (fw, fh) = fit_into_box(1920, 1080, bw, bh);
        assert_eq!((fw, fh), (140, 79), "16:9 fills the width");
        assert_eq!(fit_into_box(1080, 1920, bw, bh), (54, 96), "9:16 keeps full height");
        assert_eq!(fit_into_box(512, 512, bw, bh), (96, 96), "1:1 stays square");
        // 140x79 vs the old 96x54 stamp: more than double the area.
        assert!(fw * fh > 2 * 96 * 54);
        // Never narrower than the square icon, even in a cramped cell.
        assert_eq!(image_thumb_box(80, 96), (96, 96));
        assert_eq!(fit_into_box(0, 10, 140, 96), (1, 1));
    }

    #[test]
    fn test_image_thumb_cache_key_includes_box_and_skips_old_square_cache() {
        let p = Path::new("/tmp/nonexistent-shot.jpg");
        let a = image_thumb_cache_path(p, 140, 96);
        assert_ne!(a, image_thumb_cache_path(p, 96, 96));
        assert_ne!(a, thumb_cache_path(p, 96));
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("img2_") && name.ends_with("_140x96.png"), "{name}");
    }

    #[test]
    fn test_png_image_thumb_decodes_to_wide_box_with_exact_aspect() {
        let base = std::env::temp_dir().join(format!(
            "nfua-desktop-img-thumb-{}-{}",
            std::process::id(),
            TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        for (name, sw, sh, want) in [
            ("wide.png", 320u32, 180u32, (140u32, 79u32)),
            ("tall.png", 180, 320, (54, 96)),
            ("square.png", 200, 200, (96, 96)),
        ] {
            let p = base.join(name);
            let rgba: Vec<u8> = (0..sw * sh).flat_map(|_| [20u8, 40, 200, 255]).collect();
            assert!(write_rgba_png(&p, sw, sh, &rgba));
            let (w, h, px) = decode_image_thumb_box(&p, "png", 140, 96).expect("decode");
            assert_eq!((w, h), want, "{name}");
            assert_eq!(px.len(), (w * h * 4) as usize);
            // Uniform color survives the area resample (no cropping, no edge darkening).
            assert_eq!(&px[..4], &[20, 40, 200, 255]);
            assert_eq!(&px[px.len() - 4..], &[20, 40, 200, 255]);
        }
        assert!(load_image_thumb(&base.join("missing.svg"), 140, 96).is_none(), "vector stays an icon");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_image_thumb_frame_is_drawn_outside_the_picture() {
        let mut surf = ShmSurface::new_offscreen(40, 30);
        let black = IconPixmap { w: 20, h: 10, rgba: [0u8, 0, 0, 255].repeat(200) };
        blit_image_thumb_framed(&mut surf, 10, 10, &black, 255);
        let px = |s: &ShmSurface, x: usize, y: usize| {
            let o = (y * s.width() as usize + x) * 4;
            s.pixels()[o..o + 3].to_vec()
        };
        assert_eq!(px(&surf, 15, 15), vec![0, 0, 0], "picture pixels untouched");
        let edge = px(&surf, 9, 15);
        assert!(edge.iter().all(|&c| c >= 40), "hairline lightens the left edge: {edge:?}");
        assert_eq!(px(&surf, 15, 9), px(&surf, 15, 20), "top and bottom hairlines match");
        assert_eq!(px(&surf, 5, 5), vec![0, 0, 0], "nothing outside the frame");
    }

    #[test]
    fn test_video_strip_cache_key_tracks_strip_width() {
        let p = Path::new("/tmp/nonexistent-clip.mp4");
        let a = video_thumb_cache_path(p, 146);
        let b = video_thumb_cache_path(p, 70);
        assert_ne!(a, b);
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("vid4_"), "older cache must never be reused: {name}");
        assert!(name.ends_with("_146.png"));
    }

    #[test]
    fn test_scan_folder_media_paths_priorities_and_fallbacks() {
        let base = std::env::temp_dir().join(format!(
            "nfua-desktop-scan-test-{}-{}",
            std::process::id(),
            TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&base);

        // 1. Cover prioritized first, regular images next, hidden & symlink skipped
        let photos = base.join("Photos");
        fs::create_dir_all(&photos).unwrap();
        let target_outside = base.join("outside.png");
        fs::write(&target_outside, b"png").unwrap();
        fs::write(photos.join("alpha.jpg"), b"img1").unwrap();
        fs::write(photos.join("cover.png"), b"cov").unwrap();
        fs::write(photos.join("beta.webp"), b"img2").unwrap();
        fs::write(photos.join(".hidden.png"), b"hid").unwrap();
        let _ = symlink(&target_outside, photos.join("linked.png"));

        let found = scan_folder_media_paths(&photos, 3);
        assert_eq!(found.len(), 3);
        assert!(found[0].ends_with("cover.png"), "cover image must be first: {found:?}");
        assert!(
            found.iter().all(|p| !p.to_string_lossy().contains(".hidden") && !p.to_string_lossy().contains("linked")),
            "hidden files and symlinks must be skipped: {found:?}"
        );

        // 2. Video fallback picks largest non-sample video when no images exist
        let vids = base.join("Videos");
        fs::create_dir_all(&vids).unwrap();
        fs::write(vids.join("small.mov"), vec![0u8; 32]).unwrap();
        fs::write(vids.join("main_clip.mp4"), vec![0u8; 256]).unwrap();
        fs::write(vids.join("sample_huge.mkv"), vec![0u8; 1024]).unwrap();

        let vfound = scan_folder_media_paths(&vids, 3);
        assert_eq!(vfound.len(), 1);
        assert!(vfound[0].ends_with("main_clip.mp4"), "expected largest non-sample video: {vfound:?}");

        // 3. 1-level subfolder fallback when root has no direct media
        let nested = base.join("Album");
        let sub = nested.join("Disc1");
        fs::create_dir_all(&sub).unwrap();
        fs::write(nested.join("notes.txt"), b"text").unwrap();
        fs::write(sub.join("poster.png"), b"poster").unwrap();

        let nfound = scan_folder_media_paths(&nested, 3);
        assert_eq!(nfound.len(), 1);
        assert!(nfound[0].ends_with("poster.png"), "expected subfolder fallback image: {nfound:?}");

        // 4. Empty folder returns empty
        let empty = base.join("Empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(scan_folder_media_paths(&empty, 3).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_video_and_folder_cache_paths_use_versioned_prefixes() {
        let p = Path::new("/tmp/nfua_clip.mov");
        let vp = video_thumb_cache_path(p, 96);
        let vname = vp.file_name().unwrap().to_string_lossy();
        assert!(vname.starts_with("vid4_") && vname.ends_with("_96.png"), "got {vname}");

        let (fp, _mt) = folder_preview_cache_path(Path::new("/tmp/nfua_dir"), "esports", 96);
        let fname = fp.file_name().unwrap().to_string_lossy();
        assert!(
            fname.starts_with("folder_v1_") && fname.ends_with("_esports_96.png"),
            "got {fname}"
        );
    }

    #[test]
    fn test_folder_preview_and_video_filmstrip_jobs_end_to_end() {
        let base = std::env::temp_dir().join(format!(
            "nfua-desktop-e2e-thumbs-{}-{}",
            std::process::id(),
            TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&base);
        let photos = base.join("Photos");
        let empty = base.join("EmptyDir");
        fs::create_dir_all(&photos).unwrap();
        fs::create_dir_all(&empty).unwrap();

        // Write a real blue PNG into `Photos/cover.png`
        let blue = solid_pixmap(64, 64, 24, 140, 240);
        assert!(write_rgba_png(&photos.join("cover.png"), blue.w, blue.h, &blue.rgba));

        // 1. Folder job produces composited peeking preview PNG and bumps generation
        let out_folder = base.join("folder_v1_out.png");
        let gen_before = video_thumb_generation();
        PENDING_THUMB_JOBS.fetch_add(1, Ordering::Relaxed);
        run_thumb_job(ThumbJob::Folder {
            dir: photos.clone(),
            dir_mtime: 123,
            out_path: out_folder.clone(),
            folder_style: "classic".into(),
            target_px: 96,
            base_pack: None,
        });
        assert!(out_folder.is_file(), "folder preview PNG must be written");
        assert!(video_thumb_generation() > gen_before, "VIDEO_THUMB_GEN must increment");
        let decoded = icon_loader::decode_icon_file(&out_folder, 96).expect("decode folder preview");
        assert_eq!((decoded.w, decoded.h), (96, 96));
        let cx = (decoded.w as usize) / 2 - 4;
        let cy = (decoded.h as usize) * 62 / 100;
        let idx = (cy * decoded.w as usize + cx) * 4;
        assert!(
            decoded.rgba[idx + 2] > 180 && decoded.rgba[idx] < 80,
            "expected blue peeking cover on folder preview, got rgba=({},{},{},{})",
            decoded.rgba[idx],
            decoded.rgba[idx + 1],
            decoded.rgba[idx + 2],
            decoded.rgba[idx + 3]
        );

        // 2. Empty folder job marks EMPTY_FOLDER_CACHE without creating a PNG
        let out_empty = base.join("folder_v1_empty.png");
        PENDING_THUMB_JOBS.fetch_add(1, Ordering::Relaxed);
        run_thumb_job(ThumbJob::Folder {
            dir: empty.clone(),
            dir_mtime: 456,
            out_path: out_empty.clone(),
            folder_style: "classic".into(),
            target_px: 96,
            base_pack: None,
        });
        assert!(!out_empty.is_file());
        assert!(is_known_empty_folder(&empty, 456));

        // 3. Widescreen filmstrip video job (when ffmpeg exists)
        let vid = base.join("clip.mov");
        let mk_vid = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x28b45a:s=320x180:d=1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&vid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if mk_vid && vid.is_file() {
            let out_vid = base.join("vid3_out.png");
            let vgen_before = video_thumb_generation();
            PENDING_THUMB_JOBS.fetch_add(1, Ordering::Relaxed);
            run_thumb_job(ThumbJob::Video {
                src: vid.clone(),
                out_path: out_vid.clone(),
                strip_w: 146,
            });
            assert!(out_vid.is_file(), "video filmstrip PNG must be written");
            assert!(video_thumb_generation() > vgen_before, "VIDEO_THUMB_GEN must increment");
            let vpix = icon_loader::decode_png_bytes_native(&fs::read(&out_vid).unwrap()).expect("decode video thumb");
            // Widescreen strip: the full requested width, 16:9 frame between narrow bars.
            let g = filmstrip::geometry_for_width(146);
            assert_eq!((vpix.w, vpix.h), (146, g.h));
            assert!(vpix.w > vpix.h, "video preview must be landscape, not a square crop");
            let w = vpix.w as usize;
            let px = |x: usize, y: usize| {
                let o = (y * w + x) * 4;
                (vpix.rgba[o], vpix.rgba[o + 1], vpix.rgba[o + 2], vpix.rgba[o + 3])
            };
            // Outer columns are dark opaque filmstrip bars.
            assert_eq!(px(0, 0), (22, 24, 28, 255));
            assert_eq!(px(w - 1, 0), (22, 24, 28, 255));
            // The green 16:9 frame spans from bar to bar and top to bottom (nothing cropped away).
            let gw = g.bar_w as usize;
            for (x, y) in [(gw + 1, 1), (w - gw - 2, 1), (w / 2, g.h as usize / 2), (gw + 1, g.h as usize - 2)] {
                let (r, gg, _, a) = px(x, y);
                assert!(gg > 140 && r < 80 && a == 255, "expected green frame at {x},{y}, got {:?}", px(x, y));
            }
        }

        let _ = fs::remove_dir_all(&base);
    }
}
