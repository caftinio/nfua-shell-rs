//! Native optional uncomposited Glass Transparency engine for NFUA OS on X11.
//!
//! Architecture (zero compositor, `0.00 ns` fullscreen game tax, `0` idle wakeups on static wallpaper):
//! - **Settings (`GlassConfig`):** persisted in `~/.config/nfua/shell/theme.json` with upgrade-safe
//!   `#[serde(default)]` (`glass_enabled: false` by default).
//! - **Fast Dual-Kawase / 3-Pass Separable Blur Engine:** 4× downsampled integer sliding-window
//!   separable blur (row-major L1-friendly vertical pass) + vibrancy saturation boost (`~1.30x`) +
//!   adaptive **Dark Smoked Glass** & **Light Frosted Glass** shading + 1-LSB 4×4 Bayer dither.
//! - **Zero-Copy Shared Blurred Wallpaper SHM (`$XDG_RUNTIME_DIR/nfua/wallpaper-blur.shm`):**
//!   64-byte seqlock header + 1/4-res pre-blurred BGRA32 pixels (`O_NOFOLLOW`, `0600`, regular file).
//!   Taskbar maps it read-only and samples screen-aligned `(win_x, win_y)` in `<0.05 ms`.
//! - **Tier 1 Pre-Map MIT-SHM Root Backdrop Capture (`capture_backdrop_before_map`):**
//!   Transient shell popups capture the screen rect via MIT-SHM `GetImage` right before mapping,
//!   blur & shade the card interior + Fresnel specular rim + soft Gaussian outer drop shadow onto
//!   sharp outer pad, and map atomically (graceful solid fallback if capture fails).

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map};
use x11rb::connection::Connection;
use x11rb::protocol::shape;
use x11rb::protocol::shm;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, CreateWindowAux, ImageFormat, MapState, PropMode, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::config;
use crate::modern_ui::ModernTokens;
use crate::paths;
use crate::shm_surface::ShmSurface;
use crate::theme;

/// X11 root property updated by `nfua-desktop` whenever `wallpaper-blur.shm` receives a new frame
/// while `glass_enabled == true`.
pub const ATOM_WALLPAPER_BLUR_SEQ: &[u8] = b"_NFUA_WALLPAPER_BLUR_SEQ";

/// X11 root property (`CARDINAL`) bumped by `nfua-wm` when window stacking, visibility, or settled
/// geometry changes while `glass_enabled == true` AND `fullscreen_suspend == false`.
pub const ATOM_GLASS_BACKDROP_GEN: &[u8] = b"_NFUA_GLASS_BACKDROP_GEN";

/// X11 root property (`CARDINAL` `1|0`) maintained by `nfua-wm` while a fullscreen client is active.
pub const ATOM_FULLSCREEN_ACTIVE: &[u8] = b"_NFUA_FULLSCREEN_ACTIVE";

/// X11 root property (`WINDOW[]`) listing currently mapped glass popup windows requesting live
/// full-res desktop frames in `desktop-live.shm`.
pub const ATOM_GLASS_LIVE_USERS: &[u8] = b"_NFUA_GLASS_LIVE_USERS";

/// Returns `true` only when uncomposited glass refresh / backdrop updates are permitted.
///
/// When `fullscreen_suspend` is active (fullscreen game), ALL glass refresh/redirection work is
/// skipped immediately (`0.00 ns` esports tax).
#[inline]
pub const fn should_refresh_glass(glass_enabled: bool, fullscreen_suspend: bool) -> bool {
    glass_enabled && !fullscreen_suspend
}

/// Query root `_NFUA_FULLSCREEN_ACTIVE` (`CARDINAL`); returns `true` when a fullscreen game/client
/// is active and glass refresh must be suspended.
pub fn is_fullscreen_active(conn: &RustConnection, root: Window) -> bool {
    let Ok(cookie) = conn.intern_atom(false, ATOM_FULLSCREEN_ACTIVE) else {
        return false;
    };
    let Ok(atom) = cookie.reply().map(|r| r.atom) else {
        return false;
    };
    if atom == 0 {
        return false;
    }
    conn.get_property(false, root, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32()?.next())
        .is_some_and(|v| v != 0)
}

/// Compact laconic ambient Gaussian drop-shadow sigma (logical px) for Modern (Soft) Glass popups.
const SHADOW_AMB_SIGMA_LPX: f32 = 3.4;
/// Compact ambient Gaussian drop-shadow downward Y offset (logical px).
const SHADOW_AMB_OFFSET_Y_LPX: f32 = 2.4;
/// Subtle tight contact drop-shadow sigma (logical px).
const SHADOW_CON_SIGMA_LPX: f32 = 1.1;
/// Subtle tight contact drop-shadow downward Y offset (logical px).
const SHADOW_CON_OFFSET_Y_LPX: f32 = 0.6;
/// Extra smooth edge-fade margin (logical px) beyond `3.5 * sigma1 + dy1` (~16 lpx total pad).
const SHADOW_EDGE_FADE_LPX: f32 = 1.7;

/// G2 curvature-continuous corner tangent extent along each straight edge (`1.528665 * R`),
/// matching `nfua-wm`'s exact Bezier+arc curvature continuity with zero straight-to-curve kink.
pub const G2_CORNER_EXTENT: f32 = 1.528_665;
const G2_ARC_CENTER: f32 = 1.002;
const G2_ARC_RADIUS: f32 = 0.965;
const G2_ARC_ALPHA: f32 = 0.497_418_84; // 28.50 deg
const G2_P0_X: f32 = G2_CORNER_EXTENT;
const G2_P1_X: f32 = 1.164_134_6;
const G2_P2_X: f32 = 0.825_066_75;
const G2_P3_X: f32 = 0.541_541_8;
const G2_P3_Y: f32 = 0.153_941_5;

/// Outer drop-shadow pad in physical pixels for a transient glass popup.
///
/// Design lock: returns `0` so glass popups stay strictly `card_w x card_h` without an outer
/// drop-shadow halo box, while keeping razor-smooth G2 rounded corners, the single 1 px Fresnel
/// rim, and live `desktop-live.shm` refresh for both the glass interior and G2 corner triangles.
#[inline]
pub fn shadow_pad_px(_scale: f32, _modern: bool, _glass_enabled: bool) -> i32 {
    0
}

/// Consistent physical corner radius for transient glass popups (Start Menu, Action Center,
/// Search UI, OSD, Context Menus): `12 lpx` rounded in Modern (Soft), strict `0` in Classic 90°.
#[inline]
pub fn popup_corner_radius(modern: bool, card_w: i32, card_h: i32, scale: f32) -> i32 {
    if modern {
        ModernTokens::radius_px(12, card_w, card_h, scale)
    } else {
        0
    }
}

/// Calibrated translucent hover pill RGBA (straight alpha `0..=255`) for crisp legibility on both
/// Dark Smoked Glass and Light Frosted Glass across all 3 strength presets.
#[inline]
pub const fn glass_hover_pill_rgba(light: bool, accent: (u8, u8, u8)) -> (u8, u8, u8, u8) {
    if light {
        // Subtle cool accent-tinted frost pill keeping dark text >= 7:1 contrast
        let r = ((accent.0 as u16 * 3 + 220 * 5) / 8) as u8;
        let g = ((accent.1 as u16 * 3 + 230 * 5) / 8) as u8;
        let b = ((accent.2 as u16 * 3 + 245 * 5) / 8) as u8;
        (r, g, b, 92)
    } else {
        // Luminous cool-white glass highlight keeping white text >= 4.5:1 even over white backdrops
        let r = ((accent.0 as u16 + 240 * 7) / 8) as u8;
        let g = ((accent.1 as u16 + 246 * 7) / 8) as u8;
        let b = ((accent.2 as u16 + 255 * 7) / 8) as u8;
        (r, g, b, 34)
    }
}

/// Calibrated translucent pressed/selected pill RGBA for glass surfaces.
#[inline]
pub const fn glass_pressed_pill_rgba(light: bool, accent: (u8, u8, u8)) -> (u8, u8, u8, u8) {
    if light {
        let r = ((accent.0 as u16 * 5 + 210 * 3) / 8) as u8;
        let g = ((accent.1 as u16 * 5 + 225 * 3) / 8) as u8;
        let b = ((accent.2 as u16 * 5 + 245 * 3) / 8) as u8;
        (r, g, b, 124)
    } else {
        (255, 255, 255, 68)
    }
}

/// Calibrated hairline separator RGBA on Dark Smoked / Light Frosted Glass.
#[inline]
pub const fn glass_separator_rgba(light: bool) -> (u8, u8, u8, u8) {
    if light {
        (20, 28, 40, 42)
    } else {
        (255, 255, 255, 42)
    }
}

/// Evaluate the unit-radius G2 ease-in cubic Bezier `B1(t)` and its 1st/2nd derivatives at `t ∈ [0, 1]`.
#[inline]
fn g2_bezier_eval(t: f32) -> (f32, f32, f32, f32, f32, f32) {
    let u = 1.0 - t;
    let uu = u * u;
    let tt = t * t;
    let x = uu * u * G2_P0_X + 3.0 * uu * t * G2_P1_X + 3.0 * u * tt * G2_P2_X + tt * t * G2_P3_X;
    let y = tt * t * G2_P3_Y;
    let dx = 3.0 * uu * (G2_P1_X - G2_P0_X)
        + 6.0 * u * t * (G2_P2_X - G2_P1_X)
        + 3.0 * tt * (G2_P3_X - G2_P2_X);
    let dy = 3.0 * tt * G2_P3_Y;
    let ddx = 6.0 * u * (G2_P2_X - 2.0 * G2_P1_X + G2_P0_X)
        + 6.0 * t * (G2_P3_X - 2.0 * G2_P2_X + G2_P1_X);
    let ddy = 6.0 * t * G2_P3_Y;
    (x, y, dx, dy, ddx, ddy)
}

/// Exact Euclidean signed distance (in unit-`R` coordinates) from canonical Top-Left point `(px, py)`
/// (origin `(0, 0)` at outer vertex, `+x` right, `+y` down) to the G2 curvature-continuous corner.
/// Negative inside the rounded card, `0.0` on the boundary, positive outside (`|∇sdf| == 1.0`).
#[inline]
pub fn g2_corner_sdf_unit(px: f32, py: f32) -> f32 {
    let (u, v) = if px >= py { (px, py) } else { (py, px) };

    let rx = u.max(G2_CORNER_EXTENT);
    let d_ray = (u - rx).hypot(v);
    let s_ray = if v < 0.0 { 1.0f32 } else { -1.0f32 };

    let adx = u - G2_ARC_CENTER;
    let ady = v - G2_ARC_CENTER;
    let raw_ang = if adx < 0.0 || ady < 0.0 {
        (-adx).atan2(-ady)
    } else {
        std::f32::consts::FRAC_PI_4
    };
    let ang = raw_ang.clamp(G2_ARC_ALPHA, std::f32::consts::FRAC_PI_4);
    let ax = G2_ARC_CENTER - G2_ARC_RADIUS * ang.sin();
    let ay = G2_ARC_CENTER - G2_ARC_RADIUS * ang.cos();
    let d_arc = (u - ax).hypot(v - ay);
    let s_arc = if adx.hypot(ady) > G2_ARC_RADIUS {
        1.0f32
    } else {
        -1.0f32
    };

    let mut best_t = 0.0f32;
    let mut best_d2 = f32::INFINITY;
    for i in 0..=8 {
        let t = (i as f32) * 0.125;
        let (bx, by, _, _, _, _) = g2_bezier_eval(t);
        let d2 = (u - bx) * (u - bx) + (v - by) * (v - by);
        if d2 < best_d2 {
            best_d2 = d2;
            best_t = t;
        }
    }
    let mut t = best_t;
    for _ in 0..5 {
        let (bx, by, dx, dy, ddx, ddy) = g2_bezier_eval(t);
        let (ex, ey) = (bx - u, by - v);
        let g = ex * dx + ey * dy;
        let gp = dx * dx + dy * dy + ex * ddx + ey * ddy;
        if gp.abs() > 1e-10 {
            t = (t - g / gp).clamp(0.0, 1.0);
        }
    }
    let (bx, by, dx, dy, _, _) = g2_bezier_eval(t);
    let d_bez = (u - bx).hypot(v - by);
    let outward = (u - bx) * (-dy) + (v - by) * dx;
    let s_bez = if outward > 0.0 { 1.0f32 } else { -1.0f32 };

    let (mut best_d, mut best_s) = (d_ray, s_ray);
    if d_bez < best_d {
        best_d = d_bez;
        best_s = s_bez;
    }
    if d_arc < best_d {
        best_d = d_arc;
        best_s = s_arc;
    }
    best_s * best_d
}

/// Exact G2 (`1.528665 * R`) curvature-continuous signed distance from pixel center `(lx, ly)` to
/// a rounded rectangle `[0..w] × [0..h]` with nominal radius `r`.
/// Negative inside, `0.0` on boundary, positive outside.
#[inline]
pub fn g2_rounded_rect_sdf(lx: f32, ly: f32, w: f32, h: f32, r: f32) -> f32 {
    if r <= 0.0 {
        let hw = w * 0.5;
        let hh = h * 0.5;
        let qx = (lx - hw).abs() - hw;
        let qy = (ly - hh).abs() - hh;
        return qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0);
    }
    let max_r = (w.min(h) * 0.5) / G2_CORNER_EXTENT;
    let eff_r = r.min(max_r).max(0.0);
    if eff_r <= 0.001 {
        let hw = w * 0.5;
        let hh = h * 0.5;
        let qx = (lx - hw).abs() - hw;
        let qy = (ly - hh).abs() - hh;
        return qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0);
    }
    let px = if lx <= w * 0.5 { lx } else { w - lx };
    let py = if ly <= h * 0.5 { ly } else { h - ly };
    let ext = G2_CORNER_EXTENT * eff_r;
    if px >= ext && py >= ext {
        return -px.min(py);
    }
    if px >= ext {
        return -py;
    }
    if py >= ext {
        return -px;
    }
    g2_corner_sdf_unit(px / eff_r, py / eff_r) * eff_r
}

/// G2 corner extent in physical pixels for nominal radius `r` on a `w × h` rect.
#[inline]
fn g2_corner_band_px(r: i32, w: i32, h: i32) -> i32 {
    if r <= 0 || w <= 0 || h <= 0 {
        return 0;
    }
    let max_r = (w.min(h) as f32 * 0.5) / G2_CORNER_EXTENT;
    let eff_r = (r as f32).min(max_r).max(0.0);
    (G2_CORNER_EXTENT * eff_r).ceil() as i32
}

/// Evaluate refined multi-layer diffuse Gaussian popup shadow alpha at signed distance `card_dist`
/// (unshifted card), `amb_dist` (ambient shifted), and `con_dist` (contact shifted).
/// Smoothly tapers to exact `0.0` at `card_dist >= shadow_pad_px - 1` so there is ZERO
/// rectangular shadow cutoff over `#FFFFFF` white.
#[inline]
pub fn popup_shadow_alpha(
    card_dist: f32,
    amb_dist: f32,
    con_dist: f32,
    scale: f32,
    light: bool,
) -> f32 {
    let pad_f = ((3.5 * SHADOW_AMB_SIGMA_LPX + SHADOW_AMB_OFFSET_Y_LPX + SHADOW_EDGE_FADE_LPX)
        * scale)
        .ceil()
        .max(12.0);
    let fade_limit = (pad_f - 1.0).max(1.0);
    if card_dist >= fade_limit {
        return 0.0;
    }
    let sigma_amb = (SHADOW_AMB_SIGMA_LPX * scale).max(2.0);
    let sigma_con = (SHADOW_CON_SIGMA_LPX * scale).max(0.8);
    let alpha_amb = if light { 0.14_f32 } else { 0.15_f32 };
    let alpha_con = if light { 0.11_f32 } else { 0.12_f32 };

    let ad = amb_dist.max(0.0);
    let cd = con_dist.max(0.0);
    let a_amb = alpha_amb * (-ad * ad / (2.0 * sigma_amb * sigma_amb)).exp();
    let a_con = alpha_con * (-cd * cd / (2.0 * sigma_con * sigma_con)).exp();
    let raw = 1.0 - (1.0 - a_amb) * (1.0 - a_con);

    // Pure analytical dual-Gaussian for the inner 76% of pad, then C1 smoothstep to exact 0.0 at pad - 1.
    let u = (card_dist.max(0.0) / fade_limit).clamp(0.0, 1.0);
    let taper = if u <= 0.76 {
        1.0
    } else {
        let s = (u - 0.76) / 0.24;
        (1.0 - s * s * (3.0 - 2.0 * s)).max(0.0)
    };
    raw * taper
}

/// Magic bytes for the shared blurred wallpaper SHM header.
pub const WALLPAPER_BLUR_MAGIC: [u8; 8] = *b"NFUABLR1";

/// Byte size of [`WallpaperBlurHeader`] (cache-line aligned).
pub const WALLPAPER_BLUR_HEADER_SIZE: usize = 64;

/// Flag bit: published from an active live wallpaper frame (`Live144Hz`).
pub const WALLPAPER_BLUR_FLAG_LIVE: u32 = 1 << 0;

/// Flag bit: published once as a static snapshot (`StaticSnapshot` or static picture).
pub const WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT: u32 = 1 << 1;

/// Magic bytes for the shared live desktop frame SHM header.
pub const DESKTOP_LIVE_MAGIC: [u8; 8] = *b"NFUADLV1";

/// Format version for `desktop-live.shm`.
pub const DESKTOP_LIVE_VERSION: u32 = 1;

/// Byte size of [`DesktopLiveHeader`] (cache-line aligned).
pub const DESKTOP_LIVE_HEADER_SIZE: usize = 64;

/// Flag bit: published from an active live wallpaper frame (`Live144Hz`).
pub const DESKTOP_LIVE_FLAG_LIVE: u32 = 1 << 0;

/// Flag bit: published from a static/snapshot desktop surface.
pub const DESKTOP_LIVE_FLAG_STATIC: u32 = 1 << 1;

/// Maximum accepted dimension in `desktop-live.shm` (guards untrusted/corrupt header bounds).
const MAX_DESKTOP_LIVE_DIM: u32 = 8192;

/// Maximum accepted file size for `desktop-live.shm` (256 MiB, fits 2 × 4K/5K slots).
const MAX_DESKTOP_LIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum accepted dimension in `wallpaper-blur.shm` (guards untrusted/corrupt header bounds).
const MAX_BLUR_SHM_DIM: u32 = 4096;

/// Maximum accepted file size for `wallpaper-blur.shm` (64 MiB).
const MAX_BLUR_SHM_BYTES: u64 = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Configuration & Persistence (Upgrade-Safe `#[serde(default)]`)
// ---------------------------------------------------------------------------

/// Blur intensity and frost level for uncomposited glass surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlassStrength {
    Subtle,
    #[default]
    Balanced,
    Frosted,
}

impl GlassStrength {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subtle => "subtle",
            Self::Balanced => "balanced",
            Self::Frosted => "frosted",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "subtle" | "light" | "low" => Some(Self::Subtle),
            "balanced" | "medium" | "default" => Some(Self::Balanced),
            "frosted" | "strong" | "heavy" | "high" => Some(Self::Frosted),
            _ => None,
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Subtle => 0,
            Self::Balanced => 1,
            Self::Frosted => 2,
        }
    }

    /// 1/4-res blur radius and pass count.
    pub fn blur_params(self) -> (u32, u32) {
        match self {
            Self::Subtle => (4, 2),
            Self::Balanced => (6, 3),
            Self::Frosted => (10, 3),
        }
    }
}

/// How glass surfaces interact with live animated wallpapers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlassLiveMode {
    #[default]
    #[serde(rename = "live144hz", alias = "live_144hz", alias = "live")]
    Live144Hz,
    #[serde(rename = "static_snapshot", alias = "static")]
    StaticSnapshot,
}

impl GlassLiveMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live144Hz => "live144hz",
            Self::StaticSnapshot => "static_snapshot",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "live144hz" | "live_144hz" | "live" | "144hz" => Some(Self::Live144Hz),
            "static_snapshot" | "static" | "snapshot" => Some(Self::StaticSnapshot),
            _ => None,
        }
    }
}

/// Persisted glass transparency configuration in `~/.config/nfua/shell/theme.json`.
///
/// Uses `#[serde(default)]` so existing `theme.json` files without glass keys upgrade seamlessly
/// with `glass_enabled = false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlassConfig {
    pub glass_enabled: bool,
    pub glass_strength: GlassStrength,
    pub glass_live_wallpaper: GlassLiveMode,
}

impl Default for GlassConfig {
    fn default() -> Self {
        Self {
            glass_enabled: false,
            glass_strength: GlassStrength::Balanced,
            glass_live_wallpaper: GlassLiveMode::Live144Hz,
        }
    }
}

fn parse_bool_env(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// Parse `GlassConfig` from raw JSON text (upgrade-safe; corrupt/unknown fields fall back cleanly).
pub fn parse_config_str(raw: &str) -> GlassConfig {
    if let Ok(cfg) = serde_json::from_str::<GlassConfig>(raw) {
        return cfg;
    }
    // Tolerant fallback if a sibling or string casing differs from strict serde enum variants.
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return GlassConfig::default();
    };
    let Some(obj) = val.as_object() else {
        return GlassConfig::default();
    };
    let mut cfg = GlassConfig::default();
    if let Some(b) = obj.get("glass_enabled").and_then(|v| v.as_bool()) {
        cfg.glass_enabled = b;
    }
    if let Some(s) = obj
        .get("glass_strength")
        .and_then(|v| v.as_str())
        .and_then(GlassStrength::from_str_opt)
    {
        cfg.glass_strength = s;
    }
    if let Some(m) = obj
        .get("glass_live_wallpaper")
        .and_then(|v| v.as_str())
        .and_then(GlassLiveMode::from_str_opt)
    {
        cfg.glass_live_wallpaper = m;
    }
    cfg
}

/// Read `GlassConfig` from an explicit `theme.json` path.
pub fn read_config_from(path: &Path) -> GlassConfig {
    match fs::read_to_string(path) {
        Ok(raw) => parse_config_str(&raw),
        Err(_) => GlassConfig::default(),
    }
}

/// Read effective `GlassConfig`, honoring optional `NFUA_SHELL_GLASS*` environment overrides.
pub fn current_config() -> GlassConfig {
    let mut cfg = read_config_from(&theme::theme_file());
    if let Ok(pin) = env::var("NFUA_SHELL_GLASS") {
        if let Some(b) = parse_bool_env(&pin) {
            cfg.glass_enabled = b;
        }
    }
    if let Ok(pin) = env::var("NFUA_SHELL_GLASS_STRENGTH") {
        if let Some(s) = GlassStrength::from_str_opt(&pin) {
            cfg.glass_strength = s;
        }
    }
    if let Ok(pin) = env::var("NFUA_SHELL_GLASS_LIVE") {
        if let Some(m) = GlassLiveMode::from_str_opt(&pin) {
            cfg.glass_live_wallpaper = m;
        }
    }
    cfg
}

/// Atomically persist `GlassConfig` fields into `path` while preserving all sibling theme keys.
pub fn write_config_to(path: &Path, cfg: GlassConfig) -> Result<(), String> {
    let mut patch = Map::new();
    patch.insert("glass_enabled".into(), json!(cfg.glass_enabled));
    patch.insert("glass_strength".into(), json!(cfg.glass_strength.as_str()));
    patch.insert(
        "glass_live_wallpaper".into(),
        json!(cfg.glass_live_wallpaper.as_str()),
    );
    config::merge_write(path, &patch, &[], true).map_err(|e| format!("write glass config: {e}"))?;
    Ok(())
}

/// Atomically persist `GlassConfig` into `~/.config/nfua/shell/theme.json` and nudge live shell daemons.
pub fn write_config(cfg: GlassConfig) -> Result<(), String> {
    write_config_to(&theme::theme_file(), cfg)?;
    theme::reload_shell_daemons(&[
        "nfua-desktop",
        "nfua-taskbar",
        "nfua-startmenu",
        "nfua-actioncenter",
        "nfua-search-ui",
    ]);
    Ok(())
}

// ---------------------------------------------------------------------------
// Adaptive Glass Shading Parameters & Fast Integer Blur Engine
// ---------------------------------------------------------------------------

/// 4×4 Bayer ordered-dither matrix (`0..15`), zero 8-bit gradient banding.
const BAYER_4X4: [i32; 16] = [
    0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5,
];

