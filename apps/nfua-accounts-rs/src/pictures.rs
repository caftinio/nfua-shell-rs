//! Account pictures, shipped NFUA OS avatars, real app icon loading via `IconLoader`,
//! and crisp procedural glyph drawing on `ShmSurface` (including strict 90° sharp 3×3 NFUA
//! admin shield fallback). 1:1 with `nfua-accounts/pictures.py` + `icons.py`.

use crate::palette::Palette;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::modern_ui::{fill_rounded_rect, mix_rgb, stroke_rounded_rect};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_SIZES: &[u32] = &[48, 64, 96, 128, 192, 256, 512];
const GALLERY_NAMES: &[&str] = &[
    "dragon", "fox", "hooded", "phantom", "pilot", "ronin", "wolf",
];
pub const AVATAR_SIZE: u32 = 448;
pub const AVATAR_FALLBACK_SIZE: u32 = 256;
pub const AVATAR_MAX_BYTES: u64 = 1024 * 1024;

/// Avatar folders outside `/usr/share/nfua/avatars`: `$NFUA_APPS_DIR/nfua-backgrounds/avatars`
/// (when set), the user's `~/.local/share/nfua`, and `/usr/lib/nfua`.
fn extra_avatar_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(d) = std::env::var_os("NFUA_APPS_DIR").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(d).join("nfua-backgrounds/avatars"));
    }
    let user = paths::xdg_base(XdgKind::Data).join(paths::ROOT);
    roots.push(user.join("avatars"));
    roots.push(user.join("nfua-backgrounds/avatars"));
    roots.push(PathBuf::from("/usr/lib/nfua/nfua-backgrounds/avatars"));
    roots
}

fn default_avatar_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/nfua/avatars"),
        PathBuf::from("/usr/share/pixmaps"),
    ];
    for root in extra_avatar_roots() {
        dirs.push(root.join("default"));
        dirs.push(root);
    }
    dirs
}

fn gallery_avatar_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/usr/share/nfua/avatars/gallery")];
    dirs.extend(extra_avatar_roots().into_iter().map(|r| r.join("gallery")));
    dirs
}

pub fn default_avatar(size: u32) -> Option<PathBuf> {
    let mut names = Vec::new();
    if DEFAULT_SIZES.contains(&size) {
        names.push(format!("nfua-default-avatar-{size}.png"));
    }
    for &z in DEFAULT_SIZES.iter().filter(|&&z| z > size) {
        names.push(format!("nfua-default-avatar-{z}.png"));
    }
    for &z in DEFAULT_SIZES.iter().rev().filter(|&&z| z < size) {
        names.push(format!("nfua-default-avatar-{z}.png"));
    }
    names.push("nfua-default-avatar.png".into());
    for dir in default_avatar_dirs() {
        for n in &names {
            let p = dir.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn gallery() -> Vec<(PathBuf, String)> {
    let mut found = std::collections::HashMap::<String, PathBuf>::new();
    for dir in gallery_avatar_dirs() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if fname.starts_with("nfua-avatar-") && fname.ends_with(".png") {
                let p = entry.path();
                if p.is_file() {
                    found.entry(fname).or_insert(p);
                }
            }
        }
    }
    let mut items: Vec<(String, PathBuf)> = found.into_iter().collect();
    items.sort_by(|(a, _), (b, _)| {
        let idx = |name: &str| {
            GALLERY_NAMES
                .iter()
                .position(|g| format!("nfua-avatar-{g}.png") == name)
                .unwrap_or(GALLERY_NAMES.len())
        };
        idx(a).cmp(&idx(b)).then_with(|| a.cmp(b))
    });
    items
        .into_iter()
        .map(|(fname, p)| {
            let stem = fname
                .trim_end_matches(".png")
                .trim_start_matches("nfua-avatar-")
                .replace(['-', '_'], " ");
            let mut chars = stem.chars();
            let label = match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => fname,
            };
            (p, label)
        })
        .collect()
}

pub fn recent_pictures() -> Vec<PathBuf> {
    let dir = paths::app_dir(XdgKind::Config, "accounts")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua/accounts"))
        .join("recent");
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("png") {
                let mt = e.metadata().ok()?.modified().ok()?;
                Some((p, mt))
            } else {
                None
            }
        })
        .collect();
    files.sort_by_key(|a| std::cmp::Reverse(a.1));
    files.into_iter().take(3).map(|(p, _)| p).collect()
}

fn cache_dir() -> PathBuf {
    let dir = paths::app_dir(XdgKind::Cache, "accounts")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Cache).join("nfua/accounts"));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn recent_dir() -> PathBuf {
    let dir = paths::app_dir(XdgKind::Config, "accounts")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua/accounts"))
        .join("recent");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn sanitize_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "picture".to_string()
    } else {
        cleaned
    }
}

/// Keep a copy of `path` among the last `keep` recent custom pictures.
pub fn remember_in(path: &Path, recent_dir: &Path, keep: usize) {
    let _ = fs::create_dir_all(recent_dir);
    let Some(fname) = path.file_name() else {
        return;
    };
    let dst = recent_dir.join(fname);
    if fs::canonicalize(path).ok() != fs::canonicalize(&dst).ok() {
        let _ = fs::copy(path, &dst);
    }
    let Ok(rd) = fs::read_dir(recent_dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("png") {
                let mt = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                Some((p, mt))
            } else {
                None
            }
        })
        .collect();
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    for (old, _) in files.into_iter().skip(keep) {
        let _ = fs::remove_file(old);
    }
}