/// Adaptive shading profile for Dark Smoked Glass or Light Frosted Glass.
#[derive(Debug, Clone, Copy)]
pub struct GlassShade {
    /// Tint RGB colour `(r, g, b)`.
    pub tint: (u8, u8, u8),
    /// Tint alpha in `0..=256`.
    pub tint_alpha: i32,
    /// Saturation multiplier in 8.8 fixed point (`333` ≈ `1.30x`).
    pub sat_fp: i32,
    /// Top Fresnel glaze luminance boost in `0..=256`.
    pub top_sheen: i32,
    /// Outer hairline border RGBA (straight alpha `0..=255`).
    pub outer_border: (u8, u8, u8, u8),
    /// Inner top Fresnel specular rim RGBA (straight alpha `0..=255`).
    pub inner_top_rim: (u8, u8, u8, u8),
    /// Inner side/bottom Fresnel specular rim RGBA (straight alpha `0..=255`).
    pub inner_side_rim: (u8, u8, u8, u8),
}

impl GlassShade {
    /// Adaptive Dark Smoked Glass / Light Frosted Glass parameters calibrated for WCAG AAA text contrast.
    pub const fn for_mode(light: bool, strength: GlassStrength) -> Self {
        if light {
            let (tint, tint_alpha, sat_fp, top_sheen) = match strength {
                GlassStrength::Subtle => ((246, 248, 252), 168, 340, 24),
                GlassStrength::Balanced => ((244, 246, 250), 188, 333, 28),
                GlassStrength::Frosted => ((241, 244, 248), 210, 318, 32),
            };
            Self {
                tint,
                tint_alpha,
                sat_fp,
                top_sheen,
                outer_border: (28, 34, 46, 44),
                inner_top_rim: (255, 255, 255, 185),
                inner_side_rim: (255, 255, 255, 115),
            }
        } else {
            let (tint, tint_alpha, sat_fp, top_sheen) = match strength {
                GlassStrength::Subtle => ((18, 22, 30), 174, 342, 16),
                GlassStrength::Balanced => ((15, 19, 27), 188, 333, 18),
                GlassStrength::Frosted => ((13, 16, 23), 208, 320, 20),
            };
            Self {
                tint,
                tint_alpha,
                sat_fp,
                top_sheen,
                outer_border: (8, 10, 14, 96),
                inner_top_rim: (255, 255, 255, 50),
                inner_side_rim: (255, 255, 255, 24),
            }
        }
    }
}

/// Fast 4× BGRA32 downsampler into tightly packed `(dw, dh)` output.
///
/// Uses a 4-tap strided box sample `(0,0), (2,0), (0,2), (2,2)` per 4×4 block so 4K frames read
/// 4× fewer cache lines while remaining completely alias-free after the subsequent multi-pass blur.
pub fn downsample_4x_bgra(src: &[u8], w: u32, h: u32, dst: &mut Vec<u8>) -> (u32, u32) {
    if w == 0 || h == 0 || src.len() < (w as usize) * (h as usize) * 4 {
        dst.clear();
        return (0, 0);
    }
    let dw = w.div_ceil(4).max(1);
    let dh = h.div_ceil(4).max(1);
    let need = (dw as usize) * (dh as usize) * 4;
    dst.resize(need, 0);

    let w_us = w as usize;
    let h_us = h as usize;
    let dw_us = dw as usize;
    let dh_us = dh as usize;
    let src_stride = w_us * 4;

    for dy in 0..dh_us {
        let sy0 = (dy * 4).min(h_us - 1);
        let sy1 = (dy * 4 + 2).min(h_us - 1);
        let row0 = &src[sy0 * src_stride..(sy0 + 1) * src_stride];
        let row1 = &src[sy1 * src_stride..(sy1 + 1) * src_stride];
        let dst_row = &mut dst[dy * dw_us * 4..(dy + 1) * dw_us * 4];

        let full_cols = w_us / 4;
        for dx in 0..full_cols {
            let x0 = dx * 16;
            let x1 = x0 + 8;
            let b = (row0[x0] as u32
                + row0[x1] as u32
                + row1[x0] as u32
                + row1[x1] as u32
                + 2)
                >> 2;
            let g = (row0[x0 + 1] as u32
                + row0[x1 + 1] as u32
                + row1[x0 + 1] as u32
                + row1[x1 + 1] as u32
                + 2)
                >> 2;
            let r = (row0[x0 + 2] as u32
                + row0[x1 + 2] as u32
                + row1[x0 + 2] as u32
                + row1[x1 + 2] as u32
                + 2)
                >> 2;
            let o = dx * 4;
            dst_row[o] = b as u8;
            dst_row[o + 1] = g as u8;
            dst_row[o + 2] = r as u8;
            dst_row[o + 3] = 255;
        }
        for dx in full_cols..dw_us {
            let sx0 = (dx * 4).min(w_us - 1) * 4;
            let sx1 = (dx * 4 + 2).min(w_us - 1) * 4;
            let b = (row0[sx0] as u32
                + row0[sx1] as u32
                + row1[sx0] as u32
                + row1[sx1] as u32
                + 2)
                >> 2;
            let g = (row0[sx0 + 1] as u32
                + row0[sx1 + 1] as u32
                + row1[sx0 + 1] as u32
                + row1[sx1 + 1] as u32
                + 2)
                >> 2;
            let r = (row0[sx0 + 2] as u32
                + row0[sx1 + 2] as u32
                + row1[sx0 + 2] as u32
                + row1[sx1 + 2] as u32
                + 2)
                >> 2;
            let o = dx * 4;
            dst_row[o] = b as u8;
            dst_row[o + 1] = g as u8;
            dst_row[o + 2] = r as u8;
            dst_row[o + 3] = 255;
        }
    }
    (dw, dh)
}

/// Fast 4× BGRA32 downsampler for a sub-rectangle `(rx, ry, rw, rh)` of `src (src_w × src_h)`.
#[allow(clippy::too_many_arguments)]
pub fn downsample_4x_rect_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    rx: i32,
    ry: i32,
    rw: u32,
    rh: u32,
    dst: &mut Vec<u8>,
) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || rw == 0 || rh == 0 {
        dst.clear();
        return (0, 0);
    }
    if src.len() < (src_w as usize) * (src_h as usize) * 4 {
        dst.clear();
        return (0, 0);
    }
    if rx == 0 && ry == 0 && rw == src_w && rh == src_h {
        return downsample_4x_bgra(src, src_w, src_h, dst);
    }
    let dw = rw.div_ceil(4).max(1);
    let dh = rh.div_ceil(4).max(1);
    dst.resize((dw as usize) * (dh as usize) * 4, 0);

    let max_x = (src_w as i32) - 1;
    let max_y = (src_h as i32) - 1;
    let stride = (src_w as usize) * 4;
    let dw_us = dw as usize;
    let dh_us = dh as usize;

    for dy in 0..dh_us {
        let sy0 = (ry + (dy as i32) * 4).clamp(0, max_y) as usize;
        let sy1 = (ry + (dy as i32) * 4 + 2).clamp(0, max_y) as usize;
        let row0 = &src[sy0 * stride..(sy0 + 1) * stride];
        let row1 = &src[sy1 * stride..(sy1 + 1) * stride];
        let dst_row = &mut dst[dy * dw_us * 4..(dy + 1) * dw_us * 4];
        for dx in 0..dw_us {
            let sx0 = ((rx + (dx as i32) * 4).clamp(0, max_x) as usize) * 4;
            let sx1 = ((rx + (dx as i32) * 4 + 2).clamp(0, max_x) as usize) * 4;
            let b = (row0[sx0] as u32
                + row0[sx1] as u32
                + row1[sx0] as u32
                + row1[sx1] as u32
                + 2)
                >> 2;
            let g = (row0[sx0 + 1] as u32
                + row0[sx1 + 1] as u32
                + row1[sx0 + 1] as u32
                + row1[sx1 + 1] as u32
                + 2)
                >> 2;
            let r = (row0[sx0 + 2] as u32
                + row0[sx1 + 2] as u32
                + row1[sx0 + 2] as u32
                + row1[sx1 + 2] as u32
                + 2)
                >> 2;
            let o = dx * 4;
            dst_row[o] = b as u8;
            dst_row[o + 1] = g as u8;
            dst_row[o + 2] = r as u8;
            dst_row[o + 3] = 255;
        }
    }
    (dw, dh)
}

/// Cache-friendly multi-pass O(1) separable sliding-window blur on BGRA32 in-place.
///
/// Uses 32-bit fixed-point reciprocal multiplication (zero division in inner loops) and a
/// row-major vertical accumulation strip so memory access is 100% sequential in both H and V passes.
pub fn blur_bgra_separable(
    buf: &mut [u8],
    scratch: &mut Vec<u8>,
    w: u32,
    h: u32,
    radius: u32,
    passes: u32,
) {
    let w_us = w as usize;
    let h_us = h as usize;
    let total = w_us * h_us * 4;
    if w_us <= 1 || h_us <= 1 || radius == 0 || passes == 0 || buf.len() < total {
        return;
    }
    scratch.resize(total, 0);
    let mut acc_row = vec![0u32; w_us * 4];

    let r_h = (radius as usize).min(w_us - 1);
    let r_v = (radius as usize).min(h_us - 1);
    let win_h = (2 * r_h + 1) as u32;
    let win_v = (2 * r_v + 1) as u32;
    let inv_h = ((1u64 << 16) + (win_h as u64) / 2) / (win_h as u64);
    let inv_v = ((1u64 << 16) + (win_v as u64) / 2) / (win_v as u64);
    let inv_h32 = inv_h as u32;
    let inv_v32 = inv_v as u32;
    let stride = w_us * 4;

    for _ in 0..passes {
        // Horizontal pass: buf -> scratch
        for y in 0..h_us {
            let src = &buf[y * stride..(y + 1) * stride];
            let dst = &mut scratch[y * stride..(y + 1) * stride];

            let mut ab = (src[0] as u32) * (r_h as u32 + 1);
            let mut ag = (src[1] as u32) * (r_h as u32 + 1);
            let mut ar = (src[2] as u32) * (r_h as u32 + 1);
            for k in 1..=r_h {
                let o = k.min(w_us - 1) * 4;
                ab += src[o] as u32;
                ag += src[o + 1] as u32;
                ar += src[o + 2] as u32;
            }
            for x in 0..w_us {
                let o = x * 4;
                dst[o] = ((ab.wrapping_mul(inv_h32)) >> 16) as u8;
                dst[o + 1] = ((ag.wrapping_mul(inv_h32)) >> 16) as u8;
                dst[o + 2] = ((ar.wrapping_mul(inv_h32)) >> 16) as u8;
                dst[o + 3] = 255;

                let sub_x = x.saturating_sub(r_h) * 4;
                let add_x = (x + r_h + 1).min(w_us - 1) * 4;
                ab = ab + src[add_x] as u32 - src[sub_x] as u32;
                ag = ag + src[add_x + 1] as u32 - src[sub_x + 1] as u32;
                ar = ar + src[add_x + 2] as u32 - src[sub_x + 2] as u32;
            }
        }

        // Vertical pass (row-major sequential, 4-lane SIMD-friendly!): scratch -> buf
        let first_row = &scratch[0..stride];
        let init_mult = r_v as u32 + 1;
        for (a, &s) in acc_row.iter_mut().zip(first_row.iter()) {
            *a = (s as u32) * init_mult;
        }
        for k in 1..=r_v {
            let ky = k.min(h_us - 1);
            let row = &scratch[ky * stride..(ky + 1) * stride];
            for (a, &s) in acc_row.iter_mut().zip(row.iter()) {
                *a += s as u32;
            }
        }

        for y in 0..h_us {
            let dst = &mut buf[y * stride..(y + 1) * stride];
            for (d, &a) in dst.iter_mut().zip(acc_row.iter()) {
                *d = (a.wrapping_mul(inv_v32) >> 16) as u8;
            }

            let sub_y = y.saturating_sub(r_v);
            let add_y = (y + r_v + 1).min(h_us - 1);
            if sub_y != add_y {
                let r_sub = &scratch[sub_y * stride..(sub_y + 1) * stride];
                let r_add = &scratch[add_y * stride..(add_y + 1) * stride];
                for ((a, &add_v), &sub_v) in acc_row.iter_mut().zip(r_add.iter()).zip(r_sub.iter()) {
                    *a = *a + (add_v as u32) - (sub_v as u32);
                }
            }
        }
    }
}

/// Horizontally bilinear-upsample a pre-shaded 1/4-res BGRA row into `out_row` (`span_w * 4` bytes).
fn upsample_row_h(
    src_row: &[u8],
    x_off0: &[usize],
    x_off1: &[usize],
    x_frac: &[u16],
    out_row: &mut [u8],
) {
    for (i, out_px) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let o0 = x_off0[i];
        let o1 = x_off1[i];
        let fx = x_frac[i];
        let ifx = 256 - fx;
        out_px[0] = ((src_row[o0] as u16 * ifx + src_row[o1] as u16 * fx + 128) >> 8) as u8;
        out_px[1] = ((src_row[o0 + 1] as u16 * ifx + src_row[o1 + 1] as u16 * fx + 128) >> 8) as u8;
        out_px[2] = ((src_row[o0 + 2] as u16 * ifx + src_row[o1 + 2] as u16 * fx + 128) >> 8) as u8;
        out_px[3] = 255;
    }
}

/// Shade a 1/4-res blurred BGRA row with vibrancy saturation boost + adaptive Dark/Light tint
/// into `shaded_row` (same length as `src_row`).
fn shade_quarter_row(src_row: &[u8], shaded_row: &mut [u8], shade: &GlassShade) {
    let ta = shade.tint_alpha;
    let inv_ta = 256 - ta;
    let tb_pre = (shade.tint.2 as i32) * ta;
    let tg_pre = (shade.tint.1 as i32) * ta;
    let tr_pre = (shade.tint.0 as i32) * ta;
    let sat_fp = shade.sat_fp;

    for (s, d) in src_row
        .as_chunks::<4>()
        .0
        .iter()
        .zip(shaded_row.as_chunks_mut::<4>().0.iter_mut())
    {
        let b = s[0] as i32;
        let g = s[1] as i32;
        let r = s[2] as i32;
        let luma = (77 * r + 150 * g + 29 * b) >> 8;
        let sb = (luma + (((b - luma) * sat_fp) >> 8)).clamp(0, 255);
        let sg = (luma + (((g - luma) * sat_fp) >> 8)).clamp(0, 255);
        let sr = (luma + (((r - luma) * sat_fp) >> 8)).clamp(0, 255);
        d[0] = ((sb * inv_ta + tb_pre + 128) >> 8).clamp(0, 255) as u8;
        d[1] = ((sg * inv_ta + tg_pre + 128) >> 8).clamp(0, 255) as u8;
        d[2] = ((sr * inv_ta + tr_pre + 128) >> 8).clamp(0, 255) as u8;
        d[3] = 255;
    }
}

/// Fused row-cached bilinear upsample + vibrancy saturation boost + adaptive Dark/Light glass tint
/// + top Fresnel sheen + 1-LSB 4×4 Bayer ordered dither into a destination rectangle of `dst_bgra`.
///
/// Vibrancy & tint execute on the 1/4-res source rows (`16×` fewer pixels), horizontal bilinear
/// upsampling caches the active pair of source rows (`4×` fewer rows), and vertical interpolation +
/// 4×4 Bayer dither streams contiguously across scanlines so LLVM auto-vectorizes the inner loop.
#[allow(clippy::too_many_arguments)]
pub fn upsample_and_shade_glass_rect(
    blurred: &[u8],
    bw: u32,
    bh: u32,
    dst_bgra: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dst_x: i32,
    dst_y: i32,
    rect_w: i32,
    rect_h: i32,
    src_x0: f32,
    src_y0: f32,
    src_w: f32,
    src_h: f32,
    corner_radius: i32,
    light: bool,
    strength: GlassStrength,
) {
    if bw == 0 || bh == 0 || rect_w <= 0 || rect_h <= 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let bw_us = bw as usize;
    let bh_us = bh as usize;
    if blurred.len() < bw_us * bh_us * 4 || dst_bgra.len() < (dst_w as usize) * (dst_h as usize) * 4
    {
        return;
    }

    let shade = GlassShade::for_mode(light, strength);
    let sheen_max = shade.top_sheen;
    let sheen_rows = (rect_h / 3).max(1);

    let max_bx = (bw as i32 - 1).max(0);
    let max_by = (bh as i32 - 1).max(0);
    let bw_stride = bw_us * 4;
    let dst_stride = (dst_w as usize) * 4;

    let step_x_fp = ((src_w / (rect_w as f32).max(1.0)) * 256.0).round() as i32;
    let step_y_fp = ((src_h / (rect_h as f32).max(1.0)) * 256.0).round() as i32;
    let base_x_fp =
        ((src_x0 + 0.5 * (src_w / (rect_w as f32).max(1.0)) - 0.5) * 256.0).round() as i32;
    let base_y_fp =
        ((src_y0 + 0.5 * (src_h / (rect_h as f32).max(1.0)) - 0.5) * 256.0).round() as i32;

    let y_start = dst_y.max(0);
    let y_end = (dst_y + rect_h).min(dst_h as i32);
    let x_start = dst_x.max(0);
    let x_end = (dst_x + rect_w).min(dst_w as i32);
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let r = corner_radius.clamp(0, (rect_w.min(rect_h)) / 2);
    let corner_ext = g2_corner_band_px(r, rect_w, rect_h);

    // Precompute X sample offsets/fractions once for the scanline span.
    let span_w = (x_end - x_start) as usize;
    let mut x_off0 = Vec::with_capacity(span_w);
    let mut x_off1 = Vec::with_capacity(span_w);
    let mut x_frac = Vec::with_capacity(span_w);
    for px in x_start..x_end {
        let lx = px - dst_x;
        let sx_fp = (base_x_fp + lx * step_x_fp).clamp(0, max_bx * 256);
        let ix0 = (sx_fp >> 8).min(max_bx) as usize;
        let ix1 = (ix0 + 1).min(max_bx as usize);
        x_off0.push(ix0 * 4);
        x_off1.push(ix1 * 4);
        x_frac.push((sx_fp & 255) as u16);
    }

    // Two cached horizontally upsampled & shaded rows for consecutive source Y rows.
    let mut shaded_q = vec![0u8; bw_stride];
    let mut u_row0 = vec![0u8; span_w * 4];
    let mut u_row1 = vec![0u8; span_w * 4];
    let mut cached_y0 = usize::MAX;
    let mut cached_y1 = usize::MAX;

    let load_row = |iy: usize,
                    shaded_q: &mut [u8],
                    out: &mut [u8],
                    x_off0: &[usize],
                    x_off1: &[usize],
                    x_frac: &[u16]| {
        let src_row = &blurred[iy * bw_stride..(iy + 1) * bw_stride];
        shade_quarter_row(src_row, shaded_q, &shade);
        upsample_row_h(shaded_q, x_off0, x_off1, x_frac, out);
    };

    for py in y_start..y_end {
        let ly = py - dst_y;
        let sy_fp = (base_y_fp + ly * step_y_fp).clamp(0, max_by * 256);
        let iy0 = (sy_fp >> 8).min(max_by) as usize;
        let iy1 = (iy0 + 1).min(max_by as usize);
        let fy = (sy_fp & 255) as u16;
        let ify = 256 - fy;

        if iy0 != cached_y0 {
            if iy0 == cached_y1 {
                std::mem::swap(&mut u_row0, &mut u_row1);
                cached_y0 = cached_y1;
                cached_y1 = usize::MAX;
            } else {
                load_row(iy0, &mut shaded_q, &mut u_row0, &x_off0, &x_off1, &x_frac);
                cached_y0 = iy0;
            }
        }
        if iy1 != cached_y1 {
            if iy1 == cached_y0 {
                u_row1.copy_from_slice(&u_row0);
            } else {
                load_row(iy1, &mut shaded_q, &mut u_row1, &x_off0, &x_off1, &x_frac);
            }
            cached_y1 = iy1;
        }

        let sheen = if ly < sheen_rows {
            ((sheen_max * (sheen_rows - ly)) / sheen_rows) as u16
        } else {
            0
        };
        let inv_sh = 256 - sheen;
        let w0 = ((ify as u32 * inv_sh as u32) >> 8) as u16;
        let w1 = ((fy as u32 * inv_sh as u32) >> 8) as u16;
        let sh_add = 255 * sheen;

        let is_corner_row = corner_ext > 0 && (ly < corner_ext + 1 || ly >= rect_h - corner_ext - 1);
        let (row_x0, row_x1, aa_left_end, aa_right_start) = if is_corner_row {
            let ext_pad = (corner_ext + 2).min(rect_w / 2);
            let a_l = (dst_x + ext_pad).clamp(x_start, x_end);
            let a_r = (dst_x + rect_w - ext_pad).clamp(a_l, x_end);
            (x_start, x_end, a_l, a_r)
        } else {
            (x_start, x_end, x_start, x_end)
        };
        if row_x0 >= row_x1 {
            continue;
        }

        let bayer_row = ((py & 3) * 4) as usize;
        let row_base = (py as usize) * dst_stride;

        // Fast opaque interior span (SIMD auto-vectorized)
        if aa_left_end < aa_right_start {
            let phase = (aa_left_end as usize) & 3;
            let d = [
                BAYER_4X4[bayer_row + (phase & 3)] as u16 * 16,
                BAYER_4X4[bayer_row + ((phase + 1) & 3)] as u16 * 16,
                BAYER_4X4[bayer_row + ((phase + 2) & 3)] as u16 * 16,
                BAYER_4X4[bayer_row + ((phase + 3) & 3)] as u16 * 16,
            ];
            let bias16: [u16; 16] = [
                sh_add + d[0], sh_add + d[0], sh_add + d[0], sh_add,
                sh_add + d[1], sh_add + d[1], sh_add + d[1], sh_add,
                sh_add + d[2], sh_add + d[2], sh_add + d[2], sh_add,
                sh_add + d[3], sh_add + d[3], sh_add + d[3], sh_add,
            ];

            let rel0 = (aa_left_end - x_start) as usize;
            let rel1 = (aa_right_start - x_start) as usize;
            let r0 = &u_row0[rel0 * 4..rel1 * 4];
            let r1 = &u_row1[rel0 * 4..rel1 * 4];
            let dst_slice = &mut dst_bgra
                [row_base + (aa_left_end as usize) * 4..row_base + (aa_right_start as usize) * 4];

            let (c0, rem0) = r0.as_chunks::<16>();
            let (c1, rem1) = r1.as_chunks::<16>();
            let (cd, remd) = dst_slice.as_chunks_mut::<16>();
            for ((a, b), out) in c0.iter().zip(c1.iter()).zip(cd.iter_mut()) {
                for k in 0..16 {
                    out[k] = ((a[k] as u16 * w0 + b[k] as u16 * w1 + bias16[k]) >> 8) as u8;
                }
            }
            for k in 0..remd.len() {
                remd[k] = ((rem0[k] as u16 * w0 + rem1[k] as u16 * w1 + bias16[k]) >> 8) as u8;
            }
        }

        // Smooth subpixel anti-aliased G2 corner pixels blended seamlessly onto outer backdrop+shadow
        if is_corner_row {
            let rf = r as f32;
            let rw_f = rect_w as f32;
            let rh_f = rect_h as f32;
            let ly_f = ly as f32 + 0.5;
            for px in (row_x0..aa_left_end).chain(aa_right_start..row_x1) {
                let lx_f = (px - dst_x) as f32 + 0.5;
                let dist = g2_rounded_rect_sdf(lx_f, ly_f, rw_f, rh_f, rf);
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov <= 0.002 {
                    continue;
                }
                let rel = (px - x_start) as usize * 4;
                let d_b = BAYER_4X4[bayer_row + ((px as usize) & 3)] as u16 * 16;
                let bias = sh_add + d_b;
                let sb = ((u_row0[rel] as u16 * w0 + u_row1[rel] as u16 * w1 + bias) >> 8) as u32;
                let sg = ((u_row0[rel + 1] as u16 * w0 + u_row1[rel + 1] as u16 * w1 + bias) >> 8) as u32;
                let sr = ((u_row0[rel + 2] as u16 * w0 + u_row1[rel + 2] as u16 * w1 + bias) >> 8) as u32;
                let o = row_base + (px as usize) * 4;
                if cov >= 0.998 {
                    dst_bgra[o] = sb as u8;
                    dst_bgra[o + 1] = sg as u8;
                    dst_bgra[o + 2] = sr as u8;
                    dst_bgra[o + 3] = 255;
                } else {
                    let a = (cov * 256.0).round() as u32;
                    let ia = 256 - a;
                    dst_bgra[o] = ((sb * a + dst_bgra[o] as u32 * ia + 128) >> 8) as u8;
                    dst_bgra[o + 1] = ((sg * a + dst_bgra[o + 1] as u32 * ia + 128) >> 8) as u8;
                    dst_bgra[o + 2] = ((sr * a + dst_bgra[o + 2] as u32 * ia + 128) >> 8) as u8;
                    dst_bgra[o + 3] = 255;
                }
            }
        }
    }
}

/// Alpha-blend a single pixel `(r, g, b, a)` over `(px, py)` in `surf`.
#[inline]
fn blend_px_rgba(buf: &mut [u8], stride: usize, x: i32, y: i32, w: i32, h: i32, col: (u8, u8, u8, u8)) {
    if x < 0 || y < 0 || x >= w || y >= h || col.3 == 0 {
        return;
    }
    let o = (y as usize) * stride + (x as usize) * 4;
    let a = col.3 as u32;
    let ia = 255 - a;
    buf[o] = ((col.2 as u32 * a + buf[o] as u32 * ia + 127) / 255) as u8;
    buf[o + 1] = ((col.1 as u32 * a + buf[o + 1] as u32 * ia + 127) / 255) as u8;
    buf[o + 2] = ((col.0 as u32 * a + buf[o + 2] as u32 * ia + 127) / 255) as u8;
    buf[o + 3] = 255;
}

/// Alpha-blend a filled axis-aligned rectangle `(rx, ry, rw, rh)` into a BGRA32 slice.
#[allow(clippy::too_many_arguments)]
fn blend_rect_rgba_buf(
    buf: &mut [u8],
    sw: i32,
    sh: i32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    col: (u8, u8, u8, u8),
) {
    if rw <= 0 || rh <= 0 || sw <= 0 || sh <= 0 || col.3 == 0 {
        return;
    }
    let stride = (sw as usize) * 4;
    if buf.len() < stride * (sh as usize) {
        return;
    }
    let x0 = rx.max(0);
    let y0 = ry.max(0);
    let x1 = (rx + rw).min(sw);
    let y1 = (ry + rh).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let a = col.3 as u32;
    let ia = 255 - a;
    let sr = col.0 as u32 * a;
    let sg = col.1 as u32 * a;
    let sb = col.2 as u32 * a;
    for py in y0..y1 {
        let row = &mut buf[(py as usize) * stride..((py as usize) + 1) * stride];
        for px in x0..x1 {
            let o = (px as usize) * 4;
            row[o] = ((sb + row[o] as u32 * ia + 127) / 255) as u8;
            row[o + 1] = ((sg + row[o + 1] as u32 * ia + 127) / 255) as u8;
            row[o + 2] = ((sr + row[o + 2] as u32 * ia + 127) / 255) as u8;
            row[o + 3] = 255;
        }
    }
}

/// Alpha-blend a filled axis-aligned rectangle `(rx, ry, rw, rh)` onto `surf`.
pub fn blend_rect_rgba(
    surf: &mut ShmSurface,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    col: (u8, u8, u8, u8),
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    blend_rect_rgba_buf(surf.pixels_mut(), sw, sh, rx, ry, rw, rh, col);
}