/// Maximum input file size accepted for avatar decode (25 MiB) to stop memory-bomb payloads.
pub const AVATAR_MAX_INPUT_BYTES: u64 = 25 * 1024 * 1024;
/// Maximum input pixel width/height accepted for avatar decode.
pub const AVATAR_MAX_INPUT_DIM: u32 = 8192;
/// Maximum decoded memory budget passed to `image::Limits` (128 MiB).
const AVATAR_DECODE_MAX_ALLOC: u64 = 128 * 1024 * 1024;

/// Center-crop `src` to a square, scale to 448×448 PNG (falling back to 256×256 if over 1 MB),
/// save into `cache_dir`, and record in `recent_dir`.
pub fn prepare_into(
    src: &Path,
    name: &str,
    out_cache_dir: &Path,
    out_recent_dir: &Path,
) -> Result<PathBuf, String> {
    let meta = fs::metadata(src).map_err(|e| format!("Could not inspect picture ({e})."))?;
    if !meta.is_file() {
        return Err("This path is not a regular picture file.".into());
    }
    if meta.len() > AVATAR_MAX_INPUT_BYTES {
        return Err(format!(
            "This picture is too large to open ({} MB max).",
            AVATAR_MAX_INPUT_BYTES / (1024 * 1024)
        ));
    }
    let mut reader = image::ImageReader::open(src)
        .map_err(|e| format!("Could not open picture ({e})."))?
        .with_guessed_format()
        .map_err(|e| format!("Could not inspect picture format ({e})."))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(AVATAR_MAX_INPUT_DIM);
    limits.max_image_height = Some(AVATAR_MAX_INPUT_DIM);
    limits.max_alloc = Some(AVATAR_DECODE_MAX_ALLOC);
    reader.limits(limits);
    let (hdr_w, hdr_h) = reader
        .into_dimensions()
        .map_err(|e| format!("This file isn't a picture that can be used ({e})."))?;
    if hdr_w == 0 || hdr_h == 0 {
        return Err(i18n::tr("This picture has zero dimensions.").to_string());
    }
    if hdr_w > AVATAR_MAX_INPUT_DIM || hdr_h > AVATAR_MAX_INPUT_DIM {
        return Err(format!(
            "This picture is too large ({hdr_w}x{hdr_h}; max {AVATAR_MAX_INPUT_DIM}x{AVATAR_MAX_INPUT_DIM})."
        ));
    }
    let mut reader = image::ImageReader::open(src)
        .map_err(|e| format!("Could not open picture ({e})."))?
        .with_guessed_format()
        .map_err(|e| format!("Could not inspect picture format ({e})."))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(AVATAR_MAX_INPUT_DIM);
    limits.max_image_height = Some(AVATAR_MAX_INPUT_DIM);
    limits.max_alloc = Some(AVATAR_DECODE_MAX_ALLOC);
    reader.limits(limits);
    let img = reader
        .decode()
        .map_err(|e| format!("This file isn't a picture that can be used ({e})."))?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err(i18n::tr("This picture has zero dimensions.").to_string());
    }
    let side = w.min(h);
    let x0 = (w - side) / 2;
    let y0 = (h - side) / 2;
    let cropped = img.crop_imm(x0, y0, side, side);

    fs::create_dir_all(out_cache_dir)
        .map_err(|e| format!("Could not create picture cache folder: {e}"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let safe = sanitize_stem(name);
    let dst = out_cache_dir.join(format!("{safe}-{stamp}.png"));

    let scaled = cropped.resize_exact(
        AVATAR_SIZE,
        AVATAR_SIZE,
        image::imageops::FilterType::Lanczos3,
    );
    scaled
        .save_with_format(&dst, image::ImageFormat::Png)
        .map_err(|e| format!("The picture could not be saved to {}: {e}", dst.display()))?;

    let sz = fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
    if sz > AVATAR_MAX_BYTES {
        let smaller = cropped.resize_exact(
            AVATAR_FALLBACK_SIZE,
            AVATAR_FALLBACK_SIZE,
            image::imageops::FilterType::Lanczos3,
        );
        smaller
            .save_with_format(&dst, image::ImageFormat::Png)
            .map_err(|e| format!("The picture could not be saved to {}: {e}", dst.display()))?;
    }
    let final_sz = fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
    if final_sz > AVATAR_MAX_BYTES {
        let _ = fs::remove_file(&dst);
        return Err(i18n::tr("The picture is still over 1 MB after scaling.").to_string());
    }

    remember_in(&dst, out_recent_dir, 3);
    Ok(dst)
}

/// Square-crop, scale to 448×448 PNG, store in the accounts cache & recent list.
/// 1:1 with `nfua-accounts/pictures.py::prepare`.
pub fn prepare(src: &Path, name: &str) -> Result<PathBuf, String> {
    prepare_into(src, name, &cache_dir(), &recent_dir())
}

/// Open the native file picker (`nfua-filedialog --open` -> `zenity` -> `kdialog`)
/// filtered to supported image formats.
pub fn pick_image_file(light: bool) -> Option<PathBuf> {
    use std::process::{Command, Stdio};
    let start_dir = std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .map(|home| {
            let pics = home.join("Pictures");
            if pics.is_dir() {
                pics
            } else {
                home
            }
        })
        .unwrap_or_else(|| PathBuf::from("/"));
    let dir_str = start_dir.to_string_lossy().into_owned();
    let theme_arg = if light { "light" } else { "dark" };

    let dlg_title = i18n::tr("Browse for more pictures");
    let flt_imgs = format!("{}|*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif", i18n::tr("Images"));
    let flt_all = format!("{}|*", i18n::tr("All files"));
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--open",
            "--title",
            dlg_title,
            "--dir",
            &dir_str,
            "--theme",
            theme_arg,
            "--filter",
            &flt_imgs,
            "--filter",
            &flt_all,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !line.is_empty() {
                return Some(PathBuf::from(line));
            }
        }
        return None;
    }

    let with_slash = if dir_str.ends_with('/') {
        dir_str.clone()
    } else {
        format!("{dir_str}/")
    };
    let z_title = format!("--title={dlg_title}");
    let z_flt_imgs = format!("{} | *.png *.jpg *.jpeg *.webp *.bmp *.gif", i18n::tr("Images"));
    let z_flt_all = format!("{} | *", i18n::tr("All files"));
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            &z_title,
            &format!("--filename={with_slash}"),
            &format!("--file-filter={z_flt_imgs}"),
            &format!("--file-filter={z_flt_all}"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !line.is_empty() {
                return Some(PathBuf::from(line));
            }
        }
        return None;
    }

    let kd_flt = format!("*.png *.jpg *.jpeg *.webp *.bmp *.gif|{}", i18n::tr("Images"));
    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getopenfilename",
            &dir_str,
            &kd_flt,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !line.is_empty() {
                return Some(PathBuf::from(line));
            }
        }
        return None;
    }

    None
}