/// Alpha-blend a filled rounded rectangle `(rx, ry, rw, rh, radius)` with smooth subpixel
/// anti-aliased corners onto `surf`. Falls back to [`blend_rect_rgba`] when `radius <= 0`.
pub fn blend_rounded_rect_rgba(
    surf: &mut ShmSurface,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    radius: i32,
    col: (u8, u8, u8, u8),
) {
    if rw <= 0 || rh <= 0 || col.3 == 0 {
        return;
    }
    let r = radius.clamp(0, rw.min(rh) / 2);
    if r == 0 {
        blend_rect_rgba(surf, rx, ry, rw, rh, col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = rx.max(0);
    let y0 = ry.max(0);
    let x1 = (rx + rw).min(sw);
    let y1 = (ry + rh).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = (sw as usize) * 4;
    let buf = surf.pixels_mut();
    let rf = r as f32;
    let rwf = rw as f32;
    let rhf = rh as f32;
    let base_a = col.3 as f32;
    let a_full = col.3 as u32;
    let ia_full = 255 - a_full;
    let sr_full = col.0 as u32 * a_full;
    let sg_full = col.1 as u32 * a_full;
    let sb_full = col.2 as u32 * a_full;

    let ext = g2_corner_band_px(r, rw, rh);
    for py in y0..y1 {
        let ly = py - ry;
        let row = &mut buf[(py as usize) * stride..((py as usize) + 1) * stride];
        if ly > ext && ly < rh - ext - 1 {
            for px in x0..x1 {
                let o = (px as usize) * 4;
                row[o] = ((sb_full + row[o] as u32 * ia_full + 127) / 255) as u8;
                row[o + 1] = ((sg_full + row[o + 1] as u32 * ia_full + 127) / 255) as u8;
                row[o + 2] = ((sr_full + row[o + 2] as u32 * ia_full + 127) / 255) as u8;
                row[o + 3] = 255;
            }
            continue;
        }
        let lyf = ly as f32 + 0.5;
        for px in x0..x1 {
            let lx = px - rx;
            if lx > ext && lx < rw - ext - 1 {
                let o = (px as usize) * 4;
                row[o] = ((sb_full + row[o] as u32 * ia_full + 127) / 255) as u8;
                row[o + 1] = ((sg_full + row[o + 1] as u32 * ia_full + 127) / 255) as u8;
                row[o + 2] = ((sr_full + row[o + 2] as u32 * ia_full + 127) / 255) as u8;
                row[o + 3] = 255;
                continue;
            }
            let dist = g2_rounded_rect_sdf(lx as f32 + 0.5, lyf, rwf, rhf, rf);
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.002 {
                continue;
            }
            let a = (base_a * cov).round() as u32;
            if a == 0 {
                continue;
            }
            let ia = 255 - a;
            let o = (px as usize) * 4;
            row[o] = ((col.2 as u32 * a + row[o] as u32 * ia + 127) / 255) as u8;
            row[o + 1] = ((col.1 as u32 * a + row[o + 1] as u32 * ia + 127) / 255) as u8;
            row[o + 2] = ((col.0 as u32 * a + row[o + 2] as u32 * ia + 127) / 255) as u8;
            row[o + 3] = 255;
        }
    }
}

/// Alpha-blend a filled rounded rectangle where only the left or right corners may be rounded
/// (ideal for sleek translucent glass split-pill buttons).
#[allow(clippy::too_many_arguments)]
pub fn blend_rounded_rect_corners_rgba(
    surf: &mut ShmSurface,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    radius: i32,
    round_left: bool,
    round_right: bool,
    col: (u8, u8, u8, u8),
) {
    if rw <= 0 || rh <= 0 || col.3 == 0 {
        return;
    }
    let r = radius.clamp(0, rw.min(rh) / 2);
    if r == 0 || (!round_left && !round_right) {
        blend_rect_rgba(surf, rx, ry, rw, rh, col);
        return;
    }
    if round_left && round_right {
        blend_rounded_rect_rgba(surf, rx, ry, rw, rh, r, col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = rx.max(0);
    let y0 = ry.max(0);
    let x1 = (rx + rw).min(sw);
    let y1 = (ry + rh).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = (sw as usize) * 4;
    let buf = surf.pixels_mut();
    let rf = r as f32;
    let rwf = rw as f32;
    let rhf = rh as f32;
    let base_a = col.3 as f32;
    let a_full = col.3 as u32;
    let ia_full = 255 - a_full;
    let sr_full = col.0 as u32 * a_full;
    let sg_full = col.1 as u32 * a_full;
    let sb_full = col.2 as u32 * a_full;
    let ext = g2_corner_band_px(r, rw, rh);

    for py in y0..y1 {
        let ly = py - ry;
        let row = &mut buf[(py as usize) * stride..((py as usize) + 1) * stride];
        let in_mid_y = ly > ext && ly < rh - ext - 1;
        let lyf = ly as f32 + 0.5;
        for px in x0..x1 {
            let lx = px - rx;
            let near_left = round_left && lx < ext + 1;
            let near_right = round_right && lx >= rw - ext - 1;
            if in_mid_y || (!near_left && !near_right) {
                let o = (px as usize) * 4;
                row[o] = ((sb_full + row[o] as u32 * ia_full + 127) / 255) as u8;
                row[o + 1] = ((sg_full + row[o + 1] as u32 * ia_full + 127) / 255) as u8;
                row[o + 2] = ((sr_full + row[o + 2] as u32 * ia_full + 127) / 255) as u8;
                row[o + 3] = 255;
                continue;
            }
            let dist = g2_rounded_rect_sdf(lx as f32 + 0.5, lyf, rwf, rhf, rf);
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.002 {
                continue;
            }
            let a = (base_a * cov).round() as u32;
            if a == 0 {
                continue;
            }
            let ia = 255 - a;
            let o = (px as usize) * 4;
            row[o] = ((col.2 as u32 * a + row[o] as u32 * ia + 127) / 255) as u8;
            row[o + 1] = ((col.1 as u32 * a + row[o + 1] as u32 * ia + 127) / 255) as u8;
            row[o + 2] = ((col.0 as u32 * a + row[o + 2] as u32 * ia + 127) / 255) as u8;
            row[o + 3] = 255;
        }
    }
}

/// Alpha-blend a crisp subpixel-AA G2 rounded border stroke `(rx, ry, rw, rh, radius, thickness)`
/// onto `surf`.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect_rgba(
    surf: &mut ShmSurface,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    radius: i32,
    thickness: f32,
    col: (u8, u8, u8, u8),
) {
    if rw <= 2 || rh <= 2 || col.3 == 0 {
        return;
    }
    let tf = thickness.max(1.0);
    let ti = tf.round() as i32;
    let r = radius.clamp(0, rw.min(rh) / 2);
    if r == 0 {
        blend_rect_rgba(surf, rx, ry, rw, ti, col);
        blend_rect_rgba(surf, rx, ry + rh - ti, rw, ti, col);
        blend_rect_rgba(surf, rx, ry + ti, ti, (rh - 2 * ti).max(0), col);
        blend_rect_rgba(surf, rx + rw - ti, ry + ti, ti, (rh - 2 * ti).max(0), col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let stride = (sw as usize) * 4;
    let buf = surf.pixels_mut();
    let rf = r as f32;
    let rwf = rw as f32;
    let rhf = rh as f32;
    let ext = g2_corner_band_px(r, rw, rh);
    let band_margin = (ext + ti + 2).min(rw / 2).min(rh / 2);

    for ly in 0..rh {
        let py = ry + ly;
        if py < 0 || py >= sh {
            continue;
        }
        if ly >= band_margin && ly < rh - band_margin {
            for k in 0..ti {
                blend_px_rgba(buf, stride, rx + k, py, sw, sh, col);
                blend_px_rgba(buf, stride, rx + rw - 1 - k, py, sw, sh, col);
            }
            continue;
        }
        let lyf = ly as f32 + 0.5;
        let x_left_end = band_margin.min(rw);
        let x_right_start = (rw - band_margin).max(x_left_end);
        if (ly < ti || ly >= rh - ti) && x_left_end < x_right_start {
            for lx in x_left_end..x_right_start {
                blend_px_rgba(buf, stride, rx + lx, py, sw, sh, col);
            }
        }
        for lx in (0..x_left_end).chain(x_right_start..rw) {
            let px = rx + lx;
            if px < 0 || px >= sw {
                continue;
            }
            let dist = g2_rounded_rect_sdf(lx as f32 + 0.5, lyf, rwf, rhf, rf);
            if dist > 0.75 || dist < -(tf + 0.75) {
                continue;
            }
            let cov = ((0.5 - dist).clamp(0.0, 1.0) - (0.5 - (dist + tf)).clamp(0.0, 1.0))
                .clamp(0.0, 1.0);
            if cov > 0.01 {
                let a = (col.3 as f32 * cov).round().clamp(0.0, 255.0) as u8;
                blend_px_rgba(buf, stride, px, py, sw, sh, (col.0, col.1, col.2, a));
            }
        }
    }
}

/// Draw crisp outer hairline border + luminous inner Fresnel specular highlight around a glass card.
#[allow(clippy::too_many_arguments)]
pub fn draw_fresnel_rim(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    corner_radius: i32,
    scale: f32,
    light: bool,
    strength: GlassStrength,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    draw_fresnel_rim_buf(
        surf.pixels_mut(),
        sw,
        sh,
        x,
        y,
        w,
        h,
        corner_radius,
        scale,
        light,
        strength,
    );
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn draw_fresnel_rim_buf(
    buf: &mut [u8],
    sw: i32,
    sh: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    corner_radius: i32,
    scale: f32,
    light: bool,
    strength: GlassStrength,
) {
    if w <= 2 || h <= 2 || sw <= 0 || sh <= 0 {
        return;
    }
    let stride = (sw as usize) * 4;
    if buf.len() < stride * (sh as usize) {
        return;
    }
    let shade = GlassShade::for_mode(light, strength);
    let t = (scale.round() as i32).max(1);
    let r = corner_radius.clamp(0, (w.min(h)) / 2);

    if r == 0 {
        // Sharp 90° outer hairline border
        blend_rect_rgba_buf(buf, sw, sh, x, y, w, t, shade.outer_border);
        blend_rect_rgba_buf(buf, sw, sh, x, y + h - t, w, t, shade.outer_border);
        blend_rect_rgba_buf(buf, sw, sh, x, y + t, t, h - 2 * t, shade.outer_border);
        blend_rect_rgba_buf(buf, sw, sh, x + w - t, y + t, t, h - 2 * t, shade.outer_border);
        // Inner luminous Fresnel specular highlight (brightest along top edge)
        if w > 4 * t && h > 4 * t {
            blend_rect_rgba_buf(buf, sw, sh, x + t, y + t, w - 2 * t, t, shade.inner_top_rim);
            blend_rect_rgba_buf(buf, sw, sh, x + t, y + 2 * t, t, h - 3 * t, shade.inner_side_rim);
            blend_rect_rgba_buf(
                buf,
                sw,
                sh,
                x + w - 2 * t,
                y + 2 * t,
                t,
                h - 3 * t,
                shade.inner_side_rim,
            );
            blend_rect_rgba_buf(
                buf,
                sw,
                sh,
                x + 2 * t,
                y + h - 2 * t,
                w - 4 * t,
                t,
                (
                    shade.inner_side_rim.0,
                    shade.inner_side_rim.1,
                    shade.inner_side_rim.2,
                    shade.inner_side_rim.3 / 2,
                ),
            );
        }
        return;
    }

    // Single razor-clean continuous G2 outer rim: strictly 1 physical px subtle translucent dark
    // contrast outside + 1 physical px luminous Fresnel highlight immediately adjacent inside
    // (ZERO thick 4px double-walled frame!).
    let rf = r as f32;
    let wf = w as f32;
    let hf = h as f32;
    let ext = g2_corner_band_px(r, w, h);
    let band_margin = (ext + 4).min(w / 2).min(h / 2);

    for ly in 0..h {
        let py = y + ly;
        if py < 0 || py >= sh {
            continue;
        }
        // Fast straight-side rows between top and bottom G2 corner bands
        if ly >= band_margin && ly < h - band_margin {
            blend_px_rgba(buf, stride, x, py, sw, sh, shade.outer_border);
            blend_px_rgba(buf, stride, x + w - 1, py, sw, sh, shade.outer_border);
            blend_px_rgba(buf, stride, x + 1, py, sw, sh, shade.inner_side_rim);
            blend_px_rgba(buf, stride, x + w - 2, py, sw, sh, shade.inner_side_rim);
            continue;
        }

        let lyf = ly as f32 + 0.5;
        let is_top_half = ly < h / 2;
        let is_straight_top_bot = ly < 2 || ly >= h - 2;
        let x_left_end = band_margin.min(w);
        let x_right_start = (w - band_margin).max(x_left_end);

        // Straight top/bottom middle span (strictly 1px outer + 1px inner)
        if is_straight_top_bot && x_left_end < x_right_start {
            let rim_col = if is_top_half {
                shade.inner_top_rim
            } else {
                (
                    shade.inner_side_rim.0,
                    shade.inner_side_rim.1,
                    shade.inner_side_rim.2,
                    shade.inner_side_rim.3 / 2,
                )
            };
            let is_outer = ly == 0 || ly == h - 1;
            let col = if is_outer { shade.outer_border } else { rim_col };
            for lx in x_left_end..x_right_start {
                blend_px_rgba(buf, stride, x + lx, py, sw, sh, col);
            }
        }

        // Smooth subpixel-AA G2 corner zones
        let in_cut = 0.52 * rf + 3.0;
        let out_cut = 0.60 * rf - 2.0;
        let py_c = if is_top_half { lyf } else { hf - lyf };
        for lx in (0..x_left_end).chain(x_right_start..w) {
            let px = x + lx;
            if px < 0 || px >= sw {
                continue;
            }
            let lxf = lx as f32 + 0.5;
            let px_c = if lx < w / 2 { lxf } else { wf - lxf };
            if (px_c > in_cut && py_c > in_cut) || (px_c + py_c < out_cut) {
                continue;
            }
            let dist = g2_rounded_rect_sdf(lxf, lyf, wf, hf, rf);
            if dist > 0.75 || dist < -2.75 {
                continue;
            }
            // Outer 1-px translucent dark contrast hairline: dist in [-1.0, 0.0]
            let out_cov =
                ((0.5 - dist).clamp(0.0, 1.0) - (0.5 - (dist + 1.0)).clamp(0.0, 1.0))
                    .clamp(0.0, 1.0);
            if out_cov > 0.01 {
                let a = (shade.outer_border.3 as f32 * out_cov).round() as u8;
                blend_px_rgba(
                    buf,
                    stride,
                    px,
                    py,
                    sw,
                    sh,
                    (shade.outer_border.0, shade.outer_border.1, shade.outer_border.2, a),
                );
            }
            // Inner 1-px luminous Fresnel specular highlight: dist in [-2.0, -1.0]
            let in_cov =
                ((0.5 - (dist + 1.0)).clamp(0.0, 1.0) - (0.5 - (dist + 2.0)).clamp(0.0, 1.0))
                    .clamp(0.0, 1.0);
            if in_cov > 0.01 {
                let corner_span = (ext as f32 + 2.0).max(1.0);
                let rim_a = if is_top_half {
                    let top_weight = (1.0 - (lyf / corner_span)).clamp(0.0, 1.0);
                    shade.inner_side_rim.3 as f32
                        + (shade.inner_top_rim.3 as f32 - shade.inner_side_rim.3 as f32)
                            * top_weight
                } else {
                    let bot_weight = (1.0 - ((hf - lyf) / corner_span)).clamp(0.0, 1.0);
                    shade.inner_side_rim.3 as f32 * (1.0 - 0.5 * bot_weight)
                };
                let a = (rim_a * in_cov).round().clamp(0.0, 255.0) as u8;
                blend_px_rgba(
                    buf,
                    stride,
                    px,
                    py,
                    sw,
                    sh,
                    (shade.inner_top_rim.0, shade.inner_top_rim.1, shade.inner_top_rim.2, a),
                );
            }
        }
    }
}

/// Which taskbar edge faces the desktop screen (receives the crisp 1-px Fresnel highlight).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

/// Draw the crisp 1-px (scaled) luminous Fresnel specular highlight on a Glass Taskbar edge
/// (zero outer shadow bleed).
pub fn draw_taskbar_fresnel_edge(
    surf: &mut ShmSurface,
    edge: TaskbarEdge,
    scale: f32,
    light: bool,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let px = (scale.round() as i32).max(1);
    let highlight = if light {
        (255, 255, 255, 215)
    } else {
        (255, 255, 255, 68)
    };
    let hairline = if light {
        (40, 48, 60, 48)
    } else {
        (0, 0, 0, 96)
    };
    match edge {
        TaskbarEdge::Bottom => {
            blend_rect_rgba(surf, 0, 0, w, px, hairline);
            blend_rect_rgba(surf, 0, px, w, px, highlight);
        }
        TaskbarEdge::Top => {
            blend_rect_rgba(surf, 0, h - px, w, px, hairline);
            blend_rect_rgba(surf, 0, h - 2 * px, w, px, highlight);
        }
        TaskbarEdge::Left => {
            blend_rect_rgba(surf, w - px, 0, px, h, hairline);
            blend_rect_rgba(surf, w - 2 * px, 0, px, h, highlight);
        }
        TaskbarEdge::Right => {
            blend_rect_rgba(surf, 0, 0, px, h, hairline);
            blend_rect_rgba(surf, px, 0, px, h, highlight);
        }
    }
}

/// Apply a refined, airy, multi-layer diffuse Gaussian outer drop shadow onto sharp outer pad
/// pixels surrounding the exact G2 card `(card_x, card_y, card_w, card_h, corner_radius)`.
///
/// Reaches exact `0.000` alpha before the pad boundary (zero rectangular cutoff over `#FFFFFF`).
#[allow(clippy::too_many_arguments)]
fn apply_gaussian_outer_shadow(
    dst_bgra: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    card_x: i32,
    card_y: i32,
    card_w: i32,
    card_h: i32,
    corner_radius: i32,
    scale: f32,
    light: bool,
) {
    let sw = dst_w as i32;
    let sh = dst_h as i32;
    let stride = (dst_w as usize) * 4;
    let r = corner_radius.clamp(0, card_w.min(card_h) / 2);
    let rf = r as f32;
    let cxf = card_x as f32;
    let cyf = card_y as f32;
    let cwf = card_w as f32;
    let chf = card_h as f32;
    let amb_oy = SHADOW_AMB_OFFSET_Y_LPX * scale;
    let con_oy = SHADOW_CON_OFFSET_Y_LPX * scale;
    let ext = g2_corner_band_px(r, card_w, card_h) + 2;

    for py in 0..sh {
        let row = &mut dst_bgra[(py as usize) * stride..((py as usize) + 1) * stride];
        let in_card_y = py >= card_y + ext && py < card_y + card_h - ext;
        let pyf = py as f32 + 0.5;
        let ly_card = pyf - cyf;
        let ly_amb = ly_card - amb_oy;
        let ly_con = ly_card - con_oy;
        let bayer_row = ((py & 3) * 4) as usize;

        for px in 0..sw {
            if in_card_y && px > card_x && px < card_x + card_w - 1 {
                continue;
            }
            let lx = (px as f32 + 0.5) - cxf;
            let card_dist = g2_rounded_rect_sdf(lx, ly_card, cwf, chf, rf);
            if card_dist <= -0.75 {
                continue;
            }
            let amb_dist = g2_rounded_rect_sdf(lx, ly_amb, cwf, chf, rf);
            let con_dist = g2_rounded_rect_sdf(lx, ly_con, cwf, chf, rf);
            let alpha = popup_shadow_alpha(card_dist, amb_dist, con_dist, scale, light);
            if alpha <= 0.0005 {
                continue;
            }
            let keep = (1.0 - alpha).clamp(0.0, 1.0);
            let dither = (BAYER_4X4[bayer_row + ((px as usize) & 3)] as f32 - 7.5) * (1.0 / 16.0);
            let o = (px as usize) * 4;
            row[o] = ((row[o] as f32 * keep + dither).round().clamp(0.0, 255.0)) as u8;
            row[o + 1] = ((row[o + 1] as f32 * keep + dither).round().clamp(0.0, 255.0)) as u8;
            row[o + 2] = ((row[o + 2] as f32 * keep + dither).round().clamp(0.0, 255.0)) as u8;
        }
    }
}

/// Complete Tier 1 uncomposited glass card renderer over a pre-captured BGRA32 backdrop.
///
/// - If `card_x > 0 || card_y > 0`, copies the sharp outer pad pixels and paints a refined
///   multi-layer diffuse Gaussian outer drop shadow around the exact G2 card.
/// - Downsamples the card interior 4×, runs multi-pass separable blur, upsamples + shades with
///   vibrancy + adaptive Dark/Light glass + 1-LSB dither, and strokes the luminous Fresnel rim.
#[allow(clippy::too_many_arguments)]
pub fn render_glass_backdrop_into(
    surf: &mut ShmSurface,
    captured_bgra: &[u8],
    cap_w: u32,
    cap_h: u32,
    card_x: i32,
    card_y: i32,
    card_w: i32,
    card_h: i32,
    corner_radius: i32,
    scale: f32,
    light: bool,
    strength: GlassStrength,
) -> bool {
    render_glass_backdrop_core(
        surf,
        captured_bgra,
        cap_w,
        cap_h,
        card_x,
        card_y,
        card_w,
        card_h,
        corner_radius,
        scale,
        light,
        strength,
        true,
    )
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn render_glass_backdrop_into_buf(
    dst: &mut [u8],
    sw: u32,
    sh: u32,
    captured_bgra: &[u8],
    cap_w: u32,
    cap_h: u32,
    card_x: i32,
    card_y: i32,
    card_w: i32,
    card_h: i32,
    corner_radius: i32,
    scale: f32,
    light: bool,
    strength: GlassStrength,
    draw_rim: bool,
    small: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> bool {
    if sw == 0 || sh == 0 || cap_w != sw || cap_h != sh || card_w <= 0 || card_h <= 0 {
        return false;
    }
    let need = (sw as usize) * (sh as usize) * 4;
    if captured_bgra.len() < need || dst.len() < need {
        return false;
    }

    // 1. If there is an outer pad, start from sharp captured backdrop + soft Gaussian outer shadow.
    // If there is no outer pad and only rounded corners, copy only the 4 tiny G2 corner strips.
    let has_pad = card_x > 0 || card_y > 0 || card_w < sw as i32 || card_h < sh as i32;
    if has_pad {
        dst[..need].copy_from_slice(&captured_bgra[..need]);
        apply_gaussian_outer_shadow(
            dst,
            sw,
            sh,
            card_x,
            card_y,
            card_w,
            card_h,
            corner_radius,
            scale,
            light,
        );
    } else if corner_radius > 0 {
        let ext = (g2_corner_band_px(corner_radius, card_w, card_h) + 2)
            .min(sw as i32 / 2)
            .min(sh as i32 / 2) as usize;
        let stride = (sw as usize) * 4;
        for y in 0..ext {
            let row_top = y * stride;
            let row_bot = (sh as usize - 1 - y) * stride;
            let cbytes = ext * 4;
            let right_off = stride - cbytes;
            dst[row_top..row_top + cbytes].copy_from_slice(&captured_bgra[row_top..row_top + cbytes]);
            dst[row_top + right_off..row_top + stride]
                .copy_from_slice(&captured_bgra[row_top + right_off..row_top + stride]);
            dst[row_bot..row_bot + cbytes].copy_from_slice(&captured_bgra[row_bot..row_bot + cbytes]);
            dst[row_bot + right_off..row_bot + stride]
                .copy_from_slice(&captured_bgra[row_bot + right_off..row_bot + stride]);
        }
    }

    // 2. Downsample 4× & multi-pass blur the card interior.
    let (bw, bh) = downsample_4x_rect_bgra(
        captured_bgra,
        cap_w,
        cap_h,
        card_x,
        card_y,
        card_w as u32,
        card_h as u32,
        small,
    );
    if bw == 0 || bh == 0 {
        return false;
    }
    let (radius, passes) = strength.blur_params();
    blur_bgra_separable(small, scratch, bw, bh, radius, passes);

    // 3. Fused bilinear upsample + vibrancy + adaptive Dark/Light glass tint + 1-LSB dither.
    upsample_and_shade_glass_rect(
        small,
        bw,
        bh,
        dst,
        sw,
        sh,
        card_x,
        card_y,
        card_w,
        card_h,
        0.0,
        0.0,
        bw as f32,
        bh as f32,
        corner_radius,
        light,
        strength,
    );

    // 4. Crisp luminous Fresnel specular rim (omitted in PopupGlassCache base_bgra so
    //    `composite_card_into` strokes it strictly ONCE on top of rendered content).
    if draw_rim {
        draw_fresnel_rim_buf(
            dst,
            sw as i32,
            sh as i32,
            card_x,
            card_y,
            card_w,
            card_h,
            corner_radius,
            scale,
            light,
            strength,
        );
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn render_glass_backdrop_core(
    surf: &mut ShmSurface,
    captured_bgra: &[u8],
    cap_w: u32,
    cap_h: u32,
    card_x: i32,
    card_y: i32,
    card_w: i32,
    card_h: i32,
    corner_radius: i32,
    scale: f32,
    light: bool,
    strength: GlassStrength,
    draw_rim: bool,
) -> bool {
    let sw = surf.width();
    let sh = surf.height();
    let mut small = Vec::new();
    let mut scratch = Vec::new();
    render_glass_backdrop_into_buf(
        surf.pixels_mut(),
        sw,
        sh,
        captured_bgra,
        cap_w,
        cap_h,
        card_x,
        card_y,
        card_w,
        card_h,
        corner_radius,
        scale,
        light,
        strength,
        draw_rim,
        &mut small,
        &mut scratch,
    )
}

// ---------------------------------------------------------------------------
// Tier 1 Pre-Map MIT-SHM Root Backdrop Capture
// ---------------------------------------------------------------------------

/// Captured screen backdrop in BGRA32 format.
#[derive(Debug, Clone)]
pub struct BackdropCapture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Screen geometry of a transient glass popup window expanded by an optional outer drop-shadow pad,
/// together with the offset `(card_ox, card_oy)` where the logical card begins inside the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaddedWindowRect {
    pub win_x: i32,
    pub win_y: i32,
    pub win_w: u32,
    pub win_h: u32,
    pub card_ox: i32,
    pub card_oy: i32,
}

/// Compute bounds-clamped window geometry for a card `(card_x, card_y, card_w, card_h)` expanded
/// by `pad` pixels on each side within `[min_x..max_x] × [min_y..max_y]`.
#[allow(clippy::too_many_arguments)]
pub fn compute_padded_window_rect_in_bounds(
    card_x: i32,
    card_y: i32,
    card_w: u32,
    card_h: u32,
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
    pad: i32,
) -> PaddedWindowRect {
    let p = pad.max(0);
    if p == 0 {
        return PaddedWindowRect {
            win_x: card_x,
            win_y: card_y,
            win_w: card_w,
            win_h: card_h,
            card_ox: 0,
            card_oy: 0,
        };
    }
    let wx = (card_x - p).max(min_x).min(card_x);
    let wy = (card_y - p).max(min_y).min(card_y);
    let ox = (card_x - wx).max(0);
    let oy = (card_y - wy).max(0);
    let max_w = (max_x - wx).max(ox + card_w as i32);
    let max_h = (max_y - wy).max(oy + card_h as i32);
    let ww = (ox + card_w as i32 + p).min(max_w).max(ox + card_w as i32) as u32;
    let wh = (oy + card_h as i32 + p).min(max_h).max(oy + card_h as i32) as u32;
    PaddedWindowRect {
        win_x: wx,
        win_y: wy,
        win_w: ww,
        win_h: wh,
        card_ox: ox,
        card_oy: oy,
    }
}

/// Read the active taskbar workarea `[wx, wy, ww, wh]` from `$XDG_RUNTIME_DIR/nfua/taskbar/geometry.json`
/// (or `$NFUA_TASKBAR_GEOMETRY_FILE`) so popup outer shadow pads never cover the live taskbar.
fn read_taskbar_workarea() -> Option<[i32; 4]> {
    let path = env::var_os("NFUA_TASKBAR_GEOMETRY_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::runtime_dir().join("nfua").join("taskbar").join("geometry.json"));
    let raw = fs::read_to_string(&path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let arr = val.get("workarea")?.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let wx = arr[0].as_i64()? as i32;
    let wy = arr[1].as_i64()? as i32;
    let ww = arr[2].as_i64()? as i32;
    let wh = arr[3].as_i64()? as i32;
    (ww > 0 && wh > 0).then_some([wx, wy, ww, wh])
}

/// Compute screen-clamped window geometry for a card `(card_x, card_y, card_w, card_h)` expanded
/// by `pad` pixels on each side within `(scr_w × scr_h)`.
pub fn compute_padded_window_rect(
    card_x: i32,
    card_y: i32,
    card_w: u32,
    card_h: u32,
    scr_w: i32,
    scr_h: i32,
    pad: i32,
) -> PaddedWindowRect {
    compute_padded_window_rect_in_bounds(card_x, card_y, card_w, card_h, 0, 0, scr_w, scr_h, pad)
}

/// Reusable pre-rendered Tier 1 uncomposited glass backdrop cache for transient shell popups
/// (Start Menu, Action Center, Search UI, OSD, Context Menus).
///
/// Captures the root backdrop via MIT-SHM BEFORE `map_window`, blurs & shades once into
/// `base_bgra` (including smooth anti-aliased rounded corners, Fresnel specular rim, and optional
/// soft Gaussian outer drop shadow onto sharp outer pad), and blits into `ShmSurface` in
/// `<0.05 ms` on every repaint while open. When `glass_live_wallpaper == Live144Hz`,
/// [`Self::refresh_from_wallpaper_shm`] and [`Self::refresh_from_live_shm`] seamlessly blend
/// `$XDG_RUNTIME_DIR/nfua/desktop-live.shm` (outside `occluded_rects`) with `raw_cap_bgra`
/// (inside `occluded_rects`) so both the outer shadow pad and the glass interior animate at
/// 144 Hz with exact 0-LSB outer border seam while preserving opaque overlapping windows.
/// Call [`Self::clear`] on hide to release RAM and unregister from `_NFUA_GLASS_LIVE_USERS`.
#[derive(Debug, Default, Clone)]
pub struct PopupGlassCache {
    width: u32,
    height: u32,
    win_x: i32,
    win_y: i32,
    card_ox: i32,
    card_oy: i32,
    card_w: u32,
    card_h: u32,
    corner_radius: i32,
    scale: f32,
    light: bool,
    strength: GlassStrength,
    draw_rim: bool,
    base_bgra: Vec<u8>,
    raw_cap_bgra: Vec<u8>,
    hybrid_bgra: Vec<u8>,
    occluded_rects: Vec<[i32; 4]>,
    blur_small: Vec<u8>,
    blur_scratch: Vec<u8>,
    live_reader: DesktopLiveReader,
    live_has_updated: bool,
    live_lease: Option<Arc<GlassLiveUserLease>>,
}

impl PopupGlassCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.card_w > 0
            && self.card_h > 0
            && self.base_bgra.len() >= (self.width as usize) * (self.height as usize) * 4
    }

    pub fn has_pad(&self) -> bool {
        self.is_active()
            && (self.card_ox > 0
                || self.card_oy > 0
                || self.width > self.card_w
                || self.height > self.card_h)
    }

    pub fn card_offset(&self) -> (i32, i32) {
        if self.is_active() {
            (self.card_ox, self.card_oy)
        } else {
            (0, 0)
        }
    }

    pub fn card_size(&self) -> (u32, u32) {
        (self.card_w, self.card_h)
    }

    pub fn window_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn window_pos(&self) -> (i32, i32) {
        (self.win_x, self.win_y)
    }

    pub fn corner_radius(&self) -> i32 {
        self.corner_radius
    }

    pub fn base_bgra(&self) -> &[u8] {
        &self.base_bgra
    }

    pub fn occluded_rects(&self) -> &[[i32; 4]] {
        &self.occluded_rects
    }

    /// Override the `desktop-live.shm` path used by this cache's internal [`DesktopLiveReader`]
    /// (for deterministic unit/Xvfb tests).
    pub fn set_live_shm_path(&mut self, path: PathBuf) {
        self.live_reader = DesktopLiveReader::at_path(path);
        self.live_reader.sync_to_current_seq();
        self.live_has_updated = false;
    }

    /// Override the live sequence baseline so [`Self::refresh_from_live_shm`] picks up any live
    /// desktop frames published after an earlier clean backdrop snapshot was taken.
    pub fn set_live_baseline_seq(&mut self, seq: u64) {
        self.live_reader.set_last_seq(seq);
    }

    pub fn clear(&mut self) {
        self.width = 0;
        self.height = 0;
        self.win_x = 0;
        self.win_y = 0;
        self.card_ox = 0;
        self.card_oy = 0;
        self.card_w = 0;
        self.card_h = 0;
        self.corner_radius = 0;
        self.scale = 1.0;
        self.light = false;
        self.strength = GlassStrength::Balanced;
        self.draw_rim = false;
        self.base_bgra.clear();
        self.base_bgra.shrink_to_fit();
        self.raw_cap_bgra.clear();
        self.raw_cap_bgra.shrink_to_fit();
        self.hybrid_bgra.clear();
        self.hybrid_bgra.shrink_to_fit();
        self.occluded_rects.clear();
        self.occluded_rects.shrink_to_fit();
        self.blur_small.clear();
        self.blur_small.shrink_to_fit();
        self.blur_scratch.clear();
        self.blur_scratch.shrink_to_fit();
        self.live_reader.unmap();
        self.live_has_updated = false;
        self.live_lease = None;
    }

    /// Capture the X11 root rectangle `(x, y, width, height)` BEFORE mapping and pre-render
    /// the blurred glass + Fresnel rim backdrop into this cache (zero outer pad).
    #[allow(clippy::too_many_arguments)]
    pub fn capture_and_prepare(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        corner_radius: i32,
        scale: f32,
        light: bool,
        cfg: GlassConfig,
    ) -> bool {
        if !cfg.glass_enabled || width == 0 || height == 0 {
            self.clear();
            return false;
        }
        let Some(cap) = capture_backdrop_before_map(conn, screen_num, x, y, width, height) else {
            self.clear();
            return false;
        };
        let root = conn.setup().roots.get(screen_num).map(|s| s.root).unwrap_or(0);
        let occluded = if root != 0 {
            query_occluded_rects(conn, root, x, y, width, height, None)
        } else {
            Vec::new()
        };
        self.prepare_card_with_context(
            &cap,
            x,
            y,
            0,
            0,
            cap.width,
            cap.height,
            corner_radius,
            scale,
            light,
            cfg,
            true,
            occluded,
        )
    }

    /// Capture a transient glass card `(card_x, card_y, card_w, card_h)` expanded by an optional
    /// Modern (Soft) outer Gaussian drop-shadow pad BEFORE mapping.
    ///
    /// Returns the actual padded window geometry when glass capture succeeds, or `None` when glass
    /// is disabled, suspended by an active fullscreen game, or capture fails (caller falls back to
    /// exact unpadded `(card_x, card_y, card_w, card_h)`).
    #[allow(clippy::too_many_arguments)]
    pub fn capture_card_with_pad(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        card_x: i32,
        card_y: i32,
        card_w: u32,
        card_h: u32,
        modern: bool,
        corner_radius: i32,
        scale: f32,
        light: bool,
        cfg: GlassConfig,
    ) -> Option<PaddedWindowRect> {
        let screen = conn.setup().roots.get(screen_num)?;
        if !should_refresh_glass(cfg.glass_enabled, is_fullscreen_active(conn, screen.root))
            || card_w == 0
            || card_h == 0
        {
            self.clear();
            return None;
        }
        let pad = shadow_pad_px(scale, modern, cfg.glass_enabled);
        let scr_w = screen.width_in_pixels as i32;
        let scr_h = screen.height_in_pixels as i32;
        let (bx0, by0, bx1, by1) = match read_taskbar_workarea() {
            Some([wx, wy, ww, wh])
                if card_x >= wx
                    && card_y >= wy
                    && card_x + card_w as i32 <= wx + ww
                    && card_y + card_h as i32 <= wy + wh =>
            {
                (wx.max(0), wy.max(0), (wx + ww).min(scr_w), (wy + wh).min(scr_h))
            }
            _ => (0, 0, scr_w, scr_h),
        };
        let pr = compute_padded_window_rect_in_bounds(
            card_x, card_y, card_w, card_h, bx0, by0, bx1, by1, pad,
        );
        let cap = capture_backdrop_before_map(conn, screen_num, pr.win_x, pr.win_y, pr.win_w, pr.win_h)?;
        let occluded = query_occluded_rects(
            conn,
            screen.root,
            pr.win_x,
            pr.win_y,
            pr.win_w,
            pr.win_h,
            None,
        );
        let eff_r = if modern { corner_radius } else { 0 };
        let prev_lease = self.live_lease.take();
        if self.prepare_card_with_context(
            &cap,
            pr.win_x,
            pr.win_y,
            pr.card_ox,
            pr.card_oy,
            card_w,
            card_h,
            eff_r,
            scale,
            light,
            cfg,
            false,
            occluded,
        ) {
            if cfg.glass_live_wallpaper == GlassLiveMode::Live144Hz {
                self.live_lease = match prev_lease {
                    Some(lease) if lease.root == screen.root => Some(lease),
                    _ => GlassLiveUserLease::acquire(conn, screen_num).map(Arc::new),
                };
            }
            Some(pr)
        } else {
            None
        }
    }

    /// Pre-render the blurred glass + Fresnel rim backdrop from an existing [`BackdropCapture`]
    /// with zero outer pad (for direct [`Self::blit_into`] callers without [`Self::composite_card_into`]).
    pub fn prepare_from_capture(
        &mut self,
        cap: &BackdropCapture,
        corner_radius: i32,
        scale: f32,
        light: bool,
        cfg: GlassConfig,
    ) -> bool {
        self.prepare_card_from_capture_inner(
            cap,
            0,
            0,
            0,
            0,
            cap.width,
            cap.height,
            corner_radius,
            scale,
            light,
            cfg,
            true,
            Vec::new(),
        )
    }

    /// Pre-render the blurred glass card + smooth AA G2 corners + outer Gaussian drop shadow from
    /// an existing [`BackdropCapture`] (Fresnel rim is stroked strictly once by [`Self::composite_card_into`]).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_card_from_capture(
        &mut self,
        cap: &BackdropCapture,
        card_ox: i32,
        card_oy: i32,
        card_w: u32,
        card_h: u32,
        corner_radius: i32,
        scale: f32,
        light: bool,
        cfg: GlassConfig,
    ) -> bool {
        self.prepare_card_from_capture_inner(
            cap,
            0,
            0,
            card_ox,
            card_oy,
            card_w,
            card_h,
            corner_radius,
            scale,
            light,
            cfg,
            false,
            Vec::new(),
        )
    }

    /// Pre-render a glass backdrop while preserving screen origin `(win_x, win_y)` and
    /// window-local `occluded_rects` for occlusion-aware hybrid live refresh (used by
    /// `context_menu` and tests).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_card_with_context(
        &mut self,
        cap: &BackdropCapture,
        win_x: i32,
        win_y: i32,
        card_ox: i32,
        card_oy: i32,
        card_w: u32,
        card_h: u32,
        corner_radius: i32,
        scale: f32,
        light: bool,
        cfg: GlassConfig,
        draw_rim: bool,
        occluded_rects: Vec<[i32; 4]>,
    ) -> bool {
        self.prepare_card_from_capture_inner(
            cap,
            win_x,
            win_y,
            card_ox,
            card_oy,
            card_w,
            card_h,
            corner_radius,
            scale,
            light,
            cfg,
            draw_rim,
            occluded_rects,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_card_from_capture_inner(
        &mut self,
        cap: &BackdropCapture,
        win_x: i32,
        win_y: i32,
        card_ox: i32,
        card_oy: i32,
        card_w: u32,
        card_h: u32,
        corner_radius: i32,
        scale: f32,
        light: bool,
        cfg: GlassConfig,
        draw_rim: bool,
        occluded_rects: Vec<[i32; 4]>,
    ) -> bool {
        if !cfg.glass_enabled || cap.width == 0 || cap.height == 0 || card_w == 0 || card_h == 0 {
            self.clear();
            return false;
        }
        if card_ox < 0
            || card_oy < 0
            || (card_ox as u32).saturating_add(card_w) > cap.width
            || (card_oy as u32).saturating_add(card_h) > cap.height
        {
            self.clear();
            return false;
        }
        let need = (cap.width as usize).saturating_mul(cap.height as usize).saturating_mul(4);
        if cap.bgra.len() < need {
            self.clear();
            return false;
        }
        self.base_bgra.resize(need, 0);
        if !render_glass_backdrop_into_buf(
            &mut self.base_bgra,
            cap.width,
            cap.height,
            &cap.bgra,
            cap.width,
            cap.height,
            card_ox,
            card_oy,
            card_w as i32,
            card_h as i32,
            corner_radius,
            scale,
            light,
            cfg.glass_strength,
            draw_rim,
            &mut self.blur_small,
            &mut self.blur_scratch,
        ) {
            self.clear();
            return false;
        }
        self.width = cap.width;
        self.height = cap.height;
        self.win_x = win_x;
        self.win_y = win_y;
        self.card_ox = card_ox;
        self.card_oy = card_oy;
        self.card_w = card_w;
        self.card_h = card_h;
        self.corner_radius = corner_radius;
        self.scale = scale;
        self.light = light;
        self.strength = cfg.glass_strength;
        self.draw_rim = draw_rim;
        self.raw_cap_bgra.clear();
        self.raw_cap_bgra.extend_from_slice(&cap.bgra[..need]);
        self.occluded_rects = occluded_rects;
        self.live_has_updated = false;
        self.live_reader.sync_to_current_seq();
        true
    }

    fn apply_occlusion_to_hybrid(&mut self) {
        let need = (self.width as usize) * (self.height as usize) * 4;
        if self.raw_cap_bgra.len() < need || self.hybrid_bgra.len() < need {
            return;
        }
        let w_i = self.width as i32;
        let h_i = self.height as i32;
        let stride = (self.width as usize) * 4;
        for &[rx0, ry0, rx1, ry1] in &self.occluded_rects {
            let x0 = rx0.clamp(0, w_i) as usize;
            let y0 = ry0.clamp(0, h_i) as usize;
            let x1 = rx1.clamp(0, w_i) as usize;
            let y1 = ry1.clamp(0, h_i) as usize;
            if x0 < x1 && y0 < y1 {
                let b0 = x0 * 4;
                let b1 = x1 * 4;
                for y in y0..y1 {
                    let row = y * stride;
                    self.hybrid_bgra[row + b0..row + b1]
                        .copy_from_slice(&self.raw_cap_bgra[row + b0..row + b1]);
                }
            }
        }
    }

    /// Refresh BOTH the outer drop-shadow pad AND the blurred glass interior from `desktop-live.shm`
    /// while preserving opaque occluding windows in `occluded_rects`.
    ///
    /// Returns `None` when `desktop-live.shm` is unavailable (caller may fall back to
    /// `wallpaper-blur.shm`), `Some(false)` when already up to date, or `Some(true)` when updated.
    pub fn refresh_from_live_shm_at(
        &mut self,
        win_x: i32,
        win_y: i32,
        cfg: GlassConfig,
    ) -> Option<bool> {
        if !self.is_active() || !cfg.glass_enabled {
            return Some(false);
        }
        let seq = self.live_reader.peek_seq()?;
        let strength_changed = cfg.glass_strength != self.strength;
        let pos_changed = win_x != self.win_x || win_y != self.win_y;
        let seq_changed = seq != self.live_reader.last_seq();
        if !seq_changed && !strength_changed && !pos_changed {
            return Some(false);
        }

        let need = (self.width as usize) * (self.height as usize) * 4;
        if seq_changed || pos_changed {
            self.live_reader
                .read_rect(win_x, win_y, self.width, self.height, &mut self.hybrid_bgra)?;
            self.apply_occlusion_to_hybrid();
            self.live_has_updated = true;
            self.win_x = win_x;
            self.win_y = win_y;
        } else if !self.live_has_updated || self.hybrid_bgra.len() < need {
            if self.raw_cap_bgra.len() < need {
                return Some(false);
            }
            self.hybrid_bgra.resize(need, 0);
            self.hybrid_bgra[..need].copy_from_slice(&self.raw_cap_bgra[..need]);
        }

        let mut base = std::mem::take(&mut self.base_bgra);
        base.resize(need, 0);
        let mut small = std::mem::take(&mut self.blur_small);
        let mut scratch = std::mem::take(&mut self.blur_scratch);
        let ok = render_glass_backdrop_into_buf(
            &mut base,
            self.width,
            self.height,
            &self.hybrid_bgra,
            self.width,
            self.height,
            self.card_ox,
            self.card_oy,
            self.card_w as i32,
            self.card_h as i32,
            self.corner_radius,
            self.scale,
            self.light,
            cfg.glass_strength,
            self.draw_rim,
            &mut small,
            &mut scratch,
        );
        self.base_bgra = base;
        self.blur_small = small;
        self.blur_scratch = scratch;
        if ok {
            self.strength = cfg.glass_strength;
        }
        Some(ok)
    }

    /// Convenience wrapper around [`Self::refresh_from_live_shm_at`] using stored `(win_x, win_y)`.
    pub fn refresh_from_live_shm(&mut self, cfg: GlassConfig) -> bool {
        if !self.is_active()
            || !cfg.glass_enabled
            || cfg.glass_live_wallpaper != GlassLiveMode::Live144Hz
        {
            return false;
        }
        self.refresh_from_live_shm_at(self.win_x, self.win_y, cfg)
            .unwrap_or(false)
    }

    /// Refresh the glass backdrop cleanly while the popup stays mapped (zero unmap flicker).
    ///
    /// When `cfg.glass_live_wallpaper == GlassLiveMode::Live144Hz` and `desktop-live.shm` is
    /// available, synthesizes an occlusion-aware hybrid backdrop so BOTH the outer `shadow_pad`
    /// and the frosted card interior animate at 144 Hz with exact 0-LSB outer border seam.
    /// Falls back cleanly to `wallpaper-blur.shm` card-interior refresh when `desktop-live.shm`
    /// is unavailable or static mode is active.
    pub fn refresh_from_wallpaper_shm(
        &mut self,
        reader: &mut WallpaperBlurReader,
        card_screen_x: i32,
        card_screen_y: i32,
        cfg: GlassConfig,
    ) -> bool {
        if !self.is_active() || !cfg.glass_enabled {
            return false;
        }
        if cfg.glass_live_wallpaper == GlassLiveMode::Live144Hz {
            let wx = card_screen_x - self.card_ox;
            let wy = card_screen_y - self.card_oy;
            if let Some(updated) = self.refresh_from_live_shm_at(wx, wy, cfg) {
                return updated;
            }
        }
        let mut card_tmp = ShmSurface::new_offscreen(self.card_w, self.card_h);
        if !reader.sample_into_surface(
            &mut card_tmp,
            card_screen_x,
            card_screen_y,
            self.light,
            cfg.glass_strength,
        ) {
            return false;
        }
        self.strength = cfg.glass_strength;
        let mut win_tmp = ShmSurface::new_offscreen(self.width, self.height);
        let ok = self.composite_card_core(&card_tmp, &mut win_tmp, self.draw_rim);
        if ok {
            self.base_bgra = win_tmp.pixels().to_vec();
        }
        ok
    }

    /// Copy the cached glass backdrop into `surf` (handles both full-window surfaces and
    /// card-sized surfaces when an outer drop-shadow pad is active).
    pub fn blit_into(&self, surf: &mut ShmSurface) -> bool {
        if !self.is_active() {
            return false;
        }
        if surf.width() == self.width && surf.height() == self.height && !self.has_pad() {
            let need = (self.width as usize) * (self.height as usize) * 4;
            surf.pixels_mut()[..need].copy_from_slice(&self.base_bgra[..need]);
            return true;
        }
        if surf.width() == self.card_w && surf.height() == self.card_h {
            return self.blit_card_into(surf);
        }
        if surf.width() == self.width && surf.height() == self.height {
            let need = (self.width as usize) * (self.height as usize) * 4;
            surf.pixels_mut()[..need].copy_from_slice(&self.base_bgra[..need]);
            return true;
        }
        false
    }

    /// Copy the card region `(card_ox, card_oy, card_w, card_h)` of this cache into a
    /// `card_w × card_h` surface so existing card renderers paint at `(0, 0)` unchanged.
    pub fn blit_card_into(&self, card_surf: &mut ShmSurface) -> bool {
        if !self.is_active()
            || card_surf.width() != self.card_w
            || card_surf.height() != self.card_h
        {
            return false;
        }
        let src_stride = (self.width as usize) * 4;
        let dst_stride = (self.card_w as usize) * 4;
        let ox_bytes = (self.card_ox as usize) * 4;
        let dst = card_surf.pixels_mut();
        for y in 0..self.card_h as usize {
            let sy = (self.card_oy as usize) + y;
            let src_off = sy * src_stride + ox_bytes;
            let dst_off = y * dst_stride;
            dst[dst_off..dst_off + dst_stride]
                .copy_from_slice(&self.base_bgra[src_off..src_off + dst_stride]);
        }
        true
    }

    /// Copy a sub-rectangle `(rx, ry, rw, rh)` of the cached glass backdrop into `surf`
    /// (useful for docked headers/footers that overpaint scrolled lists without turning opaque).
    pub fn blit_rect_into(
        &self,
        surf: &mut ShmSurface,
        rx: i32,
        ry: i32,
        rw: i32,
        rh: i32,
    ) -> bool {
        if !self.is_active() {
            return false;
        }
        let (is_card, sw, sh, base_ox, base_oy) =
            if surf.width() == self.card_w && surf.height() == self.card_h && self.has_pad() {
                (true, self.card_w as i32, self.card_h as i32, self.card_ox, self.card_oy)
            } else if surf.width() == self.width && surf.height() == self.height {
                (false, self.width as i32, self.height as i32, 0, 0)
            } else {
                return false;
            };
        let _ = is_card;
        let x0 = rx.max(0);
        let y0 = ry.max(0);
        let x1 = (rx + rw).min(sw);
        let y1 = (ry + rh).min(sh);
        if x0 >= x1 || y0 >= y1 {
            return true;
        }
        let src_stride = (self.width as usize) * 4;
        let dst_stride = (sw as usize) * 4;
        let row_bytes = ((x1 - x0) as usize) * 4;
        let dst = surf.pixels_mut();
        for y in y0..y1 {
            let src_off = ((y + base_oy) as usize) * src_stride + ((x0 + base_ox) as usize) * 4;
            let dst_off = (y as usize) * dst_stride + (x0 as usize) * 4;
            dst[dst_off..dst_off + row_bytes]
                .copy_from_slice(&self.base_bgra[src_off..src_off + row_bytes]);
        }
        true
    }

    /// Composite a painted `card_w × card_h` surface onto the padded `width × height` window
    /// surface with exact G2 (`1.528665 * R`) subpixel anti-aliased rounded corners over the sharp
    /// outer diffuse Gaussian shadow pad, and stroke the single 1-px+1-px Fresnel rim on top.
    pub fn composite_card_into(&self, card_surf: &ShmSurface, win_surf: &mut ShmSurface) -> bool {
        self.composite_card_core(card_surf, win_surf, true)
    }

    fn composite_card_core(
        &self,
        card_surf: &ShmSurface,
        win_surf: &mut ShmSurface,
        draw_rim: bool,
    ) -> bool {
        if !self.is_active()
            || card_surf.width() != self.card_w
            || card_surf.height() != self.card_h
            || win_surf.width() != self.width
            || win_surf.height() != self.height
        {
            return false;
        }
        let need = (self.width as usize) * (self.height as usize) * 4;
        let dst = win_surf.pixels_mut();
        dst[..need].copy_from_slice(&self.base_bgra[..need]);

        let cw = self.card_w as i32;
        let ch = self.card_h as i32;
        let r = self.corner_radius.clamp(0, cw.min(ch) / 2);
        let src = card_surf.pixels();
        let src_stride = (self.card_w as usize) * 4;
        let dst_stride = (self.width as usize) * 4;
        let ox = self.card_ox as usize;
        let oy = self.card_oy as usize;

        if r == 0 {
            for ly in 0..self.card_h as usize {
                let s_off = ly * src_stride;
                let d_off = (oy + ly) * dst_stride + ox * 4;
                dst[d_off..d_off + src_stride].copy_from_slice(&src[s_off..s_off + src_stride]);
            }
        } else {
            let rf = r as f32;
            let cwf = cw as f32;
            let chf = ch as f32;
            let band = g2_corner_band_px(r, cw, ch) + 2;
            for ly in 0..ch {
                let s_row = (ly as usize) * src_stride;
                let d_row = (oy + ly as usize) * dst_stride + ox * 4;
                if ly >= band && ly < ch - band {
                    dst[d_row..d_row + src_stride].copy_from_slice(&src[s_row..s_row + src_stride]);
                    continue;
                }
                let mid0 = band.min(cw);
                let mid1 = (cw - band).max(mid0);
                if mid0 < mid1 {
                    let b0 = (mid0 as usize) * 4;
                    let b1 = (mid1 as usize) * 4;
                    dst[d_row + b0..d_row + b1].copy_from_slice(&src[s_row + b0..s_row + b1]);
                }
                let lyf = ly as f32 + 0.5;
                for lx in (0..mid0).chain(mid1..cw) {
                    let dist = g2_rounded_rect_sdf(lx as f32 + 0.5, lyf, cwf, chf, rf);
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    if cov <= 0.002 {
                        continue;
                    }
                    let lo = (lx as usize) * 4;
                    let so = s_row + lo;
                    let do_ = d_row + lo;
                    if cov >= 0.998 {
                        dst[do_..do_ + 4].copy_from_slice(&src[so..so + 4]);
                    } else {
                        let a = (cov * 256.0).round() as u32;
                        let ia = 256 - a;
                        dst[do_] = ((src[so] as u32 * a + dst[do_] as u32 * ia + 128) >> 8) as u8;
                        dst[do_ + 1] =
                            ((src[so + 1] as u32 * a + dst[do_ + 1] as u32 * ia + 128) >> 8) as u8;
                        dst[do_ + 2] =
                            ((src[so + 2] as u32 * a + dst[do_ + 2] as u32 * ia + 128) >> 8) as u8;
                        dst[do_ + 3] = 255;
                    }
                }
            }
        }

        // Stroke crisp final 1-px outer + 1-px inner Fresnel highlight rim strictly ONCE on top.
        if draw_rim {
            draw_fresnel_rim(
                win_surf,
                self.card_ox,
                self.card_oy,
                cw,
                ch,
                r,
                self.scale,
                self.light,
                self.strength,
            );
        }
        true
    }
}

/// Capture screen rectangle `(x, y, width, height)` from the X11 root window BEFORE mapping a popup.
///
/// Uses MIT-SHM `ShmGetImage` (zero compositor, zero XComposite, immediate `IPC_RMID` so kernel
/// reclaims the segment on detach/crash), falling back cleanly to `GetImage` if MIT-SHM is
/// unavailable, and returning `None` on error so callers fall back to solid rendering.
pub fn capture_backdrop_before_map(
    conn: &RustConnection,
    screen_num: usize,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Option<BackdropCapture> {
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let screen = conn.setup().roots.get(screen_num)?;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    if scr_w <= 0 || scr_h <= 0 {
        return None;
    }

    // Clamp requested rect to screen bounds; if partially outside, we edge-clamp into the output.
    let cx0 = x.clamp(0, scr_w - 1);
    let cy0 = y.clamp(0, scr_h - 1);
    let cx1 = (x + width as i32).clamp(cx0 + 1, scr_w);
    let cy1 = (y + height as i32).clamp(cy0 + 1, scr_h);
    let cw = (cx1 - cx0) as u32;
    let ch = (cy1 - cy0) as u32;
    let raw = capture_root_rect_shm(conn, screen.root, cx0 as i16, cy0 as i16, cw, ch)
        .or_else(|| capture_root_rect_fallback(conn, screen.root, cx0 as i16, cy0 as i16, cw, ch))?;

    if cx0 == x && cy0 == y && cw == width && ch == height {
        return Some(BackdropCapture {
            width,
            height,
            bgra: raw,
        });
    }

    // Edge-clamp any off-screen margin cleanly into the exact requested `(width × height)` buffer.
    let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
    let dst_stride = (width as usize) * 4;
    let src_stride = (cw as usize) * 4;
    for row in 0..height as i32 {
        let sy = (y + row - cy0).clamp(0, ch as i32 - 1) as usize;
        let srow = &raw[sy * src_stride..(sy + 1) * src_stride];
        let drow = &mut bgra[(row as usize) * dst_stride..((row as usize) + 1) * dst_stride];
        for col in 0..width as i32 {
            let sx = ((x + col - cx0).clamp(0, cw as i32 - 1) as usize) * 4;
            let dx = (col as usize) * 4;
            drow[dx] = srow[sx];
            drow[dx + 1] = srow[sx + 1];
            drow[dx + 2] = srow[sx + 2];
            drow[dx + 3] = 255;
        }
    }
    Some(BackdropCapture {
        width,
        height,
        bgra,
    })
}

fn capture_root_rect_shm(
    conn: &RustConnection,
    root: Window,
    x: i16,
    y: i16,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600) };
    if shmid < 0 {
        return None;
    }
    let ptr = unsafe { libc::shmat(shmid, ptr::null(), 0) };
    // Immediate IPC_RMID so kernel destroys the segment automatically even on crash.
    unsafe {
        libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
    }
    if ptr == usize::MAX as *mut libc::c_void || ptr.is_null() {
        return None;
    }

    let seg = match conn.generate_id() {
        Ok(id) => id,
        Err(_) => {
            unsafe { libc::shmdt(ptr) };
            return None;
        }
    };
    let attach_ok = shm::attach(conn, seg, shmid as u32, false)
        .ok()
        .and_then(|c| c.check().ok())
        .is_some();
    if !attach_ok {
        let _ = shm::detach(conn, seg);
        let _ = conn.flush();
        unsafe { libc::shmdt(ptr) };
        return None;
    }

    let rep = shm::get_image(
        conn,
        root,
        x,
        y,
        width as u16,
        height as u16,
        !0u32,
        u8::from(ImageFormat::Z_PIXMAP),
        seg,
        0,
    )
    .ok()
    .and_then(|c| c.reply().ok());

    let out = if rep.is_some_and(|r| r.size as usize >= len) {
        let mut buf = vec![0u8; len];
        // SAFETY: `ptr` points to a valid attached SHM segment of `len` bytes filled by Xorg.
        unsafe {
            ptr::copy_nonoverlapping(ptr.cast::<u8>(), buf.as_mut_ptr(), len);
        }
        Some(buf)
    } else {
        None
    };

    let _ = shm::detach(conn, seg);
    let _ = conn.flush();
    unsafe { libc::shmdt(ptr) };
    out
}

fn capture_root_rect_fallback(
    conn: &RustConnection,
    root: Window,
    x: i16,
    y: i16,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let rep = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            root,
            x,
            y,
            width as u16,
            height as u16,
            !0u32,
        )
        .ok()?
        .reply()
        .ok()?;
    if rep.data.len() < len {
        return None;
    }
    Some(rep.data[..len].to_vec())
}

// ---------------------------------------------------------------------------
// Zero-Copy Shared Blurred Wallpaper SHM (`$XDG_RUNTIME_DIR/nfua/wallpaper-blur.shm`)
// ---------------------------------------------------------------------------

/// 64-byte atomic seqlock header at byte 0 of `wallpaper-blur.shm`.
#[repr(C)]
pub struct WallpaperBlurHeader {
    pub magic: [u8; 8],
    /// Seqlock counter: even = stable frame, odd = writer currently updating pixels.
    pub seq: AtomicU64,
    pub width: u32,
    pub height: u32,
    pub screen_w: u32,
    pub screen_h: u32,
    pub stride: u32,
    pub flags: u32,
    pub strength: u32,
    pub _reserved: [u32; 5],
}

const _: () = assert!(std::mem::size_of::<WallpaperBlurHeader>() == WALLPAPER_BLUR_HEADER_SIZE);

/// Path to the shared blurred wallpaper SHM (`$NFUA_WALLPAPER_BLUR_SHM` or
/// `$XDG_RUNTIME_DIR/nfua/wallpaper-blur.shm`).
pub fn wallpaper_blur_shm_path() -> PathBuf {
    if let Some(over) = env::var_os("NFUA_WALLPAPER_BLUR_SHM").filter(|v| !v.is_empty()) {
        return PathBuf::from(over);
    }
    paths::runtime_dir().join("nfua").join("wallpaper-blur.shm")
}

fn ensure_private_parent_dir(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "wallpaper-blur.shm path has no parent".to_string())?;
    if let Err(e) = fs::DirBuilder::new().mode(0o700).recursive(true).create(parent) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("create runtime dir: {e}"));
        }
    }
    let dir_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(parent)
        .map_err(|e| format!("open runtime dir: {e}"))?;
    let meta = dir_fd.metadata().map_err(|e| format!("stat runtime dir: {e}"))?;
    let uid = unsafe { libc::geteuid() };
    if !meta.file_type().is_dir() || meta.uid() != uid {
        return Err("runtime dir failed ownership/type check".into());
    }
    if (meta.permissions().mode() & 0o077) != 0 {
        dir_fd
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod runtime dir: {e}"))?;
    }
    Ok(())
}

/// Zero-copy writer owned by `nfua-desktop` that publishes 1/4-res pre-blurred wallpaper BGRA32
/// frames into `$XDG_RUNTIME_DIR/nfua/wallpaper-blur.shm`.
pub struct WallpaperBlurPublisher {
    path: PathBuf,
    ptr: *mut u8,
    len: usize,
    width: u32,
    height: u32,
    screen_w: u32,
    screen_h: u32,
    seq_frame: u64,
    small_buf: Vec<u8>,
    scratch_buf: Vec<u8>,
    /// Unblurred 1/4-res static wallpaper source cached for instant `<10 ms` `glass_strength`
    /// re-blurs without re-decoding or rescaling the wallpaper from disk (freed on `cleanup`).
    cached_source: Vec<u8>,
    cached_dw: u32,
    cached_dh: u32,
    cached_screen_w: u32,
    cached_screen_h: u32,
}

// SAFETY: `WallpaperBlurPublisher` owns its mmap exclusively and never shares the raw pointer.
unsafe impl Send for WallpaperBlurPublisher {}

impl WallpaperBlurPublisher {
    pub fn new() -> Self {
        Self::at_path(wallpaper_blur_shm_path())
    }

    pub fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            ptr: ptr::null_mut(),
            len: 0,
            width: 0,
            height: 0,
            screen_w: 0,
            screen_h: 0,
            seq_frame: 0,
            small_buf: Vec::new(),
            scratch_buf: Vec::new(),
            cached_source: Vec::new(),
            cached_dw: 0,
            cached_dh: 0,
            cached_screen_w: 0,
            cached_screen_h: 0,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_mapped(&self) -> bool {
        !self.ptr.is_null() && self.len >= WALLPAPER_BLUR_HEADER_SIZE
    }

    fn unmap(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr.cast(), self.len);
            }
        }
        self.ptr = ptr::null_mut();
        self.len = 0;
        self.width = 0;
        self.height = 0;
        self.screen_w = 0;
        self.screen_h = 0;
    }

    /// Drop any cached unblurred static wallpaper source (called when wallpaper or resolution changes).
    pub fn invalidate_cached_source(&mut self) {
        self.cached_source.clear();
        self.cached_dw = 0;
        self.cached_dh = 0;
        self.cached_screen_w = 0;
        self.cached_screen_h = 0;
    }

    /// True when an unblurred 1/4-res framebuffer matching `(screen_w, screen_h)` is cached and
    /// ready for instant [`Self::republish_cached`] without re-decoding the wallpaper from disk.
    pub fn has_cached_source(&self, screen_w: u32, screen_h: u32) -> bool {
        !self.cached_source.is_empty()
            && self.cached_dw > 0
            && self.cached_dh > 0
            && self.cached_screen_w == screen_w
            && self.cached_screen_h == screen_h
    }

    /// Unmap and remove `wallpaper-blur.shm` cleanly (used when `glass_enabled == false`).
    pub fn cleanup(&mut self) {
        self.unmap();
        self.small_buf.clear();
        self.small_buf.shrink_to_fit();
        self.scratch_buf.clear();
        self.scratch_buf.shrink_to_fit();
        self.invalidate_cached_source();
        self.cached_source.shrink_to_fit();
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if meta.file_type().is_file() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    fn ensure_mapping(
        &mut self,
        dw: u32,
        dh: u32,
        screen_w: u32,
        screen_h: u32,
        strength: GlassStrength,
        flags: u32,
    ) -> Result<(), String> {
        let stride = dw.checked_mul(4).ok_or("stride overflow")?;
        let pixel_bytes = (stride as usize)
            .checked_mul(dh as usize)
            .ok_or("pixel size overflow")?;
        let total = WALLPAPER_BLUR_HEADER_SIZE
            .checked_add(pixel_bytes)
            .ok_or("total shm size overflow")?;
        if total as u64 > MAX_BLUR_SHM_BYTES {
            return Err("wallpaper-blur.shm exceeds size cap".into());
        }

        if self.is_mapped()
            && self.width == dw
            && self.height == dh
            && self.screen_w == screen_w
            && self.screen_h == screen_h
            && self.len == total
        {
            return Ok(());
        }

        self.unmap();
        ensure_private_parent_dir(&self.path)?;

        let tmp = self.path.with_extension(format!(
            "shm.tmp.{}.{}",
            std::process::id(),
            self.seq_frame
        ));
        let _ = fs::remove_file(&tmp);

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|e| format!("create tmp shm: {e}"))?;

        file.set_len(total as u64)
            .map_err(|e| format!("truncate shm: {e}"))?;
        let _ = file.flush();

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            let _ = fs::remove_file(&tmp);
            return Err("mmap wallpaper-blur.shm failed".into());
        }

        // Initialize header with seq = 0 before atomic rename into place.
        unsafe {
            let hdr = &mut *ptr.cast::<WallpaperBlurHeader>();
            hdr.magic = WALLPAPER_BLUR_MAGIC;
            hdr.seq = AtomicU64::new(0);
            hdr.width = dw;
            hdr.height = dh;
            hdr.screen_w = screen_w;
            hdr.screen_h = screen_h;
            hdr.stride = stride;
            hdr.flags = flags;
            hdr.strength = strength.as_u32();
            hdr._reserved = [0; 5];
        }

        if let Err(e) = fs::rename(&tmp, &self.path) {
            unsafe { libc::munmap(ptr, total) };
            let _ = fs::remove_file(&tmp);
            return Err(format!("rename wallpaper-blur.shm: {e}"));
        }

        self.ptr = ptr.cast::<u8>();
        self.len = total;
        self.width = dw;
        self.height = dh;
        self.screen_w = screen_w;
        self.screen_h = screen_h;
        Ok(())
    }

    /// Downsample 4×, blur, and atomically publish `full_bgra` (`screen_w × screen_h`) into
    /// `wallpaper-blur.shm`. Returns the monotonic frame sequence number (`>= 1`).
    pub fn publish_full(
        &mut self,
        full_bgra: &[u8],
        screen_w: u32,
        screen_h: u32,
        strength: GlassStrength,
        flags: u32,
    ) -> Result<u64, String> {
        let (dw, dh) = downsample_4x_bgra(full_bgra, screen_w, screen_h, &mut self.small_buf);
        if dw == 0 || dh == 0 {
            return Err("empty wallpaper buffer".into());
        }
        if (flags & WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT) != 0 {
            self.cached_source.clear();
            self.cached_source.extend_from_slice(&self.small_buf);
            self.cached_dw = dw;
            self.cached_dh = dh;
            self.cached_screen_w = screen_w;
            self.cached_screen_h = screen_h;
        }
        self.blur_and_publish_small(dw, dh, screen_w, screen_h, strength, flags)
    }

    /// Re-blur and atomically republish the already-cached unblurred 1/4-res static wallpaper
    /// framebuffer with a new `strength` (`Subtle | Balanced | Frosted`) in `< 10 ms` without
    /// re-decoding or rescaling the wallpaper from disk. Returns `None` if no source is cached.
    pub fn republish_cached(
        &mut self,
        strength: GlassStrength,
        flags: u32,
    ) -> Option<Result<u64, String>> {
        if self.cached_source.is_empty() || self.cached_dw == 0 || self.cached_dh == 0 {
            return None;
        }
        self.small_buf.clear();
        self.small_buf.extend_from_slice(&self.cached_source);
        let (dw, dh, sw, sh) = (
            self.cached_dw,
            self.cached_dh,
            self.cached_screen_w,
            self.cached_screen_h,
        );
        Some(self.blur_and_publish_small(dw, dh, sw, sh, strength, flags))
    }

    fn blur_and_publish_small(
        &mut self,
        dw: u32,
        dh: u32,
        screen_w: u32,
        screen_h: u32,
        strength: GlassStrength,
        flags: u32,
    ) -> Result<u64, String> {
        let (radius, passes) = strength.blur_params();
        blur_bgra_separable(
            &mut self.small_buf,
            &mut self.scratch_buf,
            dw,
            dh,
            radius,
            passes,
        );
        self.ensure_mapping(dw, dh, screen_w, screen_h, strength, flags)?;

        let pixel_bytes = (dw as usize) * (dh as usize) * 4;
        // SAFETY: `self.ptr` is a valid `MAP_SHARED` region of `WALLPAPER_BLUR_HEADER_SIZE + pixel_bytes`.
        unsafe {
            let hdr = &mut *self.ptr.cast::<WallpaperBlurHeader>();
            hdr.seq.fetch_add(1, Ordering::AcqRel); // odd = write in progress
            hdr.flags = flags;
            hdr.strength = strength.as_u32();
            ptr::copy_nonoverlapping(
                self.small_buf.as_ptr(),
                self.ptr.add(WALLPAPER_BLUR_HEADER_SIZE),
                pixel_bytes,
            );
            hdr.seq.fetch_add(1, Ordering::Release); // even = stable
        }
        self.seq_frame = self.seq_frame.wrapping_add(1).max(1);
        Ok(self.seq_frame)
    }

    /// Notify X11 listeners (e.g. `nfua-taskbar`) via root property `_NFUA_WALLPAPER_BLUR_SEQ`.
    pub fn notify_x11_seq(conn: &RustConnection, root: Window, atom: Atom, seq: u64) {
        let val = (seq & 0xffff_ffff) as u32;
        let _ = conn.change_property32(PropMode::REPLACE, root, atom, AtomEnum::CARDINAL, &[val]);
        let _ = conn.flush();
    }
}

impl Default for WallpaperBlurPublisher {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WallpaperBlurPublisher {
    fn drop(&mut self) {
        self.unmap();
    }
}

/// Zero-copy read-only consumer of `$XDG_RUNTIME_DIR/nfua/wallpaper-blur.shm` (used by `nfua-taskbar`).
pub struct WallpaperBlurReader {
    path: PathBuf,
    ptr: *const u8,
    len: usize,
    dev: u64,
    ino: u64,
    last_seq: u64,
}

// SAFETY: `WallpaperBlurReader` owns its read-only mmap exclusively.
unsafe impl Send for WallpaperBlurReader {}

impl WallpaperBlurReader {
    pub fn new() -> Self {
        Self::at_path(wallpaper_blur_shm_path())
    }

    pub fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            ptr: ptr::null(),
            len: 0,
            dev: 0,
            ino: 0,
            last_seq: 0,
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn unmap(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
        self.ptr = ptr::null();
        self.len = 0;
        self.dev = 0;
        self.ino = 0;
    }

    fn ensure_mapped(&mut self) -> bool {
        let Ok(smeta) = fs::symlink_metadata(&self.path) else {
            self.unmap();
            return false;
        };
        if !smeta.file_type().is_file() {
            self.unmap();
            return false;
        }
        if !self.ptr.is_null() && smeta.dev() == self.dev && smeta.ino() == self.ino {
            return true;
        }

        self.unmap();
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.path)
        else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        let uid = unsafe { libc::geteuid() };
        if !meta.file_type().is_file()
            || meta.uid() != uid
            || (meta.permissions().mode() & 0o077) != 0
            || meta.len() < WALLPAPER_BLUR_HEADER_SIZE as u64
            || meta.len() > MAX_BLUR_SHM_BYTES
        {
            return false;
        }
        let len = meta.len() as usize;
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            return false;
        }
        self.ptr = ptr.cast::<u8>();
        self.len = len;
        self.dev = meta.dev();
        self.ino = meta.ino();
        true
    }

    /// Sample the screen-aligned rectangle `(win_x, win_y, surf.width(), surf.height())` from
    /// `wallpaper-blur.shm` directly into `surf` with adaptive Dark/Light glass shading.
    ///
    /// Returns `true` if sampled successfully, or `false` if no valid SHM file exists (caller
    /// falls back cleanly to solid rendering).
    pub fn sample_into_surface(
        &mut self,
        surf: &mut ShmSurface,
        win_x: i32,
        win_y: i32,
        light: bool,
        strength: GlassStrength,
    ) -> bool {
        if !self.ensure_mapped() {
            return false;
        }
        let sw = surf.width();
        let sh = surf.height();
        if sw == 0 || sh == 0 {
            return false;
        }

        // Seqlock read (at most 2 retries if writer is mid-update).
        for _ in 0..3 {
            // SAFETY: `self.ptr` is mapped read-only for `self.len >= WALLPAPER_BLUR_HEADER_SIZE`.
            let hdr = unsafe { &*self.ptr.cast::<WallpaperBlurHeader>() };
            if hdr.magic != WALLPAPER_BLUR_MAGIC {
                self.unmap();
                return false;
            }
            let seq1 = hdr.seq.load(Ordering::Acquire);
            if (seq1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let bw = hdr.width;
            let bh = hdr.height;
            let screen_w = hdr.screen_w;
            let screen_h = hdr.screen_h;
            let stride = hdr.stride;
            if bw == 0
                || bh == 0
                || bw > MAX_BLUR_SHM_DIM
                || bh > MAX_BLUR_SHM_DIM
                || screen_w == 0
                || screen_h == 0
                || stride != bw * 4
            {
                return false;
            }
            let pixel_bytes = (stride as usize).saturating_mul(bh as usize);
            if WALLPAPER_BLUR_HEADER_SIZE.saturating_add(pixel_bytes) > self.len {
                return false;
            }

            let sx0 = (win_x as f32) * (bw as f32) / (screen_w as f32);
            let sy0 = (win_y as f32) * (bh as f32) / (screen_h as f32);
            let s_w = (sw as f32) * (bw as f32) / (screen_w as f32);
            let s_h = (sh as f32) * (bh as f32) / (screen_h as f32);

            let blurred = unsafe {
                std::slice::from_raw_parts(self.ptr.add(WALLPAPER_BLUR_HEADER_SIZE), pixel_bytes)
            };

            upsample_and_shade_glass_rect(
                blurred,
                bw,
                bh,
                surf.pixels_mut(),
                sw,
                sh,
                0,
                0,
                sw as i32,
                sh as i32,
                sx0,
                sy0,
                s_w,
                s_h,
                0,
                light,
                strength,
            );

            let seq2 = hdr.seq.load(Ordering::Acquire);
            if seq1 == seq2 {
                self.last_seq = seq2;
                return true;
            }
        }
        false
    }
}