/// Blit an account picture (real file, else shipped default avatar, else crisp silhouette).
pub fn draw_account_picture(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    icon_path: &str,
    x: i32,
    y: i32,
    size: i32,
    disabled: bool,
) {
    let sz = size.max(16) as u32;
    let resolved = if !icon_path.is_empty() && Path::new(icon_path).is_file() {
        Some(PathBuf::from(icon_path))
    } else {
        default_avatar(sz)
    };
    if let Some(p) = resolved {
        if let Some(key) = p.to_str() {
            if let Some(pix) = icons.load(key, sz) {
                let pic = pix.clone();
                surf.blit_icon(x, y, &pic);
                if disabled {
                    surf.blend_rect(x, y, size, size, (255, 255, 255), 140);
                }
                return;
            }
        }
    }
    // Built-in grey silhouette fallback (1:1 with icons.py::silhouette)
    surf.fill_rect(x, y, size, size, (0x7a, 0x7a, 0x7a));
    let cx = x as f32 + size as f32 * 0.50;
    let head_cy = y as f32 + size as f32 * 0.36;
    let head_r = size as f32 * 0.17;
    fill_circle(surf, cx, head_cy, head_r, (255, 255, 255));
    let body_cy = y as f32 + size as f32 * 0.91;
    let body_rx = size as f32 * 0.34;
    let body_ry = size as f32 * 0.31;
    fill_ellipse_clipped(
        surf,
        cx,
        body_cy,
        body_rx,
        body_ry,
        x,
        y,
        x + size,
        y + size,
        (255, 255, 255),
    );
    if disabled {
        surf.blend_rect(x, y, size, size, (255, 255, 255), 140);
    }
}

/// Avatars smaller than this (logical px) show a single initial.
const MINI_AVATAR_LPX: f32 = 30.0;

fn avatar_initials(name: &str) -> String {
    let mut parts = name.split_whitespace().filter(|s| !s.is_empty());
    let first = parts.next().and_then(|w| w.chars().next());
    let second = parts.next().and_then(|w| w.chars().next());
    match (first, second) {
        (Some(a), Some(b)) => format!(
            "{}{}",
            a.to_uppercase().collect::<String>(),
            b.to_uppercase().collect::<String>()
        ),
        (Some(a), None) => a.to_uppercase().collect::<String>(),
        _ => "?".to_string(),
    }
}

fn avatar_tint(seed: &str, pal: &Palette) -> (u8, u8, u8) {
    const HUES: &[(u8, u8, u8)] = &[
        (56, 152, 255),  // sky blue
        (34, 197, 94),   // emerald
        (168, 85, 247),  // violet
        (245, 158, 11),  // amber
        (20, 184, 166),  // teal
        (236, 72, 153),  // rose
    ];
    let mut h: usize = 5381;
    for b in seed.bytes() {
        h = h.wrapping_mul(33).wrapping_add(b as usize);
    }
    let base = HUES[h % HUES.len()];
    if pal.light {
        mix_rgb(pal.tok.card, base, 0.22)
    } else {
        mix_rgb(pal.tok.card2, base, 0.34)
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_icon_circle(
    surf: &mut ShmSurface,
    pic: &IconPixmap,
    x: i32,
    y: i32,
    size: i32,
    disabled: bool,
) {
    if size <= 0 || pic.w == 0 || pic.h == 0 {
        return;
    }
    // A pixmap whose buffer is shorter than w*h*4 (truncated / corrupt cache) would index out
    // of bounds below: draw nothing instead of panicking.
    let need = (pic.w as usize)
        .checked_mul(pic.h as usize)
        .and_then(|n| n.checked_mul(4));
    if need.is_none_or(|n| pic.rgba.len() < n) {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + size).min(sw);
    let y1 = (y + size).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let cx = x as f32 + size as f32 * 0.5;
    let cy = y as f32 + size as f32 * 0.5;
    let radius = size as f32 * 0.5;
    let pw = pic.w as i32;
    let ph = pic.h as i32;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        let sy = (((py - y) as i64 * ph as i64) / size as i64).clamp(0, (ph - 1) as i64) as usize;
        let dst_row = (py as usize) * (sw as usize) * 4;
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.001 {
                continue;
            }
            let sx =
                (((px - x) as i64 * pw as i64) / size as i64).clamp(0, (pw - 1) as i64) as usize;
            let soff = (sy * (pic.w as usize) + sx) * 4;
            let mut r = pic.rgba[soff] as f32;
            let mut g = pic.rgba[soff + 1] as f32;
            let mut b = pic.rgba[soff + 2] as f32;
            let sa = (pic.rgba[soff + 3] as f32 / 255.0) * cov;
            if disabled {
                let gray = 0.299 * r + 0.587 * g + 0.114 * b;
                r = gray * 0.65;
                g = gray * 0.65;
                b = gray * 0.65;
            }
            let doff = dst_row + (px as usize) * 4;
            let inv = 1.0 - sa;
            buf[doff] = (buf[doff] as f32 * inv + b * sa).round().clamp(0.0, 255.0) as u8;
            buf[doff + 1] =
                (buf[doff + 1] as f32 * inv + g * sa).round().clamp(0.0, 255.0) as u8;
            buf[doff + 2] =
                (buf[doff + 2] as f32 * inv + r * sa).round().clamp(0.0, 255.0) as u8;
            buf[doff + 3] = 255;
        }
    }
}