impl Default for WallpaperBlurReader {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WallpaperBlurReader {
    fn drop(&mut self) {
        self.unmap();
    }
}

/// Utility helper to verify symlink/file safety when opening `path` (also useful in tests).
pub fn open_blur_shm_readonly(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

// ---------------------------------------------------------------------------
// Double-Buffered Live Desktop Frame SHM (`$XDG_RUNTIME_DIR/nfua/desktop-live.shm`)
// + Crash-Proof Demand-Gating (`_NFUA_GLASS_LIVE_USERS`) & Window Occlusion
// ---------------------------------------------------------------------------

/// 64-byte atomic seqlock header at byte 0 of `desktop-live.shm`.
#[repr(C)]
pub struct DesktopLiveHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub flags: AtomicU32,
    /// Seqlock counter: even = stable frame, odd = slot flip in progress.
    pub seq: AtomicU64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// Active double-buffer slot index (`0` or `1`) holding the latest complete desktop frame.
    pub active_slot: AtomicU32,
    pub slot_bytes: u64,
    pub _reserved: [u32; 4],
}

const _: () = assert!(std::mem::size_of::<DesktopLiveHeader>() == DESKTOP_LIVE_HEADER_SIZE);

/// Path to the shared live desktop frame SHM (`$NFUA_DESKTOP_LIVE_SHM` or
/// `$XDG_RUNTIME_DIR/nfua/desktop-live.shm`).
pub fn desktop_live_shm_path() -> PathBuf {
    if let Some(over) = env::var_os("NFUA_DESKTOP_LIVE_SHM").filter(|v| !v.is_empty()) {
        return PathBuf::from(over);
    }
    paths::runtime_dir().join("nfua").join("desktop-live.shm")
}

/// Zero-copy double-buffered (2-slot ping-pong) writer owned by `nfua-desktop` that publishes
/// the composited full-res BGRA32 desktop surface (wallpaper + icons) ONLY while glass popups
/// are open (`_NFUA_GLASS_LIVE_USERS` non-empty or `MenuLiveTicker` active).
pub struct DesktopLivePublisher {
    path: PathBuf,
    ptr: *mut u8,
    len: usize,
    width: u32,
    height: u32,
    slot_bytes: usize,
    active_slot: u32,
    seq_frame: u64,
}

// SAFETY: `DesktopLivePublisher` owns its mmap exclusively and never aliases the raw pointer across threads.
unsafe impl Send for DesktopLivePublisher {}

impl DesktopLivePublisher {
    pub fn new() -> Self {
        Self::at_path(desktop_live_shm_path())
    }

    pub fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            ptr: ptr::null_mut(),
            len: 0,
            width: 0,
            height: 0,
            slot_bytes: 0,
            active_slot: 0,
            seq_frame: 0,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_mapped(&self) -> bool {
        !self.ptr.is_null() && self.len >= DESKTOP_LIVE_HEADER_SIZE
    }

    fn unmap(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            // SAFETY: `self.ptr` was returned by `libc::mmap` with length `self.len`.
            unsafe {
                libc::munmap(self.ptr.cast(), self.len);
            }
        }
        self.ptr = ptr::null_mut();
        self.len = 0;
        self.width = 0;
        self.height = 0;
        self.slot_bytes = 0;
        self.active_slot = 0;
    }

    /// Unmap and remove `desktop-live.shm` cleanly (used when glass or live wallpaper is disabled).
    pub fn cleanup(&mut self) {
        self.unmap();
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if meta.file_type().is_file() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    fn ensure_mapping(&mut self, width: u32, height: u32, flags: u32) -> Result<(), String> {
        if width == 0 || height == 0 || width > MAX_DESKTOP_LIVE_DIM || height > MAX_DESKTOP_LIVE_DIM {
            return Err("invalid desktop-live.shm dimensions".into());
        }
        let stride = width.checked_mul(4).ok_or("stride overflow")?;
        let slot_bytes = (stride as usize)
            .checked_mul(height as usize)
            .ok_or("slot size overflow")?;
        let both_slots = slot_bytes.checked_mul(2).ok_or("double-buffer overflow")?;
        let total = DESKTOP_LIVE_HEADER_SIZE
            .checked_add(both_slots)
            .ok_or("total desktop-live.shm size overflow")?;
        if total as u64 > MAX_DESKTOP_LIVE_BYTES {
            return Err("desktop-live.shm exceeds size cap".into());
        }

        if self.is_mapped()
            && self.width == width
            && self.height == height
            && self.slot_bytes == slot_bytes
            && self.len == total
        {
            return Ok(());
        }

        self.unmap();
        ensure_private_parent_dir(&self.path)?;

        let tmp = self.path.with_extension(format!(
            "shm.tmp.{}.{}",
            std::process::id(),
            self.seq_frame
        ));
        let _ = fs::remove_file(&tmp);

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|e| format!("create tmp desktop-live.shm: {e}"))?;

        file.set_len(total as u64)
            .map_err(|e| format!("truncate desktop-live.shm: {e}"))?;
        let _ = file.flush();

        // SAFETY: `file` is a valid regular file sized to `total` bytes.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            let _ = fs::remove_file(&tmp);
            return Err("mmap desktop-live.shm failed".into());
        }

        // SAFETY: `ptr` is uniquely owned before `rename` and has size `total >= DESKTOP_LIVE_HEADER_SIZE`.
        unsafe {
            let hdr = &mut *ptr.cast::<DesktopLiveHeader>();
            hdr.magic = DESKTOP_LIVE_MAGIC;
            hdr.version = DESKTOP_LIVE_VERSION;
            hdr.flags = AtomicU32::new(flags);
            hdr.seq = AtomicU64::new(0);
            hdr.width = width;
            hdr.height = height;
            hdr.stride = stride;
            hdr.active_slot = AtomicU32::new(0);
            hdr.slot_bytes = slot_bytes as u64;
            hdr._reserved = [0; 4];
        }

        if let Err(e) = fs::rename(&tmp, &self.path) {
            // SAFETY: `ptr` is a valid mapping of length `total`.
            unsafe { libc::munmap(ptr, total) };
            let _ = fs::remove_file(&tmp);
            return Err(format!("rename desktop-live.shm: {e}"));
        }

        self.ptr = ptr.cast::<u8>();
        self.len = total;
        self.width = width;
        self.height = height;
        self.slot_bytes = slot_bytes;
        self.active_slot = 0;
        Ok(())
    }

    /// Publish a composited full-res BGRA32 desktop frame (`width × height`) into the inactive
    /// ping-pong slot and flip `active_slot` under the atomic seqlock.
    pub fn publish(
        &mut self,
        full_bgra: &[u8],
        width: u32,
        height: u32,
        flags: u32,
    ) -> Result<u64, String> {
        let need = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or("desktop frame size overflow")?;
        if full_bgra.len() < need {
            return Err("desktop frame buffer too small".into());
        }
        self.ensure_mapping(width, height, flags)?;

        let next_slot = 1 - self.active_slot;
        let slot_off = DESKTOP_LIVE_HEADER_SIZE + (next_slot as usize) * self.slot_bytes;
        // SAFETY: `self.ptr` is mapped for `self.len >= slot_off + need` and `next_slot` is inactive.
        unsafe {
            ptr::copy_nonoverlapping(full_bgra.as_ptr(), self.ptr.add(slot_off), need);
            std::sync::atomic::fence(Ordering::Release);
            let hdr = &*self.ptr.cast::<DesktopLiveHeader>();
            hdr.seq.fetch_add(1, Ordering::AcqRel); // odd: flipping slot
            hdr.flags.store(flags, Ordering::Relaxed);
            hdr.active_slot.store(next_slot, Ordering::Release);
            hdr.seq.fetch_add(1, Ordering::Release); // even: complete
        }
        self.active_slot = next_slot;
        self.seq_frame = self.seq_frame.wrapping_add(1).max(1);
        Ok(self.seq_frame)
    }
}

impl Default for DesktopLivePublisher {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DesktopLivePublisher {
    fn drop(&mut self) {
        self.unmap();
    }
}

/// Zero-copy read-only consumer of `$XDG_RUNTIME_DIR/nfua/desktop-live.shm`.
pub struct DesktopLiveReader {
    path: PathBuf,
    ptr: *const u8,
    len: usize,
    dev: u64,
    ino: u64,
    last_seq: u64,
}

impl std::fmt::Debug for DesktopLiveReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopLiveReader")
            .field("path", &self.path)
            .field("mapped", &(!self.ptr.is_null()))
            .field("last_seq", &self.last_seq)
            .finish()
    }
}

impl Clone for DesktopLiveReader {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            ptr: ptr::null(),
            len: 0,
            dev: 0,
            ino: 0,
            last_seq: self.last_seq,
        }
    }
}

// SAFETY: `DesktopLiveReader` owns its read-only mmap exclusively.
unsafe impl Send for DesktopLiveReader {}

impl DesktopLiveReader {
    pub fn new() -> Self {
        Self::at_path(desktop_live_shm_path())
    }

    pub fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            ptr: ptr::null(),
            len: 0,
            dev: 0,
            ino: 0,
            last_seq: 0,
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn unmap(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            // SAFETY: `self.ptr` was returned by `libc::mmap` with length `self.len`.
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
        self.ptr = ptr::null();
        self.len = 0;
        self.dev = 0;
        self.ino = 0;
    }

    fn ensure_mapped(&mut self) -> bool {
        let Ok(smeta) = fs::symlink_metadata(&self.path) else {
            self.unmap();
            return false;
        };
        if !smeta.file_type().is_file() {
            self.unmap();
            return false;
        }
        if !self.ptr.is_null() && smeta.dev() == self.dev && smeta.ino() == self.ino {
            return true;
        }

        self.unmap();
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.path)
        else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        // SAFETY: `geteuid()` has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if !meta.file_type().is_file()
            || meta.uid() != uid
            || (meta.permissions().mode() & 0o077) != 0
            || meta.len() < DESKTOP_LIVE_HEADER_SIZE as u64
            || meta.len() > MAX_DESKTOP_LIVE_BYTES
        {
            return false;
        }
        let len = meta.len() as usize;
        // SAFETY: `file` is a valid fd owned by the same user with verified size `len`.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            return false;
        }
        self.ptr = ptr.cast::<u8>();
        self.len = len;
        self.dev = meta.dev();
        self.ino = meta.ino();
        true
    }

    fn validated_header(&mut self) -> Option<&DesktopLiveHeader> {
        if !self.ensure_mapped() {
            return None;
        }
        // SAFETY: `self.ptr` is mapped read-only for `self.len >= DESKTOP_LIVE_HEADER_SIZE`.
        let hdr = unsafe { &*self.ptr.cast::<DesktopLiveHeader>() };
        if hdr.magic != DESKTOP_LIVE_MAGIC || hdr.version != DESKTOP_LIVE_VERSION {
            self.unmap();
            return None;
        }
        let w = hdr.width;
        let h = hdr.height;
        let stride = hdr.stride;
        let slot_bytes = hdr.slot_bytes as usize;
        let need_slot = (stride as usize).checked_mul(h as usize)?;
        let need_total = DESKTOP_LIVE_HEADER_SIZE.checked_add(slot_bytes.checked_mul(2)?)?;
        if w == 0
            || h == 0
            || w > MAX_DESKTOP_LIVE_DIM
            || h > MAX_DESKTOP_LIVE_DIM
            || stride != w * 4
            || slot_bytes < need_slot
            || need_total > self.len
        {
            return None;
        }
        Some(hdr)
    }

    /// Return the latest stable (non-zero, even) sequence counter in `desktop-live.shm`, or `None`
    /// if the file does not exist or has no published frame yet.
    pub fn peek_seq(&mut self) -> Option<u64> {
        let hdr = self.validated_header()?;
        for _ in 0..4 {
            let seq = hdr.seq.load(Ordering::Acquire);
            if seq == 0 {
                return None;
            }
            if (seq & 1) == 0 {
                return Some(seq);
            }
            std::hint::spin_loop();
        }
        None
    }

    /// Record the current sequence counter (if any) so stale pre-open frames do not trigger updates.
    pub fn sync_to_current_seq(&mut self) {
        if let Some(s) = self.peek_seq() {
            self.last_seq = s;
        }
    }

    /// Explicitly set the last-seen sequence counter (used when seeding from a pre-captured snapshot).
    pub fn set_last_seq(&mut self, seq: u64) {
        self.last_seq = seq;
    }

    /// Copy the screen-aligned BGRA32 rectangle `(x, y, w, h)` from `desktop-live.shm` into
    /// `out_bgra` under the atomic seqlock, returning the read sequence counter.
    pub fn read_rect(
        &mut self,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        out_bgra: &mut Vec<u8>,
    ) -> Option<u64> {
        if w == 0 || h == 0 {
            return None;
        }
        let need_out = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let (src_w, src_h, src_stride, slot_bytes) = {
            let hdr = self.validated_header()?;
            (hdr.width, hdr.height, hdr.stride as usize, hdr.slot_bytes as usize)
        };
        let base_ptr = self.ptr;
        // SAFETY: `validated_header` verified `base_ptr` is mapped for `self.len >= DESKTOP_LIVE_HEADER_SIZE`.
        let hdr = unsafe { &*base_ptr.cast::<DesktopLiveHeader>() };

        out_bgra.resize(need_out, 0);
        for _ in 0..4 {
            let seq1 = hdr.seq.load(Ordering::Acquire);
            if seq1 == 0 || (seq1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let slot = hdr.active_slot.load(Ordering::Acquire);
            if slot > 1 {
                return None;
            }
            let slot_off = DESKTOP_LIVE_HEADER_SIZE + (slot as usize) * slot_bytes;
            // SAFETY: `validated_header` verified `slot_off + slot_bytes <= self.len`.
            let src = unsafe { std::slice::from_raw_parts(base_ptr.add(slot_off), slot_bytes) };

            let dst_stride = (w as usize) * 4;
            if x >= 0
                && y >= 0
                && x + w as i32 <= src_w as i32
                && y + h as i32 <= src_h as i32
            {
                let x_bytes = (x as usize) * 4;
                for row in 0..h as usize {
                    let s_off = ((y as usize) + row) * src_stride + x_bytes;
                    let d_off = row * dst_stride;
                    out_bgra[d_off..d_off + dst_stride]
                        .copy_from_slice(&src[s_off..s_off + dst_stride]);
                }
            } else {
                let max_x = src_w as i32 - 1;
                let max_y = src_h as i32 - 1;
                for row in 0..h as i32 {
                    let sy = (y + row).clamp(0, max_y) as usize;
                    let s_row = &src[sy * src_stride..(sy + 1) * src_stride];
                    let d_row = &mut out_bgra[(row as usize) * dst_stride..((row as usize) + 1) * dst_stride];
                    for col in 0..w as i32 {
                        let sx = ((x + col).clamp(0, max_x) as usize) * 4;
                        let dx = (col as usize) * 4;
                        d_row[dx..dx + 4].copy_from_slice(&s_row[sx..sx + 4]);
                    }
                }
            }

            std::sync::atomic::fence(Ordering::Acquire);
            let seq2 = hdr.seq.load(Ordering::Acquire);
            if seq1 == seq2 {
                self.last_seq = seq2;
                return Some(seq2);
            }
        }
        None
    }

    /// Read `(x, y, w, h)` only if `desktop-live.shm` holds a sequence newer than `self.last_seq`.
    pub fn read_rect_if_newer(
        &mut self,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        out_bgra: &mut Vec<u8>,
    ) -> Option<u64> {
        let seq = self.peek_seq()?;
        if seq == self.last_seq {
            return None;
        }
        self.read_rect(x, y, w, h, out_bgra)
    }
}

impl Default for DesktopLiveReader {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DesktopLiveReader {
    fn drop(&mut self) {
        self.unmap();
    }
}

struct ServerGrabGuard<'a> {
    conn: &'a RustConnection,
}

impl<'a> ServerGrabGuard<'a> {
    fn acquire(conn: &'a RustConnection) -> Self {
        let _ = conn.grab_server();
        Self { conn }
    }
}

impl Drop for ServerGrabGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.ungrab_server();
        let _ = self.conn.flush();
    }
}

/// Read root `_NFUA_GLASS_LIVE_USERS` (`WINDOW[]`) window IDs.
pub fn read_glass_live_users(conn: &RustConnection, root: Window, atom: Atom) -> Vec<Window> {
    if atom == 0 || root == 0 {
        return Vec::new();
    }
    conn.get_property(false, root, atom, AtomEnum::WINDOW, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().map(|it| it.filter(|&w| w != 0).collect()))
        .unwrap_or_default()
}

/// Register a popup window ID in root `_NFUA_GLASS_LIVE_USERS` (server-grabbed RMW).
pub fn register_glass_live_user(conn: &RustConnection, root: Window, win: Window) -> bool {
    if root == 0 || win == 0 {
        return false;
    }
    let Ok(Ok(atom_rep)) = conn.intern_atom(false, ATOM_GLASS_LIVE_USERS).map(|c| c.reply()) else {
        return false;
    };
    let atom = atom_rep.atom;
    if atom == 0 {
        return false;
    }
    let _grab = ServerGrabGuard::acquire(conn);
    let mut users = read_glass_live_users(conn, root, atom);
    if !users.contains(&win) {
        users.push(win);
        let ok = conn
            .change_property32(PropMode::REPLACE, root, atom, AtomEnum::WINDOW, &users)
            .is_ok();
        let _ = conn.flush();
        return ok;
    }
    true
}

/// Unregister a popup window ID from root `_NFUA_GLASS_LIVE_USERS` (server-grabbed RMW).
pub fn unregister_glass_live_user(conn: &RustConnection, root: Window, win: Window) {
    if root == 0 || win == 0 {
        return;
    }
    let Ok(Ok(atom_rep)) = conn.intern_atom(false, ATOM_GLASS_LIVE_USERS).map(|c| c.reply()) else {
        return;
    };
    let atom = atom_rep.atom;
    if atom == 0 {
        return;
    }
    let _grab = ServerGrabGuard::acquire(conn);
    let mut users = read_glass_live_users(conn, root, atom);
    let before = users.len();
    users.retain(|&w| w != win);
    if users.len() != before {
        let _ = conn.change_property32(PropMode::REPLACE, root, atom, AtomEnum::WINDOW, &users);
        let _ = conn.flush();
    }
}

/// Read `_NFUA_GLASS_LIVE_USERS` and prune any dead/destroyed window IDs automatically via
/// pipelined `get_geometry` checks (crash-proof demand-gating).
pub fn prune_dead_glass_live_users(conn: &RustConnection, root: Window, atom: Atom) -> Vec<Window> {
    let users = read_glass_live_users(conn, root, atom);
    if users.is_empty() {
        return users;
    }
    let pending: Vec<_> = users
        .iter()
        .map(|&w| (w, conn.get_geometry(w).ok()))
        .collect();
    let _ = conn.flush();
    let mut dead = Vec::new();
    let mut alive = Vec::new();
    for (w, cookie) in pending {
        if cookie.and_then(|c| c.reply().ok()).is_some() {
            alive.push(w);
        } else {
            dead.push(w);
        }
    }
    if !dead.is_empty() {
        let _grab = ServerGrabGuard::acquire(conn);
        let mut latest = read_glass_live_users(conn, root, atom);
        let before = latest.len();
        latest.retain(|w| !dead.contains(w));
        if latest.len() != before {
            let _ = conn.change_property32(PropMode::REPLACE, root, atom, AtomEnum::WINDOW, &latest);
        }
        return latest;
    }
    alive
}

/// RAII guard registering a popup `Window` in `_NFUA_GLASS_LIVE_USERS` and removing it on Drop.
pub struct GlassLiveUserGuard<'a> {
    conn: &'a RustConnection,
    root: Window,
    win: Window,
    active: bool,
}

impl<'a> GlassLiveUserGuard<'a> {
    pub fn register(conn: &'a RustConnection, root: Window, win: Window) -> Self {
        let active = register_glass_live_user(conn, root, win);
        Self {
            conn,
            root,
            win,
            active,
        }
    }
}

impl Drop for GlassLiveUserGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            unregister_glass_live_user(self.conn, self.root, self.win);
        }
    }
}

fn display_for_conn(conn: &RustConnection, screen_num: usize) -> Option<String> {
    let fd = conn.stream().as_raw_fd();
    // SAFETY: `sockaddr_storage` is POD and all-zero initialization is valid.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: `fd` is a valid socket owned by `conn`, and `storage`/`len` point to valid memory.
    let rc = unsafe {
        libc::getpeername(
            fd,
            (&raw mut storage).cast::<libc::sockaddr>(),
            &raw mut len,
        )
    };
    if rc == 0 && storage.ss_family as i32 == libc::AF_UNIX {
        // SAFETY: `ss_family == AF_UNIX`, so `storage` stores a `sockaddr_un` populated up to `len`.
        let sun = unsafe { &*(&raw const storage).cast::<libc::sockaddr_un>() };
        let offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
        let total = (len as usize).saturating_sub(offset).min(sun.sun_path.len());
        // SAFETY: `sun_path` bytes are valid for `total` bytes.
        let raw_bytes =
            unsafe { std::slice::from_raw_parts(sun.sun_path.as_ptr().cast::<u8>(), total) };
        let trimmed = if raw_bytes.first() == Some(&0) {
            &raw_bytes[1..]
        } else {
            let end = raw_bytes.iter().position(|&b| b == 0).unwrap_or(raw_bytes.len());
            &raw_bytes[..end]
        };
        if let Ok(path_str) = std::str::from_utf8(trimmed) {
            if let Some(num) = path_str.strip_prefix("/tmp/.X11-unix/X") {
                if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                    return Some(if screen_num > 0 {
                        format!(":{num}.{screen_num}")
                    } else {
                        format!(":{num}")
                    });
                }
            }
        }
    }
    None
}

/// Owned crash-proof `_NFUA_GLASS_LIVE_USERS` lease for [`PopupGlassCache`].
///
/// Holds an unmapped 1×1 `InputOnly` marker window on its own dedicated connection to the same X11
/// display so:
/// 1. Normal [`PopupGlassCache::clear`] / `Drop` unregisters and destroys it immediately.
/// 2. If the popup process crashes (`SIGKILL`), the kernel closes the socket and Xorg destroys
///    the marker window, so `nfua-desktop` prunes it automatically.
struct GlassLiveUserLease {
    conn: RustConnection,
    root: Window,
    marker_win: Window,
}

impl std::fmt::Debug for GlassLiveUserLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlassLiveUserLease")
            .field("root", &self.root)
            .field("marker_win", &self.marker_win)
            .finish()
    }
}

impl GlassLiveUserLease {
    fn acquire(parent_conn: &RustConnection, screen_num: usize) -> Option<Self> {
        let disp = display_for_conn(parent_conn, screen_num);
        let (conn, snum) = match disp.as_deref() {
            Some(d) => RustConnection::connect(Some(d)).ok()?,
            None => RustConnection::connect(None).ok()?,
        };
        let screen = conn.setup().roots.get(snum)?;
        let root = screen.root;
        let marker_win = conn.generate_id().ok()?;
        conn.create_window(
            0,
            marker_win,
            root,
            -10,
            -10,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .ok()?;
        if !register_glass_live_user(&conn, root, marker_win) {
            let _ = conn.destroy_window(marker_win);
            let _ = conn.flush();
            return None;
        }
        let _ = conn.flush();
        Some(Self {
            conn,
            root,
            marker_win,
        })
    }
}

impl Drop for GlassLiveUserLease {
    fn drop(&mut self) {
        unregister_glass_live_user(&self.conn, self.root, self.marker_win);
        let _ = self.conn.destroy_window(self.marker_win);
        let _ = self.conn.flush();
    }
}

/// Query X11 window stacking for visible `Viewable` `InputOutput` windows strictly ABOVE the
/// `_NET_WM_WINDOW_TYPE_DESKTOP` window that overlap `(win_x, win_y, win_w, win_h)`.
///
/// Returns clipped window-local rectangles `[x0, y0, x1, y1]` (respecting X11 SHAPE bounding
/// rects when present) so live glass refresh preserves opaque overlapping windows cleanly.
pub fn query_occluded_rects(
    conn: &RustConnection,
    root: Window,
    win_x: i32,
    win_y: i32,
    win_w: u32,
    win_h: u32,
    exclude_win: Option<Window>,
) -> Vec<[i32; 4]> {
    if root == 0 || win_w == 0 || win_h == 0 {
        return Vec::new();
    }
    let atom_wm_type = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let atom_desktop_type = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DESKTOP")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);

    let Ok(Ok(tree)) = conn.query_tree(root).map(|c| c.reply()) else {
        return Vec::new();
    };
    if tree.children.is_empty() {
        return Vec::new();
    }

    let pending: Vec<_> = tree
        .children
        .into_iter()
        .filter(|&w| w != 0 && Some(w) != exclude_win)
        .filter_map(|w| {
            let c_attr = conn.get_window_attributes(w).ok()?;
            let c_geom = conn.get_geometry(w).ok()?;
            let c_type = if atom_wm_type != 0 {
                conn.get_property(false, w, atom_wm_type, AtomEnum::ATOM, 0, 8)
                    .ok()
            } else {
                None
            };
            Some((w, c_attr, c_geom, c_type))
        })
        .collect();
    let _ = conn.flush();

    let mut desktop_idx: Option<usize> = None;
    let mut candidates = Vec::new();
    for (idx, (w, c_attr, c_geom, c_type)) in pending.into_iter().enumerate() {
        let Ok(attr) = c_attr.reply() else {
            continue;
        };
        let Ok(geom) = c_geom.reply() else {
            continue;
        };
        let types: Vec<u32> = c_type
            .and_then(|c| c.reply().ok())
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        if atom_desktop_type != 0 && types.contains(&atom_desktop_type) {
            desktop_idx = Some(idx);
            continue;
        }
        if attr.map_state != MapState::VIEWABLE || attr.class == WindowClass::INPUT_ONLY {
            continue;
        }
        candidates.push((idx, w, geom));
    }

    let wx1 = win_x + win_w as i32;
    let wy1 = win_y + win_h as i32;
    let mut overlapping = Vec::new();
    for (idx, w, g) in candidates {
        if let Some(d_idx) = desktop_idx {
            if idx <= d_idx {
                continue;
            }
        }
        let gx0 = i32::from(g.x);
        let gy0 = i32::from(g.y);
        let bw = i32::from(g.border_width);
        let gx1 = gx0 + i32::from(g.width) + 2 * bw;
        let gy1 = gy0 + i32::from(g.height) + 2 * bw;
        if gx1 <= win_x || gx0 >= wx1 || gy1 <= win_y || gy0 >= wy1 {
            continue;
        }
        let shape_cookie = shape::get_rectangles(conn, w, shape::SK::BOUNDING).ok();
        overlapping.push((gx0, gy0, gx1, gy1, shape_cookie));
    }
    if overlapping.is_empty() {
        return Vec::new();
    }
    let _ = conn.flush();

    let mut rects: Vec<[i32; 4]> = Vec::new();
    for (gx0, gy0, gx1, gy1, shape_cookie) in overlapping {
        match shape_cookie.and_then(|c| c.reply().ok()) {
            Some(rep) => {
                for r in rep.rectangles {
                    let rx0 = (gx0 + i32::from(r.x)).max(win_x) - win_x;
                    let ry0 = (gy0 + i32::from(r.y)).max(win_y) - win_y;
                    let rx1 = (gx0 + i32::from(r.x) + i32::from(r.width)).min(wx1) - win_x;
                    let ry1 = (gy0 + i32::from(r.y) + i32::from(r.height)).min(wy1) - win_y;
                    if rx0 < rx1 && ry0 < ry1 {
                        if let Some(last) = rects.last_mut() {
                            if last[0] == rx0 && last[2] == rx1 && last[3] == ry0 {
                                last[3] = ry1;
                                continue;
                            }
                        }
                        rects.push([rx0, ry0, rx1, ry1]);
                    }
                }
            }
            None => {
                let rx0 = gx0.max(win_x) - win_x;
                let ry0 = gy0.max(win_y) - win_y;
                let rx1 = gx1.min(wx1) - win_x;
                let ry1 = gy1.min(wy1) - win_y;
                if rx0 < rx1 && ry0 < ry1 {
                    rects.push([rx0, ry0, rx1, ry1]);
                }
            }
        }
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-glass-test-{tag}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)
            .unwrap();
        dir
    }