/// Draw a Code C circular user avatar: clipped user photo or crisp initial badge, optional
/// accent ring, and optional bottom-right status dot with card cutout ring.
pub type StatusDotColors = ((u8, u8, u8), (u8, u8, u8));

#[allow(clippy::too_many_arguments)]
pub fn draw_circular_avatar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    icon_path: &str,
    display_name: &str,
    x: i32,
    y: i32,
    size: i32,
    scale: f32,
    disabled: bool,
    ring_color: Option<(u8, u8, u8)>,
    status_dot: Option<StatusDotColors>,
    prefer_initials: bool,
    pal: &Palette,
) {
    let ring_pad = if ring_color.is_some() {
        (3.0 * scale).round().max(2.0) as i32
    } else {
        0
    };
    let inner_sz = (size - ring_pad * 2).max(12);
    let ix = x + ring_pad;
    let iy = y + ring_pad;

    let mut blitted = false;
    let has_custom = !icon_path.is_empty() && Path::new(icon_path).is_file();
    let resolved = if has_custom {
        Some(PathBuf::from(icon_path))
    } else if !prefer_initials {
        default_avatar(inner_sz as u32)
    } else {
        None
    };

    if let Some(p) = resolved {
        if let Some(key) = p.to_str() {
            if let Some(pix) = icons.load(key, inner_sz as u32) {
                let pic = pix.clone();
                fill_rounded_rect(surf, ix, iy, inner_sz, inner_sz, inner_sz / 2, pal.tok.card2);
                blit_icon_circle(surf, &pic, ix, iy, inner_sz, disabled);
                blitted = true;
            }
        }
    }

    if !blitted {
        let bg = if disabled {
            // Plain card2 vanished on Light list rows (same colour as the row): tint it toward
            // the muted text colour so a disabled account's circle stays visible.
            mix_rgb(pal.tok.card2, pal.tok.muted, if pal.light { 0.22 } else { 0.08 })
        } else {
            avatar_tint(display_name, pal)
        };
        let fg = if disabled {
            pal.disabled_text
        } else {
            pal.tok.text
        };
        fill_rounded_rect(surf, ix, iy, inner_sz, inner_sz, inner_sz / 2, bg);
        // Mini avatars (lists, ~22 lpx) only fit one letter beside the status dot.
        let mut init = avatar_initials(display_name);
        if (inner_sz as f32) / scale < MINI_AVATAR_LPX {
            init = init.chars().take(1).collect();
        }
        let font_lpx = ((inner_sz as f32 / scale) * 0.36).clamp(9.5, 24.0);
        let tw = text.measure_width(&init, font_lpx, scale, FontRole::UiBold);
        let (asc, desc, _) = text.line_metrics(font_lpx, scale, FontRole::UiBold);
        let tx = ix + (inner_sz - tw) / 2;
        let baseline = iy + (inner_sz - (asc + desc)) / 2 + asc;
        let bw = surf.width();
        let bh = surf.height();
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            tx,
            baseline,
            ix + inner_sz,
            &init,
            font_lpx,
            scale,
            FontRole::UiBold,
            fg,
        );
    }

    if let Some(rc) = ring_color {
        let rw = (2.0 * scale).round().max(2.0) as i32;
        stroke_rounded_rect(surf, x, y, size, size, size / 2, rw, rc);
    }

    if let Some((dot_col, cutout_bg)) = status_dot {
        let dot_sz = ((size as f32) * 0.24).round().clamp(8.0 * scale, 14.0 * scale) as i32;
        let halo = (2.0 * scale).round().max(2.0) as i32;
        let outer = dot_sz + halo * 2;
        let dx = x + size - outer + (halo / 2);
        let dy = y + size - outer + (halo / 2);
        fill_rounded_rect(surf, dx, dy, outer, outer, outer / 2, cutout_bg);
        fill_rounded_rect(surf, dx + halo, dy + halo, dot_sz, dot_sz, dot_sz / 2, dot_col);
    }
}