    fn make_colorful_bgra(w: u32, h: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                let r = ((x * 255) / w.max(1)) as u8;
                let g = ((y * 255) / h.max(1)) as u8;
                let b = (((x + y) * 180) / (w + h).max(1)) as u8;
                buf[o] = b;
                buf[o + 1] = g;
                buf[o + 2] = r;
                buf[o + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn test_old_theme_json_upgrade_defaults_glass_off() {
        let dir = temp_dir("upgrade");
        let path = dir.join("theme.json");
        fs::write(
            &path,
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7","ui_style":"classic"}"##,
        )
        .unwrap();

        let cfg = read_config_from(&path);
        assert!(!cfg.glass_enabled, "upgrade must default glass_enabled=false");
        assert_eq!(cfg.glass_strength, GlassStrength::Balanced);
        assert_eq!(cfg.glass_live_wallpaper, GlassLiveMode::Live144Hz);

        // Corrupt JSON also falls back cleanly to OFF.
        fs::write(&path, "{bad json").unwrap();
        let corrupt = read_config_from(&path);
        assert!(!corrupt.glass_enabled);

        // Round-trip write preserves sibling keys.
        fs::write(
            &path,
            r##"{"shell":"dark","apps":"dark","accent":"#38bdf8","custom_keep":42}"##,
        )
        .unwrap();
        let next = GlassConfig {
            glass_enabled: true,
            glass_strength: GlassStrength::Frosted,
            glass_live_wallpaper: GlassLiveMode::StaticSnapshot,
        };
        write_config_to(&path, next).unwrap();
        assert_eq!(read_config_from(&path), next);
        let raw = config::read(&path);
        assert_eq!(raw.get("accent"), Some(&json!("#38bdf8")));
        assert_eq!(raw.get("custom_keep"), Some(&json!(42)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_dark_and_light_glass_contrast_over_extremes() {
        // Dark Smoked Glass over pure white backdrop must stay dark enough for crisp white text (WCAG >= 4.5:1).
        let w = 240u32;
        let h = 160u32;
        let white_bg = vec![255u8; (w * h * 4) as usize];
        let black_bg = vec![0u8; (w * h * 4) as usize];

        for strength in [GlassStrength::Subtle, GlassStrength::Balanced, GlassStrength::Frosted] {
            let mut dark_surf = ShmSurface::new_offscreen(w, h);
            assert!(render_glass_backdrop_into(
                &mut dark_surf,
                &white_bg,
                w,
                h,
                0,
                0,
                w as i32,
                h as i32,
                0,
                2.0,
                false,
                strength,
            ));
            let c_off = ((h / 2) * w + (w / 2)) as usize * 4;
            let px = dark_surf.pixels();
            let dark_rgb = (px[c_off + 2], px[c_off + 1], px[c_off]);
            let cr_dark = theme::contrast_ratio_rgb((255, 255, 255), dark_rgb);
            assert!(
                cr_dark >= 4.5,
                "Dark glass ({strength:?}) over white must keep white text readable: rgb={dark_rgb:?} cr={cr_dark:.2}"
            );

            let mut light_surf = ShmSurface::new_offscreen(w, h);
            assert!(render_glass_backdrop_into(
                &mut light_surf,
                &black_bg,
                w,
                h,
                0,
                0,
                w as i32,
                h as i32,
                0,
                2.0,
                true,
                strength,
            ));
            let lpx = light_surf.pixels();
            let light_rgb = (lpx[c_off + 2], lpx[c_off + 1], lpx[c_off]);
            let cr_light = theme::contrast_ratio_rgb((16, 16, 16), light_rgb);
            assert!(
                cr_light >= 4.5,
                "Light glass ({strength:?}) over black must keep dark text readable: rgb={light_rgb:?} cr={cr_light:.2}"
            );
        }
    }

    #[test]
    fn test_wallpaper_blur_shm_atomic_seq_nofollow_and_cleanup() {
        let dir = temp_dir("shm");
        let shm_path = dir.join("wallpaper-blur.shm");

        // Symlink attack must be rejected by reader (O_NOFOLLOW).
        let decoy = dir.join("decoy.bin");
        fs::write(&decoy, vec![0u8; 4096]).unwrap();
        symlink(&decoy, &shm_path).unwrap();
        let mut reader = WallpaperBlurReader::at_path(shm_path.clone());
        let mut bar_surf = ShmSurface::new_offscreen(384, 48);
        assert!(
            !reader.sample_into_surface(&mut bar_surf, 0, 168, false, GlassStrength::Balanced),
            "symlink wallpaper-blur.shm must be rejected"
        );
        let _ = fs::remove_file(&shm_path);

        // Publish real wallpaper frame and read screen-aligned strip.
        let mut pubw = WallpaperBlurPublisher::at_path(shm_path.clone());
        let wp = make_colorful_bgra(640, 360);
        let s1 = pubw
            .publish_full(
                &wp,
                640,
                360,
                GlassStrength::Balanced,
                WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT,
            )
            .unwrap();
        assert_eq!(s1, 1);
        let meta = fs::symlink_metadata(&shm_path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        assert!(reader.sample_into_surface(&mut bar_surf, 0, 312, false, GlassStrength::Balanced));
        let seq_after_1 = reader.last_seq();
        assert!(seq_after_1 >= 2 && (seq_after_1 & 1) == 0);

        // Second live frame bumps atomic seqlock.
        let s2 = pubw
            .publish_full(&wp, 640, 360, GlassStrength::Balanced, WALLPAPER_BLUR_FLAG_LIVE)
            .unwrap();
        assert_eq!(s2, 2);
        assert!(reader.sample_into_surface(&mut bar_surf, 0, 312, false, GlassStrength::Balanced));
        assert!(reader.last_seq() > seq_after_1);

        // Cleanup removes SHM file cleanly.
        pubw.cleanup();
        assert!(!shm_path.exists());
        assert!(!reader.sample_into_surface(&mut bar_surf, 0, 312, false, GlassStrength::Balanced));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_blur_4k_200_popup_and_taskbar_strip_performance() {
        // Measure 4K 200% popup (680x760) blur + shade and 1/4-res 4K taskbar strip (3840x96 -> 960x24).
        let pop_w = 680u32;
        let pop_h = 760u32;
        let pop_cap = make_colorful_bgra(pop_w, pop_h);
        let mut pop_surf = ShmSurface::new_offscreen(pop_w, pop_h);

        // Warm up
        let _ = render_glass_backdrop_into(
            &mut pop_surf,
            &pop_cap,
            pop_w,
            pop_h,
            0,
            0,
            pop_w as i32,
            pop_h as i32,
            16,
            2.0,
            false,
            GlassStrength::Balanced,
        );

        let iters = 5;
        let t0 = Instant::now();
        for _ in 0..iters {
            assert!(render_glass_backdrop_into(
                &mut pop_surf,
                &pop_cap,
                pop_w,
                pop_h,
                0,
                0,
                pop_w as i32,
                pop_h as i32,
                16,
                2.0,
                false,
                GlassStrength::Balanced,
            ));
        }
        let popup_ms = t0.elapsed().as_secs_f64() * 1000.0 / (iters as f64);

        // 1/4-res 4K taskbar strip blur (960x24) and taskbar SHM upsample+shade (3840x96)
        let strip_w = 3840u32;
        let strip_h = 96u32;
        let strip_raw = make_colorful_bgra(strip_w, strip_h);
        let mut small = Vec::new();
        let mut scratch = Vec::new();
        let mut bar_surf = ShmSurface::new_offscreen(strip_w, strip_h);
        let (bw, bh) = downsample_4x_bgra(&strip_raw, strip_w, strip_h, &mut small);
        let (r, p) = GlassStrength::Balanced.blur_params();

        let t1 = Instant::now();
        for _ in 0..iters {
            let (dw, dh) = downsample_4x_bgra(&strip_raw, strip_w, strip_h, &mut small);
            blur_bgra_separable(&mut small, &mut scratch, dw, dh, r, p);
        }
        let strip_blur_ms = t1.elapsed().as_secs_f64() * 1000.0 / (iters as f64);

        let t2 = Instant::now();
        for _ in 0..iters {
            upsample_and_shade_glass_rect(
                &small,
                bw,
                bh,
                bar_surf.pixels_mut(),
                strip_w,
                strip_h,
                0,
                0,
                strip_w as i32,
                strip_h as i32,
                0.0,
                0.0,
                bw as f32,
                bh as f32,
                0,
                false,
                GlassStrength::Balanced,
            );
        }
        let taskbar_sample_ms = t2.elapsed().as_secs_f64() * 1000.0 / (iters as f64);

        eprintln!(
            "[glass-bench] popup_ms={popup_ms:.3} strip_blur_ms={strip_blur_ms:.3} taskbar_sample_ms={taskbar_sample_ms:.3}"
        );
        // Debug builds are ~10-20x slower than release; enforce tight budget in release and generous sanity in debug.
        #[cfg(not(debug_assertions))]
        {
            assert!(
                popup_ms < 1.5,
                "4K 200% popup glass blur+shade exceeded 1.5 ms: {popup_ms:.3} ms"
            );
            assert!(
                strip_blur_ms < 0.6,
                "4K 200% 1/4-res taskbar strip blur exceeded 0.6 ms: {strip_blur_ms:.3} ms"
            );
            assert!(
                taskbar_sample_ms < 0.8,
                "4K 200% taskbar SHM sample+shade exceeded 0.8 ms: {taskbar_sample_ms:.3} ms"
            );
        }
        #[cfg(debug_assertions)]
        {
            assert!(popup_ms < 120.0, "debug popup_ms={popup_ms:.3}");
            assert!(strip_blur_ms < 120.0, "debug strip_blur_ms={strip_blur_ms:.3}");
            assert!(taskbar_sample_ms < 120.0, "debug taskbar_sample_ms={taskbar_sample_ms:.3}");
        }
    }

    #[test]
    fn test_fullscreen_suspend_glass_gate() {
        assert!(should_refresh_glass(true, false));
        assert!(!should_refresh_glass(true, true), "fullscreen_suspend must block all glass refresh");
        assert!(!should_refresh_glass(false, false));
        assert!(!should_refresh_glass(false, true));
    }

    #[test]
    fn test_modern_soft_rounded_glass_vs_classic_90_deg() {
        let card_w = 240u32;
        let card_h = 180u32;
        let pad = shadow_pad_px(2.0, true, true);
        assert_eq!(pad, 0, "Design lock: Modern Soft Glass uses 0 outer shadow pad, got {pad}");
        assert_eq!(shadow_pad_px(2.0, false, true), 0, "Classic 90° must have 0 outer shadow pad");
        assert_eq!(shadow_pad_px(2.0, true, false), 0, "Disabled glass must have 0 shadow pad");

        let r_modern = popup_corner_radius(true, card_w as i32, card_h as i32, 2.0);
        let r_classic = popup_corner_radius(false, card_w as i32, card_h as i32, 2.0);
        assert!(r_modern >= 20, "200% Modern Soft corner radius should be >= 20 px, got {r_modern}");
        assert_eq!(r_classic, 0, "Classic 90° corner radius must be 0");

        // Bright white backdrop so dark smoked glass & G2 rounded outer corner triangles are unmistakable.
        let pr = compute_padded_window_rect(100, 100, card_w, card_h, 3840, 2160, pad);
        assert_eq!((pr.win_w, pr.win_h, pr.card_ox, pr.card_oy), (card_w, card_h, 0, 0));
        let cap_modern = BackdropCapture {
            width: pr.win_w,
            height: pr.win_h,
            bgra: vec![255u8; (pr.win_w as usize) * (pr.win_h as usize) * 4],
        };
        let cfg = GlassConfig {
            glass_enabled: true,
            glass_strength: GlassStrength::Balanced,
            glass_live_wallpaper: GlassLiveMode::Live144Hz,
        };
        let mut cache_modern = PopupGlassCache::new();
        assert!(cache_modern.prepare_card_from_capture(
            &cap_modern,
            pr.card_ox,
            pr.card_oy,
            card_w,
            card_h,
            r_modern,
            2.0,
            false,
            cfg,
        ));
        assert!(!cache_modern.has_pad());
        assert_eq!(cache_modern.window_size(), (card_w, card_h));
        assert_eq!(cache_modern.card_offset(), (0, 0));

        // Paint onto card_surf and composite onto win_surf.
        let mut card_surf = ShmSurface::new_offscreen(card_w, card_h);
        assert!(cache_modern.blit_card_into(&mut card_surf));
        let mut win_surf = ShmSurface::new_offscreen(pr.win_w, pr.win_h);
        assert!(cache_modern.composite_card_into(&card_surf, &mut win_surf));

        let px_at = |s: &ShmSurface, x: u32, y: u32| -> (u8, u8, u8) {
            let o = ((y * s.width() + x) * 4) as usize;
            let p = s.pixels();
            (p[o + 2], p[o + 1], p[o])
        };

        // Top-left corner `(0, 0)` is OUTSIDE the G2 rounded arc, so it stays exact (255, 255, 255)
        // backdrop with zero shadow pad and zero corner box!
        let corner_out = px_at(&win_surf, 0, 0);
        let center_in = px_at(&win_surf, card_w / 2, card_h / 2);
        assert_eq!(corner_out, (255, 255, 255), "Modern Soft G2 outer corner must reveal pure backdrop");
        assert!(
            corner_out.0 > center_in.0 + 40,
            "Modern Soft rounded corner should reveal outer backdrop: out={corner_out:?} in={center_in:?}"
        );

        // Classic 90° glass: corner `(0, 0)` IS strictly inside the sharp card!
        let cap_classic = BackdropCapture {
            width: card_w,
            height: card_h,
            bgra: vec![255u8; (card_w as usize) * (card_h as usize) * 4],
        };
        let mut cache_classic = PopupGlassCache::new();
        assert!(cache_classic.prepare_from_capture(&cap_classic, r_classic, 2.0, false, cfg));
        assert!(!cache_classic.has_pad());
        let mut classic_surf = ShmSurface::new_offscreen(card_w, card_h);
        assert!(cache_classic.blit_into(&mut classic_surf));
        let classic_corner = px_at(&classic_surf, 0, 0);
        let classic_center = px_at(&classic_surf, card_w / 2, card_h / 2);
        assert!(
            classic_corner.0 < classic_center.0 + 10,
            "Classic 90° corner (0,0) must be dark glass hairline, not unclipped white: corner={classic_corner:?} center={classic_center:?}"
        );
    }

    #[test]
    fn test_dark_and_light_glass_hover_pill_legibility_all_presets() {
        let w = 200u32;
        let h = 100u32;
        let white_bg = vec![255u8; (w * h * 4) as usize];
        let black_bg = vec![0u8; (w * h * 4) as usize];
        let accent = (0, 120, 215);

        for strength in [GlassStrength::Subtle, GlassStrength::Balanced, GlassStrength::Frosted] {
            // Dark Smoked Glass + hover pill over white backdrop -> white text >= 4.5:1
            let mut dark_surf = ShmSurface::new_offscreen(w, h);
            assert!(render_glass_backdrop_into(
                &mut dark_surf, &white_bg, w, h, 0, 0, w as i32, h as i32, 12, 2.0, false, strength,
            ));
            blend_rounded_rect_rgba(
                &mut dark_surf, 20, 20, 160, 60, 10, glass_hover_pill_rgba(false, accent),
            );
            let o = ((h / 2) * w + (w / 2)) as usize * 4;
            let p = dark_surf.pixels();
            let drgb = (p[o + 2], p[o + 1], p[o]);
            let cr_d = theme::contrast_ratio_rgb((255, 255, 255), drgb);
            assert!(cr_d >= 4.5, "Dark glass hover pill ({strength:?}) contrast too low: rgb={drgb:?} cr={cr_d:.2}");

            // Light Frosted Glass + hover pill over black backdrop -> dark text >= 4.5:1
            let mut light_surf = ShmSurface::new_offscreen(w, h);
            assert!(render_glass_backdrop_into(
                &mut light_surf, &black_bg, w, h, 0, 0, w as i32, h as i32, 12, 2.0, true, strength,
            ));
            blend_rounded_rect_rgba(
                &mut light_surf, 20, 20, 160, 60, 10, glass_hover_pill_rgba(true, accent),
            );
            let lp = light_surf.pixels();
            let lrgb = (lp[o + 2], lp[o + 1], lp[o]);
            let cr_l = theme::contrast_ratio_rgb((14, 16, 20), lrgb);
            assert!(cr_l >= 4.5, "Light glass hover pill ({strength:?}) contrast too low: rgb={lrgb:?} cr={cr_l:.2}");
        }
    }

    #[test]
    fn test_popup_shadow_zero_cutoff_and_g2_single_rim_over_white() {
        let cfg = GlassConfig {
            glass_enabled: true,
            glass_strength: GlassStrength::Balanced,
            glass_live_wallpaper: GlassLiveMode::Live144Hz,
        };
        for scale in [1.0_f32, 1.5_f32, 2.0_f32] {
            let pad = shadow_pad_px(scale, true, true);
            assert_eq!(pad, 0, "scale={scale}: shadow_pad_px must return 0 (no-shadow design lock)");
            let analytical_pad = ((3.5 * SHADOW_AMB_SIGMA_LPX + SHADOW_AMB_OFFSET_Y_LPX + SHADOW_EDGE_FADE_LPX)
                * scale)
                .ceil()
                .max(12.0) as i32;
            // Analytical shadow alpha at analytical_pad - 1 MUST stay exact 0.0 if called directly.
            let edge_a_dark = popup_shadow_alpha(
                (analytical_pad - 1) as f32,
                (analytical_pad - 1) as f32,
                (analytical_pad - 1) as f32,
                scale,
                false,
            );
            let edge_a_light = popup_shadow_alpha(
                (analytical_pad - 1) as f32,
                (analytical_pad - 1) as f32,
                (analytical_pad - 1) as f32,
                scale,
                true,
            );
            assert_eq!(edge_a_dark, 0.0, "scale={scale}: dark shadow alpha at pad-1 must be exact 0.0");
            assert_eq!(edge_a_light, 0.0, "scale={scale}: light shadow alpha at pad-1 must be exact 0.0");

            // Render a Modern (Soft) Glass popup over pure #FFFFFF white and assert:
            // 1. Window is strictly `card_w x card_h` (`pad == 0`).
            // 2. Every outer G2 corner triangle pixel (`sdf > 0.75`) equals exact (255, 255, 255).
            // 3. Outer border is strictly a single 1px dark + 1px white Fresnel rim (no 2nd inset wall).
            let card_w = (220.0 * scale).round() as u32;
            let card_h = (160.0 * scale).round() as u32;
            let r = popup_corner_radius(true, card_w as i32, card_h as i32, scale);
            let pr = compute_padded_window_rect(200, 200, card_w, card_h, 3840, 2160, pad);
            assert_eq!((pr.win_w, pr.win_h, pr.card_ox, pr.card_oy), (card_w, card_h, 0, 0));
            let cap = BackdropCapture {
                width: pr.win_w,
                height: pr.win_h,
                bgra: vec![255u8; (pr.win_w as usize) * (pr.win_h as usize) * 4],
            };
            let mut cache = PopupGlassCache::new();
            assert!(cache.prepare_card_from_capture(
                &cap, pr.card_ox, pr.card_oy, card_w, card_h, r, scale, false, cfg
            ));
            let mut card_surf = ShmSurface::new_offscreen(card_w, card_h);
            assert!(cache.blit_card_into(&mut card_surf));
            let mut win_surf = ShmSurface::new_offscreen(pr.win_w, pr.win_h);
            assert!(cache.composite_card_into(&card_surf, &mut win_surf));

            let px_at = |x: u32, y: u32| -> (u8, u8, u8) {
                let o = ((y * pr.win_w + x) * 4) as usize;
                let p = win_surf.pixels();
                (p[o + 2], p[o + 1], p[o])
            };

            // Outer G2 corner triangles over pure white must be untouched exact (255, 255, 255).
            let mut corner_outer_count = 0usize;
            for y in 0..pr.win_h {
                for x in 0..pr.win_w {
                    if g2_rounded_rect_sdf(
                        x as f32 + 0.5,
                        y as f32 + 0.5,
                        card_w as f32,
                        card_h as f32,
                        r as f32,
                    ) > 0.75
                    {
                        corner_outer_count += 1;
                        assert_eq!(
                            px_at(x, y),
                            (255, 255, 255),
                            "scale={scale}: outer G2 corner ({x},{y}) must be exact white (0 shadow)"
                        );
                    }
                }
            }
            assert!(corner_outer_count > 16, "expected outer G2 corner pixels at scale={scale}");

            // Single 1px+1px rim check along middle of left edge:
            // x = card_ox (1px dark hairline) < x = card_ox + 2 (clean card interior),
            // x = card_ox + 1 (1px Fresnel white highlight) > x = card_ox + 2,
            // and x = card_ox + 2..card_ox + 10 stays uniform glass (ZERO second inset border!).
            let mid_y = pr.card_oy as u32 + card_h / 2;
            let p_out = px_at(pr.card_ox as u32, mid_y).0;
            let p_rim = px_at(pr.card_ox as u32 + 1, mid_y).0;
            let p_in2 = px_at(pr.card_ox as u32 + 2, mid_y).0;
            let p_in4 = px_at(pr.card_ox as u32 + 4, mid_y).0;
            let p_in6 = px_at(pr.card_ox as u32 + 6, mid_y).0;
            assert!(p_out < p_in2, "scale={scale}: outer 1px border must be darker than interior ({p_out} vs {p_in2})");
            assert!(p_rim > p_in2, "scale={scale}: inner 1px Fresnel rim must be brighter than interior ({p_rim} vs {p_in2})");
            assert!(
                p_in2.abs_diff(p_in4) <= 2 && p_in2.abs_diff(p_in6) <= 2,
                "scale={scale}: interior past 2px must be uniform glass (no 2nd border): in2={p_in2} in4={p_in4} in6={p_in6}"
            );

            // G2 continuity sanity: at straight-edge join x = G2_CORNER_EXTENT * r, y = 0, SDF == 0.
            let join_sdf = g2_rounded_rect_sdf(G2_CORNER_EXTENT * r as f32, 0.0, card_w as f32, card_h as f32, r as f32);
            assert!(join_sdf.abs() < 1e-4, "G2 straight-to-curve join SDF must be 0, got {join_sdf}");
        }
    }

    #[test]
    fn test_desktop_live_shm_double_buffer_seqlock_nofollow_and_cleanup() {
        let dir = temp_dir("desktop-live");
        let shm_path = dir.join("desktop-live.shm");

        // Symlink attack must be rejected by reader (O_NOFOLLOW).
        let decoy = dir.join("decoy.bin");
        fs::write(&decoy, vec![0u8; 4096]).unwrap();
        symlink(&decoy, &shm_path).unwrap();
        let mut reader = DesktopLiveReader::at_path(shm_path.clone());
        let mut rect = Vec::new();
        assert!(
            reader.read_rect(0, 0, 32, 32, &mut rect).is_none(),
            "symlink desktop-live.shm must be rejected"
        );
        let _ = fs::remove_file(&shm_path);

        let mut pubw = DesktopLivePublisher::at_path(shm_path.clone());
        let (w, h) = (320u32, 180u32);
        let frame_a = vec![40u8; (w as usize) * (h as usize) * 4];
        let mut frame_b = vec![200u8; (w as usize) * (h as usize) * 4];
        for px in frame_b.as_chunks_mut::<4>().0 {
            px[0] = 220; // B
            px[1] = 240; // G
            px[2] = 20;  // R
            px[3] = 255;
        }

        let s1 = pubw.publish(&frame_a, w, h, DESKTOP_LIVE_FLAG_LIVE).unwrap();
        assert_eq!(s1, 1);
        let meta = fs::symlink_metadata(&shm_path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let rseq1 = reader.read_rect_if_newer(10, 10, 40, 40, &mut rect).unwrap();
        assert_eq!(rseq1, 2);
        assert_eq!(&rect[0..4], &[40, 40, 40, 40]);
        assert!(
            reader.read_rect_if_newer(10, 10, 40, 40, &mut rect).is_none(),
            "duplicate read without new publish must return None"
        );

        let s2 = pubw.publish(&frame_b, w, h, DESKTOP_LIVE_FLAG_LIVE).unwrap();
        assert_eq!(s2, 2);
        let rseq2 = reader.read_rect_if_newer(10, 10, 40, 40, &mut rect).unwrap();
        assert_eq!(rseq2, 4);
        assert_eq!(&rect[0..4], &[220, 240, 20, 255]);

        // Edge-clamped partial off-screen read must succeed cleanly.
        assert!(reader.read_rect(-5, -5, 20, 20, &mut rect).is_some());
        assert_eq!(&rect[0..4], &[220, 240, 20, 255]);

        pubw.cleanup();
        assert!(!shm_path.exists());
        assert!(reader.peek_seq().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_live_glass_occlusion_hybrid_zero_seam_and_xvfb_composite_png() {
        use std::io::BufWriter;
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};
        use x11rb::protocol::xproto::{
            CreateGCAux, ImageFormat, StackMode,
        };

        // Enforce RLIMIT_CORE = 1 byte so test runs never pollute core dumps.
        // SAFETY: `rlimit` is POD and `RLIMIT_CORE` is a standard POSIX resource limit.
        unsafe {
            let lim = libc::rlimit {
                rlim_cur: 1,
                rlim_max: 1,
            };
            let _ = libc::setrlimit(libc::RLIMIT_CORE, &lim);
        }

        struct XvfbGuard(Option<Child>);
        impl Drop for XvfbGuard {
            fn drop(&mut self) {
                if let Some(mut ch) = self.0.take() {
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
        }

        let (scr_w, scr_h) = (1280u32, 720u32);
        let mut guard = XvfbGuard(None);
        let mut disp = String::new();
        for d in 170..198 {
            if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
                && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                if let Ok(ch) = Command::new("Xvfb")
                    .args([
                        &format!(":{d}"),
                        "-screen",
                        "0",
                        &format!("{scr_w}x{scr_h}x24"),
                        "-noreset",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    guard.0 = Some(ch);
                    disp = format!(":{d}");
                    break;
                }
            }
        }
        assert!(guard.0.is_some(), "failed to spawn hidden Xvfb >= :170");

        // Wait up to 3 s for Xvfb socket to accept connections.
        let t_wait = Instant::now();
        let (conn, screen_num) = loop {
            if let Ok(c) = RustConnection::connect(Some(&disp)) {
                break c;
            }
            assert!(
                t_wait.elapsed() < Duration::from_secs(3),
                "Xvfb {disp} failed to accept connections"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;

        let make_aurora_frame = |bright: bool| -> Vec<u8> {
            let mut buf = vec![0u8; (scr_w as usize) * (scr_h as usize) * 4];
            for y in 0..scr_h {
                let ny = y as f32 / scr_h as f32;
                for x in 0..scr_w {
                    let nx = x as f32 / scr_w as f32;
                    let wave = ((nx * 9.0 + ny * 3.5).sin() * 0.5 + 0.5)
                        * ((nx * 4.0 - ny * 6.0).cos() * 0.5 + 0.5);
                    let (r, g, b) = if !bright {
                        // Frame A: dark blue-green aurora
                        (
                            (8.0 + 18.0 * wave) as u8,
                            (28.0 + 52.0 * wave + 12.0 * (1.0 - ny)) as u8,
                            (44.0 + 68.0 * wave) as u8,
                        )
                    } else {
                        // Frame B: vivid bright emerald-cyan aurora
                        (
                            (18.0 + 48.0 * wave) as u8,
                            (145.0 + 95.0 * wave + 15.0 * (1.0 - ny)) as u8,
                            (155.0 + 88.0 * wave) as u8,
                        )
                    };
                    let o = ((y * scr_w + x) * 4) as usize;
                    buf[o] = b;
                    buf[o + 1] = g;
                    buf[o + 2] = r;
                    buf[o + 3] = 255;
                }
            }
            buf
        };

        let frame_a = make_aurora_frame(false);
        let frame_b = make_aurora_frame(true);

        // 1. Create desktop window tagged `_NET_WM_WINDOW_TYPE_DESKTOP` showing Frame A.
        let desk_win = conn.generate_id().unwrap();
        let desk_gc = conn.generate_id().unwrap();
        conn.create_window(
            depth,
            desk_win,
            root,
            0,
            0,
            scr_w as u16,
            scr_h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new(),
        )
        .unwrap();
        conn.create_gc(desk_gc, desk_win, &CreateGCAux::new().graphics_exposures(0))
            .unwrap();
        let atom_type = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").unwrap().reply().unwrap().atom;
        let atom_desk = conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DESKTOP")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        conn.change_property32(PropMode::REPLACE, desk_win, atom_type, AtomEnum::ATOM, &[atom_desk])
            .unwrap();
        conn.map_window(desk_win).unwrap();
        conn.configure_window(desk_win, &x11rb::protocol::xproto::ConfigureWindowAux::new().stack_mode(StackMode::BELOW))
            .unwrap();
        let chunk_rows = 120u32;
        let stride = (scr_w as usize) * 4;
        for y0 in (0..scr_h).step_by(chunk_rows as usize) {
            let rows = chunk_rows.min(scr_h - y0);
            let slice = &frame_a[(y0 as usize) * stride..((y0 + rows) as usize) * stride];
            conn.put_image(
                ImageFormat::Z_PIXMAP,
                desk_win,
                desk_gc,
                scr_w as u16,
                rows as u16,
                0,
                y0 as i16,
                0,
                depth,
                slice,
            )
            .unwrap();
        }

        // 2. Create opaque white normal window covering right half of popup area.
        let white_x = 520i32;
        let white_y = 120i32;
        let white_w = 520u32;
        let white_h = 480u32;
        let white_win = conn.generate_id().unwrap();
        let white_gc = conn.generate_id().unwrap();
        conn.create_window(
            depth,
            white_win,
            root,
            white_x as i16,
            white_y as i16,
            white_w as u16,
            white_h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new(),
        )
        .unwrap();
        conn.create_gc(white_gc, white_win, &CreateGCAux::new().graphics_exposures(0))
            .unwrap();
        conn.map_window(white_win).unwrap();
        conn.configure_window(
            white_win,
            &x11rb::protocol::xproto::ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )
        .unwrap();
        let white_row = vec![255u8; (white_w as usize) * 4];
        for y in 0..white_h {
            conn.put_image(
                ImageFormat::Z_PIXMAP,
                white_win,
                white_gc,
                white_w as u16,
                1,
                0,
                y as i16,
                0,
                depth,
                &white_row,
            )
            .unwrap();
        }
        conn.sync().unwrap();

        // 3. Capture 200% Modern Soft Glass popup straddling exposed desktop (left) and white window (right).
        let scale = 2.0f32;
        let card_x = 340i32;
        let card_y = 180i32;
        let card_w = 360u32;
        let card_h = 320u32;
        let corner_r = popup_corner_radius(true, card_w as i32, card_h as i32, scale);
        let cfg = GlassConfig {
            glass_enabled: true,
            glass_strength: GlassStrength::Balanced,
            glass_live_wallpaper: GlassLiveMode::Live144Hz,
        };

        let dir = temp_dir("xvfb-seam");
        let live_shm = dir.join("desktop-live.shm");
        let blur_shm = dir.join("wallpaper-blur.shm");
        let mut live_pub = DesktopLivePublisher::at_path(live_shm.clone());
        let _ = live_pub.publish(&frame_a, scr_w, scr_h, DESKTOP_LIVE_FLAG_LIVE).unwrap();

        let mut cache = PopupGlassCache::new();
        let pr = cache
            .capture_card_with_pad(
                &conn,
                screen_num,
                card_x,
                card_y,
                card_w,
                card_h,
                true,
                corner_r,
                scale,
                false,
                cfg,
            )
            .expect("capture_card_with_pad must succeed on Xvfb");
        cache.set_live_shm_path(live_shm.clone());

        // Verify `_NFUA_GLASS_LIVE_USERS` was automatically registered by PopupGlassCache!
        let atom_users = conn
            .intern_atom(false, ATOM_GLASS_LIVE_USERS)
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let active_users = read_glass_live_users(&conn, root, atom_users);
        assert!(
            !active_users.is_empty(),
            "_NFUA_GLASS_LIVE_USERS must be non-empty while PopupGlassCache is active"
        );
        assert!(
            !cache.occluded_rects().is_empty(),
            "white right-side window must be detected in occluded_rects"
        );

        // 4. Advance live desktop from Frame A -> Frame B and trigger refresh_from_wallpaper_shm!
        live_pub.publish(&frame_b, scr_w, scr_h, DESKTOP_LIVE_FLAG_LIVE).unwrap();
        let mut blur_reader = WallpaperBlurReader::at_path(blur_shm);
        assert!(
            cache.refresh_from_wallpaper_shm(&mut blur_reader, card_x, card_y, cfg),
            "refresh_from_wallpaper_shm must advance from Frame A to Frame B"
        );

        // Composite card + Fresnel rim onto win_surf.
        let mut card_surf = ShmSurface::new_offscreen(card_w, card_h);
        assert!(cache.blit_card_into(&mut card_surf));
        // Paint subtle glass hover pill on card so QC PNG clearly shows the popup card UI.
        blend_rounded_rect_rgba(
            &mut card_surf,
            16,
            64,
            card_w as i32 - 32,
            52,
            14,
            glass_hover_pill_rgba(false, (56, 189, 248)),
        );
        let mut win_surf = ShmSurface::new_offscreen(pr.win_w, pr.win_h);
        assert!(cache.composite_card_into(&card_surf, &mut win_surf));

        let px_win = |x: u32, y: u32| -> (u8, u8, u8) {
            let o = ((y * pr.win_w + x) * 4) as usize;
            let p = win_surf.pixels();
            (p[o + 2], p[o + 1], p[o])
        };
        let px_frame_b = |sx: i32, sy: i32| -> (u8, u8, u8) {
            let o = ((sy as usize) * (scr_w as usize) + (sx as usize)) * 4;
            (frame_b[o + 2], frame_b[o + 1], frame_b[o])
        };

        assert!(!cache.has_pad());
        assert_eq!((pr.win_w, pr.win_h, pr.card_ox, pr.card_oy), (card_w, card_h, 0, 0));

        // 5. Verify EXACT <= 1 LSB corner seam over exposed Frame B aurora on left G2 outer corners
        // AND exact (255, 255, 255) over the right-side opaque WHITE window G2 outer corners!
        let split_lx = (white_x - pr.win_x).clamp(0, pr.win_w as i32) as u32;
        assert!(split_lx > 32 && split_lx < pr.win_w - 32);
        let mut left_corner_px = 0usize;
        let mut right_corner_px = 0usize;
        for y in 0..pr.win_h {
            for x in 0..pr.win_w {
                if g2_rounded_rect_sdf(
                    x as f32 + 0.5,
                    y as f32 + 0.5,
                    card_w as f32,
                    card_h as f32,
                    corner_r as f32,
                ) > 0.75
                {
                    let got = px_win(x, y);
                    if x < split_lx {
                        left_corner_px += 1;
                        let exp = px_frame_b(pr.win_x + x as i32, pr.win_y + y as i32);
                        assert!(
                            got.0.abs_diff(exp.0) <= 1
                                && got.1.abs_diff(exp.1) <= 1
                                && got.2.abs_diff(exp.2) <= 1,
                            "left outer G2 corner ({x},{y}) seam mismatch: got={got:?} exp={exp:?}"
                        );
                    } else {
                        right_corner_px += 1;
                        assert_eq!(
                            got,
                            (255, 255, 255),
                            "right outer G2 corner ({x},{y}) must stay exact white"
                        );
                    }
                }
            }
        }
        assert!(left_corner_px > 20 && right_corner_px > 20);

        let right_interior = px_win(pr.win_w - 36, pr.win_h / 2);
        let left_interior = px_win(36, pr.win_h / 2);
        assert!(
            right_interior.0.abs_diff(right_interior.1) <= 8
                && right_interior.1.abs_diff(right_interior.2) <= 8,
            "right glass interior over white window must stay neutral (no aurora bleed!): {right_interior:?}"
        );
        assert!(
            left_interior.1 > left_interior.0 + 18 && left_interior.2 > left_interior.0 + 18,
            "left glass interior must reflect bright Frame B emerald-cyan aurora: {left_interior:?}"
        );

        // 7. Dump full 1280x720 200% composite PNG to `/tmp/glass_live_seam_verify.png` for Gate 4 Vision QC.
        let mut scene_bgra = frame_b.clone();
        for y in white_y..(white_y + white_h as i32) {
            for x in white_x..(white_x + white_w as i32) {
                let o = ((y as usize) * (scr_w as usize) + (x as usize)) * 4;
                scene_bgra[o] = 255;
                scene_bgra[o + 1] = 255;
                scene_bgra[o + 2] = 255;
                scene_bgra[o + 3] = 255;
            }
        }
        let wbuf = win_surf.pixels();
        for ly in 0..pr.win_h as i32 {
            let sy = pr.win_y + ly;
            if sy < 0 || sy >= scr_h as i32 {
                continue;
            }
            for lx in 0..pr.win_w as i32 {
                let sx = pr.win_x + lx;
                if sx < 0 || sx >= scr_w as i32 {
                    continue;
                }
                let so = ((ly as usize) * (pr.win_w as usize) + (lx as usize)) * 4;
                let do_ = ((sy as usize) * (scr_w as usize) + (sx as usize)) * 4;
                scene_bgra[do_..do_ + 3].copy_from_slice(&wbuf[so..so + 3]);
                scene_bgra[do_ + 3] = 255;
            }
        }
        let mut rgba = vec![0u8; scene_bgra.len()];
        for (s, d) in scene_bgra.as_chunks::<4>().0.iter().zip(rgba.as_chunks_mut::<4>().0.iter_mut()) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        let png_file = fs::File::create("/tmp/glass_live_seam_verify.png").unwrap();
        let mut enc = png::Encoder::new(BufWriter::new(png_file), scr_w, scr_h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&rgba).unwrap();

        // 8. Clearing PopupGlassCache unregisters `_NFUA_GLASS_LIVE_USERS`, and dead windows are pruned!
        cache.clear();
        assert!(
            read_glass_live_users(&conn, root, atom_users).is_empty(),
            "_NFUA_GLASS_LIVE_USERS must be empty after PopupGlassCache::clear()"
        );
        assert!(register_glass_live_user(&conn, root, 0x7fff_fffe));
        let pruned = prune_dead_glass_live_users(&conn, root, atom_users);
        assert!(pruned.is_empty(), "dead window ID must be pruned from _NFUA_GLASS_LIVE_USERS");

        live_pub.cleanup();
        let _ = fs::remove_dir_all(&dir);
    }
}