/// Draw the app icon (`nfua-accounts`), loading the real installed PNG via `IconLoader`.
pub fn draw_app_icon(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    x: i32,
    y: i32,
    size: i32,
    pal: &Palette,
) {
    let sz = size.max(16) as u32;
    if let Some(pix) = icons.load_any(&["accounts.app", "nfua-accounts"], sz) {
        surf.blit_icon(x, y, &pix);
        return;
    }
    // Crisp fallback: dual-person orange/grey emblem
    draw_person_glyph(
        surf,
        x + size / 3,
        y + size / 8,
        (size * 2) / 3,
        (size * 3) / 4,
        (0x9a, 0xa8, 0xb8),
    );
    draw_person_glyph(
        surf,
        x,
        y + size / 5,
        (size * 2) / 3,
        (size * 3) / 4,
        if pal.light {
            (0xd8, 0x5c, 0x16)
        } else {
            (0xe8, 0x70, 0x24)
        },
    );
}

/// Draw the NFUA admin shield (`symbol.admin-shield` slot if available, else crisp shield with
/// strict 90° sharp-corner 3×3 NFUA grid inside — zero rounded squares!).
pub fn draw_admin_shield(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    x: i32,
    y: i32,
    size: i32,
    disabled: bool,
) {
    let sz = size.max(12) as u32;
    if !disabled {
        if let Some(pix) = icons.load("symbol.admin-shield", sz) {
            let pic = pix.clone();
            surf.blit_icon(x, y, &pic);
            return;
        }
    }
    let u = size as f32 / 16.0;
    let border = if disabled {
        (0x70, 0x70, 0x70)
    } else {
        (0x50, 0x98, 0xe8)
    };
    let bg = if disabled {
        (0x3a, 0x3a, 0x3a)
    } else {
        (0x1b, 0x38, 0x5c)
    };
    let outer = if disabled {
        (0x8a, 0x8a, 0x8a)
    } else {
        (0x38, 0xbd, 0xf8)
    };
    let center = if disabled {
        (0xb0, 0xb0, 0xb0)
    } else {
        (0xff, 0xd6, 0x0a)
    };

    // Shield polygon (crisp top + straight upper body + tapered bottom point)
    let left = (x as f32 + 1.5 * u).round() as i32;
    let right = (x as f32 + 14.5 * u).round() as i32;
    let top = (y as f32 + 1.0 * u).round() as i32;
    let mid = (y as f32 + 10.5 * u).round() as i32;
    let bot = (y as f32 + 15.0 * u).round() as i32;
    let t = (u.round() as i32).max(1);

    let shield_span = |py: i32| -> (i32, i32) {
        if py <= mid {
            (left, right)
        } else {
            let frac = (py - mid) as f32 / ((bot - mid).max(1) as f32);
            let inset = (frac * ((right - left) as f32 * 0.5)).round() as i32;
            (left + inset, right - inset)
        }
    };

    for py in top..=bot {
        let (xl, xr) = shield_span(py);
        if xr > xl {
            surf.fill_rect(xl, py, xr - xl, 1, bg);
            surf.fill_rect(xl, py, t, 1, border);
            surf.fill_rect((xr - t).max(xl), py, t, 1, border);
        }
    }
    surf.fill_rect(left, top, (right - left).max(1), t, border);

    // Strict 90° sharp-corner 3×3 NFUA grid strictly inside the straight upper shield body (rx = 0!)
    let inner_top = top + t + t.min(2);
    let inner_bot = (mid - 1).max(inner_top + 3);
    let inner_w = ((right - t) - (left + t) - 2 * t).max(3);
    let inner_h = (inner_bot - inner_top).max(3);
    let avail = inner_w.min(inner_h);
    let gap = if avail >= 14 { (u * 0.6).round().max(1.0) as i32 } else if avail >= 6 { 1 } else { 0 };
    let sq = ((avail - gap * 2) / 3).max(1);
    let grid_w = sq * 3 + gap * 2;
    let gx0 = left + ((right - left) - grid_w) / 2;
    let gy0 = inner_top + (inner_h - grid_w) / 2;
    for r in 0..3 {
        for c in 0..3 {
            let col = if r == 1 && c == 1 { center } else { outer };
            let rx = gx0 + c * (sq + gap);
            let ry = gy0 + r * (sq + gap);
            for py in ry..(ry + sq) {
                let (xl, xr) = shield_span(py);
                let cx0 = rx.max(xl + t);
                let cx1 = (rx + sq).min(xr - t);
                if cx1 > cx0 {
                    surf.fill_rect(cx0, py, cx1 - cx0, 1, col);
                }
            }
        }
    }
}

pub fn draw_glyph(
    surf: &mut ShmSurface,
    name: &str,
    x: i32,
    y: i32,
    size: i32,
    pal: &Palette,
    enabled: bool,
) {
    let fg = if enabled { pal.glyph } else { pal.glyph_dim };
    let u = size as f32 / 16.0;
    let stroke = (1.4 * u).round().max(1.0) as i32;
    match name {
        "back" => {
            let cy = y + size / 2;
            let x0 = x + (3.0 * u).round() as i32;
            let x1 = x + (13.0 * u).round() as i32;
            surf.fill_rect(x0, cy - stroke / 2, x1 - x0, stroke, fg);
            let arm = (4.5 * u).round() as i32;
            for i in 0..=arm {
                surf.fill_rect(x0 + i, cy - i - stroke / 2, stroke, stroke, fg);
                surf.fill_rect(x0 + i, cy + i - stroke / 2, stroke, stroke, fg);
            }
        }
        "forward" => {
            let cy = y + size / 2;
            let x0 = x + (3.0 * u).round() as i32;
            let x1 = x + (13.0 * u).round() as i32;
            surf.fill_rect(x0, cy - stroke / 2, x1 - x0, stroke, fg);
            let arm = (4.5 * u).round() as i32;
            for i in 0..=arm {
                surf.fill_rect(x1 - i - stroke, cy - i - stroke / 2, stroke, stroke, fg);
                surf.fill_rect(x1 - i - stroke, cy + i - stroke / 2, stroke, stroke, fg);
            }
        }
        "up" => {
            let cx = x + size / 2;
            let y0 = y + (3.0 * u).round() as i32;
            let y1 = y + (13.0 * u).round() as i32;
            surf.fill_rect(cx - stroke / 2, y0, stroke, y1 - y0, fg);
            let arm = (4.5 * u).round() as i32;
            for i in 0..=arm {
                surf.fill_rect(cx - i - stroke / 2, y0 + i, stroke, stroke, fg);
                surf.fill_rect(cx + i - stroke / 2, y0 + i, stroke, stroke, fg);
            }
        }
        "refresh" => {
            let cx = x as f32 + size as f32 * 0.5;
            let cy = y as f32 + size as f32 * 0.5;
            let r = 5.0 * u;
            let t = (1.3 * u).max(1.0);
            for deg in 35..325 {
                let rad = (deg as f32).to_radians();
                let px = (cx + rad.cos() * r).round() as i32;
                let py = (cy + rad.sin() * r).round() as i32;
                surf.fill_rect(px - (t as i32) / 2, py - (t as i32) / 2, t as i32, t as i32, fg);
            }
            // Arrow head near top-right
            let ax = (cx + (35f32).to_radians().cos() * r).round() as i32;
            let ay = (cy - (35f32).to_radians().sin() * r).round() as i32;
            let ah = (2.8 * u).round().max(2.0) as i32;
            surf.fill_rect(ax - ah, ay, ah + stroke, stroke, fg);
            surf.fill_rect(ax, ay - ah, stroke, ah + stroke, fg);
        }
        "tree" => {
            let pad = (1.5 * u).round() as i32;
            let t = (u.round() as i32).max(1);
            surf.fill_rect(x + pad, y + (2.5 * u).round() as i32, size - 2 * pad, size - (5.0 * u).round() as i32, pal.paper);
            surf.stroke_rect(x + pad, y + (2.5 * u).round() as i32, size - 2 * pad, size - (5.0 * u).round() as i32, t, fg);
            surf.fill_rect(x + (6.0 * u).round() as i32, y + (2.5 * u).round() as i32, t, size - (5.0 * u).round() as i32, fg);
        }
        "properties" => {
            let t = (u.round() as i32).max(1);
            let rx = x + (3.5 * u).round() as i32;
            let ry = y + (1.5 * u).round() as i32;
            let rw = (9.0 * u).round() as i32;
            let rh = (13.0 * u).round() as i32;
            surf.fill_rect(rx, ry, rw, rh, pal.paper);
            surf.stroke_rect(rx, ry, rw, rh, t, pal.paper_line);
            for i in 0..4 {
                let ly = y + ((4.5 + 2.5 * i as f32) * u).round() as i32;
                surf.fill_rect(x + (5.5 * u).round() as i32, ly, (5.0 * u).round() as i32, t, pal.blue);
            }
        }
        "help" => {
            let cx = x as f32 + size as f32 * 0.5;
            let cy = y as f32 + size as f32 * 0.5;
            let fill = if enabled { pal.blue } else { pal.glyph_dim };
            fill_circle(surf, cx, cy, size as f32 * 0.44, fill);
            let t = (1.5 * u).round().max(2.0) as i32;
            let mid = cx as i32;
            // Clean "?" silhouette inside the circle
            surf.fill_rect(mid - (2.4 * u).round() as i32, y + (4.0 * u).round() as i32, (4.8 * u).round() as i32, t, (255, 255, 255));
            surf.fill_rect(mid + (1.2 * u).round() as i32, y + (4.8 * u).round() as i32, t, (2.4 * u).round() as i32, (255, 255, 255));
            surf.fill_rect(mid - t / 2, y + (6.8 * u).round() as i32, (2.2 * u).round() as i32, t, (255, 255, 255));
            surf.fill_rect(mid - t / 2, y + (7.6 * u).round() as i32, t, (1.8 * u).round() as i32, (255, 255, 255));
            surf.fill_rect(mid - t / 2, y + (10.8 * u).round() as i32, t, t, (255, 255, 255));
        }
        "info" => {
            let cx = x as f32 + size as f32 * 0.5;
            let cy = y as f32 + size as f32 * 0.5;
            fill_circle(surf, cx, cy, size as f32 * 0.44, pal.blue);
            let t = (1.6 * u).round().max(2.0) as i32;
            surf.fill_rect(cx as i32 - t / 2, y + (4.2 * u).round() as i32, t, t, (255, 255, 255));
            surf.fill_rect(cx as i32 - t / 2, y + (7.2 * u).round() as i32, t, (4.8 * u).round() as i32, (255, 255, 255));
        }
        "warning" => {
            let top_y = y + (1.5 * u).round() as i32;
            let bot_y = y + (14.5 * u).round() as i32;
            let cx = x + size / 2;
            for py in top_y..=bot_y {
                let frac = (py - top_y) as f32 / ((bot_y - top_y).max(1) as f32);
                let hw = (frac * (size as f32 * 0.45)).round() as i32;
                surf.fill_rect(cx - hw, py, (hw * 2).max(1), 1, pal.yellow);
            }
            let t = (1.6 * u).round().max(2.0) as i32;
            surf.fill_rect(cx - t / 2, y + (5.5 * u).round() as i32, t, (4.5 * u).round() as i32, (0, 0, 0));
            surf.fill_rect(cx - t / 2, y + (11.4 * u).round() as i32, t, t, (0, 0, 0));
        }
        "user" => {
            draw_person_glyph(surf, x + (2.5 * u).round() as i32, y + (1.5 * u).round() as i32, (11.0 * u).round() as i32, (13.0 * u).round() as i32, (0x2f, 0x8f, 0xd8));
        }
        "user_off" => {
            draw_person_glyph(surf, x + (2.5 * u).round() as i32, y + (1.5 * u).round() as i32, (11.0 * u).round() as i32, (13.0 * u).round() as i32, (0x9a, 0x9a, 0x9a));
            fill_circle(surf, x as f32 + 12.5 * u, y as f32 + 12.5 * u, 3.2 * u, pal.blue);
            let t = (u.round() as i32).max(1);
            surf.fill_rect(x + (12.0 * u).round() as i32, y + (10.5 * u).round() as i32, t, (4.0 * u).round() as i32, (255, 255, 255));
        }
        "group" => {
            draw_person_glyph(surf, x + (6.5 * u).round() as i32, y + (2.0 * u).round() as i32, (9.0 * u).round() as i32, (11.0 * u).round() as i32, (0xc9, 0x9a, 0x2e));
            draw_person_glyph(surf, x + (0.5 * u).round() as i32, y + (4.0 * u).round() as i32, (10.0 * u).round() as i32, (11.5 * u).round() as i32, (0xe8, 0xb8, 0x4a));
        }
        "folder" => {
            let col = (0xf2, 0xc9, 0x4c);
            let bdr = (0xb4, 0x8a, 0x1f);
            let t = (u.round() as i32).max(1);
            surf.fill_rect(x + (1.0 * u).round() as i32, y + (3.0 * u).round() as i32, (6.0 * u).round() as i32, (2.0 * u).round() as i32, col);
            surf.fill_rect(x + (1.0 * u).round() as i32, y + (4.5 * u).round() as i32, (14.0 * u).round() as i32, (9.0 * u).round() as i32, col);
            surf.stroke_rect(x + (1.0 * u).round() as i32, y + (4.5 * u).round() as i32, (14.0 * u).round() as i32, (9.0 * u).round() as i32, t, bdr);
        }
        "computer" => {
            let t = (u.round() as i32).max(1);
            surf.fill_rect(x + (1.5 * u).round() as i32, y + (2.5 * u).round() as i32, (13.0 * u).round() as i32, (9.0 * u).round() as i32, pal.blue);
            surf.stroke_rect(x + (1.5 * u).round() as i32, y + (2.5 * u).round() as i32, (13.0 * u).round() as i32, (9.0 * u).round() as i32, t, fg);
            surf.fill_rect(x + (7.5 * u).round() as i32, y + (11.5 * u).round() as i32, t, (2.0 * u).round() as i32, fg);
            surf.fill_rect(x + (5.0 * u).round() as i32, y + (13.5 * u).round() as i32, (6.0 * u).round() as i32, t, fg);
        }
        "keys" => {
            for (dx, dy, fill, tooth) in [
                (0.0f32, 0.0f32, (0xc9, 0xa2, 0x27), (0x7a, 0x5f, 0x0f)),
                (3.2, 3.6, (0xe8, 0xc9, 0x5a), (0x8a, 0x6a, 0x1f)),
            ] {
                let cx = x as f32 + (3.6 + dx) * u;
                let cy = y as f32 + (3.6 + dy) * u;
                fill_circle(surf, cx, cy, 2.7 * u, fill);
                fill_circle(surf, cx, cy, 0.9 * u, pal.paper);
                let shaft = (1.4 * u).round().max(2.0) as i32;
                let steps = (5.4 * u).round() as i32;
                for i in 0..steps {
                    let sx = x + ((5.4 + dx) * u).round() as i32 + i;
                    let sy = y + ((5.4 + dy) * u).round() as i32 + i;
                    surf.fill_rect(sx, sy, shaft, shaft, fill);
                }
                // Key teeth (bitting) matching icons.py
                let tooth_len = (1.6 * u).round().max(2.0) as i32;
                for off_f in [3.2f32, 4.6f32] {
                    let bx = x + ((5.4 + dx + off_f) * u).round() as i32;
                    let by = y + ((5.4 + dy + off_f) * u).round() as i32;
                    for j in 0..tooth_len {
                        surf.fill_rect(bx - j, by + j, shaft, shaft, tooth);
                    }
                }
            }
        }
        _ => {}
    }
}

fn draw_person_glyph(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, fill: (u8, u8, u8)) {
    let cx = x as f32 + w as f32 * 0.5;
    let head_cy = y as f32 + h as f32 * 0.25;
    let head_r = (w.min(h) as f32) * 0.24;
    fill_circle(surf, cx, head_cy, head_r, fill);
    let body_cy = y as f32 + h as f32 * 0.98;
    let body_rx = w as f32 * 0.48;
    let body_ry = h as f32 * 0.45;
    fill_ellipse_clipped(surf, cx, body_cy, body_rx, body_ry, x, y, x + w, y + h, fill);
}

fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, rgb: (u8, u8, u8)) {
    fill_ellipse_clipped(
        surf,
        cx,
        cy,
        r,
        r,
        0,
        0,
        surf.width() as i32,
        surf.height() as i32,
        rgb,
    );
}

#[allow(clippy::too_many_arguments)]
fn fill_ellipse_clipped(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    clip_x0: i32,
    clip_y0: i32,
    clip_x1: i32,
    clip_y1: i32,
    rgb: (u8, u8, u8),
) {
    if rx <= 0.5 || ry <= 0.5 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = ((cx - rx).floor() as i32).max(clip_x0).max(0);
    let x1 = ((cx + rx).ceil() as i32).min(clip_x1).min(bw);
    let y0 = ((cy - ry).floor() as i32).max(clip_y0).max(0);
    let y1 = ((cy + ry).ceil() as i32).min(clip_y1).min(bh);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5 - cy) / ry;
        let dy2 = dy * dy;
        if dy2 > 1.0 {
            continue;
        }
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5 - cx) / rx;
            if dx * dx + dy2 <= 1.0 {
                let off = (row + px as usize) * 4;
                buf[off] = rgb.2;
                buf[off + 1] = rgb.1;
                buf[off + 2] = rgb.0;
                buf[off + 3] = 255;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_crops_scales_to_448_and_remembers_recent() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-accounts-pic-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let cache = tmp.join("cache");
        let recent = tmp.join("recent");
        fs::create_dir_all(&tmp).unwrap();

        // Create a non-square 120x80 source PNG
        let src = tmp.join("wide.png");
        let img = image::RgbaImage::from_fn(120, 80, |x, y| {
            image::Rgba([(x % 255) as u8, (y % 255) as u8, 200, 255])
        });
        img.save(&src).unwrap();

        let prepared = prepare_into(&src, "alice", &cache, &recent).expect("prepare ok");
        assert!(prepared.is_file());
        let decoded = image::open(&prepared).expect("decode prepared png");
        assert_eq!(decoded.width(), AVATAR_SIZE);
        assert_eq!(decoded.height(), AVATAR_SIZE);

        let recent_files: Vec<_> = fs::read_dir(&recent)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("png"))
            .collect();
        assert_eq!(recent_files.len(), 1);

        // Invalid image file returns a clear error
        let bad = tmp.join("not-an-image.png");
        fs::write(&bad, b"hello world").unwrap();
        assert!(prepare_into(&bad, "alice", &cache, &recent).is_err());

        // Oversized input file is rejected BEFORE decoding (memory-bomb guard).
        let big = tmp.join("too-big.png");
        let f = fs::File::create(&big).unwrap();
        f.set_len(AVATAR_MAX_INPUT_BYTES + 1).unwrap();
        let err = prepare_into(&big, "alice", &cache, &recent).unwrap_err();
        assert!(err.contains("too large"), "{err}");

        // Crafted PNG header claiming 20000x20000 pixels is rejected before full decode.
        let mut bomb = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, // PNG signature
            0x00, 0x00, 0x00, 0x0d, // IHDR length = 13
            b'I', b'H', b'D', b'R',
        ];
        bomb.extend_from_slice(&20_000u32.to_be_bytes());
        bomb.extend_from_slice(&20_000u32.to_be_bytes());
        bomb.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        let bomb_path = tmp.join("bomb.png");
        fs::write(&bomb_path, &bomb).unwrap();
        assert!(prepare_into(&bomb_path, "alice", &cache, &recent).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn avatar_initials_handle_ukrainian_empty_and_odd_names() {
        assert_eq!(avatar_initials("Олена Петренко"), "ОП");
        assert_eq!(avatar_initials("ґанна"), "Ґ");
        assert_eq!(avatar_initials(""), "?");
        assert_eq!(avatar_initials("   \t "), "?");
        assert_eq!(avatar_initials("a b c d"), "AB");
        // German sharp s upper-cases to two letters; still no panic.
        assert_eq!(avatar_initials("ß"), "SS");
    }

    #[test]
    fn blit_icon_circle_survives_corrupt_pixmaps_and_off_surface_targets() {
        let mut surf = ShmSurface::new_offscreen(40, 40);
        // Buffer far shorter than w*h*4 (corrupt / truncated cache entry).
        let short = IconPixmap { w: 64, h: 64, rgba: vec![255; 16] };
        blit_icon_circle(&mut surf, &short, 0, 0, 32, false);
        // Absurd dimensions whose byte count overflows usize.
        let huge = IconPixmap { w: u32::MAX, h: u32::MAX, rgba: Vec::new() };
        blit_icon_circle(&mut surf, &huge, 0, 0, 32, true);
        let ok = IconPixmap { w: 2, h: 2, rgba: [200, 200, 200, 255].repeat(4) };
        for (x, y, size) in [(-100, -100, 32), (39, 39, 32), (0, 0, 0), (0, 0, -5), (-1, -1, 1)] {
            blit_icon_circle(&mut surf, &ok, x, y, size, false);
        }
        blit_icon_circle(&mut surf, &ok, 4, 4, 32, false);
        assert!(surf.pixels().contains(&200));
    }
}

#[cfg(test)]
mod root_tests {
    use super::*;

    /// Only NFUA data roots may be searched, never a folder right below the user's home.
    #[test]
    fn search_roots_stay_inside_nfua_folders() {
        if std::env::var_os("NFUA_APPS_DIR").is_some() {
            return;
        }
        let user = paths::xdg_base(paths::XdgKind::Data).join(paths::ROOT);
        let dirs = [default_avatar_dirs(), gallery_avatar_dirs()].concat();
        assert!(dirs.iter().any(|d| d.starts_with(&user)));
        for d in dirs {
            assert!(
                d.starts_with(&user) || d.starts_with("/usr"),
                "unexpected root {}",
                d.display()
            );
        }
    }
}
