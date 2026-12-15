//! `nfua-desktop-rs`: 1:1 Drop-in Rust 4K Desktop Shell + Live Wallpapers Phase 2.
//!
//! - Exact `_NET_WM_WINDOW_TYPE_DESKTOP` surface (`BELOW`/`STICKY`/`SKIP_TASKBAR`/`SKIP_PAGER`)
//!   on a single zero-flicker MIT-SHM 4K backbuffer (`background_pixmap=None`, `NorthWestGravity`).
//! - 1:1 HiDPI desktop icon grid (`positions.json` layout persistence, `labels.rs` wrapping,
//!   real `IconLoader` + NFUA Explorer PNG icons, 3-pass soft drop shadows, cyan 45°-cut shortcut
//!   badges, active/inactive selection frames, marquee rubber-band drag, drag-to-reposition with
//!   grid snapping & folder/trash drops, `F2` inline rename, `Alt+C` hide/show, `Ctrl+wheel` icon
//!   sizing, `XdndTarget` external drops, `ClipboardManager` copy/cut/paste, `CursorManager`, and
//!   zero-ghost `show_context_menu_with_expose` right-click menus).
//! - Live Wallpapers Phase 2: Static (`picture`/`color`/`slideshow`), R18 Slow Ambient Hue-Shift,
//!   4K `aurora-silk`, 4K `starfield`, and `mpv --wid` hardware video loops with strict `0.00%` CPU
//!   auto-pause when covered by a maximized/fullscreen window, Game Mode, Lock Screen, or battery.

mod drag_ghost;
mod icons;
mod hue_pace;
mod idle_park;
mod item_dialogs;
mod item_ops;
use item_ops::unique_path;
mod keytext;
mod labels;
mod lasso;
mod layout;
mod live_engine;
mod menu_order;
mod personalize;
mod snapshots;
mod tile_store;
mod wallpaper;

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::filmstrip;
use nfua_common_rs::glass::{
    self, DesktopLivePublisher, GlassConfig, GlassLiveMode, WallpaperBlurPublisher,
    ATOM_GLASS_LIVE_USERS, ATOM_WALLPAPER_BLUR_SEQ, DESKTOP_LIVE_FLAG_LIVE,
    WALLPAPER_BLUR_FLAG_LIVE, WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT,
};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::display_hz;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE,
    XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndSource, XdndTarget};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::present::{self, ConnectionExt as PresentConnectionExt};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, BackPixmap, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt,
    CreateWindowAux, EventMask, Gravity, KeyButMask, MapState, PropMode, StackMode, Window,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::drag_ghost::{DragGhostPayload, DragGhostPopup, GhostBadge};
use crate::icons::{
    blend_fill, blend_stroke_rect, blit_icon_centered_alpha, blit_image_thumb_framed, image_thumb_box,
    load_image_thumb, discover_explorer_icons_dir, draw_dotted_focus_rect,
    draw_fallback_glyph, draw_shortcut_arrow, explorer_folder_style, load_desktop_icon, load_desktop_icon_ex,
    local_trash_has_items, LabelRasterScratch, DIM_EDGE, DIM_FILL, HOT_EDGE,
    HOT_FILL, SELHOT_EDGE, SELHOT_FILL, SEL_EDGE, SEL_FILL,
};
use crate::labels::wrap_label;
use crate::lasso::PxRect;
use crate::layout::{layout_key, sort_ids, Layout, LayoutStore, SortMeta};
use crate::live_engine::{
    build_overlay_row_index, composite_overlay_all, composite_overlay_rect, composite_overlay_rows,
    is_game_mode_active, is_on_battery_power, is_session_locked_full, start_lockwatch, AdaptiveFps,
    coalesce_present_rects, DirtyRect, LiveColor, LiveDirty, LiveEngines,
    LiveScene, MAX_PRESENT_STRIPS, MpvWallpaperGuard, OverlayPx,
};
use crate::tile_store::CleanTile;
use crate::wallpaper::{
    hue_interval_and_step, is_picture_path, render_wallpaper_into_surface, HueBboxCache,
    SlideshowState,
};

const APP: &str = "nfua-desktop";
const ID: &str = "desktop";
const LABEL_BASE: f64 = 14.5;
const LABEL_SEL_INSET: f64 = 1.5;
const LABEL_INNER_PAD: f32 = 2.0;
const SIZES: &[i32] = &[32, 48, 64, 96, 128, 256];

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_HOME: u32 = 0xff95;
const XK_KP_LEFT: u32 = 0xff96;
const XK_KP_RIGHT: u32 = 0xff98;
const XK_KP_END: u32 = 0xff9c;
const XK_KP_DELETE: u32 = 0xff9f;
const XK_F2: u32 = 0xffbf;
const XK_F5: u32 = 0xffc2;
const XK_F10: u32 = 0xffc7;
const XK_MENU: u32 = 0xff67;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_signal as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_signal as *const () as usize as libc::sighandler_t,
        );
    }
}

fn display_tag() -> String {
    let raw = env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
    raw.split('.').next().unwrap_or(":0").replace('/', "_")
}

pub(crate) fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_DESKTOP_SERVER") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}{}.sock", display_tag()))
            };
        }
    }
    paths::runtime_dir().join(format!("{APP}{}.sock", display_tag()))
}

fn lock_path() -> PathBuf {
    let s = socket_path();
    let base = s.to_string_lossy();
    let stem = base.strip_suffix(".sock").unwrap_or(&base);
    PathBuf::from(format!("{stem}.lock"))
}

fn config_dir() -> PathBuf {
    if let Ok(s) = env::var("NFUA_DESKTOP_CONFIG_DIR") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
}

fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

fn positions_path() -> PathBuf {
    config_dir().join("positions.json")
}

/// Default / bounds of `wallpaper.live_speed` (multiplier of the procedural scenes' clock).
const DEFAULT_LIVE_SPEED: f64 = 1.0;
const MIN_LIVE_SPEED: f64 = 0.1;
const MAX_LIVE_SPEED: f64 = 4.0;

/// Default / bounds of `wallpaper.live_fps` (procedural live wallpaper frame-rate cap).
/// When unset in config, `default_live_fps()` auto-matches the primary monitor's refresh rate
/// (falling back to 60 FPS headless) so high-Hz displays are smooth out of the box while
/// `AdaptiveFps` automatically eases down on slower CPUs.
pub const DEFAULT_LIVE_FPS: i32 = 60;
pub const MIN_LIVE_FPS: i32 = 5;
/// Highest selectable cap. A cap at or above the monitor rate paces at the refresh rate itself
/// (VBlank divisor 1), so faster panels are never held back below this.
pub const MAX_LIVE_FPS: i32 = 2000;

/// Exact refresh period (ns) of the active primary monitor's mode via X11 RandR (DoubleScan /
/// Interlace aware, any sane rate up to `display_hz::MAX_SANE_HZ`).
/// Returns `None` in headless / test harnesses, if RandR is unavailable, or below 24 Hz.
pub(crate) fn primary_monitor_period_ns() -> Option<u64> {
    use x11rb::protocol::randr::ConnectionExt as RandrExt;
    if cfg!(test) || paths::in_test() || env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
        return None;
    }
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    let res = conn.randr_get_screen_resources_current(root).ok()?.reply().ok()?;
    let mut target_mode = 0u32;
    if let Ok(Ok(prim)) = conn.randr_get_output_primary(root).map(|c| c.reply()) {
        if prim.output != x11rb::NONE {
            if let Ok(Ok(info)) = conn
                .randr_get_output_info(prim.output, res.config_timestamp)
                .map(|c| c.reply())
            {
                if info.crtc != x11rb::NONE {
                    if let Ok(Ok(crtc)) = conn
                        .randr_get_crtc_info(info.crtc, res.config_timestamp)
                        .map(|c| c.reply())
                    {
                        if crtc.width > 0 && crtc.height > 0 && crtc.mode != 0 {
                            target_mode = crtc.mode;
                        }
                    }
                }
            }
        }
    }
    if target_mode == 0 {
        for &crtc_id in &res.crtcs {
            if let Ok(Ok(crtc)) = conn
                .randr_get_crtc_info(crtc_id, res.config_timestamp)
                .map(|c| c.reply())
            {
                if crtc.width > 0 && crtc.height > 0 && crtc.mode != 0 {
                    target_mode = crtc.mode;
                    break;
                }
            }
        }
    }
    let mode = res.modes.iter().find(|m| m.id == target_mode)?;
    sane_monitor_period(display_hz::mode_period_ns(mode))
}

/// A mode period the live wallpaper paces on: at least 24 Hz (rounded), at most
/// `display_hz::MAX_SANE_HZ` (already enforced by `display_hz`).
fn sane_monitor_period(period_ns: Option<u64>) -> Option<u64> {
    period_ns.filter(|&p| display_hz::sane_period_ns(p) && display_hz::hz_from_period(p) >= 24)
}

/// The active primary monitor's refresh rate in whole Hz (`None` headless / unknown).
pub(crate) fn primary_monitor_hz() -> Option<i32> {
    primary_monitor_period_ns().map(|p| display_hz::hz_from_period(p).min(i32::MAX as u64) as i32)
}

/// Default live wallpaper FPS: matches the primary monitor's refresh rate, else 60 FPS.
pub(crate) fn default_live_fps() -> i32 {
    primary_monitor_hz().unwrap_or(DEFAULT_LIVE_FPS)
}

/// Clamp a configured `wallpaper.live_fps` to `MIN_LIVE_FPS..=MAX_LIVE_FPS`.
pub fn clamp_live_fps(fps: i64) -> i32 {
    fps.clamp(MIN_LIVE_FPS as i64, MAX_LIVE_FPS as i64) as i32
}

/// Parse `wallpaper.live_speed` safely: non-finite values fall back to the default, the rest is
/// clamped to `MIN_LIVE_SPEED..=MAX_LIVE_SPEED`.
fn sanitize_live_speed(v: f64) -> f32 {
    if v.is_finite() {
        v.clamp(MIN_LIVE_SPEED, MAX_LIVE_SPEED) as f32
    } else {
        DEFAULT_LIVE_SPEED as f32
    }
}

/// Current shell accent colour as RGB (the `accent` live colour theme follows it).
fn shell_accent_rgb() -> [u8; 3] {
    let (r, g, b) = theme::hex_to_rgb(&theme::current_theme().accent).unwrap_or((0, 120, 215));
    [r, g, b]
}

/// Hand the configured `wallpaper.live_color` (+ the shell accent, read fresh from `theme.json`)
/// to every procedural scene. Runs at start-up and on every config / `theme.json` change, so
/// `Follow Accent` repaints with a new accent at once.
fn apply_live_color(cfg: &DesktopConfig, engines: &mut LiveEngines) {
    engines.set_color(cfg.live_color, shell_accent_rgb());
    engines.set_solar_orbits(cfg.solar_orbits);
    engines.set_solar_asteroids(cfg.solar_asteroids);
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "wallpaper.mode",
        KeySpec::word(
            "",
            &["", "picture", "color", "slideshow"],
            "Background mode: picture, color, slideshow",
        ),
    );
    t.insert(
        "wallpaper.style",
        KeySpec::word(
            "fill",
            &["fill", "fit", "stretch", "center", "tile", "span"],
            "Wallpaper fit style",
        ),
    );
    t.insert(
        "wallpaper.image",
        KeySpec::text("", 4096, true, "Background picture path"),
    );
    t.insert(
        "wallpaper.color",
        KeySpec::text("#000000", 16, false, "Solid background colour (#rrggbb)"),
    );
    t.insert(
        "wallpaper.slideshow.folder",
        KeySpec::text("", 4096, true, "Slideshow folder of pictures"),
    );
    t.insert(
        "wallpaper.slideshow.interval_min",
        KeySpec::int(30, 1, 1440, "Slideshow interval in minutes"),
    );
    t.insert(
        "wallpaper.slideshow.shuffle",
        KeySpec::bool(false, "Slideshow random order"),
    );
    t.insert(
        "wallpaper_hue_shift",
        KeySpec::word(
            "off",
            &["off", "slow", "medium", "fast"],
            "R18 slow ambient hue-shift wallpaper rotation (off/slow/medium/fast)",
        ),
    );
    t.insert(
        "wallpaper.live",
        KeySpec::text(
            "off",
            1024,
            false,
            "Live wallpaper engine: off, hue-shift, aurora-silk, polyhedra, midnight-rain, sakura-night, twilight-comets, starfield (legacy), or video:/path/to/loop.mp4",
        ),
    );
    t.insert(
        "wallpaper.live_fps",
        KeySpec::int(
            DEFAULT_LIVE_FPS as i64,
            MIN_LIVE_FPS as i64,
            MAX_LIVE_FPS as i64,
            "Procedural live wallpaper FPS cap (5..2000, default: monitor refresh rate)",
        ),
    );
    t.insert(
        "wallpaper.live_speed",
        KeySpec::Num {
            default: DEFAULT_LIVE_SPEED,
            min: MIN_LIVE_SPEED,
            max: MAX_LIVE_SPEED,
            help: "Procedural live wallpaper animation speed (0.25 zen, 0.5 calm, 1 normal, 2 fast; 0.1..4)".into(),
        },
    );
    t.insert(
        "wallpaper.live_color",
        KeySpec::word(
            "default",
            &["default", "borealis", "accent", "crimson", "emerald", "violet", "gold", "hue_shift"],
            "Procedural live wallpaper colour theme (default, borealis, accent, crimson, emerald, violet, gold, hue_shift)",
        ),
    );
    t.insert(
        "wallpaper.pause_on_covered",
        KeySpec::bool(
            true,
            "Auto-pause live/video wallpapers when covered by maximized or fullscreen windows",
        ),
    );
    t.insert(
        "wallpaper.pause_on_battery",
        KeySpec::bool(
            true,
            "Auto-pause live/video wallpapers while discharging on battery",
        ),
    );
    t.insert(
        "wallpaper.pause_in_games",
        KeySpec::bool(
            true,
            "Auto-pause live/video wallpapers while a game or Game Mode is active (turn off to keep animating during games)",
        ),
    );
    t.insert(
        "wallpaper.solar_orbits",
        KeySpec::bool(
            true,
            "Show planetary orbit trajectory rings in the Solar System live wallpaper",
        ),
    );
    t.insert(
        "wallpaper.solar_asteroids",
        KeySpec::bool(
            true,
            "Show the Main Asteroid Belt in the Solar System live wallpaper",
        ),
    );
    t.insert(
        "screensaver.minutes",
        KeySpec::int(
            0,
            0,
            1440,
            "Idle minutes before launching the fullscreen live screensaver (0 = off)",
        ),
    );
    t.insert(
        "screensaver.scene",
        KeySpec::text(
            "same",
            128,
            false,
            "Screensaver live scene: same (matches desktop) or any procedural scene name",
        ),
    );
    t.insert(
        "special.pc",
        KeySpec::bool(true, "Show My PC icon on desktop"),
    );
    t.insert(
        "special.home",
        KeySpec::bool(true, "Show User's Files icon on desktop"),
    );
    t.insert(
        "special.trash",
        KeySpec::bool(true, "Show Recycle Bin icon on desktop"),
    );
    t.insert(
        "special.network",
        KeySpec::bool(false, "Show Network icon on desktop"),
    );
    t.insert(
        "special.control_panel",
        KeySpec::bool(false, "Show Control Panel icon on desktop"),
    );
    t.insert(
        "thumbnails",
        KeySpec::bool(true, "Show image file thumbnails on desktop"),
    );
    t.insert(
        "drop_text",
        KeySpec::bool(true, "Allow dropping plain text onto desktop"),
    );
    t.insert(
        "icon_size",
        KeySpec::int(48, 8, 512, "Desktop icon size in logical px"),
    );
    t.insert(
        "show_icons",
        KeySpec::bool(true, "Show desktop icons (Alt+C toggles)"),
    );
    t.insert(
        "auto_arrange",
        KeySpec::bool(false, "Auto arrange desktop icons"),
    );
    t.insert(
        "align_to_grid",
        KeySpec::bool(true, "Align desktop icons to grid"),
    );
    t.insert(
        "label.font",
        KeySpec::text("", 100, true, "Font of the icon names"),
    );
    t.insert(
        "label.size_pt",
        KeySpec::text("9.375", 16, false, "Size of icon names in points"),
    );
    t.insert(
        "label.smooth",
        KeySpec::bool(true, "Icon names antialiased"),
    );
    t.insert(
        "label.shadow",
        KeySpec::bool(true, "Draw soft drop shadow under desktop icon labels"),
    );
    t.insert(
        "label.lines",
        KeySpec::int(2, 1, 6, "Most lines of an unselected icon name"),
    );
    t.insert(
        "label.line_height",
        KeySpec::int(16, 6, 80, "Line height of icon names, logical px"),
    );
    t.insert(
        "shortcut_arrow",
        KeySpec::bool(true, "Show cyan shortcut badge on links and launchers"),
    );
    t.insert(
        "single_click",
        KeySpec::bool(false, "Single-click to open items"),
    );
    t
}

#[derive(Debug, Clone)]
struct DesktopConfig {
    desktop_dir: PathBuf,
    show_icons: bool,
    icon_size: i32,
    auto_arrange: bool,
    align_to_grid: bool,
    sort_by: String,
    sort_desc: bool,
    special_pc: bool,
    special_home: bool,
    special_trash: bool,
    special_network: bool,
    special_control_panel: bool,
    special_names: HashMap<String, String>,
    hide_duplicates: bool,
    wp_mode: String,
    wp_style: String,
    wp_image: String,
    wp_color: (u8, u8, u8),
    wp_color_hex: String,
    slide_folder: String,
    slide_interval_min: u32,
    slide_shuffle: bool,
    hue_shift: String,
    live_mode: String,
    live_fps: u32,
    /// Animation speed multiplier of the procedural live scenes (`wallpaper.live_speed`).
    live_speed: f32,
    /// Colour theme of the procedural live scenes (`wallpaper.live_color`).
    live_color: LiveColor,
    pause_on_covered: bool,
    pause_on_battery: bool,
    pause_in_games: bool,
    solar_orbits: bool,
    solar_asteroids: bool,
    screensaver_minutes: u32,
    screensaver_scene: String,
    thumbnails: bool,
    drop_text: bool,
    label_size_pt: f32,
    label_smooth: bool,
    label_shadow: bool,
    label_lines: usize,
    label_line_height: f64,
    grid_overrides: HashMap<i32, (f64, f64, f64)>,
    margin_x: f64,
    margin_y: f64,
    shortcut_arrow: bool,
    single_click: bool,
    middle_click: String,
    display_settings: String,
}

impl DesktopConfig {
    fn grid_for(&self, icon_size: i32) -> (f64, f64, f64) {
        if let Some(&g) = self.grid_overrides.get(&icon_size) {
            return g;
        }
        match icon_size {
            32 => (76.0, 85.0, 3.5),
            48 => (76.0, 101.0, 3.5),
            64 => (92.0, 117.0, 3.5),
            96 => (124.0, 149.0, 3.5),
            128 => (156.0, 181.0, 3.5),
            256 => (284.0, 309.0, 3.5),
            other => {
                let grow = other as f64 - 48.0;
                (
                    (76.0 + grow.max(0.0)).max(24.0),
                    (101.0 + grow).max(24.0),
                    3.5,
                )
            }
        }
    }

    fn label_logical_px(&self) -> f32 {
        (self.label_size_pt * 96.0 / 72.0).clamp(6.0, 64.0)
    }

    fn effective_wp_mode(&self) -> &str {
        if !self.wp_mode.is_empty() {
            return &self.wp_mode;
        }
        if !self.wp_image.is_empty() {
            "picture"
        } else {
            "color"
        }
    }
}

fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
    let h = hex.trim().trim_start_matches('#');
    if h.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        ) {
            return (r, g, b);
        }
    }
    (0, 0, 0)
}

fn current_username() -> String {
    env::var("USER")
        .or_else(|_| env::var("LOGNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Home".into())
}

/// Preferred default wallpaper on a fresh install when no `wallpaper.mode` or `wallpaper.image`
/// has been configured yet (matches the login greeter and costs 0% CPU on low-end hardware).
pub(crate) fn default_system_wallpaper() -> Option<String> {
    let resolved = nfua_common_rs::themes_gallery::resolve_static_wallpaper_path(
        "nfua-crimson-chevron-4k.jpg",
    );
    if !resolved.is_empty() && Path::new(&resolved).is_file() {
        return Some(resolved);
    }
    const CANDIDATES: &[&str] = &[
        "/usr/share/backgrounds/nfua/nfua-crimson-chevron-4k.jpg",
        "/usr/share/backgrounds/nfua/nfua-crimson-chevron-4k.png",
        "/usr/share/backgrounds/nfua/nfua-midnight-silk-4k.jpg",
    ];
    for c in CANDIDATES {
        if Path::new(c).is_file() {
            return Some((*c).to_string());
        }
    }
    if let Ok(rd) = fs::read_dir("/usr/share/backgrounds/nfua") {
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && matches!(
                        p.extension()
                            .and_then(|e| e.to_str())
                            .map(|s| s.to_ascii_lowercase())
                            .as_deref(),
                        Some("jpg" | "jpeg" | "png" | "webp")
                    )
            })
            .collect();
        files.sort();
        if let Some(first) = files.into_iter().next() {
            return Some(first.to_string_lossy().into_owned());
        }
    }
    None
}

fn load_config() -> DesktopConfig {
    let raw = config::read(&config_path());
    let get_str = |k: &str, def: &str| -> String {
        config::get_in(&raw, k)
            .and_then(|v| v.as_str())
            .unwrap_or(def)
            .to_string()
    };
    let get_bool = |k: &str, def: bool| -> bool {
        config::get_in(&raw, k)
            .and_then(|v| v.as_bool())
            .unwrap_or(def)
    };
    let get_i32 = |k: &str, def: i32| -> i32 {
        config::get_in(&raw, k)
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
            .map(|n| n as i32)
            .unwrap_or(def)
    };
    let get_f64 = |k: &str, def: f64| -> f64 {
        config::get_in(&raw, k)
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_i64().map(|i| i as f64))
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            })
            .unwrap_or(def)
    };

    let ddir_s = get_str("desktop_dir", "");
    let desktop_dir = if !ddir_s.is_empty() {
        if let Some(rest) = ddir_s.strip_prefix("~/") {
            paths::home_dir().join(rest)
        } else {
            PathBuf::from(ddir_s)
        }
    } else if let Ok(xd) = env::var("XDG_DESKTOP_DIR") {
        if !xd.is_empty() {
            PathBuf::from(xd)
        } else {
            paths::home_dir().join("Desktop")
        }
    } else {
        paths::home_dir().join("Desktop")
    };

    let (mx, my) = config::get_in(&raw, "margin")
        .and_then(|v| v.as_array())
        .map(|a| {
            (
                a.first().and_then(|x| x.as_f64()).unwrap_or(0.0),
                a.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0),
            )
        })
        .unwrap_or((0.0, 0.0));

    let (sort_by, sort_desc) = config::get_in(&raw, "sort")
        .and_then(|v| v.as_array())
        .map(|a| {
            (
                a.first()
                    .and_then(|x| x.as_str())
                    .unwrap_or("name")
                    .to_string(),
                a.get(1).and_then(|x| x.as_bool()).unwrap_or(false),
            )
        })
        .unwrap_or_else(|| ("name".into(), false));

    let mut special_names = HashMap::new();
    if let Some(Value::Object(sn)) = config::get_in(&raw, "special_names") {
        for (k, v) in sn {
            if let Some(s) = v.as_str() {
                if !s.trim().is_empty() {
                    special_names.insert(k.clone(), s.trim().to_string());
                }
            }
        }
    }

    let mut grid_overrides = HashMap::new();
    if let Some(Value::Object(gm)) = config::get_in(&raw, "grid") {
        for (k, v) in gm {
            if let (Ok(sz), Some(arr)) = (k.parse::<i32>(), v.as_array()) {
                if let (Some(cw), Some(ch), Some(top)) = (
                    arr.first().and_then(Value::as_f64),
                    arr.get(1).and_then(Value::as_f64),
                    arr.get(2).and_then(Value::as_f64),
                ) {
                    if cw >= 16.0 && ch >= 16.0 {
                        grid_overrides.insert(sz, (cw, ch, top));
                    }
                }
            }
        }
    }

    let wp_color_hex = get_str("wallpaper.color", "#000000");
    let wp_mode = get_str("wallpaper.mode", "");
    let live_mode = get_str("wallpaper.live", "off");
    let mut wp_image = get_str("wallpaper.image", "");
    if wp_mode.is_empty() && wp_image.is_empty() && (live_mode.is_empty() || live_mode == "off") {
        if let Some(def) = default_system_wallpaper() {
            wp_image = def;
        }
    }

    DesktopConfig {
        desktop_dir,
        show_icons: get_bool("show_icons", true),
        icon_size: get_i32("icon_size", 48).clamp(8, 512),
        auto_arrange: get_bool("auto_arrange", false),
        align_to_grid: get_bool("align_to_grid", true),
        sort_by,
        sort_desc,
        special_pc: get_bool("special.pc", true),
        special_home: get_bool("special.home", true),
        special_trash: get_bool("special.trash", true),
        special_network: get_bool("special.network", false),
        special_control_panel: get_bool("special.control_panel", false),
        special_names,
        hide_duplicates: get_bool("hide_duplicates", true),
        wp_mode,
        wp_style: get_str("wallpaper.style", "fill"),
        wp_image,
        wp_color: parse_hex_rgb(&wp_color_hex),
        wp_color_hex,
        slide_folder: get_str("wallpaper.slideshow.folder", ""),
        slide_interval_min: get_i32("wallpaper.slideshow.interval_min", 30).clamp(1, 1440) as u32,
        slide_shuffle: get_bool("wallpaper.slideshow.shuffle", false),
        hue_shift: get_str("wallpaper_hue_shift", "off"),
        live_mode,
        live_fps: clamp_live_fps(get_i32("wallpaper.live_fps", default_live_fps()) as i64) as u32,
        live_speed: sanitize_live_speed(get_f64("wallpaper.live_speed", DEFAULT_LIVE_SPEED)),
        live_color: LiveColor::parse(&get_str("wallpaper.live_color", "default")),
        pause_on_covered: get_bool("wallpaper.pause_on_covered", true),
        pause_on_battery: get_bool("wallpaper.pause_on_battery", true),
        pause_in_games: get_bool("wallpaper.pause_in_games", true),
        solar_orbits: get_bool("wallpaper.solar_orbits", true),
        solar_asteroids: get_bool("wallpaper.solar_asteroids", true),
        screensaver_minutes: get_i32("screensaver.minutes", 0).clamp(0, 1440) as u32,
        screensaver_scene: {
            let s = get_str("screensaver.scene", "same");
            if s.trim().is_empty() {
                "same".into()
            } else {
                s
            }
        },
        thumbnails: get_bool("thumbnails", true),
        drop_text: get_bool("drop_text", true),
        label_size_pt: (get_f64("label.size_pt", 9.375) as f32).clamp(4.0, 40.0),
        label_smooth: get_bool("label.smooth", true),
        label_shadow: get_bool("label.shadow", true),
        label_lines: get_i32("label.lines", 2).clamp(1, 6) as usize,
        label_line_height: get_f64("label.line_height", 16.0).clamp(6.0, 80.0),
        grid_overrides,
        margin_x: mx.clamp(0.0, 1000.0),
        margin_y: my.clamp(0.0, 1000.0),
        shortcut_arrow: get_bool("shortcut_arrow", true),
        single_click: get_bool("single_click", false),
        middle_click: get_str("middle_click", "nfua-presets --wheel"),
        display_settings: get_str("display_settings", ""),
    }
}

fn persist_config_key(key: &str, val: Value) {
    let mut root = config::read(&config_path());
    config::set_in(&mut root, key, val);
    let _ = config::atomic_write_json(&config_path(), &root);
}

// ---------------------------------------------------------------------------
// Desktop Items & Launcher Parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct LauncherInfo {
    name: String,
    exec: Option<String>,
    url: Option<String>,
    icon: Option<String>,
    is_link: bool,
    trusted: bool,
    #[allow(dead_code)]
    comment: String,
}

#[derive(Debug, Clone)]
struct DesktopItem {
    id: String,
    label: String,
    is_special: bool,
    is_dir: bool,
    #[allow(dead_code)]
    is_link: bool,
    is_hidden: bool,
    arrow: bool,
    size: u64,
    mtime: i64,
    type_name: String,
    path: Option<PathBuf>,
    launcher: Option<LauncherInfo>,
}

fn parse_desktop_entry(path: &Path) -> Option<LauncherInfo> {
    let txt = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut map: HashMap<String, String> = HashMap::new();
    for ln in txt.lines() {
        let l = ln.trim();
        if l.starts_with('[') {
            if in_entry {
                break;
            }
            in_entry = l == "[Desktop Entry]";
            continue;
        }
        if in_entry && !l.starts_with('#') {
            if let Some((k, v)) = l.split_once('=') {
                map.entry(k.trim().to_string())
                    .or_insert_with(|| v.trim().to_string());
            }
        }
    }
    let kind = map.get("Type").map(|s| s.as_str()).unwrap_or("");
    if !matches!(kind, "Application" | "Link" | "Directory") && !map.contains_key("Exec") {
        return None;
    }
    if map
        .get("Hidden")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
        || map
            .get("NoDisplay")
            .map(|s| s.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    {
        return None;
    }
    let fallback = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("App")
        .to_string();
    let name = map
        .get("Name")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or(fallback);
    Some(LauncherInfo {
        name,
        exec: map.get("Exec").filter(|s| !s.is_empty()).cloned(),
        url: map.get("URL").filter(|s| !s.is_empty()).cloned(),
        icon: map.get("Icon").filter(|s| !s.is_empty()).cloned(),
        is_link: kind == "Link",
        trusted: !item_ops::is_untrusted_desktop_file(path),
        comment: map.get("Comment").cloned().unwrap_or_default(),
    })
}

fn is_builtin_twin(info: &LauncherInfo) -> Option<&'static str> {
    if info.is_link {
        let u = info.url.as_deref().unwrap_or("").trim_end_matches('/');
        if u == "trash:" || u == "trash://" {
            return Some("::trash");
        }
        let home_s = paths::home_dir().to_string_lossy().to_string();
        if u == home_s || u == format!("file://{home_s}") {
            return Some("::home");
        }
        return None;
    }
    let ex = info.exec.as_deref().unwrap_or("").trim().to_lowercase();
    if ex == "nfua-explorer"
        || ex == "nfua-explorer \"my pc\""
        || ex == "nfua-explorer 'my pc'"
        || ex == "nfua-explorer \"this pc\""
        || ex == "nfua-explorer 'this pc'"
        || ex.ends_with("/nfua-explorer")
    {
        return Some("::pc");
    }
    None
}

fn rename_desktop_entry_name(path: &Path, new_name: &str) -> io::Result<()> {
    let txt = fs::read_to_string(path)?;
    let mut out = Vec::new();
    let mut inside = false;
    let mut done = false;
    for line in txt.split('\n') {
        let s = line.trim();
        if s.starts_with('[') {
            if inside && !done {
                out.push(format!("Name={new_name}"));
                done = true;
            }
            inside = s == "[Desktop Entry]";
            out.push(line.to_string());
            continue;
        }
        if inside && (s.starts_with("Name=") || s.starts_with("Name[")) {
            if !done {
                out.push(format!("Name={new_name}"));
                done = true;
            }
            continue;
        }
        out.push(line.to_string());
    }
    if !done {
        return Err(io::Error::other("missing [Desktop Entry]"));
    }
    let tmp = path.with_extension(format!("desktop.{}.tmp", std::process::id()));
    fs::write(&tmp, out.join("\n"))?;
    if let Ok(md) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp, md.permissions());
    }
    fs::rename(&tmp, path)
}

fn scan_desktop_items(cfg: &DesktopConfig) -> Vec<DesktopItem> {
    let mut items = Vec::new();
    let mut want_special = HashSet::new();

    if cfg.special_pc {
        want_special.insert("::pc");
        let label = cfg
            .special_names
            .get("pc")
            .cloned()
            .unwrap_or_else(|| i18n::tr("My PC").into());
        items.push(DesktopItem {
            id: "::pc".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: i18n::tr("System Folder").into(),
            path: None,
            launcher: None,
        });
    }
    if cfg.special_home {
        want_special.insert("::home");
        let label = cfg
            .special_names
            .get("home")
            .cloned()
            .unwrap_or_else(current_username);
        items.push(DesktopItem {
            id: "::home".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: i18n::tr("System Folder").into(),
            path: Some(paths::home_dir()),
            launcher: None,
        });
    }
    if cfg.special_network {
        want_special.insert("::network");
        let label = cfg
            .special_names
            .get("network")
            .cloned()
            .unwrap_or_else(|| i18n::t(MsgKey::Network).into());
        items.push(DesktopItem {
            id: "::network".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: i18n::tr("System Folder").into(),
            path: None,
            launcher: None,
        });
    }
    if cfg.special_control_panel {
        want_special.insert("::control_panel");
        let label = cfg
            .special_names
            .get("control_panel")
            .cloned()
            .unwrap_or_else(|| i18n::tr("Control Panel").into());
        items.push(DesktopItem {
            id: "::control_panel".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: i18n::tr("System Folder").into(),
            path: None,
            launcher: None,
        });
    }
    if cfg.special_trash {
        want_special.insert("::trash");
        let label = cfg
            .special_names
            .get("trash")
            .cloned()
            .unwrap_or_else(|| i18n::tr("Recycle Bin").into());
        items.push(DesktopItem {
            id: "::trash".into(),
            label,
            is_special: true,
            is_dir: false,
            is_link: false,
            is_hidden: false,
            arrow: false,
            size: 0,
            mtime: 0,
            type_name: i18n::tr("System Folder").into(),
            path: None,
            launcher: None,
        });
    }

    let mut hidden: HashSet<String> = HashSet::new();
    if let Ok(h) = fs::read_to_string(cfg.desktop_dir.join(".hidden")) {
        for ln in h.lines() {
            let t = ln.trim();
            if !t.is_empty() {
                hidden.insert(t.to_string());
            }
        }
    }

    let mut seen_twins = HashSet::new();
    if let Ok(rd) = fs::read_dir(&cfg.desktop_dir) {
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let nm = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                !nm.is_empty() && !nm.starts_with('.') && !hidden.contains(nm)
            })
            .collect();
        files.sort_by(|a, b| {
            let an = a.file_name().unwrap_or_default().to_string_lossy();
            let bn = b.file_name().unwrap_or_default().to_string_lossy();
            crate::layout::natural_cmp(&an, &bn)
        });

        for p in files {
            let fname = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let sym_md = fs::symlink_metadata(&p).ok();
            let is_link = sym_md
                .as_ref()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            let md = fs::metadata(&p).ok().or(sym_md);
            let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = md.as_ref().map(|m| m.mtime()).unwrap_or(0);

            if !is_dir && fname.to_lowercase().ends_with(".desktop") {
                if let Some(info) = parse_desktop_entry(&p) {
                    if info.trusted {
                        if let Some(twin) = is_builtin_twin(&info) {
                            if cfg.hide_duplicates
                                && want_special.contains(twin)
                                && seen_twins.insert(twin)
                            {
                                continue;
                            }
                        }
                    }
                    let label = if info.trusted {
                        info.name.clone()
                    } else {
                        fname.clone()
                    };
                    let type_name = if info.trusted {
                        i18n::tr("Application").into()
                    } else {
                        item_ops::type_name(&fname, false)
                    };
                    let arrow = is_link || info.trusted;
                    items.push(DesktopItem {
                        id: fname,
                        label,
                        is_special: false,
                        is_dir: false,
                        is_link,
                        is_hidden: false,
                        arrow,
                        size,
                        mtime,
                        type_name,
                        path: Some(p),
                        launcher: Some(info),
                    });
                    continue;
                }
            }

            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_uppercase();
            let type_name = if is_dir {
                i18n::tr("File folder").into()
            } else if ext.is_empty() {
                i18n::tr("File").into()
            } else {
                format!("{ext} {}", i18n::tr("File"))
            };

            items.push(DesktopItem {
                id: fname.clone(),
                label: fname,
                is_special: false,
                is_dir,
                is_link,
                is_hidden: false,
                arrow: is_link,
                size,
                mtime,
                type_name,
                path: Some(p),
                launcher: None,
            });
        }
    }
    items
}

// ---------------------------------------------------------------------------
// File Operations (Unique names, Copy/Move, Freedesktop Trash)
// ---------------------------------------------------------------------------

fn is_removable_or_fat_ntfs_src(path: &Path) -> bool {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    if s.starts_with("/run/media/") || s.starts_with("/media/") || s.starts_with("/mnt/") {
        return true;
    }
    if let Ok(c_path) = std::ffi::CString::new(resolved.as_os_str().as_bytes()) {
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c_path.as_ptr(), &mut st) } == 0 {
            let ftype = st.f_type as u64;
            // MSDOS (vfat), NTFS-3G/FUSE, NTFS3, exFAT, CIFS/SMB
            if matches!(
                ftype,
                0x4d44 | 0x5346_544e | 0x7366_746e | 0x2011_bab0 | 0x6573_5546 | 0xff53_4d42 | 0xfe53_4d42
            ) {
                return true;
            }
        }
    }
    false
}

fn is_desktop_or_appimage(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop") || e.eq_ignore_ascii_case("appimage"))
}

fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let md = fs::symlink_metadata(src)?;
    let ft = md.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        if dst.symlink_metadata().is_ok() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "destination exists"));
        }
        std::os::unix::fs::symlink(target, dst)
    } else if ft.is_dir() {
        if let Ok(dm) = fs::symlink_metadata(dst) {
            if dm.file_type().is_symlink() || !dm.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "destination directory is a symlink or non-directory",
                ));
            }
        } else {
            fs::create_dir_all(dst)?;
        }
        for ent in fs::read_dir(src)? {
            let ent = ent?;
            copy_recursive(&ent.path(), &dst.join(ent.file_name()))?;
        }
        Ok(())
    } else if !ft.is_file() {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to copy non-regular special file",
        ))
    } else {
        let mut reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(src)?;
        let rmeta = reader.metadata()?;
        if !rmeta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source is not a regular file",
            ));
        }
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dst)?;
        io::copy(&mut reader, &mut writer)?;
        let mut mode = rmeta.permissions().mode() & 0o777;
        if is_desktop_or_appimage(dst) && is_removable_or_fat_ntfs_src(src) {
            mode &= !0o111;
        }
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
        Ok(())
    }
}

fn move_path(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_recursive(src, dst)?;
    if src.is_dir() && !fs::symlink_metadata(src).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        fs::remove_dir_all(src)
    } else {
        fs::remove_file(src)
    }
}

fn percent_encode_path(p: &Path) -> String {
    let mut out = String::new();
    for &b in p.as_os_str().as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn move_to_trash_tracked(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&info_dir)?;

    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let dst = unique_path(&files_dir, base);
    let dst_name = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let info_path = info_dir.join(format!("{dst_name}.trashinfo"));
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let enc = percent_encode_path(path);
    let info_txt = format!("[Trash Info]\nPath={enc}\nDeletionDate=1970-01-01T00:00:00\n# ts={now_s}\n");
    fs::write(&info_path, info_txt)?;
    if let Err(e) = move_path(path, &dst) {
        let _ = fs::remove_file(&info_path);
        return Err(e);
    }
    Ok((dst, info_path))
}

/// The proprietary GPU driver's own settings tool (looked up by its real executable name, which
/// is functional and never shown; the menu label stays generic).
fn find_gpu_driver_settings() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("nvidia-settings");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn empty_local_trash() {
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    for sub in ["files", "info"] {
        let dir = trash_root.join(sub);
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                let is_real_dir = fs::symlink_metadata(&p)
                    .map(|m| m.is_dir() && !m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_real_dir {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

fn format_uri_list(paths_list: &[PathBuf]) -> String {
    paths_list
        .iter()
        .map(|p| format!("file://{}", percent_encode_path(p)))
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Safety fence: in test/automation mode, ONLY permit disk mutations inside a temporary directory
/// (`/tmp/...`), NEVER touching the user's real `~/Desktop`!
fn allow_file_mutation(desktop_dir: &Path, test_mode: bool) -> bool {
    if !test_mode && !paths::in_automation() {
        return true;
    }
    desktop_dir.starts_with("/tmp")
}

// ---------------------------------------------------------------------------
// Geometry & Workarea (Taskbar Geometry File + _NET_WORKAREA)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
struct RectF {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl RectF {
    fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    fn intersects(&self, o: &RectF) -> bool {
        self.x < o.x + o.w && self.x + self.w > o.x && self.y < o.y + o.h && self.y + self.h > o.y
    }

    fn center(&self) -> (f64, f64) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    fn united(&self, o: &RectF) -> RectF {
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w).max(o.x + o.w);
        let y1 = (self.y + self.h).max(o.y + o.h);
        RectF {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0.0),
            h: (y1 - y0).max(0.0),
        }
    }
}

fn read_free_area_logical(
    conn: &RustConnection,
    screen_num: usize,
    scr_w: u32,
    scr_h: u32,
    scale: f32,
    cfg: &DesktopConfig,
) -> RectF {
    let dpr = scale.max(0.5) as f64;
    let mut area = RectF {
        x: 0.0,
        y: 0.0,
        w: scr_w as f64 / dpr,
        h: scr_h as f64 / dpr,
    };

    // 1. Prefer taskbar's live geometry file (~/.config/nfua/taskbar/geometry.json)
    let tb_geom = paths::app_dir(XdgKind::Config, "taskbar")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("taskbar"))
        .join("geometry.json");
    let mut got_tb = false;
    if let Ok(txt) = fs::read_to_string(&tb_geom) {
        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
            if let Some(arr) = v.get("workarea").and_then(Value::as_array) {
                if arr.len() == 4 {
                    if let (Some(x), Some(y), Some(w), Some(h)) = (
                        arr[0].as_f64(),
                        arr[1].as_f64(),
                        arr[2].as_f64(),
                        arr[3].as_f64(),
                    ) {
                        if w > 0.0 && h > 0.0 {
                            area = RectF {
                                x: x / dpr,
                                y: y / dpr,
                                w: w / dpr,
                                h: h / dpr,
                            };
                            got_tb = true;
                        }
                    }
                }
            }
        }
    }

    // 2. Else query EWMH _NET_WORKAREA
    if !got_tb {
        let root = conn.setup().roots[screen_num].root;
        if let Ok(Ok(atom_rep)) = conn.intern_atom(false, b"_NET_WORKAREA").map(|c| c.reply()) {
            if let Ok(Ok(prop)) = conn
                .get_property(false, root, atom_rep.atom, AtomEnum::CARDINAL, 0, 4)
                .map(|c| c.reply())
            {
                if let Some(mut it) = prop.value32() {
                    if let (Some(x), Some(y), Some(w), Some(h)) =
                        (it.next(), it.next(), it.next(), it.next())
                    {
                        if w > 0 && h > 0 {
                            area = RectF {
                                x: x as f64 / dpr,
                                y: y as f64 / dpr,
                                w: w as f64 / dpr,
                                h: h as f64 / dpr,
                            };
                        }
                    }
                }
            }
        }
    }

    area.x += cfg.margin_x;
    area.y += cfg.margin_y;
    area.w = (area.w - cfg.margin_x).max(64.0);
    area.h = (area.h - cfg.margin_y).max(64.0);
    area
}

// ---------------------------------------------------------------------------
// Inline Rename State (`F2` / Slow Second Click)
// ---------------------------------------------------------------------------

/// An inline rename that hit a name already in use (kept so the user can pick what to do).
#[derive(Debug, Clone)]
struct RenameConflict {
    edit: InlineRename,
    old_path: PathBuf,
    taken: String,
    suggested: String,
}

#[derive(Debug, Clone)]
struct InlineRename {
    item_id: String,
    text: String,
    cursor: usize,     // char index
    sel_anchor: usize, // char index (selection = min..max)
    dragging: bool,
    click_streak: Option<(Instant, usize, u8)>,
}

fn is_rename_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

fn rename_word_bounds(text: &str, ci: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    if n == 0 {
        return (0, 0);
    }
    let idx = ci.min(n - 1);
    let target_word = is_rename_word_char(chars[idx]);
    let mut start = idx;
    while start > 0 && is_rename_word_char(chars[start - 1]) == target_word {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < n && is_rename_word_char(chars[end]) == target_word {
        end += 1;
    }
    (start, end)
}

fn rename_word_left(text: &str, ci: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let mut p = ci.min(chars.len());
    while p > 0 && !is_rename_word_char(chars[p - 1]) {
        p -= 1;
    }
    while p > 0 && is_rename_word_char(chars[p - 1]) {
        p -= 1;
    }
    p
}

fn rename_word_right(text: &str, ci: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut p = ci.min(n);
    while p < n && is_rename_word_char(chars[p]) {
        p += 1;
    }
    while p < n && !is_rename_word_char(chars[p]) {
        p += 1;
    }
    p
}

impl InlineRename {
    /// Same edit, with the part before the extension selected again (after a refused name).
    fn reopened(mut self) -> Self {
        let total = self.text.chars().count();
        let stem = match self.text.rfind('.') {
            Some(b) if b > 0 => self.text[..b].chars().count(),
            _ => total,
        };
        self.sel_anchor = 0;
        self.cursor = stem;
        self.dragging = false;
        self.click_streak = None;
        self
    }

    fn start(it: &DesktopItem) -> Self {
        let trusted_launcher = it.launcher.as_ref().is_some_and(|l| l.trusted);
        let text = if trusted_launcher || it.is_special {
            it.label.clone()
        } else {
            it.id.clone()
        };
        let total = text.chars().count();
        let select_to = if trusted_launcher || it.is_special || it.is_dir {
            total
        } else if let Some(dot_byte) = text.rfind('.') {
            if dot_byte > 0 {
                text[..dot_byte].chars().count()
            } else {
                total
            }
        } else {
            total
        };
        Self {
            item_id: it.id.clone(),
            text,
            cursor: select_to,
            sel_anchor: 0,
            dragging: false,
            click_streak: None,
        }
    }

    fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    fn sel_range(&self) -> (usize, usize) {
        let len = self.char_len();
        (self.cursor.min(len).min(self.sel_anchor.min(len)), self.cursor.min(len).max(self.sel_anchor.min(len)))
    }

    fn has_selection(&self) -> bool {
        let (a, b) = self.sel_range();
        a < b
    }

    fn select_all(&mut self) {
        self.sel_anchor = 0;
        self.cursor = self.char_len();
    }

    /// Handle left mouse press at character index `ci`:
    /// - 1st click: place caret (or extend selection if `shift`), arm drag selection
    /// - 2nd click (<= 420 ms): select word around `ci`
    /// - 3rd click (<= 420 ms): select all text
    fn click_at(&mut self, ci: usize, shift: bool, now: Instant) {
        let clamped = ci.min(self.char_len());
        let count = match self.click_streak {
            Some((ts, prev_ci, prev_cnt))
                if !shift
                    && now.duration_since(ts) <= Duration::from_millis(420)
                    && prev_ci.abs_diff(clamped) <= 1 =>
            {
                if prev_cnt >= 3 { 1 } else { prev_cnt + 1 }
            }
            _ => 1,
        };
        self.click_streak = Some((now, clamped, count));
        match count {
            2 => {
                let (wa, wb) = rename_word_bounds(&self.text, clamped);
                self.sel_anchor = wa;
                self.cursor = wb;
                self.dragging = false;
            }
            3 => {
                self.select_all();
                self.dragging = false;
            }
            _ => {
                self.cursor = clamped;
                if !shift {
                    self.sel_anchor = clamped;
                }
                self.dragging = true;
            }
        }
    }

    fn drag_to(&mut self, ci: usize) {
        self.cursor = ci.min(self.char_len());
    }

    fn move_left(&mut self, ctrl: bool, shift: bool) {
        if ctrl {
            self.cursor = rename_word_left(&self.text, self.cursor);
            if !shift {
                self.sel_anchor = self.cursor;
            }
            return;
        }
        if !shift && self.has_selection() {
            let (a, _) = self.sel_range();
            self.cursor = a;
            self.sel_anchor = a;
            return;
        }
        self.cursor = self.cursor.saturating_sub(1);
        if !shift {
            self.sel_anchor = self.cursor;
        }
    }

    fn move_right(&mut self, ctrl: bool, shift: bool) {
        let len = self.char_len();
        if ctrl {
            self.cursor = rename_word_right(&self.text, self.cursor);
            if !shift {
                self.sel_anchor = self.cursor;
            }
            return;
        }
        if !shift && self.has_selection() {
            let (_, b) = self.sel_range();
            self.cursor = b;
            self.sel_anchor = b;
            return;
        }
        self.cursor = (self.cursor + 1).min(len);
        if !shift {
            self.sel_anchor = self.cursor;
        }
    }

    fn move_home(&mut self, shift: bool) {
        self.cursor = 0;
        if !shift {
            self.sel_anchor = 0;
        }
    }

    fn move_end(&mut self, shift: bool) {
        let len = self.char_len();
        self.cursor = len;
        if !shift {
            self.sel_anchor = len;
        }
    }

    fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a == b {
            return false;
        }
        let mut chars: Vec<char> = self.text.chars().collect();
        chars.drain(a..b);
        self.text = chars.into_iter().collect();
        self.cursor = a;
        self.sel_anchor = a;
        true
    }

    fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        let mut chars: Vec<char> = self.text.chars().collect();
        let idx = self.cursor.min(chars.len());
        let added: Vec<char> = s.chars().filter(|&c| c != '\n' && c != '\r').collect();
        let n = added.len();
        chars.splice(idx..idx, added);
        self.text = chars.into_iter().collect();
        self.cursor = idx + n;
        self.sel_anchor = self.cursor;
    }

    fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor > 0 {
            let mut chars: Vec<char> = self.text.chars().collect();
            let idx = (self.cursor - 1).min(chars.len().saturating_sub(1));
            chars.remove(idx);
            self.text = chars.into_iter().collect();
            self.cursor = idx;
            self.sel_anchor = idx;
        }
    }

    fn backspace_word(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let target = rename_word_left(&self.text, self.cursor);
        let mut chars: Vec<char> = self.text.chars().collect();
        let cur = self.cursor.min(chars.len());
        if target < cur {
            chars.drain(target..cur);
            self.text = chars.into_iter().collect();
            self.cursor = target;
            self.sel_anchor = target;
        }
    }

    fn delete_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        let mut chars: Vec<char> = self.text.chars().collect();
        if self.cursor < chars.len() {
            chars.remove(self.cursor);
            self.text = chars.into_iter().collect();
        }
    }

    fn delete_word_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        let target = rename_word_right(&self.text, self.cursor);
        let mut chars: Vec<char> = self.text.chars().collect();
        let cur = self.cursor.min(chars.len());
        if cur < target && target <= chars.len() {
            chars.drain(cur..target);
            self.text = chars.into_iter().collect();
            self.sel_anchor = self.cursor;
        }
    }

    fn selected_text(&self) -> String {
        let (a, b) = self.sel_range();
        if a == b {
            return self.text.clone();
        }
        self.text.chars().skip(a).take(b - a).collect()
    }

    fn cut_selected(&mut self) -> Option<String> {
        let (a, b) = self.sel_range();
        if a >= b {
            return None;
        }
        let sel: String = self.text.chars().skip(a).take(b - a).collect();
        self.delete_selection();
        Some(sel)
    }
}

// ---------------------------------------------------------------------------
// Desktop State & Metrics Helpers
// ---------------------------------------------------------------------------

struct UndoArrange {
    pos: HashMap<String, (f64, f64)>,
    layout_key: String,
}

#[derive(Debug, Clone)]
struct DragState {
    ids: Vec<String>,
    start_x: f64,
    start_y: f64,
    cur_x: f64,
    cur_y: f64,
    active: bool,
    over_external: bool,
}

#[derive(Debug, Clone)]
enum DesktopUndoAction {
    Delete {
        items: Vec<(PathBuf, PathBuf, PathBuf)>, // (orig, trashed_file, info_path)
    },
    Create {
        path: PathBuf,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    Arrange {
        pos: HashMap<String, (f64, f64)>,
        layout_key: String,
    },
}

impl DesktopUndoAction {
    fn label(&self) -> &'static str {
        match self {
            Self::Delete { .. } => "Delete",
            Self::Create { .. } => "Create",
            Self::Rename { .. } => "Rename",
            Self::Arrange { .. } => "Arrange",
        }
    }
}

#[derive(Debug, Default, Clone)]
struct DesktopUndoStack {
    done: Vec<DesktopUndoAction>,
    undone: Vec<DesktopUndoAction>,
}

impl DesktopUndoStack {
    fn push(&mut self, act: DesktopUndoAction) {
        self.done.push(act);
        if self.done.len() > 32 {
            self.done.remove(0);
        }
        self.undone.clear();
    }

    fn undo_label(&self) -> String {
        match self.done.last() {
            Some(DesktopUndoAction::Arrange { .. }) => i18n::tr("Undo Arrange").into(),
            Some(a) => format!("{} {}", i18n::tr("Undo"), i18n::tr(a.label())),
            None => i18n::tr("Undo").into(),
        }
    }

    fn redo_label(&self) -> String {
        self.undone
            .last()
            .map(|a| format!("{} {}", i18n::tr("Redo"), i18n::tr(a.label())))
            .unwrap_or_else(|| i18n::tr("Redo").into())
    }
}

struct DesktopState {
    cfg: DesktopConfig,
    scale: f32,
    area: RectF,
    cw: f64,
    ch: f64,
    icon_top: f64,
    items: Vec<DesktopItem>,
    by_id: HashMap<String, usize>,
    layout: Layout,
    store: LayoutStore,
    selected: HashSet<String>,
    current: Option<String>,
    anchor: Option<String>,
    hover: Option<String>,
    drop_hot: Option<String>,
    kbd_focus: bool,
    window_active: bool,
    cut_paths: HashSet<PathBuf>,
    rename: Option<InlineRename>,
    lasso: Option<(f64, f64, f64, f64)>, // logical (sx, sy, cx, cy)
    lasso_base: HashSet<String>,
    drag: Option<DragState>,
    last_click: Option<(String, Instant)>,
    pending_slow_rename: Option<(String, Instant)>,
    typed: String,
    typed_at: Instant,
    undo_arrange: Option<UndoArrange>,
    undo: DesktopUndoStack,
    menu_custom: menu_order::MenuCustomization,
    arranged_by: Option<String>,
    explorer_icons: Option<PathBuf>,
    folder_style: String,
    trash_full: bool,
    slideshow: SlideshowState,
    label_cache: HashMap<(String, bool), Vec<String>>,
    label_scratch: LabelRasterScratch,
    /// Logical size of each item's last drawn wide image preview (hit-testing uses the real
    /// thumbnail box instead of the square icon box).
    image_thumb_sizes: HashMap<String, (f64, f64)>,
}

impl DesktopState {
    fn new(
        conn: &RustConnection,
        screen_num: usize,
        scr_w: u32,
        scr_h: u32,
        scale: f32,
        cfg: DesktopConfig,
    ) -> Self {
        let (cw, ch, icon_top) = cfg.grid_for(cfg.icon_size);
        let area = read_free_area_logical(conn, screen_num, scr_w, scr_h, scale, &cfg);
        let cols = ((area.w + 0.01) / cw).floor().max(1.0) as i32;
        let rows = ((area.h + 0.01) / ch).floor().max(1.0) as i32;
        let store = LayoutStore::load(&positions_path());
        let key = layout_key(cols, rows, cw, ch);
        let layout = store.layout(&key, cols, rows);

        let mut slideshow = SlideshowState::default();
        if cfg.effective_wp_mode() == "slideshow" {
            slideshow.configure(&cfg.slide_folder, cfg.slide_interval_min, cfg.slide_shuffle);
        }

        let mut st = Self {
            cfg,
            scale,
            area,
            cw,
            ch,
            icon_top,
            items: Vec::new(),
            by_id: HashMap::new(),
            layout,
            store,
            selected: HashSet::new(),
            current: None,
            anchor: None,
            hover: None,
            drop_hot: None,
            kbd_focus: false,
            window_active: true,
            cut_paths: HashSet::new(),
            rename: None,
            lasso: None,
            lasso_base: HashSet::new(),
            drag: None,
            last_click: None,
            pending_slow_rename: None,
            typed: String::new(),
            typed_at: Instant::now(),
            undo_arrange: None,
            undo: DesktopUndoStack::default(),
            menu_custom: menu_order::MenuCustomization::load_from(&config_path()),
            arranged_by: None,
            explorer_icons: discover_explorer_icons_dir(),
            folder_style: explorer_folder_style(),
            trash_full: local_trash_has_items(),
            slideshow,
            label_cache: HashMap::new(),
            label_scratch: LabelRasterScratch::new(),
            image_thumb_sizes: HashMap::new(),
        };
        st.rescan();
        st
    }

    fn live_positions(&self) -> HashMap<String, (f64, f64)> {
        self.layout
            .live
            .iter()
            .filter_map(|id| self.layout.pos.get(id).map(|&p| (id.clone(), p)))
            .collect()
    }

    fn snapshot(&self, reason: &str, name: Option<&str>) -> Option<PathBuf> {
        let pos = self.live_positions();
        if pos.is_empty() {
            return None;
        }
        snapshots::take_snapshot(
            &config_dir(),
            &self.layout.key,
            self.layout.cols,
            self.layout.rows,
            &pos,
            reason,
            name,
        )
    }

    fn apply_geometry(&mut self, conn: &RustConnection, screen_num: usize, scr_w: u32, scr_h: u32) -> bool {
        let old_area = self.area;
        let old_cw = self.cw;
        let old_ch = self.ch;
        let old_key = self.layout.key.clone();
        let (cw, ch, icon_top) = self.cfg.grid_for(self.cfg.icon_size);
        self.cw = cw;
        self.ch = ch;
        self.icon_top = icon_top;
        self.area = read_free_area_logical(conn, screen_num, scr_w, scr_h, self.scale, &self.cfg);
        let cols = ((self.area.w + 0.01) / cw).floor().max(1.0) as i32;
        let rows = ((self.area.h + 0.01) / ch).floor().max(1.0) as i32;
        let key = layout_key(cols, rows, cw, ch);
        if self.layout.key != key {
            self.snapshot("Before screen change", None);
            let _ = self.store.save(&self.layout);
            self.layout = self.store.layout(&key, cols, rows);
            let ids = self.sorted_ids("name", false);
            self.layout.sync(&ids);
            let any_oob = self.layout.live.iter().any(|id| {
                self.layout.pos.get(id).is_some_and(|&(gx, gy)| {
                    gx < 0.0 || gy < 0.0 || gx > (cols - 1) as f64 || gy > (rows - 1) as f64
                })
            });
            if self.layout.fresh || any_oob {
                self.layout.refit(cols, rows);
            }
            if self.cfg.auto_arrange {
                let ord = self.live_order();
                self.layout.arrange(&ord);
            }
            let _ = self.store.save(&self.layout);
        } else {
            let any_oob = self.layout.live.iter().any(|id| {
                self.layout.pos.get(id).is_some_and(|&(gx, gy)| {
                    gx < 0.0 || gy < 0.0 || gx > (cols - 1) as f64 || gy > (rows - 1) as f64
                })
            });
            if any_oob && self.layout.refit(cols, rows) {
                let _ = self.store.save(&self.layout);
            }
        }
        let changed = (self.area.x - old_area.x).abs() > 0.01
            || (self.area.y - old_area.y).abs() > 0.01
            || (self.area.w - old_area.w).abs() > 0.01
            || (self.area.h - old_area.h).abs() > 0.01
            || (self.cw - old_cw).abs() > 0.01
            || (self.ch - old_ch).abs() > 0.01
            || self.layout.key != old_key;
        if changed {
            self.label_cache.clear();
        }
        changed
    }

    fn sorted_ids(&self, by: &str, desc: bool) -> Vec<String> {
        let meta: Vec<SortMeta<'_>> = self
            .items
            .iter()
            .map(|it| SortMeta {
                id: &it.id,
                label: &it.label,
                is_dir: it.is_dir,
                size: it.size,
                mtime: it.mtime,
                type_name: &it.type_name,
            })
            .collect();
        sort_ids(&meta, by, desc)
    }

    fn live_order(&self) -> Vec<String> {
        self.layout
            .order()
            .into_iter()
            .filter(|id| self.by_id.contains_key(id))
            .collect()
    }

    fn rescan(&mut self) {
        self.trash_full = local_trash_has_items();
        self.folder_style = explorer_folder_style();
        self.items = scan_desktop_items(&self.cfg);
        self.by_id.clear();
        for (i, it) in self.items.iter().enumerate() {
            self.by_id.insert(it.id.clone(), i);
        }
        self.selected.retain(|id| self.by_id.contains_key(id));
        if self
            .current
            .as_ref()
            .is_some_and(|c| !self.by_id.contains_key(c))
        {
            self.current = None;
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|h| !self.by_id.contains_key(h))
        {
            self.hover = None;
        }
        self.label_cache.clear();

        let ids = self.sorted_ids("name", false);
        let mut changed = self.layout.sync(&ids);
        if self.cfg.auto_arrange {
            let ord = self.live_order();
            changed = self.layout.arrange(&ord) || changed;
        }
        if changed {
            let _ = self.store.save(&self.layout);
        }
    }

    fn cell_rect(&self, id: &str, override_pos: Option<(f64, f64)>) -> RectF {
        let (gx, gy) = override_pos
            .or_else(|| self.layout.pos.get(id).copied())
            .unwrap_or((0.0, 0.0));
        RectF {
            x: self.area.x + gx * self.cw,
            y: self.area.y + gy * self.ch,
            w: self.cw,
            h: self.ch,
        }
    }

    fn icon_rect(&self, id: &str, override_pos: Option<(f64, f64)>) -> RectF {
        let c = self.cell_rect(id, override_pos);
        let isz = self.cfg.icon_size as f64;
        RectF {
            x: c.x + (self.cw - isz) * 0.5,
            y: c.y + self.icon_top,
            w: isz,
            h: isz,
        }
    }

    fn grid_pos(&self, lx: f64, ly: f64) -> (f64, f64) {
        ((lx - self.area.x) / self.cw, (ly - self.area.y) / self.ch)
    }

    fn max_label_width_phys(&self) -> i32 {
        let sel_w_phys = ((self.cw - 2.0 * LABEL_SEL_INSET).max(1.0) * self.scale as f64).floor() as i32;
        let border_t = self.scale.round().max(1.0) as i32;
        let inner_pad = (LABEL_INNER_PAD * self.scale).ceil() as i32;
        let shadow_overhang = if self.cfg.label_shadow { 2 } else { 0 };
        (sel_w_phys - 2 * border_t - 2 * inner_pad - 2 * shadow_overhang).max(16)
    }

    fn lines_for(&mut self, id: &str, full: bool, eng: Option<&mut TextEngine>) -> Vec<String> {
        let key = (id.to_string(), full);
        if let Some(cached) = self.label_cache.get(&key) {
            return cached.clone();
        }
        let Some(&idx) = self.by_id.get(id) else {
            return vec![];
        };
        let label = self.items[idx].label.clone();
        let max_w_phys = self.max_label_width_phys();
        let max_lines = if full {
            None
        } else {
            Some(self.cfg.label_lines)
        };
        let lines = if let Some(e) = eng {
            let lpx = self.cfg.label_logical_px();
            let scale = self.scale;
            let mut adv = |s: &str| e.measure_width(s, lpx, scale, FontRole::UiRegular);
            wrap_label(&label, &mut adv, max_w_phys, max_lines)
        } else {
            vec![label]
        };
        self.label_cache.insert(key, lines.clone());
        lines
    }

    /// Items whose label is shown untruncated: a lone selected item, or with a multi-selection
    /// only the focused one. Expanding every selected long name (e.g. after Ctrl+A) piled the
    /// labels over the icons below them.
    fn full_ids(&self) -> HashSet<String> {
        let mut s = HashSet::new();
        if self.selected.len() == 1 {
            s.extend(self.selected.iter().cloned());
        } else if let Some(c) = self.current.as_ref().filter(|c| self.selected.contains(*c)) {
            s.insert(c.clone());
        }
        if self.kbd_focus {
            if let Some(ref c) = self.current {
                s.insert(c.clone());
            }
        }
        s
    }

    fn frame_rect(
        &mut self,
        id: &str,
        full: bool,
        override_pos: Option<(f64, f64)>,
        mut eng: Option<&mut TextEngine>,
    ) -> RectF {
        let c = self.cell_rect(id, override_pos);
        let lines = self.lines_for(id, full, eng.as_deref_mut());
        let n = lines.len().max(1);
        let top = c.y + self.icon_top - 0.5;
        let bottom = c.y
            + self.icon_top
            + self.cfg.icon_size as f64
            + LABEL_BASE
            + (n as f64 - 1.0) * self.cfg.label_line_height
            + 3.5;
        let mut x = c.x + LABEL_SEL_INSET;
        let mut w = (self.cw - 2.0 * LABEL_SEL_INSET).max(1.0);
        if let Some(e) = eng {
            let lpx = self.cfg.label_logical_px();
            let scale = self.scale;
            let max_tw = lines
                .iter()
                .map(|line| e.measure_width(line, lpx, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0);
            let border_t = scale.round().max(1.0) as i32;
            let inner_pad = (LABEL_INNER_PAD * scale).ceil() as i32;
            let shadow_overhang = if self.cfg.label_shadow { 2 } else { 0 };
            let need_w = (max_tw + 2 * border_t + 2 * inner_pad + 2 * shadow_overhang) as f64
                / f64::from(scale.max(0.5));
            if need_w > w {
                let extra = need_w - w;
                x -= extra * 0.5;
                w = need_w;
            }
        }
        RectF {
            x,
            y: top,
            w,
            h: (bottom - top).max(1.0),
        }
    }

    fn hit_rect(&mut self, id: &str, full: bool, eng: Option<&mut TextEngine>) -> RectF {
        self.frame_rect(id, full, None, eng)
    }

    /// Tight hit test: only the actual icon artwork box (plus 3 lpx) or the actual rendered text
    /// label box (plus 4 lpx) counts as hitting the item. Empty margins beside the icon, gaps
    /// between columns, and space below short labels stay empty desktop.
    fn item_contains(
        &mut self,
        id: &str,
        full: bool,
        lx: f64,
        ly: f64,
        mut eng: Option<&mut TextEngine>,
    ) -> bool {
        let fr = self.frame_rect(id, full, None, eng.as_deref_mut());
        if !fr.contains(lx, ly) {
            return false;
        }
        let c = self.cell_rect(id, None);
        let icon_h = self.cfg.icon_size as f64;
        let icon_y0 = c.y + self.icon_top - 1.0;
        let icon_y1 = c.y + self.icon_top + icon_h + 2.0;

        let is_video = self
            .by_id
            .get(id)
            .and_then(|&i| self.items.get(i))
            .is_some_and(|it| {
                !it.is_dir
                    && it.launcher.is_none()
                    && it
                        .path
                        .as_deref()
                        .and_then(|p| p.extension())
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| crate::icons::is_video_ext(&e.to_ascii_lowercase()))
            });
        // Wide image previews: exactly the drawn thumbnail (centered in the cell, bottom-aligned to
        // the icon baseline) plus a 1.5 lpx margin, so the empty corners above a 16:9 shot stay desktop.
        let thumb = self.image_thumb_sizes.get(id).copied();
        let (icon_w, icon_y0) = match thumb {
            Some((tw, th)) => ((tw + 3.0).min(fr.w), c.y + self.icon_top + icon_h - th - 1.5),
            None if is_video => (fr.w, icon_y0),
            None => ((icon_h + 6.0).min(fr.w), icon_y0),
        };
        let icon_x0 = c.x + (self.cw - icon_w) / 2.0;
        if lx >= icon_x0 && lx <= icon_x0 + icon_w && ly >= icon_y0 && ly <= icon_y1 {
            return true;
        }

        // Check tight label bounding box below the icon.
        let label_y0 = c.y + self.icon_top + icon_h;
        if ly < label_y0 || ly > fr.y + fr.h {
            return false;
        }
        let lpx = self.cfg.label_logical_px();
        let lines = self.lines_for(id, full, eng.as_deref_mut());
        let max_line_w = if let Some(te) = eng {
            let scale = self.scale;
            lines
                .iter()
                .map(|line| te.measure_width(line, lpx, scale, FontRole::UiRegular) as f64 / scale as f64)
                .fold(0.0_f64, f64::max)
        } else {
            // Reasonable width estimate when no TextEngine is supplied (e.g. headless unit tests).
            lines
                .iter()
                .map(|line| line.chars().count() as f64 * (lpx as f64 * 0.62))
                .fold(0.0_f64, f64::max)
        };
        let label_w = (max_line_w + 8.0).clamp(24.0, fr.w);
        let label_x0 = c.x + (self.cw - label_w) / 2.0;
        lx >= label_x0 && lx <= label_x0 + label_w
    }

    fn item_at(&mut self, lx: f64, ly: f64, mut eng: Option<&mut TextEngine>) -> Option<String> {
        if !self.cfg.show_icons {
            return None;
        }
        let full = self.full_ids();
        let order = self.live_order();
        let mut hit = None;
        for id in &order {
            if !full.contains(id) && self.item_contains(id, false, lx, ly, eng.as_deref_mut()) {
                hit = Some(id.clone());
            }
        }
        for id in &order {
            if full.contains(id) && self.item_contains(id, true, lx, ly, eng.as_deref_mut()) {
                hit = Some(id.clone());
            }
        }
        hit
    }

    fn drop_target_at(
        &mut self,
        lx: f64,
        ly: f64,
        dragged: &[String],
        eng: Option<&mut TextEngine>,
    ) -> Option<String> {
        let id = self.item_at(lx, ly, eng)?;
        if dragged.iter().any(|d| d == &id) {
            return None;
        }
        if id == "::trash" || id == "::home" {
            return Some(id);
        }
        let it = self.by_id.get(&id).and_then(|&i| self.items.get(i))?;
        if it.is_dir {
            return Some(id);
        }
        if let Some(ref l) = it.launcher {
            if !l.is_link && l.exec.is_some() {
                return Some(id);
            }
        }
        None
    }

    fn moved_ghost_positions(&self, drag: &DragState) -> Vec<(String, (f64, f64))> {
        let mut tmp = self.layout.clone();
        if self.cfg.auto_arrange {
            let (gx, gy) = self.grid_pos(drag.cur_x, drag.cur_y);
            let idx = tmp.index_at(gx - 0.5, gy - 0.5);
            tmp.reinsert(&drag.ids, idx);
            tmp.live
                .iter()
                .filter_map(|id| {
                    let np = tmp.pos.get(id).copied()?;
                    if Some(np) != self.layout.pos.get(id).copied() {
                        Some((id.clone(), np))
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            let dx = (drag.cur_x - drag.start_x) / self.cw;
            let dy = (drag.cur_y - drag.start_y) / self.ch;
            tmp.move_ids(&drag.ids, dx, dy, self.cfg.align_to_grid);
            drag.ids
                .iter()
                .filter_map(|id| tmp.pos.get(id).copied().map(|p| (id.clone(), p)))
                .collect()
        }
    }

    fn effective_wallpaper_image(&self) -> String {
        match self.cfg.effective_wp_mode() {
            "slideshow" => self
                .slideshow
                .current()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            "picture" => self.cfg.wp_image.clone(),
            _ => String::new(),
        }
    }

    /// The rubber band in device pixels, `None` while it has no area.
    fn lasso_px(&self) -> Option<PxRect> {
        let (sx, sy, cx, cy) = self.lasso?;
        let dpr = self.scale as f64;
        let r = PxRect::sized(
            (sx.min(cx) * dpr).round() as i32,
            (sy.min(cy) * dpr).round() as i32,
            ((cx - sx).abs() * dpr).round() as i32,
            ((cy - sy).abs() * dpr).round() as i32,
        );
        (!r.is_empty()).then_some(r)
    }

    /// Border width of the rubber band in device pixels.
    fn band_px(&self) -> i32 {
        self.scale.round().max(1.0) as i32
    }

    /// Move the rubber band's loose corner and select what it touches.
    fn move_lasso(&mut self, lx: f64, ly: f64, toggle: bool, mut eng: Option<&mut TextEngine>) {
        let Some((sx, sy, _, _)) = self.lasso else {
            return;
        };
        self.lasso = Some((sx, sy, lx, ly));
        let band = RectF {
            x: sx.min(lx),
            y: sy.min(ly),
            w: (lx - sx).abs(),
            h: (ly - sy).abs(),
        };
        let mut hit_set = HashSet::new();
        for id in self.live_order() {
            if self.frame_rect(&id, false, None, eng.as_deref_mut()).intersects(&band) {
                hit_set.insert(id);
            }
        }
        self.selected = if toggle {
            self.lasso_base.symmetric_difference(&hit_set).cloned().collect()
        } else {
            self.lasso_base.union(&hit_set).cloned().collect()
        };
    }

    fn label_mode(&self) -> TextMode {
        if self.cfg.label_smooth {
            TextMode::Smooth
        } else {
            TextMode::HardPixel
        }
    }

    /// The pixels an item paints when selected or not, a few to spare. Much less than
    /// [`Self::paint_rect`], so neighbours seldom touch. The engine must be in [`Self::label_mode`].
    fn ink_rect(&mut self, id: &str, selected: bool, mut eng: Option<&mut TextEngine>) -> PxRect {
        // Beyond the frame: descenders and shadow. Beyond the text: bearings and shadow.
        const SPARE: i32 = 4;
        let dpr = self.scale as f64;
        let f = self.frame_rect(id, selected, None, eng.as_deref_mut());
        let mut r = PxRect {
            x0: (f.x * dpr).floor() as i32,
            y0: (f.y * dpr).floor() as i32,
            x1: ((f.x + f.w) * dpr).ceil() as i32,
            y1: ((f.y + f.h) * dpr).ceil() as i32 + SPARE,
        };
        let lines = self.lines_for(id, selected, eng.as_deref_mut());
        if let Some(e) = eng {
            let cell = self.cell_rect(id, None);
            let mid = (cell.x + cell.w * 0.5) * dpr;
            for line in &lines {
                let half = e.measure_width(line, self.cfg.label_logical_px(), self.scale, FontRole::UiRegular) as f64 / 2.0;
                r.x0 = r.x0.min((mid - half).floor() as i32 - SPARE);
                r.x1 = r.x1.max((mid + half).ceil() as i32 + SPARE);
            }
        }
        r
    }

    /// Every pixel an item can paint: cell, full label, frame and shadow.
    fn paint_rect(&mut self, id: &str, eng: Option<&mut TextEngine>) -> PxRect {
        let r = self.hit_rect(id, true, eng);
        let dpr = self.scale as f64;
        let pad = (8.0 * dpr).round() as i32;
        PxRect {
            x0: (r.x * dpr).floor() as i32 - pad,
            y0: (r.y * dpr).floor() as i32 - pad,
            x1: ((r.x + r.w) * dpr).ceil() as i32 + pad,
            y1: ((r.y + r.h) * dpr).ceil() as i32 + pad,
        }
    }

    /// Where the open inline rename box is and how its text is wrapped.
    fn rename_layout(&self, eng: Option<&mut TextEngine>) -> Option<RenameLayout> {
        let ren = self.rename.as_ref()?;
        let cell = self.cell_rect(&ren.item_id, None);
        let top = cell.y + self.icon_top + self.cfg.icon_size as f64 + 2.0;
        let dpr = self.scale as f64;
        let lpx = self.cfg.label_logical_px();
        let scale = self.scale;
        let mut eng = eng;
        let measure = |s: &str| match eng.as_deref_mut() {
            Some(e) => e.measure_width(s, lpx, scale, FontRole::UiRegular) as f64 / dpr,
            None => s.chars().count() as f64 * lpx as f64 * 0.55,
        };
        Some(compute_rename_layout(
            &ren.text,
            ren.cursor,
            &cell,
            top,
            &self.area,
            self.cfg.label_line_height,
            measure,
        ))
    }

    fn active_rename_box(&self, eng: Option<&mut TextEngine>) -> Option<RectF> {
        self.rename_layout(eng).map(|l| l.rect)
    }

    /// The item whose label is replaced by the inline rename box. No drawing pass may paint that label.
    fn editing_id(&self) -> Option<&str> {
        self.rename.as_ref().map(|r| r.item_id.as_str())
    }

    fn arrange(&mut self, by: Option<&str>, explicit_desc: Option<bool>) {
        let reason_key = by.unwrap_or(self.cfg.sort_by.as_str());
        self.snapshot(&format!("Before Sort by {reason_key}"), None);
        let prev_pos = self.layout.pos.clone();
        let prev_key = self.layout.key.clone();
        self.undo_arrange = Some(UndoArrange {
            pos: prev_pos.clone(),
            layout_key: prev_key.clone(),
        });
        self.undo.push(DesktopUndoAction::Arrange {
            pos: prev_pos,
            layout_key: prev_key,
        });
        if let Some(b) = by {
            let desc = match explicit_desc {
                Some(d) => d,
                None => {
                    if self.cfg.sort_by == b && self.arranged_by.as_deref() == Some(b) {
                        !self.cfg.sort_desc
                    } else {
                        false
                    }
                }
            };
            self.arranged_by = Some(b.to_string());
            self.cfg.sort_by = b.to_string();
            self.cfg.sort_desc = desc;
            persist_config_key("sort", json!([b, desc]));
        }
        let ordered = self.sorted_ids(&self.cfg.sort_by, self.cfg.sort_desc);
        if self.layout.arrange(&ordered) {
            let _ = self.store.save(&self.layout);
        }
    }

    /// Rename a plain desktop file/folder on disk and carry its grid spot, selection and an
    /// undo entry over to the new name. Returns true when the rename happened.
    fn apply_file_rename(&mut self, old_id: &str, old_p: &Path, new_p: &Path) -> bool {
        let Some(new_name) = new_p.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            return false;
        };
        if fs::rename(old_p, new_p).is_err() {
            return false;
        }
        self.undo.push(DesktopUndoAction::Rename {
            from: old_p.to_path_buf(),
            to: new_p.to_path_buf(),
        });
        self.layout.rename(old_id, &new_name);
        let _ = self.store.save(&self.layout);
        self.selected.clear();
        self.selected.insert(new_name.clone());
        self.current = Some(new_name);
        true
    }

    fn undo_last(&mut self) -> bool {
        let Some(act) = self.undo.done.pop() else {
            return self.undo_arrange();
        };
        match act {
            DesktopUndoAction::Delete { items } => {
                let mut restored = Vec::new();
                for (orig, trashed, info) in items {
                    if trashed.exists() {
                        if let Some(par) = orig.parent() {
                            let _ = fs::create_dir_all(par);
                        }
                        if move_path(&trashed, &orig).is_ok() {
                            let _ = fs::remove_file(&info);
                            restored.push(orig);
                        }
                    }
                }
                if !restored.is_empty() {
                    if restored.len() == 1 {
                        self.undo.undone.push(DesktopUndoAction::Create {
                            path: restored.remove(0),
                        });
                    }
                    self.rescan();
                    return true;
                }
                false
            }
            DesktopUndoAction::Create { path } => {
                if path.exists() {
                    if let Ok((trashed, info)) = move_to_trash_tracked(&path) {
                        self.undo.undone.push(DesktopUndoAction::Delete {
                            items: vec![(path, trashed, info)],
                        });
                        self.rescan();
                        return true;
                    }
                }
                false
            }
            DesktopUndoAction::Rename { from, to } => {
                if to.exists() && !from.exists() && fs::rename(&to, &from).is_ok() {
                    self.undo.undone.push(DesktopUndoAction::Rename { from, to });
                    self.rescan();
                    return true;
                }
                false
            }
            DesktopUndoAction::Arrange { pos, layout_key } => {
                if layout_key != self.layout.key {
                    return false;
                }
                let cur_pos = self.layout.pos.clone();
                if self.cfg.auto_arrange {
                    self.cfg.auto_arrange = false;
                    persist_config_key("auto_arrange", json!(false));
                }
                let live: Vec<String> = self.layout.live.clone();
                for id in live {
                    if let Some(&(gx, gy)) = pos.get(&id) {
                        self.layout.set_pos(&id, gx, gy);
                    }
                }
                self.layout.take_changed();
                let _ = self.store.save(&self.layout);
                self.undo.undone.push(DesktopUndoAction::Arrange {
                    pos: cur_pos,
                    layout_key,
                });
                true
            }
        }
    }

    fn redo_last(&mut self) -> bool {
        let Some(act) = self.undo.undone.pop() else {
            return false;
        };
        match act {
            DesktopUndoAction::Delete { items } => {
                let mut restored = Vec::new();
                for (orig, trashed, info) in items {
                    if trashed.exists() && move_path(&trashed, &orig).is_ok() {
                        let _ = fs::remove_file(&info);
                        restored.push(orig);
                    }
                }
                if let Some(p) = restored.into_iter().next() {
                    self.undo.done.push(DesktopUndoAction::Create { path: p });
                    self.rescan();
                    return true;
                }
                false
            }
            DesktopUndoAction::Create { path } => {
                if path.exists() {
                    if let Ok((trashed, info)) = move_to_trash_tracked(&path) {
                        self.undo.done.push(DesktopUndoAction::Delete {
                            items: vec![(path, trashed, info)],
                        });
                        self.rescan();
                        return true;
                    }
                }
                false
            }
            DesktopUndoAction::Rename { from, to } => {
                if from.exists() && !to.exists() && fs::rename(&from, &to).is_ok() {
                    self.undo.done.push(DesktopUndoAction::Rename { from, to });
                    self.rescan();
                    return true;
                }
                false
            }
            DesktopUndoAction::Arrange { pos, layout_key } => {
                if layout_key != self.layout.key {
                    return false;
                }
                let cur_pos = self.layout.pos.clone();
                let live: Vec<String> = self.layout.live.clone();
                for id in live {
                    if let Some(&(gx, gy)) = pos.get(&id) {
                        self.layout.set_pos(&id, gx, gy);
                    }
                }
                self.layout.take_changed();
                let _ = self.store.save(&self.layout);
                self.undo.done.push(DesktopUndoAction::Arrange {
                    pos: cur_pos,
                    layout_key,
                });
                true
            }
        }
    }

    fn undo_arrange(&mut self) -> bool {
        let Some(u) = self.undo_arrange.take() else {
            return false;
        };
        if u.layout_key != self.layout.key {
            return false;
        }
        if self.cfg.auto_arrange {
            self.cfg.auto_arrange = false;
            persist_config_key("auto_arrange", json!(false));
        }
        let live: Vec<String> = self.layout.live.clone();
        for id in live {
            if let Some(&(gx, gy)) = u.pos.get(&id) {
                self.layout.set_pos(&id, gx, gy);
            }
        }
        self.layout.take_changed();
        let _ = self.store.save(&self.layout);
        true
    }

    fn navigate(&mut self, key: u32, ctrl: bool, shift: bool) {
        let order = self.live_order();
        if order.is_empty() {
            return;
        }
        let cur = self.current.clone();
        let target: Option<String> =
            if cur.as_deref().is_none_or(|c| !self.by_id.contains_key(c)) || key == XK_HOME {
                order.first().cloned()
            } else if key == XK_END {
            order.last().cloned()
        } else {
            let cur_id = cur.as_ref().unwrap();
            let (cx, cy) = self.layout.pos.get(cur_id).copied().unwrap_or((0.0, 0.0));
            let mut best: Option<(f64, String)> = None;
            for id in &order {
                if id == cur_id {
                    continue;
                }
                let (x, y) = self.layout.pos.get(id).copied().unwrap_or((0.0, 0.0));
                let (dx, dy) = (x - cx, y - cy);
                let (along, across) = match key {
                    XK_RIGHT => (dx, dy.abs()),
                    XK_LEFT => (-dx, dy.abs()),
                    XK_DOWN => (dy, dx.abs()),
                    XK_UP => (-dy, dx.abs()),
                    _ => continue,
                };
                if along <= 0.01 || across > along + 0.5 {
                    continue;
                }
                let score = if across > 0.01 {
                    along + across * 3.0
                } else {
                    along
                };
                if best.as_ref().is_none_or(|b| score < b.0) {
                    best = Some((score, id.clone()));
                }
            }
            best.map(|b| b.1)
        };

        let Some(tgt) = target else {
            return;
        };
        self.kbd_focus = true;
        self.pending_slow_rename = None;
        if shift {
            let anchor = self
                .anchor
                .clone()
                .filter(|a| self.by_id.contains_key(a))
                .or_else(|| cur.filter(|c| self.by_id.contains_key(c)))
                .unwrap_or_else(|| tgt.clone());
            self.anchor = Some(anchor.clone());
            let ra = self.cell_rect(&anchor, None);
            let rb = self.cell_rect(&tgt, None);
            let box_r = ra.united(&rb);
            self.selected.clear();
            for id in &order {
                let (cx, cy) = self.cell_rect(id, None).center();
                if box_r.contains(cx, cy) {
                    self.selected.insert(id.clone());
                }
            }
            self.current = Some(tgt);
        } else if ctrl {
            self.current = Some(tgt);
        } else {
            self.selected.clear();
            self.selected.insert(tgt.clone());
            self.current = Some(tgt.clone());
            self.anchor = Some(tgt);
        }
    }

    fn type_ahead(&mut self, ch: char) {
        let now = Instant::now();
        if now.duration_since(self.typed_at) > Duration::from_secs(1) {
            self.typed.clear();
        }
        self.typed_at = now;
        let order = self.live_order();
        if order.is_empty() {
            return;
        }
        let start = self
            .current
            .as_ref()
            .and_then(|c| order.iter().position(|id| id == c))
            .map(|i| i as isize)
            .unwrap_or(-1);
        for lc in ch.to_lowercase() {
            self.typed.push(lc);
        }
        let chars: Vec<char> = self.typed.chars().collect();
        let all_same = chars.len() > 1 && chars.iter().all(|&c| c == chars[0]);
        let (probe, begin): (String, usize) = if all_same {
            (chars[0].to_string(), (start + 1).max(0) as usize)
        } else {
            (self.typed.clone(), start.max(0) as usize)
        };
        for n in 0..order.len() {
            let id = &order[(begin + n) % order.len()];
            if let Some(&idx) = self.by_id.get(id) {
                if self.items[idx].label.to_lowercase().starts_with(&probe) {
                    self.kbd_focus = true;
                    self.selected.clear();
                    self.selected.insert(id.clone());
                    self.current = Some(id.clone());
                    self.anchor = Some(id.clone());
                    return;
                }
            }
        }
    }

    fn status_items_json(&mut self, mut eng: Option<&mut TextEngine>) -> Value {
        let dpr = self.scale as f64;
        let full = self.full_ids();
        let order = self.live_order();
        let mut arr = Vec::with_capacity(order.len());
        for id in order {
            let Some(&idx) = self.by_id.get(&id) else {
                continue;
            };
            let is_sel = self.selected.contains(&id);
            let is_full = full.contains(&id);
            let lines = self.lines_for(&id, is_full, eng.as_deref_mut());
            let ic = self.icon_rect(&id, None);
            let (cx, cy) = ic.center();
            let fr = self.frame_rect(&id, is_full, None, eng.as_deref_mut());
            let pos = self.layout.pos.get(&id).copied().unwrap_or((0.0, 0.0));
            let it = &self.items[idx];
            arr.push(json!({
                "id": it.id,
                "label": it.label,
                "cell": [pos.0, pos.1],
                "x": (cx * dpr).round() as i32,
                "y": (cy * dpr).round() as i32,
                "frame": [
                    (fr.x * dpr).round() as i32,
                    (fr.y * dpr).round() as i32,
                    (fr.w * dpr).round() as i32,
                    (fr.h * dpr).round() as i32,
                ],
                "label_y": ((fr.y + fr.h - 6.0) * dpr).round() as i32,
                "lines": lines,
                "selected": is_sel,
                "dir": it.is_dir,
                "launcher": it.launcher.is_some(),
            }));
        }
        Value::Array(arr)
    }
}

// ---------------------------------------------------------------------------
// Desktop Icon + Overlay Rendering
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_single_item(
    surface: &mut ShmSurface,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    id: &str,
    selected: bool,
    hot: bool,
    drop_hot: bool,
    editing: bool,
    override_pos: Option<(f64, f64)>,
    ghost: bool,
    full: bool,
) {
    let Some(&idx) = st.by_id.get(id) else {
        return;
    };
    let scale = st.scale;
    let dpr = scale as f64;
    let to_px = |v: f64| (v * dpr).round() as i32;
    let border_t = scale.round().max(1.0) as i32;

    let lines = st.lines_for(id, full && !ghost, eng.as_mut());
    let mut fr = st.frame_rect(id, full && !ghost, override_pos, eng.as_mut());
    let ic = st.icon_rect(id, override_pos);
    let cell = st.cell_rect(id, override_pos);
    if editing {
        // The rename box stands in for the label: only the icon keeps its highlight.
        fr.h = ic.y + ic.h + 2.0 - fr.y;
    }

    if !ghost && (selected || hot || drop_hot) {
        let (fill, edge) = if selected || drop_hot {
            if !st.window_active && !drop_hot {
                (DIM_FILL, DIM_EDGE)
            } else if hot || drop_hot {
                (SELHOT_FILL, SELHOT_EDGE)
            } else {
                (SEL_FILL, SEL_EDGE)
            }
        } else {
            (HOT_FILL, HOT_EDGE)
        };
        let fx = to_px(fr.x);
        let fy = to_px(fr.y);
        let fw = to_px(fr.w);
        let fh = to_px(fr.h);
        blend_fill(surface, fx, fy, fw, fh, fill.0, fill.1);
        blend_stroke_rect(surface, fx, fy, fw, fh, border_t, edge.0, edge.1);
    }

    let it = st.items[idx].clone();
    let faded = ghost
        || it.is_hidden
        || it
            .path
            .as_ref()
            .is_some_and(|p| st.cut_paths.contains(p));
    let opacity: u8 = if faded { 128 } else { 255 };

    let ix = to_px(ic.x);
    let iy = to_px(ic.y);
    let isz = to_px(ic.w).max(16);
    let special_id = if it.is_special {
        Some(it.id.as_str())
    } else {
        None
    };
    let trusted_launcher = it.launcher.as_ref().is_some_and(|l| l.trusted);
    let l_icon = it
        .launcher
        .as_ref()
        .filter(|l| l.trusted)
        .and_then(|l| l.icon.as_deref());
    let l_link = it
        .launcher
        .as_ref()
        .is_some_and(|l| l.trusted && l.is_link);
    let exp_dir = st.explorer_icons.as_deref();
    // A video preview is a widescreen filmstrip spanning the whole cell (minus a hair of
    // padding), centered over the icon area; other icons stay in the square icon box.
    let video_strip_w = filmstrip::strip_width_for_cell(to_px(cell.w).max(0) as u32, isz as u32, scale);
    // A raster image preview fits the wide `image_thumb_box` (aspect kept, uncropped), centered
    // horizontally in the cell and bottom-aligned to the icon baseline, with a hairline frame.
    let image_thumb = if st.cfg.thumbnails && special_id.is_none() && !it.is_dir && it.launcher.is_none() {
        it.path.as_deref().and_then(|p| {
            let (bw, bh) = image_thumb_box(to_px(cell.w).max(0) as u32, isz as u32);
            load_image_thumb(p, bw, bh)
        })
    } else {
        None
    };
    let image_thumb_drawn = image_thumb.is_some();
    if let Some(thumb) = image_thumb {
        let (tw, th) = (thumb.w as i32, thumb.h as i32);
        let tx = to_px(cell.x) + (to_px(cell.w) - tw) / 2;
        let ty = iy + isz - th;
        blit_image_thumb_framed(surface, tx, ty, &thumb, opacity);
        st.image_thumb_sizes.insert(id.to_string(), (tw as f64 / dpr, th as f64 / dpr));
    } else if let Some(pix) = load_desktop_icon_ex(
        icon_loader,
        exp_dir,
        &st.folder_style,
        st.trash_full,
        st.cfg.thumbnails,
        special_id,
        it.is_dir,
        l_icon,
        l_link,
        it.path.as_deref(),
        isz as u32,
        Some(video_strip_w),
    ) {
        blit_icon_centered_alpha(surface, ix, iy, isz, pix, opacity);
    } else {
        draw_fallback_glyph(
            surface,
            special_id,
            it.is_dir,
            trusted_launcher,
            ix,
            iy,
            isz,
        );
    }

    if !image_thumb_drawn {
        st.image_thumb_sizes.remove(id);
    }

    if it.arrow && st.cfg.shortcut_arrow {
        draw_shortcut_arrow(surface, ix, iy, isz, opacity);
    }

    if !editing {
        if let Some(e) = eng.as_mut() {
            let lpx = st.cfg.label_logical_px();
            let base = cell.y + st.icon_top + st.cfg.icon_size as f64 + LABEL_BASE;
            let cell_x_px = cell.x * dpr;
            let cell_w_px = st.cw * dpr;
            let clip_x = (to_px(fr.x) + to_px(fr.w) - border_t).max(to_px(fr.x) + 1);
            let fg_alpha = if ghost { 140 } else { 255 };
            let shadow = st.cfg.label_shadow && !ghost;
            for (n, line) in lines.iter().enumerate() {
                let tw = e.measure_width(line, lpx, scale, FontRole::UiRegular);
                let tx = (cell_x_px + (cell_w_px - tw as f64) * 0.5).round() as i32;
                let ty = ((base + n as f64 * st.cfg.label_line_height) * dpr).round() as i32;
                st.label_scratch.draw_shadowed_line(
                    surface,
                    e,
                    tx,
                    ty,
                    clip_x,
                    line,
                    lpx,
                    scale,
                    shadow,
                    (255, 255, 255),
                    fg_alpha,
                );
            }
        }
    }

    if st.kbd_focus
        && st.window_active
        && !ghost
        && st.current.as_deref() == Some(id)
    {
        draw_dotted_focus_rect(surface, to_px(fr.x), to_px(fr.y), to_px(fr.w), to_px(fr.h), scale);
    }
}

fn draw_desktop_base_icons(
    surface: &mut ShmSurface,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    shell_text_mode: TextMode,
    include_hover: bool,
    only: Option<&HashSet<String>>,
) {
    if !st.cfg.show_icons {
        return;
    }
    if let Some(e) = eng.as_mut() {
        e.set_mode(st.label_mode());
    }

    let full_set = st.full_ids();
    let mut order = st.live_order();
    if let Some(only) = only {
        order.retain(|id| only.contains(id));
    }
    let editing_id = st.editing_id().map(str::to_string);
    let mut late = Vec::new();

    for id in &order {
        if full_set.contains(id) {
            late.push(id.clone());
            continue;
        }
        // Selected items of a multi-selection keep their highlight even with a short label.
        let sel = st.selected.contains(id);
        let hot = include_hover && st.hover.as_deref() == Some(id.as_str());
        let drop_hot = include_hover && st.drop_hot.as_deref() == Some(id.as_str());
        let editing = editing_id.as_deref() == Some(id.as_str());
        draw_single_item(
            surface,
            st,
            eng,
            icon_loader,
            id,
            sel,
            hot,
            drop_hot,
            editing,
            None,
            false,
            false,
        );
    }

    for id in &late {
        let sel = st.selected.contains(id);
        let hot = include_hover && st.hover.as_deref() == Some(id.as_str());
        let drop_hot = include_hover && st.drop_hot.as_deref() == Some(id.as_str());
        let editing = editing_id.as_deref() == Some(id.as_str());
        draw_single_item(
            surface,
            st,
            eng,
            icon_loader,
            id,
            sel,
            hot,
            drop_hot,
            editing,
            None,
            false,
            true,
        );
    }

    if let Some(e) = eng.as_mut() {
        e.set_mode(shell_text_mode);
    }
}

fn draw_desktop_dynamic_overlay(
    surface: &mut ShmSurface,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    shell_text_mode: TextMode,
    draw_hover_frames: bool,
) {
    if !st.cfg.show_icons {
        return;
    }
    if let Some(e) = eng.as_mut() {
        e.set_mode(st.label_mode());
    }

    if draw_hover_frames {
        let dpr = st.scale as f64;
        let to_px = |v: f64| (v * dpr).round() as i32;
        let border_t = st.scale.round().max(1.0) as i32;
        let full_set = st.full_ids();
        let mut draw_hot_frame = |id: &str, drop_hot: bool, st: &mut DesktopState, eng: &mut Option<TextEngine>| {
            if !st.by_id.contains_key(id) {
                return;
            }
            let sel = st.selected.contains(id);
            let full = full_set.contains(id);
            let fr = st.frame_rect(id, full, None, eng.as_mut());
            let (fill, edge) = if sel || drop_hot {
                (SELHOT_FILL, SELHOT_EDGE)
            } else {
                (HOT_FILL, HOT_EDGE)
            };
            let fx = to_px(fr.x);
            let fy = to_px(fr.y);
            let fw = to_px(fr.w);
            let fh = to_px(fr.h);
            blend_fill(surface, fx, fy, fw, fh, fill.0, fill.1);
            blend_stroke_rect(surface, fx, fy, fw, fh, border_t, edge.0, edge.1);
        };
        if let Some(hid) = st.hover.clone() {
            draw_hot_frame(&hid, false, st, eng);
        }
        if let Some(did) = st.drop_hot.clone() {
            draw_hot_frame(&did, true, st, eng);
        }
    }

    // Drag ghost preview at target snapped grid cell (only when over desktop, not external windows)!
    if let Some(drag) = st.drag.clone() {
        if drag.active && !drag.over_external && st.drop_hot.is_none() {
            let ghosts = st.moved_ghost_positions(&drag);
            for (gid, gpos) in ghosts {
                draw_single_item(
                    surface,
                    st,
                    eng,
                    icon_loader,
                    &gid,
                    false,
                    false,
                    false,
                    false,
                    Some(gpos),
                    true,
                    false,
                );
            }
        }
    }

    // Inline F2 rename editor box
    if let Some(e) = eng.as_mut() {
        e.set_mode(shell_text_mode);
    }
    if let (Some(ren), Some(lay), Some(e)) =
        (st.rename.clone(), st.rename_layout(eng.as_mut()), eng.as_mut())
    {
        draw_rename_box(surface, st, e, &ren, &lay);
    }

    // Marquee rubber-band selection rectangle
    if let Some(r) = st.lasso_px() {
        lasso::draw_band(surface, r, st.band_px(), r);
    }

    if let Some(e) = eng.as_mut() {
        e.set_mode(shell_text_mode);
    }
}

fn draw_rename_box(
    surface: &mut ShmSurface,
    st: &DesktopState,
    e: &mut TextEngine,
    ren: &InlineRename,
    lay: &RenameLayout,
) {
    let th = theme::current_theme();
    let light = th.apps_mode == ThemeMode::Light;
    let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
    let edit_bg = if light { (255, 255, 255) } else { (32, 32, 32) };
    let edit_fg = if light { (0, 0, 0) } else { (255, 255, 255) };
    let dpr = st.scale as f64;
    let px = |v: f64| (v * dpr).round() as i32;
    let (bx, by, bw, bh) = (px(lay.rect.x), px(lay.rect.y), px(lay.rect.w), px(lay.rect.h));
    let t = st.scale.round().max(1.0) as i32;
    surface.fill_rect(bx, by, bw, bh, edit_bg);
    surface.stroke_rect(bx, by, bw, bh, t, accent);

    let lpx = st.cfg.label_logical_px();
    let scale = st.scale;
    let (asc, desc, _) = e.line_metrics(lpx, scale, FontRole::UiRegular);
    let chars: Vec<char> = ren.text.chars().collect();
    let part = |a: usize, b: usize| chars[a..b].iter().collect::<String>();
    let (sa, sb) = ren.sel_range();
    let caret_line = rename_caret_line(&lay.lines, ren.cursor);
    let right = bx + bw - t;
    for (n, &(a, b)) in lay.lines.iter().enumerate() {
        let y0 = by + px(RENAME_VPAD * 0.5 + n as f64 * lay.line_h);
        let y1 = by + px(RENAME_VPAD * 0.5 + (n + 1) as f64 * lay.line_h);
        let baseline = y0 + (y1 - y0 + asc - desc) / 2;
        let line_w = e.measure_width(part(a, b).trim_end(), lpx, scale, FontRole::UiRegular);
        let tx = bx + ((bw - line_w) / 2).max(t);

        // Before, inside and after the selection, each in its own colour.
        let (ia, ib) = (sa.clamp(a, b), sb.clamp(a, b));
        let mut x = tx;
        for (from, to, selected) in [(a, ia, false), (ia, ib, true), (ib, b, false)] {
            if from == to {
                continue;
            }
            let s = part(from, to);
            let w = e.measure_width(&s, lpx, scale, FontRole::UiRegular);
            if selected {
                surface.fill_rect(x, y0, w.min(right - x), y1 - y0, accent);
            }
            let fg = if selected { (255, 255, 255) } else { edit_fg };
            surface.draw_text(e, x, baseline, right, &s, lpx, scale, FontRole::UiRegular, fg);
            x += w;
        }
        if n == caret_line {
            let to = ren.cursor.clamp(a, b);
            let cx = tx + e.measure_width(&part(a, to), lpx, scale, FontRole::UiRegular);
            surface.fill_rect(cx.min(right - t).max(bx + t), y0, t, y1 - y0, edit_fg);
        }
    }
}

/// Copy the changed parts of the surface to the window and wait until the server has read them.
fn present_dirty(
    conn: &RustConnection,
    surface: &ShmSurface,
    win: Window,
    gc: u32,
    depth: u8,
    rects: &[PxRect],
) {
    if surface.uses_shm() {
        for r in rects {
            let _ = surface.present_rect(conn, win, gc, depth, r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0);
        }
        let _ = conn.sync();
    } else if !rects.is_empty() {
        let _ = surface.present(conn, win, gc, depth);
        let _ = conn.flush();
    }
}

fn draw_desktop_overlay(
    surface: &mut ShmSurface,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    shell_text_mode: TextMode,
) {
    draw_desktop_base_icons(surface, st, eng, icon_loader, shell_text_mode, true, None);
    draw_desktop_dynamic_overlay(surface, st, eng, icon_loader, shell_text_mode, false);
}

/// The hue-shift source pixels, taken ONLY from a clean wallpaper: a solid-colour desktop is
/// built straight from its colour, a picture / slideshow is rendered fresh into `surface` first.
/// Never reads pixels that may already carry desktop icons: a cache scraped from such a surface
/// stamped the icons back (hue-rotated) after the user hid them. `surface` is left holding the
/// clean wallpaper; every caller repaints the whole frame afterwards.
fn clean_hue_cache(
    surface: &mut ShmSurface,
    wp_mode: &str,
    wp_image: &str,
    wp_style: &str,
    wp_color: (u8, u8, u8),
    scr_w: u32,
    scr_h: u32,
) -> Option<HueBboxCache> {
    if wp_mode == "color" {
        return Some(HueBboxCache::from_solid(scr_w, scr_h, wp_color));
    }
    let _ = render_wallpaper_into_surface(surface, wp_mode, wp_image, wp_style, wp_color);
    hue_cache_from_clean_surface(surface, wp_mode, wp_color, scr_w, scr_h)
}

/// `clean_hue_cache` for a `surface` that holds ONLY the freshly rendered wallpaper (no icons).
fn hue_cache_from_clean_surface(
    surface: &ShmSurface,
    wp_mode: &str,
    wp_color: (u8, u8, u8),
    scr_w: u32,
    scr_h: u32,
) -> Option<HueBboxCache> {
    if wp_mode == "color" {
        return Some(HueBboxCache::from_solid(scr_w, scr_h, wp_color));
    }
    HueBboxCache::extract_from_bgra(surface.pixels(), scr_w, scr_h).or_else(|| {
        // Near-black picture: one solid colour, so the cache is never rebuilt every tick.
        let p = surface.pixels();
        let px = if p.len() >= 3 { (p[2], p[1], p[0]) } else { wp_color };
        Some(HueBboxCache::from_solid(scr_w, scr_h, px))
    })
}

/// One hue-shift wallpaper frame with NO icons on it: the caller draws the overlay (if icons
/// are shown) on top afterwards.
fn paint_hue_frame(
    surface: &mut ShmSurface,
    hc: &HueBboxCache,
    _wp_color: (u8, u8, u8),
    scr_w: u32,
    scr_h: u32,
    deg: f64,
) {
    let fills_screen = hc.x0 == 0 && hc.y0 == 0 && hc.w == scr_w && hc.h == scr_h;
    if !fills_screen {
        // `HueBboxCache::extract_from_bgra` only skips near-black pixels (`R|G|B < 8`, e.g. dark
        // regions of wallpapers like Crimson Chevron). Clearing the skipped margin to `wp_color`
        // painted a giant blue/solid rectangle over the dark half of the wallpaper!
        surface.clear((0, 0, 0));
    }
    hc.apply_hue_to_bgra(surface.pixels_mut(), scr_w, deg);
}

// ---------------------------------------------------------------------------
// Context Menus (1:1 with Python `menus.py` + Live Wallpapers Phase 2)
// ---------------------------------------------------------------------------

const PAGE_DISPLAY_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32"><g fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="butt" stroke-linejoin="miter"><rect x="3.2" y="6.2" width="25.6" height="16.4"/><line x1="16.0" y1="22.6" x2="16.0" y2="26.2"/><line x1="10.4" y1="26.2" x2="21.6" y2="26.2"/></g></svg>"##;

const SETTINGS_PERSONALISATION_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32"><g fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="butt" stroke-linejoin="miter"><polyline points="17.0,9.4 3.0,9.4 3.0,22.2 22.4,22.2 22.4,16.8"/><line x1="3.0" y1="19.2" x2="22.4" y2="19.2" stroke-width="1.15"/><line x1="12.6" y1="22.2" x2="12.6" y2="26.0"/><line x1="8.0" y1="26.0" x2="17.2" y2="26.0"/><polygon points="27.4,4.6 29.0,6.2 20.6,14.6 19.0,13.0"/><polygon points="19.0,13.0 20.6,14.6 17.6,17.2 15.0,18.0 16.0,15.6"/></g></svg>"##;

fn build_desktop_empty_menu_raw(
    st: &DesktopState,
    has_clip: bool,
    _live_scene: &LiveScene,
    has_gpu_tool: bool,
) -> Vec<MenuItem> {
    let mut view_sub = vec![
        MenuItem::action("view_large", i18n::tr("Large icons")).with_mark(if st.cfg.icon_size == 96 {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("view_medium", i18n::tr("Medium icons")).with_mark(if st.cfg.icon_size == 48 {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("view_small", i18n::tr("Small icons")).with_mark(if st.cfg.icon_size == 32 {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::Separator,
        MenuItem::action("auto_arrange", i18n::tr("Auto arrange icons")).with_mark(if st.cfg.auto_arrange {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::action("align_grid", i18n::tr("Align icons to grid")).with_mark(if st.cfg.align_to_grid {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::Separator,
        MenuItem::action("toggle_icons", i18n::tr("Show desktop icons")).with_mark(if st.cfg.show_icons {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::Separator,
        MenuItem::action("save_layout", i18n::tr("Save icon layout...")),
    ];
    let snaps = snapshots::list_snapshots(&config_dir());
    let mut restore_sub: Vec<MenuItem> = Vec::new();
    for snap in snaps.iter().take(10) {
        if let Some(fname) = snap.path.file_name().and_then(|s| s.to_str()) {
            restore_sub.push(MenuItem::action(
                format!("restore_layout:{fname}"),
                snapshots::menu_label(snap),
            ));
        }
    }
    if !restore_sub.is_empty() {
        restore_sub.push(MenuItem::Separator);
    }
    restore_sub.push(MenuItem::action("restore_layout_more", i18n::tr("More...")));
    view_sub.push(MenuItem::submenu(i18n::tr("Restore icon layout"), restore_sub));
    if st.undo_arrange.is_some() {
        view_sub.push(MenuItem::action("undo_arrange", i18n::tr("Undo arrange")).with_shortcut("Ctrl+Z"));
    }

    let sb = st.cfg.sort_by.as_str();
    let sort_sub = vec![
        MenuItem::action("sort_name", i18n::tr("Name")).with_mark(if sb == "name" {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("sort_size", i18n::tr("Size")).with_mark(if sb == "size" {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("sort_type", i18n::tr("Item type")).with_mark(if sb == "type" {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
        MenuItem::action("sort_date", i18n::tr("Date modified")).with_mark(if sb == "date" {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
    ];

    let can_undo = !st.undo.done.is_empty() || st.undo_arrange.is_some();
    let undo_label = if !st.undo.done.is_empty() {
        st.undo.undo_label()
    } else if st.undo_arrange.is_some() {
        i18n::tr("Undo Arrange").to_string()
    } else {
        i18n::tr("Undo").to_string()
    };
    let can_redo = !st.undo.undone.is_empty();
    let redo_label = st.undo.redo_label();

    let accent = theme::current_theme().accent;

    let mut out = vec![
        MenuItem::submenu(i18n::tr("View"), view_sub),
        MenuItem::submenu(i18n::tr("Sort by"), sort_sub),
        MenuItem::action("refresh", i18n::tr("Refresh")),
        MenuItem::Separator,
        MenuItem::action("paste", i18n::tr("Paste"))
            .with_shortcut("Ctrl+V")
            .with_enabled(has_clip),
        MenuItem::action("paste_shortcut", i18n::tr("Paste shortcut")).with_enabled(has_clip),
        MenuItem::Separator,
        MenuItem::action("undo", undo_label)
            .with_shortcut("Ctrl+Z")
            .with_enabled(can_undo),
        MenuItem::action("redo", redo_label)
            .with_shortcut("Ctrl+Y")
            .with_enabled(can_redo),
        MenuItem::Separator,
        MenuItem::action("terminal", i18n::tr("Open in Terminal")),
        MenuItem::action("arrange_menu", i18n::tr(menu_order::TOOL_ARRANGE)),
    ];
    // GPU block: the vendor driver tool (only when installed) plus the
    // vendor-neutral GPU Tuning page, so every GPU gets a one-click entry.
    out.push(MenuItem::Separator);
    if has_gpu_tool {
        out.push(
            MenuItem::action("gpu_driver_settings", i18n::tr("Graphics Driver Settings"))
                .with_icon("nvidia-settings"),
        );
    }
    out.push(
        MenuItem::action("gpu_tuning", i18n::tr("GPU Tuning"))
            .with_icon(resolve_desktop_menu_icon_tinted("page-advanced-display", &accent)),
    );
    out.push(MenuItem::Separator);
    let mut new_sub = vec![
        MenuItem::action("new_folder", i18n::tr("Folder")).with_icon("folder"),
        MenuItem::action("new_shortcut", i18n::tr("Shortcut")).with_icon("application-x-executable"),
        MenuItem::Separator,
        MenuItem::action("new_text", i18n::tr("Text Document")).with_icon("nfua-notepad"),
    ];
    if let Some(tdir) = templates_dir() {
        for tpl in list_template_files(&tdir) {
            if let Some(fname) = tpl.file_name().and_then(|n| n.to_str()) {
                let stem = tpl
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(fname);
                new_sub.push(
                    MenuItem::action(format!("new_template:{fname}"), stem)
                        .with_icon("text-x-generic"),
                );
            }
        }
    }
    out.push(MenuItem::submenu(i18n::tr("New"), new_sub));
    out.push(MenuItem::Separator);
    if st.cfg.effective_wp_mode() == "slideshow" && !st.slideshow.list.is_empty() {
        out.push(MenuItem::action("next_bg", i18n::tr("Next desktop background")));
    }
    out.push(
        MenuItem::action("display", i18n::tr("Display settings"))
            .with_icon(resolve_desktop_menu_icon_tinted("page-display", &accent)),
    );
    out.push(
        MenuItem::action("personalize", i18n::t(MsgKey::Personalize))
            .with_icon(resolve_desktop_menu_icon_tinted("settings-personalisation", &accent)),
    );
    out
}

/// Program + arguments the desktop's "GPU Tuning" entry launches.
const GPU_TUNING_LAUNCH: (&str, &[&str]) = ("nfua-settings", &["--page", "gpu-tuning"]);

fn build_desktop_empty_menu_opts(
    st: &DesktopState,
    has_clip: bool,
    live_scene: &LiveScene,
    has_gpu_tool: bool,
    show_tools: bool,
) -> Vec<MenuItem> {
    let raw = build_desktop_empty_menu_raw(st, has_clip, live_scene, has_gpu_tool);
    menu_order::apply_menu_order(
        raw,
        st.menu_custom.order_for("desktop"),
        st.menu_custom.hidden_for("desktop"),
        show_tools,
    )
}

fn build_desktop_empty_menu(st: &DesktopState, has_clip: bool, live_scene: &LiveScene) -> Vec<MenuItem> {
    build_desktop_empty_menu_opts(st, has_clip, live_scene, find_gpu_driver_settings().is_some(), false)
}

/// Background the desktop's context menu is drawn on (same rule as the common menu renderer).
fn desktop_menu_bg() -> (u8, u8, u8) {
    let th = theme::current_theme();
    let light = th.apps_mode == ThemeMode::Light;
    let modern = theme::ui_style()
        .is_modern()
        .then(|| ModernTokens::from_mode_accent(light, &th.accent));
    desktop_menu_bg_for(modern.as_ref(), light)
}

/// Menu surface for the given look: the Titanium Neon card in Modern, the flat
/// Classic menu grey otherwise (mirrors `context_menu::render_menu_into_themed`).
fn desktop_menu_bg_for(modern: Option<&ModernTokens>, light: bool) -> (u8, u8, u8) {
    match modern {
        Some(tok) => tok.card,
        None if light => (242, 242, 242),
        None => (43, 43, 43),
    }
}

/// Accent as `#rrggbb` for a menu icon, lifted or darkened when it would blend into `menu_bg`.
fn visible_menu_tint(accent_hex: &str, menu_bg: (u8, u8, u8)) -> String {
    let accent = theme::hex_to_rgb(accent_hex)
        .or_else(|| theme::hex_to_rgb(theme::DEFAULT_ACCENT))
        .unwrap_or((0, 120, 215));
    let (r, g, b) = theme::ensure_visible_on_bg(accent, menu_bg, 3.5);
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn resolve_desktop_menu_icon_tinted(stem: &str, accent_hex: &str) -> String {
    let norm = visible_menu_tint(accent_hex, desktop_menu_bg());
    let fname = format!("{stem}.svg");
    for cand in [
        paths::xdg_base(XdgKind::Data).join("nfua/desktop/assets/menu").join(&fname),
        PathBuf::from("/usr/share/nfua/desktop/assets/menu").join(&fname),
        PathBuf::from("/usr/local/share/nfua/desktop/assets/menu").join(&fname),
    ] {
        if cand.is_file() {
            if let Some(s) = cand.to_str() {
                return format!("tinted:{norm}:{s}");
            }
        }
    }
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().take(5) {
            let p = anc.join("nfua-desktop/assets/menu").join(&fname);
            if p.is_file() {
                if let Some(s) = p.to_str() {
                    return format!("tinted:{norm}:{s}");
                }
            }
        }
    }
    let inline = match stem {
        "page-display" | "page-advanced-display" => PAGE_DISPLAY_SVG,
        _ => SETTINGS_PERSONALISATION_SVG,
    };
    format!("tinted:{norm}:{inline}")
}

fn selected_regular_items<'a>(st: &'a DesktopState, it: &'a DesktopItem) -> Vec<&'a DesktopItem> {
    let mut out: Vec<&'a DesktopItem> = st
        .live_order()
        .into_iter()
        .filter(|id| !id.starts_with("::") && st.selected.contains(id))
        .filter_map(|id| st.by_id.get(&id).and_then(|&i| st.items.get(i)))
        .collect();
    if out.is_empty() && !it.is_special {
        out.push(it);
    }
    out
}

fn build_desktop_item_menu_raw(
    st: &DesktopState,
    it: &DesktopItem,
    has_clip: bool,
    light_menu: bool,
) -> Vec<MenuItem> {
    let glyph = |name: &str| item_ops::menu_glyph(name, light_menu);

    if it.is_special {
        let lbl_open = i18n::tr("Open");
        let lbl_del = i18n::tr("Delete");
        let lbl_ren = i18n::tr("Rename");
        let lbl_props = i18n::tr("Properties");
        let lbl_map = i18n::tr("Map network drive...");
        match it.id.as_str() {
            "::pc" => {
                return vec![
                    MenuItem::action("item_open", lbl_open),
                    MenuItem::Separator,
                    MenuItem::action("pc_manage", i18n::tr("Manage")),
                    MenuItem::action("pc_map_drive", lbl_map),
                    MenuItem::action("pc_disconnect_drive", i18n::tr("Disconnect network drive...")),
                    MenuItem::Separator,
                    MenuItem::action("pc_pin_start", i18n::tr("Pin to Start")),
                    MenuItem::action("item_delete", lbl_del).with_icon(glyph("delete")),
                    MenuItem::action("item_rename", lbl_ren).with_icon(glyph("rename")),
                    MenuItem::Separator,
                    MenuItem::action("item_props", lbl_props).with_icon(glyph("properties")),
                ];
            }
            "::trash" => {
                return vec![
                    MenuItem::action("item_open", lbl_open),
                    MenuItem::Separator,
                    MenuItem::action("empty_trash", i18n::tr("Empty Recycle Bin")).with_enabled(st.trash_full),
                    MenuItem::Separator,
                    MenuItem::action("item_props", lbl_props).with_icon(glyph("properties")),
                ];
            }
            "::home" => {
                return vec![
                    MenuItem::action("item_open", lbl_open),
                    MenuItem::action("home_terminal", i18n::tr("Open in Terminal")).with_icon("utilities-terminal"),
                    MenuItem::Separator,
                    MenuItem::action("home_paste", i18n::tr("Paste")).with_enabled(has_clip),
                    MenuItem::Separator,
                    MenuItem::action("item_delete", lbl_del).with_icon(glyph("delete")),
                    MenuItem::action("item_rename", lbl_ren).with_icon(glyph("rename")),
                    MenuItem::Separator,
                    MenuItem::action("item_props", lbl_props).with_icon(glyph("properties")),
                ];
            }
            "::network" => {
                return vec![
                    MenuItem::action("item_open", lbl_open),
                    MenuItem::Separator,
                    MenuItem::action("pc_map_drive", lbl_map),
                    MenuItem::Separator,
                    MenuItem::action("item_delete", lbl_del).with_icon(glyph("delete")),
                    MenuItem::action("item_rename", lbl_ren).with_icon(glyph("rename")),
                    MenuItem::Separator,
                    MenuItem::action("item_props", lbl_props).with_icon(glyph("properties")),
                ];
            }
            "::control_panel" => {
                return vec![
                    MenuItem::action("item_open", lbl_open),
                    MenuItem::Separator,
                    MenuItem::action("item_delete", lbl_del).with_icon(glyph("delete")),
                ];
            }
            _ => {
                return vec![
                    MenuItem::action("item_open", lbl_open),
                    MenuItem::Separator,
                    MenuItem::action("item_delete", lbl_del).with_icon(glyph("delete")),
                    MenuItem::action("item_rename", lbl_ren).with_icon(glyph("rename")),
                    MenuItem::Separator,
                    MenuItem::action("item_props", lbl_props).with_icon(glyph("properties")),
                ];
            }
        }
    }

    let sel = selected_regular_items(st, it);
    let single = sel.len() <= 1;
    let first = sel.first().copied().unwrap_or(it);
    let first_path = first.path.as_deref();
    let first_fname = first_path
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or(&first.id);
    let first_ext = item_ops::ext_of(first_fname);

    // 1. Open (default item — no noisy "Enter" shortcut clutter!)
    let mut items = vec![MenuItem::action("item_open", i18n::tr("Open"))];

    // 2. Open with ▸
    if single && !first.is_dir {
        if let Some(p) = first_path {
            let mut ow_items: Vec<MenuItem> = item_ops::discover_open_with_apps(p)
                .into_iter()
                .map(|(lbl, cmd)| MenuItem::action(format!("open_with:{cmd}"), lbl))
                .collect();
            if !ow_items.is_empty() {
                ow_items.push(MenuItem::Separator);
            }
            ow_items.push(MenuItem::action("item_open_with_choose", i18n::tr("Choose another app...")));
            items.push(MenuItem::submenu(i18n::tr("Open with"), ow_items));
        }
    }

    // 3. Quick Look (Ctrl+Space)
    if single {
        items.push(
            MenuItem::action("item_quick_look", i18n::tr("Quick Look"))
                .with_shortcut("Ctrl+Space")
                .with_icon(glyph("preview")),
        );
    }

    // 4. Context-specific primary actions: Images / Text & .desktop / Archives / Disk images
    if single && !first.is_dir {
        if let Some(p) = first_path {
            if item_ops::is_image_ext(&first_ext) || is_picture_path(p) {
                items.push(
                    MenuItem::action("set_wallpaper", i18n::tr("Set as desktop background"))
                        .with_icon(glyph("wallpaper")),
                );
                items.push(
                    MenuItem::action("item_edit_paint", i18n::tr("Edit with Paint")).with_icon("nfua-paint"),
                );
            } else if item_ops::is_text_like(p) {
                items.push(
                    MenuItem::action("item_edit_notepad", i18n::tr("Edit with Notepad"))
                        .with_icon("nfua-notepad"),
                );
            }
        }
    }

    // Archive extraction entries
    let any_archive = sel.iter().any(|e| {
        !e.is_dir
            && e.path
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .is_some_and(item_ops::is_archive_name)
    });
    if any_archive {
        items.push(MenuItem::action("item_extract_all", i18n::tr("Extract All...")));
        items.push(MenuItem::action("item_extract_here", i18n::tr("Extract here")));
        let to_lbl = if single {
            let tr_prefix = i18n::tr("Extract to folder");
            let prefix = if tr_prefix == "Extract to folder" {
                "Extract to"
            } else {
                tr_prefix
            };
            format!("{prefix} \"{}/\"", item_ops::archive_stem(first_fname))
        } else {
            i18n::tr("Extract each to its own folder").to_string()
        };
        items.push(MenuItem::action("item_extract_folder", to_lbl));
    }

    // Disk image (.iso / .img): Mount / Unmount & Write to USB...
    if single && !first.is_dir && item_ops::is_disk_image_name(first_fname) {
        if let Some(p) = first_path {
            if item_ops::image_loop_devices(p).is_empty() {
                items.push(MenuItem::action("item_iso_mount", i18n::tr("Mount")));
            } else {
                items.push(MenuItem::action("item_iso_unmount", i18n::tr("Unmount")));
            }
            items.push(MenuItem::action("item_iso_write_usb", i18n::tr("Write to USB...")));
        }
    }

    // 5. Actions ▸ submenu
    let mut act_sub = vec![
        MenuItem::action("item_terminal", i18n::tr("Open Terminal here")).with_icon("utilities-terminal"),
    ];
    if single && !first.is_dir {
        act_sub.push(MenuItem::action("item_checksums", i18n::tr("Checksums (SHA-256 / MD5)...")));
    }
    act_sub.push(MenuItem::Separator);
    act_sub.push(MenuItem::action("item_compress_zip", i18n::tr("Compress to ZIP")));
    act_sub.push(MenuItem::action("item_compress_targz", i18n::tr("Compress to tar.gz")));
    act_sub.push(MenuItem::action("item_compress_7z", i18n::tr("Compress to 7z")));
    if single {
        act_sub.push(MenuItem::Separator);
        act_sub.push(MenuItem::action("item_share", i18n::tr("Give access to...")));
    }
    if single && !first.is_dir {
        if let Some(p) = first_path {
            if item_ops::is_shell_or_exec(p) {
                act_sub.push(MenuItem::Separator);
                act_sub.push(MenuItem::action("item_run_terminal", i18n::tr("Run in Terminal")));
                if !item_ops::is_executable(p) {
                    act_sub.push(MenuItem::action("item_make_exec", i18n::tr("Make executable")));
                }
            }
        }
    }
    items.push(MenuItem::submenu(i18n::tr("Actions"), act_sub));

    items.push(MenuItem::Separator);

    // 6. Send to ▸ submenu
    let home = paths::home_dir();
    let mut send_sub = vec![
        MenuItem::action("item_shortcut_desktop", i18n::tr("Desktop (create shortcut)")),
        MenuItem::action(
            format!("item_copy_to:{}", home.join("Documents").display()),
            i18n::tr("Documents"),
        ),
        MenuItem::action(
            format!("item_copy_to:{}", home.join("Downloads").display()),
            i18n::tr("Downloads"),
        ),
        MenuItem::action("item_compress_zip", i18n::tr("Compressed (zipped) folder")),
    ];
    let removables = item_ops::list_mounted_removable_drives();
    if !removables.is_empty() {
        send_sub.push(MenuItem::Separator);
        for (lbl, mp) in removables {
            send_sub.push(
                MenuItem::action(format!("item_copy_to:{}", mp.display()), lbl)
                    .with_icon("drive-removable-media"),
            );
        }
    }
    items.push(MenuItem::submenu(i18n::tr("Send to"), send_sub));

    // 7. Rating ▸ submenu
    let cur_rating = if single {
        first_path.map(item_ops::get_rating).unwrap_or(0)
    } else {
        0
    };
    let mut rate_sub = vec![
        MenuItem::action("item_rate:0", i18n::tr("Clear rating")).with_mark(if single && cur_rating == 0 {
            MenuMark::Radio
        } else {
            MenuMark::None
        }),
    ];
    for stars in 1u8..=5 {
        rate_sub.push(
            MenuItem::action(format!("item_rate:{stars}"), "★".repeat(stars as usize)).with_mark(
                if single && cur_rating == stars {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                },
            ),
        );
    }
    items.push(MenuItem::submenu(i18n::tr("Rating"), rate_sub));

    items.push(MenuItem::Separator);

    // 8. Cut / Copy / Copy to ▸ / Move to ▸
    items.push(MenuItem::action("item_cut", i18n::tr("Cut")).with_icon(glyph("cut")));
    items.push(MenuItem::action("item_copy", i18n::tr("Copy")).with_icon(glyph("copy")));
    if single && first.is_dir {
        items.push(MenuItem::action("item_paste_into", i18n::tr("Paste")).with_enabled(has_clip));
    }

    let cm_targets = item_ops::list_copy_move_targets();
    let choose_loc = i18n::tr("Choose location...");
    let mut copy_to_sub: Vec<MenuItem> = cm_targets
        .iter()
        .map(|(lbl, p)| MenuItem::action(format!("item_copy_to:{}", p.display()), lbl.clone()))
        .collect();
    copy_to_sub.push(MenuItem::Separator);
    copy_to_sub.push(MenuItem::action("item_copy_to_choose", choose_loc));
    items.push(MenuItem::submenu(i18n::tr("Copy to"), copy_to_sub));

    let mut move_to_sub: Vec<MenuItem> = cm_targets
        .iter()
        .map(|(lbl, p)| MenuItem::action(format!("item_move_to:{}", p.display()), lbl.clone()))
        .collect();
    move_to_sub.push(MenuItem::Separator);
    move_to_sub.push(MenuItem::action("item_move_to_choose", choose_loc));
    items.push(MenuItem::submenu(i18n::tr("Move to"), move_to_sub));

    items.push(MenuItem::Separator);

    // 9. Duplicate, Create link in..., Create shortcut, Delete, Rename, Edit/Arrange menu
    items.push(MenuItem::action("item_duplicate", i18n::tr("Duplicate")).with_shortcut("Ctrl+D"));
    items.push(MenuItem::action("item_create_link_in", i18n::tr("Create link in...")));
    items.push(MenuItem::action("item_create_shortcut", i18n::tr("Create shortcut")));
    items.push(MenuItem::action("item_delete", i18n::tr("Delete")).with_icon(glyph("delete")));
    items.push(
        MenuItem::action("item_rename", i18n::tr("Rename"))
            .with_icon(glyph("rename"))
            .with_enabled(single),
    );
    items.push(MenuItem::action("item_edit_menu", i18n::tr(menu_order::TOOL_EDIT)));
    items.push(MenuItem::action("item_arrange_menu", i18n::tr(menu_order::TOOL_ARRANGE)));

    items.push(MenuItem::Separator);

    // 10. Copy as path & Properties
    items.push(MenuItem::action("item_copy_path", i18n::tr("Copy as path")));
    items.push(MenuItem::action("item_props", i18n::tr("Properties")).with_icon(glyph("properties")));
    items
}

fn build_desktop_item_menu_opts(
    st: &DesktopState,
    it: &DesktopItem,
    has_clip: bool,
    light_menu: bool,
    show_tools: bool,
) -> Vec<MenuItem> {
    let raw = build_desktop_item_menu_raw(st, it, has_clip, light_menu);
    if it.is_special {
        return raw;
    }
    menu_order::apply_menu_order(
        raw,
        st.menu_custom.order_for("items"),
        st.menu_custom.hidden_for("items"),
        show_tools,
    )
}

#[cfg(test)]
fn build_desktop_item_menu(st: &DesktopState, it: &DesktopItem, has_clip: bool) -> Vec<MenuItem> {
    let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
    build_desktop_item_menu_opts(st, it, has_clip, light_menu, false)
}

// ---------------------------------------------------------------------------
// Launching & Occlusion Checks
// ---------------------------------------------------------------------------

fn spawn_detached(cmd: &str, args: &[&str], cwd: Option<&Path>) {
    let mut c = Command::new(cmd);
    c.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        c.current_dir(dir);
    }
    if let Ok(mut child) = c.spawn() {
        let hint = if cmd == "xdg-open" {
            args.first().copied().unwrap_or(cmd)
        } else {
            cmd
        };
        nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(hint));
        // Reap every detached child cleanly so zero <defunct> zombies accumulate.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[derive(Debug, Default)]
struct BgJobDone {
    need_rescan: bool,
    undo_creates: Vec<PathBuf>,
    /// `(original, trashed file, .trashinfo)` of one finished delete, for a single Undo step.
    undo_deletes: Vec<(PathBuf, PathBuf, PathBuf)>,
    hint_spot: Option<(String, (f64, f64))>,
    select_and_rename: Option<String>,
}

static BG_FILE_JOBS: AtomicUsize = AtomicUsize::new(0);
/// Delete jobs run one after another: two of them must never pick the same free name in the
/// Recycle Bin (the second rename would silently replace the first file).
static BG_FILE_QUEUE: Mutex<()> = Mutex::new(());

/// Run `work` off the X11 thread and wake the desktop with its result.
fn spawn_bg_file_job(wake: &BgWakeHandle, work: impl FnOnce() -> BgJobDone + Send + 'static) {
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) {
            BG_FILE_JOBS.fetch_sub(1, Ordering::SeqCst);
        }
    }
    BG_FILE_JOBS.fetch_add(1, Ordering::SeqCst);
    let running = Running;
    let wake = wake.clone();
    std::thread::spawn(move || {
        let _running = running;
        let _turn = BG_FILE_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        wake.notify(work());
    });
}

/// Give running delete jobs a moment before the process ends or re-executes itself.
fn wait_bg_file_jobs(limit: Duration) {
    let t0 = Instant::now();
    while BG_FILE_JOBS.load(Ordering::SeqCst) > 0 && t0.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn format_trash_confirm_body(targets: &[PathBuf]) -> String {
    if i18n::active_locale() != "en" {
        return if targets.len() == 1 {
            let fname = targets[0]
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| targets[0].display().to_string());
            format!("{} '{fname}'?", i18n::tr("Move to Recycle Bin?"))
        } else {
            format!("{} ({})", i18n::tr("Move to Recycle Bin?"), targets.len())
        };
    }
    if targets.len() == 1 {
        let fname = targets[0]
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| targets[0].display().to_string());
        format!("Are you sure you want to move '{fname}' to the Recycle Bin?")
    } else {
        format!(
            "Are you sure you want to move these {} items to the Recycle Bin?",
            targets.len()
        )
    }
}

/// Space between the rename box's border and its text (logical px).
const RENAME_PAD: f64 = 4.0;
/// Extra height around the text lines of the rename box (logical px).
const RENAME_VPAD: f64 = 6.0;
const RENAME_MIN_W: f64 = 32.0;

/// Geometry and wrapped text of the inline rename box.
#[derive(Debug, Clone, PartialEq)]
struct RenameLayout {
    rect: RectF,
    /// Char ranges of the visible lines.
    lines: Vec<(usize, usize)>,
    line_h: f64,
}

/// Split `text` into lines of at most `width` without losing a character: the ranges follow each other,
/// so every caret position has a place. Breaks where the icon's label breaks.
fn wrap_rename_lines(text: &str, width: f64, measure: &mut dyn FnMut(&str) -> f64) -> Vec<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    let mut lines = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut fit = start;
        let mut line = String::new();
        while fit < chars.len() {
            line.push(chars[fit]);
            if measure(line.trim_end()) > width {
                break;
            }
            fit += 1;
        }
        if fit == chars.len() {
            lines.push((start, fit));
            break;
        }
        let fit = fit.max(start + 1);
        // A space stays at the end of its line; other breaks must keep the line half full.
        let end = (start + 1..=fit)
            .rev()
            .find(|&i| {
                chars[i - 1] == ' '
                    || (labels::soft_break_kind(&chars, i) == 1 && 2 * (i - start) >= fit - start)
            })
            .unwrap_or(fit);
        lines.push((start, end));
        start = end;
    }
    if lines.is_empty() {
        lines.push((0, 0));
    }
    lines
}

/// Line that shows the caret: at a line break it belongs to the following line.
fn rename_caret_line(lines: &[(usize, usize)], cursor: usize) -> usize {
    lines.iter().rposition(|&(a, _)| a <= cursor).unwrap_or(0)
}

/// The box hugs its text, stays centered under the icon, never leaves the icon's cell sideways (so it
/// cannot cut a neighbour's label) and grows downward. `top` is its place right below the icon.
fn compute_rename_layout(
    text: &str,
    cursor: usize,
    cell: &RectF,
    top: f64,
    area: &RectF,
    line_h: f64,
    mut measure: impl FnMut(&str) -> f64,
) -> RenameLayout {
    let max_w = cell.w.max(RENAME_MIN_W);
    let mut lines = wrap_rename_lines(text, max_w - 2.0 * RENAME_PAD, &mut measure);
    let chars: Vec<char> = text.chars().collect();
    let widest = lines
        .iter()
        .map(|&(a, b)| measure(chars[a..b].iter().collect::<String>().trim_end()))
        .fold(0.0, f64::max);
    let w = (widest + 2.0 * RENAME_PAD).clamp(RENAME_MIN_W, max_w);

    // A name taller than the desktop scrolls with the caret.
    let room = (((area.h - RENAME_VPAD) / line_h).floor() as usize).max(1);
    if lines.len() > room {
        let first = (rename_caret_line(&lines, cursor) + 1).saturating_sub(room);
        lines = lines[first..first + room].to_vec();
    }
    let h = lines.len() as f64 * line_h + RENAME_VPAD;
    let x = cell.x + (cell.w - w) * 0.5;
    let y = top.min(area.y + area.h - h).max(area.y);
    RenameLayout { rect: RectF { x, y, w, h }, lines, line_h }
}

/// Map a logical pointer point `(lx, ly)` to the nearest char index inside a wrapped, centered
/// inline rename box (`RenameLayout`).
fn rename_char_index_at(
    text: &str,
    lay: &RenameLayout,
    lx: f64,
    ly: f64,
    mut measure: impl FnMut(&str) -> f64,
) -> usize {
    if lay.lines.is_empty() {
        return 0;
    }
    let line_idx = ((ly - (lay.rect.y + RENAME_VPAD * 0.5)) / lay.line_h.max(1.0)).floor() as isize;
    let n = line_idx.clamp(0, lay.lines.len() as isize - 1) as usize;
    let (a, b) = lay.lines[n];
    let chars: Vec<char> = text.chars().collect();
    let part = |from: usize, to: usize| chars[from..to].iter().collect::<String>();
    let trimmed = part(a, b);
    let line_w = measure(trimmed.trim_end());
    let tx = lay.rect.x + ((lay.rect.w - line_w) * 0.5).max(1.0);
    if lx <= tx {
        return a;
    }
    let mut prev_w = 0.0;
    for i in a..b {
        let next_w = measure(&part(a, i + 1));
        let mid = tx + (prev_w + next_w) * 0.5;
        if lx < mid {
            return i;
        }
        prev_w = next_w;
    }
    if n + 1 < lay.lines.len() && b > a && chars[b - 1] == ' ' {
        b - 1
    } else {
        b
    }
}

/// Map held Ctrl/Shift modifiers during a Desktop drag to an XDND v5 action override.
fn desktop_xdnd_action(src: &XdndSource, ctrl: bool, shift: bool) -> Option<Atom> {
    if ctrl && shift {
        Some(src.xdnd_action_link)
    } else if shift {
        Some(src.xdnd_action_move)
    } else if ctrl {
        Some(src.xdnd_action_copy)
    } else {
        None
    }
}

/// Whether `XdndSource` still has active, pending-drop, or waiting-finish XDND state that
/// requires serving `SelectionRequest` and staying awake (not parking the surface).
fn desktop_xdnd_busy(src: &XdndSource) -> bool {
    src.is_active() || src.has_pending_drop() || src.is_waiting_finish()
}

/// Ensure `XdndSource::begin` has been invoked for `dragged_ids` (handles fast drags that cross
/// the drag threshold and leave the desktop in a single coalesced burst before release).
#[allow(clippy::too_many_arguments)]
fn ensure_desktop_xdnd_started(
    conn: &RustConnection,
    root: Window,
    win: Window,
    st: &DesktopState,
    dragged_ids: &[String],
    ghost_win: Option<Window>,
    xdnd_source: &mut Option<XdndSource>,
    time: u32,
) {
    if let Some(ref mut src) = xdnd_source {
        if !src.is_active() {
            let drag_paths = collect_drag_paths(st, dragged_ids);
            if !drag_paths.is_empty() {
                let ignore = desktop_ignore_windows(conn, root, win, ghost_win);
                src.begin(conn, win, &drag_paths, ignore, time);
            }
        } else if let Some(gw) = ghost_win {
            src.add_ignore_window(gw);
        }
    }
}

/// Apply completed incoming XDND file paths (from either single-shot `SelectionNotify` or
/// multi-chunk ICCCM `INCR` `PropertyNotify`) onto the Desktop or hovered folder/trash target.
fn apply_desktop_xdnd_drop(
    st: &mut DesktopState,
    dropped_paths: Vec<PathBuf>,
    drop_pt: Option<(f64, f64)>,
    bg_wake_handle: &BgWakeHandle,
    test_mode: bool,
) {
    let target_id = st.drop_hot.take();
    if !dropped_paths.is_empty() && allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
        if target_id.as_deref() == Some("::trash") {
            trash_in_background(dropped_paths, false, bg_wake_handle);
        } else {
            let dest_dir = match target_id.as_deref() {
                Some("::home") => paths::home_dir(),
                Some(tid) => st
                    .by_id
                    .get(tid)
                    .and_then(|&i| st.items[i].path.clone())
                    .filter(|p| p.is_dir())
                    .unwrap_or_else(|| st.cfg.desktop_dir.clone()),
                None => st.cfg.desktop_dir.clone(),
            };
            if dest_dir == st.cfg.desktop_dir {
                if let Some((lx, ly)) = drop_pt {
                    let (gx, gy) = st.grid_pos(lx, ly);
                    let spot = if st.cfg.align_to_grid {
                        (gx.floor(), gy.floor())
                    } else {
                        (gx - 0.5, gy - 0.5)
                    };
                    st.layout.hint_next(spot.0, spot.1, dropped_paths.len(), 60);
                }
            }
            let to_copy: Vec<PathBuf> = dropped_paths
                .into_iter()
                .filter(|p| p.parent() != Some(dest_dir.as_path()))
                .collect();
            dispatch_copy_move_job(false, &dest_dir, to_copy, bg_wake_handle, test_mode);
        }
    }
}

/// Move `targets` to the Recycle Bin on a worker (from another drive this copies every byte).
fn trash_in_background(targets: Vec<PathBuf>, record_undo: bool, wake: &BgWakeHandle) {
    spawn_bg_file_job(wake, move || {
        let mut undo_deletes = Vec::new();
        for p in targets {
            if let Ok((dst, info)) = move_to_trash_tracked(&p) {
                if record_undo {
                    undo_deletes.push((p, dst, info));
                }
            }
        }
        BgJobDone {
            need_rescan: true,
            undo_deletes,
            ..BgJobDone::default()
        }
    });
}

/// Empty the Recycle Bin on a worker; the receiver fires (or disconnects) when it is done.
fn empty_trash_in_background(wake: &BgWakeHandle) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    spawn_bg_file_job(wake, move || {
        empty_local_trash();
        let _ = tx.send(());
        BgJobDone {
            need_rescan: true,
            ..BgJobDone::default()
        }
    });
    rx
}

#[derive(Clone)]
struct BgWakeHandle {
    tx: mpsc::Sender<BgJobDone>,
    write_end: Option<Arc<File>>,
}

impl BgWakeHandle {
    fn notify(&self, done: BgJobDone) {
        let _ = self.tx.send(done);
        if let Some(ref wf) = self.write_end {
            let _ = (&**wf).write(&[1u8]);
        }
    }
}

struct BgWakeChannel {
    rx: mpsc::Receiver<BgJobDone>,
    tx: mpsc::Sender<BgJobDone>,
    read_end: Option<File>,
    write_end: Option<Arc<File>>,
}

impl BgWakeChannel {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let mut fds = [-1i32; 2];
        let (read_end, write_end) = unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) == 0 {
                (
                    Some(File::from_raw_fd(fds[0])),
                    Some(Arc::new(File::from_raw_fd(fds[1]))),
                )
            } else {
                (None, None)
            }
        };
        Self {
            rx,
            tx,
            read_end,
            write_end,
        }
    }

    fn handle(&self) -> BgWakeHandle {
        BgWakeHandle {
            tx: self.tx.clone(),
            write_end: self.write_end.clone(),
        }
    }

    fn read_fd(&self) -> RawFd {
        self.read_end.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1)
    }

    fn write_end_handle(&self) -> Option<Arc<File>> {
        self.write_end.clone()
    }

    fn drain(&self) -> Vec<BgJobDone> {
        if let Some(ref rf) = self.read_end {
            let mut buf = [0u8; 64];
            loop {
                match (&*rf).read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            out.push(item);
        }
        out
    }
}

/// Build the exact CLI argument list for `nfua-explorer --copy-job <copy|move> <DEST_DIR> <SRCS...>`.
pub fn build_copy_job_argv(is_move: bool, dest_dir: &Path, sources: &[PathBuf]) -> Vec<String> {
    let mut argv = Vec::with_capacity(3 + sources.len());
    argv.push("--copy-job".to_string());
    argv.push(if is_move { "move" } else { "copy" }.to_string());
    argv.push(dest_dir.to_string_lossy().into_owned());
    for s in sources {
        argv.push(s.to_string_lossy().into_owned());
    }
    argv
}

fn build_copy_job_os_argv(is_move: bool, dest_dir: &Path, sources: &[PathBuf]) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(3 + sources.len());
    argv.push(OsString::from("--copy-job"));
    argv.push(OsString::from(if is_move { "move" } else { "copy" }));
    argv.push(dest_dir.as_os_str().to_os_string());
    for s in sources {
        argv.push(s.as_os_str().to_os_string());
    }
    argv
}

fn resolve_explorer_bin() -> PathBuf {
    if let Some(arg0) = env::args_os().next() {
        let p0 = PathBuf::from(arg0);
        if let Some(dir) = p0.parent() {
            if !dir.as_os_str().is_empty() {
                let sibling = dir.join("nfua-explorer");
                if sibling.is_file() {
                    return sibling;
                }
            }
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("nfua-explorer");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    let local_bin = paths::home_dir().join(".local/bin/nfua-explorer");
    if local_bin.is_file() {
        return local_bin;
    }
    PathBuf::from("nfua-explorer")
}

/// Dispatch a non-blocking Copy or Move job off Desktop's main X11 thread.
///
/// Spawns `nfua-explorer --copy-job <copy|move> <dest_dir> <sources...>` detached (with a
/// tiny waiter thread that reaps the child and wakes Desktop to rescan). If `nfua-explorer`
/// cannot be spawned (or in isolated test/automation mode), runs the operation on a background
/// `std::thread::spawn` and wakes Desktop over the `BgWakeHandle` channel so the X11 loop
/// never blocks for even 1 ms.
fn dispatch_copy_move_job(
    is_move: bool,
    dest_dir: &Path,
    sources: Vec<PathBuf>,
    wake: &BgWakeHandle,
    test_mode: bool,
) -> bool {
    let sources: Vec<PathBuf> = sources
        .into_iter()
        .filter(|s| !s.as_os_str().is_empty())
        .collect();
    if sources.is_empty() || !allow_file_mutation(dest_dir, test_mode) {
        return false;
    }

    if !test_mode && !paths::in_automation() {
        let bin = resolve_explorer_bin();
        let argv = build_copy_job_os_argv(is_move, dest_dir, &sources);
        let mut cmd = Command::new(&bin);
        cmd.args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            let wake_c = wake.clone();
            std::thread::spawn(move || {
                let _ = child.wait();
                wake_c.notify(BgJobDone {
                    need_rescan: true,
                    ..BgJobDone::default()
                });
            });
            return true;
        }
    }

    // Background-thread fallback (isolated unit tests or if nfua-explorer isn't installed yet)
    let dest = dest_dir.to_path_buf();
    let wake_c = wake.clone();
    std::thread::spawn(move || {
        let _ = fs::create_dir_all(&dest);
        let mut undo_creates = Vec::new();
        for src in &sources {
            if !src.exists() && fs::symlink_metadata(src).is_err() {
                continue;
            }
            if is_move && src.parent() == Some(dest.as_path()) {
                continue;
            }
            let base = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
            let dst = unique_path(&dest, base);
            let ok = if is_move {
                move_path(src, &dst).is_ok()
            } else {
                copy_recursive(src, &dst).is_ok()
            };
            if ok && !is_move {
                undo_creates.push(dst);
            }
        }
        wake_c.notify(BgJobDone {
            need_rescan: true,
            undo_creates,
            ..BgJobDone::default()
        });
    });
    true
}

/// Ask what to do when an inline rename targets a name already in use: "Yes" renames to the
/// next free `name (N).ext`, "No" reopens the rename box with the typed text so it can be fixed.
/// Returns (redraw, rescan).
fn resolve_rename_conflict(
    st: &mut DesktopState,
    conflict: RenameConflict,
    ui: &mut DesktopOpenUi<'_>,
) -> (bool, bool) {
    let accept = if let Some(ref mut eng) = ui.text_engine {
        eng.set_mode(ui.shell_text_mode);
        let light = theme::current_theme().apps_mode == ThemeMode::Light;
        let (conn, win, gc, depth) = (ui.conn, ui.win, ui.gc, ui.depth);
        let surface = &mut *ui.surface;
        let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
        let body = rename_conflict_body(&conflict.edit.item_id, &conflict.taken, &conflict.suggested);
        dialogs::show_confirm_dialog(
            conn,
            ui.screen_num,
            win,
            eng,
            ui.scale,
            light,
            &ConfirmOpts {
                title: i18n::tr("Rename File"),
                heading: i18n::tr("This name is already in use"),
                body: &body,
                confirm_label: i18n::tr("Yes"),
                cancel_label: i18n::tr("No"),
                danger: false,
            },
            &mut repaint,
        )
    } else {
        false
    };
    if accept {
        let new_p = st.cfg.desktop_dir.join(&conflict.suggested);
        let done = st.apply_file_rename(&conflict.edit.item_id, &conflict.old_path, &new_p);
        return (true, done);
    }
    st.rename = Some(conflict.edit.reopened());
    (true, false)
}

fn rename_conflict_body(old: &str, taken: &str, suggested: &str) -> String {
    if i18n::active_locale() != "en" {
        return format!(
            "'{taken}': {}. '{old}' \u{2192} '{suggested}'?",
            i18n::tr("This name is already in use")
        );
    }
    format!("'{taken}' is already in use. Would you like to rename '{old}' to '{suggested}' instead?")
}

struct DesktopOpenUi<'a> {
    conn: &'a RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surface: &'a mut ShmSurface,
    text_engine: &'a mut Option<TextEngine>,
    scale: f32,
    shell_text_mode: TextMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DesktopLaunchPlan {
    Special(String),
    ConfirmUntrusted {
        real_name: String,
        target: String,
        is_link: bool,
    },
    LaunchLink(String),
    LaunchExec(String),
    OpenFile(PathBuf, bool),
    Noop,
}

/// Allowlist safe URL schemes for `.desktop` `Type=Link` launchers; rejects leading `-`,
/// control characters, and dangerous schemes (`file://`, `javascript:`, `smb://`, etc.).
fn is_safe_desktop_link_url(raw: &str) -> bool {
    let url = raw.trim();
    if url.is_empty() || url.starts_with('-') || url.chars().any(|c| c.is_control()) {
        return false;
    }
    let low = url.to_ascii_lowercase();
    low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("mailto:")
        || low.starts_with("trash://")
}

/// Strip ASCII/Unicode control characters and BiDi override characters, truncating to `max_chars`.
fn sanitize_desktop_preview_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .take(max_chars)
        .collect()
}

/// Extract `(is_link, target)` from `[Desktop Entry]` for displaying in untrusted launcher dialogs,
/// even if the launcher was hidden or skipped by `parse_desktop_entry`.
fn extract_desktop_target_preview(path: &Path) -> (bool, String) {
    let Ok(txt) = fs::read_to_string(path) else {
        return (false, String::new());
    };
    let mut in_entry = false;
    let mut kind = String::new();
    let mut exec = String::new();
    let mut url = String::new();
    for ln in txt.lines() {
        let l = ln.trim();
        if l.starts_with('[') {
            if in_entry {
                break;
            }
            in_entry = l == "[Desktop Entry]";
            continue;
        }
        if in_entry && !l.starts_with('#') {
            if let Some((k, v)) = l.split_once('=') {
                match k.trim() {
                    "Type" if kind.is_empty() => kind = v.trim().to_string(),
                    "Exec" if exec.is_empty() => exec = v.trim().to_string(),
                    "URL" if url.is_empty() => url = v.trim().to_string(),
                    _ => {}
                }
            }
        }
    }
    if kind == "Link" || (!url.is_empty() && exec.is_empty()) {
        (true, url)
    } else {
        (false, exec)
    }
}

fn format_untrusted_desktop_body(target: &str, is_link: bool, locale: &str) -> String {
    let clean_target = sanitize_desktop_preview_text(target.trim(), 160);
    let label = if is_link { "URL" } else { "Exec" };
    let base = match locale {
        "en" => "This .desktop launcher is outside trusted application folders and not marked executable. Only run launchers from sources you trust.",
        "uk" => "Цей ярлик .desktop знаходиться поза довіреними папками програм і не позначений як виконуваний. Запускайте ярлики лише з надійних джерел.",
        _ => i18n::tr("This .desktop launcher is outside trusted application folders and not marked executable. Only run launchers from sources you trust."),
    };
    if clean_target.is_empty() {
        base.to_string()
    } else {
        format!("{base}\n{label}: {clean_target}")
    }
}

fn plan_desktop_launch(it: &DesktopItem) -> DesktopLaunchPlan {
    if matches!(
        it.id.as_str(),
        "::pc" | "::home" | "::trash" | "::network" | "::control_panel"
    ) {
        return DesktopLaunchPlan::Special(it.id.clone());
    }
    if let Some(ref l) = it.launcher {
        if !l.trusted {
            let target = if l.is_link {
                l.url.clone().unwrap_or_default()
            } else {
                l.exec.clone().unwrap_or_default()
            };
            return DesktopLaunchPlan::ConfirmUntrusted {
                real_name: it.id.clone(),
                target,
                is_link: l.is_link,
            };
        }
        if l.is_link {
            return match l.url {
                Some(ref url) if is_safe_desktop_link_url(url) => {
                    DesktopLaunchPlan::LaunchLink(url.trim().to_string())
                }
                _ => DesktopLaunchPlan::Noop,
            };
        }
        return match l.exec {
            Some(ref ex) => DesktopLaunchPlan::LaunchExec(ex.clone()),
            None => DesktopLaunchPlan::Noop,
        };
    }
    if let Some(ref p) = it.path {
        if item_ops::is_untrusted_desktop_file(p) {
            let (is_link, target) = extract_desktop_target_preview(p);
            return DesktopLaunchPlan::ConfirmUntrusted {
                real_name: it.id.clone(),
                target,
                is_link,
            };
        }
        return DesktopLaunchPlan::OpenFile(p.clone(), it.is_dir);
    }
    DesktopLaunchPlan::Noop
}

fn confirm_untrusted_desktop_launch(
    real_name: &str,
    target: &str,
    is_link: bool,
    ui: &mut DesktopOpenUi<'_>,
) -> bool {
    let Some(ref mut eng) = ui.text_engine else {
        return false;
    };
    eng.set_mode(ui.shell_text_mode);
    let light = theme::current_theme().apps_mode == ThemeMode::Light;
    let conn = ui.conn;
    let win = ui.win;
    let gc = ui.gc;
    let depth = ui.depth;
    let surface = &mut *ui.surface;
    let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
    let locale = i18n::current_locale();
    let is_en = locale == "en";
    let clean_name = sanitize_desktop_preview_text(real_name, 120);
    let heading = if is_en {
        format!("Launch '{clean_name}'?")
    } else {
        format!("{} '{clean_name}'?", i18n::tr("Run"))
    };
    let body = format_untrusted_desktop_body(target, is_link, locale);
    dialogs::show_confirm_dialog(
        conn,
        ui.screen_num,
        win,
        eng,
        ui.scale,
        light,
        &ConfirmOpts {
            title: if is_en {
                "Untrusted Application Launcher"
            } else {
                i18n::tr("Warning")
            },
            heading: &heading,
            body: &body,
            confirm_label: if is_en { "Launch Anyway" } else { i18n::tr("Run") },
            cancel_label: i18n::t(MsgKey::Cancel),
            danger: true,
        },
        &mut repaint,
    )
}

fn open_desktop_file_path(
    p: &Path,
    is_dir: bool,
    ui: &mut DesktopOpenUi<'_>,
    test_mode: bool,
) -> bool {
    if test_mode || paths::in_automation() {
        return false;
    }
    let safe_p = item_ops::safe_path_cli_arg(p);
    let ps = safe_p.to_string_lossy().to_string();
    if is_dir {
        spawn_detached("nfua-explorer", &[&ps], Some(&paths::home_dir()));
        return false;
    }
    let name = p
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    if item_ops::is_untrusted_desktop_file(p) {
        let (is_link, target) = extract_desktop_target_preview(p);
        if confirm_untrusted_desktop_launch(&name, &target, is_link, ui)
            && item_ops::trust_desktop_file(p).is_ok()
        {
            spawn_detached("xdg-open", &[&ps], Some(&paths::home_dir()));
            return true;
        }
        return false;
    }
    match item_ops::classify_file_open(p) {
        item_ops::FileOpenKind::AppImage => {
            let install_bin = item_ops::find_nfua_binary(&["nfua-install", "nfua-install-rs"]);
            match item_ops::plan_appimage_open(
                p,
                item_ops::is_executable(p),
                install_bin.as_deref(),
            ) {
                item_ops::AppImageOpenPlan::RunDirectly(path) => {
                    let _ = item_ops::launch_executable_direct(&path);
                }
                item_ops::AppImageOpenPlan::OpenInInstaller { file, .. } => {
                    let _ = item_ops::launch_app_installer_file(&file);
                }
                item_ops::AppImageOpenPlan::PromptRunOnce(path) => {
                    let ok = if let Some(ref mut eng) = ui.text_engine {
                        eng.set_mode(ui.shell_text_mode);
                        let light = theme::current_theme().apps_mode == ThemeMode::Light;
                        let conn = ui.conn;
                        let win = ui.win;
                        let gc = ui.gc;
                        let depth = ui.depth;
                        let surface = &mut *ui.surface;
                        let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                        let run_heading = format!("{} {name}?", i18n::tr("Run"));
                        dialogs::show_confirm_dialog(
                            conn,
                            ui.screen_num,
                            win,
                            eng,
                            ui.scale,
                            light,
                            &ConfirmOpts {
                                title: i18n::tr("Run AppImage"),
                                heading: &run_heading,
                                body: i18n::tr("This AppImage is not marked executable yet. Only run AppImages from sources you trust."),
                                confirm_label: i18n::tr("Run once"),
                                cancel_label: i18n::t(MsgKey::Cancel),
                                danger: false,
                            },
                            &mut repaint,
                        )
                    } else {
                        false
                    };
                    if ok && item_ops::make_executable(&path).is_ok() {
                        let _ = item_ops::launch_executable_direct(&path);
                    }
                }
            }
        }
        item_ops::FileOpenKind::ExecutableInstaller => {
            let ext = item_ops::ext_of(&name);
            let query = item_ops::clean_installer_search_query(&name);
            let choice = if let Some(ref mut eng) = ui.text_engine {
                eng.set_mode(ui.shell_text_mode);
                let conn = ui.conn;
                let win = ui.win;
                let gc = ui.gc;
                let depth = ui.depth;
                let surface = &mut *ui.surface;
                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                item_dialogs::show_exe_installer_dialog(
                    conn,
                    ui.screen_num,
                    win,
                    eng,
                    ui.scale,
                    &name,
                    &ext,
                    &query,
                    &mut repaint,
                )
            } else {
                item_dialogs::ExeInstallerChoice::Cancel
            };
            match choice {
                item_dialogs::ExeInstallerChoice::SearchAppInstaller => {
                    let _ = item_ops::launch_app_installer_search(&query);
                }
                item_dialogs::ExeInstallerChoice::OpenWith => {
                    if let Some(ref mut eng) = ui.text_engine {
                        eng.set_mode(ui.shell_text_mode);
                        let conn = ui.conn;
                        let win = ui.win;
                        let gc = ui.gc;
                        let depth = ui.depth;
                        let surface = &mut *ui.surface;
                        let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                        if let Some(cmd) = item_dialogs::show_path_prompt_dialog(
                            conn,
                            ui.screen_num,
                            win,
                            eng,
                            ui.scale,
                            i18n::tr("Open with"),
                            i18n::tr("Command or application binary to open with:"),
                            "",
                            i18n::tr("Open"),
                            &mut repaint,
                        ) {
                            let _ = item_ops::launch_command_with_path(&cmd, p);
                        }
                    }
                }
                item_dialogs::ExeInstallerChoice::Cancel => {}
            }
        }
        item_ops::FileOpenKind::Normal => {
            spawn_detached("xdg-open", &[&ps], Some(&paths::home_dir()));
        }
    }
    false
}

fn exec_desktop_launcher(l: &LauncherInfo) {
    if l.is_link {
        if let Some(ref url) = l.url {
            let trimmed = url.trim();
            if is_safe_desktop_link_url(trimmed) {
                spawn_detached("xdg-open", &[trimmed], Some(&paths::home_dir()));
            }
        }
    } else if let Some(ref ex) = l.exec {
        let parts: Vec<&str> = ex
            .split_whitespace()
            .filter(|t| !matches!(*t, "%f" | "%F" | "%u" | "%U" | "%i" | "%c" | "%k"))
            .collect();
        if let Some((cmd, rest)) = parts.split_first() {
            spawn_detached(cmd, rest, Some(&paths::home_dir()));
        }
    }
}

fn open_desktop_item(it: &DesktopItem, ui: &mut DesktopOpenUi<'_>, test_mode: bool) -> bool {
    if test_mode || paths::in_automation() {
        return false;
    }
    match plan_desktop_launch(it) {
        DesktopLaunchPlan::Special(id) => match id.as_str() {
            "::pc" => spawn_detached("nfua-explorer", &["My PC"], Some(&paths::home_dir())),
            "::home" => {
                let h = paths::home_dir();
                let hs = h.to_string_lossy().to_string();
                spawn_detached("nfua-explorer", &[&hs], Some(&h));
            }
            "::trash" => spawn_detached("nfua-explorer", &["trash:///"], Some(&paths::home_dir())),
            "::network" => spawn_detached("nfua-explorer", &["network:///"], Some(&paths::home_dir())),
            "::control_panel" => spawn_detached("nfua-settings", &["--control"], Some(&paths::home_dir())),
            _ => {}
        },
        DesktopLaunchPlan::ConfirmUntrusted {
            real_name,
            target,
            is_link,
        } => {
            let Some(ref p) = it.path else {
                return false;
            };
            if confirm_untrusted_desktop_launch(&real_name, &target, is_link, ui)
                && item_ops::trust_desktop_file(p).is_ok()
            {
                if let Some(ref l) = it.launcher {
                    exec_desktop_launcher(l);
                } else {
                    let safe_p = item_ops::safe_path_cli_arg(p);
                    let ps = safe_p.to_string_lossy().to_string();
                    spawn_detached("xdg-open", &[&ps], Some(&paths::home_dir()));
                }
                return true;
            }
        }
        DesktopLaunchPlan::LaunchLink(url) => {
            let trimmed = url.trim();
            if is_safe_desktop_link_url(trimmed) {
                spawn_detached("xdg-open", &[trimmed], Some(&paths::home_dir()));
            }
        }
        DesktopLaunchPlan::LaunchExec(ex) => {
            let parts: Vec<&str> = ex
                .split_whitespace()
                .filter(|t| !matches!(*t, "%f" | "%F" | "%u" | "%U" | "%i" | "%c" | "%k"))
                .collect();
            if let Some((cmd, rest)) = parts.split_first() {
                spawn_detached(cmd, rest, Some(&paths::home_dir()));
            }
        }
        DesktopLaunchPlan::OpenFile(p, is_dir) => {
            return open_desktop_file_path(&p, is_dir, ui, test_mode);
        }
        DesktopLaunchPlan::Noop => {}
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn paste_from_clipboard(
    conn: &RustConnection,
    win: Window,
    st: &mut DesktopState,
    clip: &mut Option<ClipboardManager>,
    dest_dir: &Path,
    spot: Option<(f64, f64)>,
    as_shortcut: bool,
    bg_wake: &BgWakeHandle,
    test_mode: bool,
) -> bool {
    if !allow_file_mutation(dest_dir, test_mode) {
        return false;
    }
    let Some(cm) = clip.as_mut() else {
        return false;
    };
    let Some((src_paths, is_cut)) = cm.read_file_uris(conn, win, Duration::from_millis(200)) else {
        return false;
    };
    if src_paths.is_empty() {
        return false;
    }
    if let Some((gx, gy)) = spot {
        if dest_dir == st.cfg.desktop_dir {
            st.layout.hint_next(gx, gy, src_paths.len(), 60);
        }
    }
    if as_shortcut {
        let mut changed = false;
        for src in &src_paths {
            if src.as_os_str().is_empty() {
                continue;
            }
            let base = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
            let dst = unique_path(dest_dir, &format!("{base} - Shortcut"));
            if std::os::unix::fs::symlink(src, &dst).is_ok() {
                changed = true;
            }
        }
        return changed;
    }

    let is_move = is_cut || src_paths.iter().any(|s| st.cut_paths.contains(s));
    let dispatched = dispatch_copy_move_job(is_move, dest_dir, src_paths, bg_wake, test_mode);
    if dispatched && is_move {
        st.cut_paths.clear();
    }
    // Shortcuts return true to trigger immediate rescan; async jobs wake via bg_wake on completion.
    false
}

#[derive(Default)]
struct ItemActionOutcome {
    need_rescan: bool,
    cfg_changed: bool,
}

fn collect_selected_paths(st: &DesktopState, hit_id: Option<&str>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = st
        .live_order()
        .into_iter()
        .filter(|id| !id.starts_with("::") && st.selected.contains(id))
        .filter_map(|id| st.by_id.get(&id).and_then(|&i| st.items[i].path.clone()))
        .collect();
    if out.is_empty() {
        if let Some(hid) = hit_id {
            if !hid.starts_with("::") {
                if let Some(&idx) = st.by_id.get(hid) {
                    if let Some(ref p) = st.items[idx].path {
                        out.push(p.clone());
                    }
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn dispatch_item_menu_action(
    act: &str,
    hit_id: Option<&str>,
    st: &mut DesktopState,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surface: &mut ShmSurface,
    text_engine: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    clipboard: &mut Option<ClipboardManager>,
    cursors: &mut CursorManager,
    scale: f32,
    shell_text_mode: TextMode,
    has_clip: bool,
    bg_wake: &BgWakeHandle,
    test_mode: bool,
) -> ItemActionOutcome {
    let mut out = ItemActionOutcome::default();
    let allow_mut = allow_file_mutation(&st.cfg.desktop_dir, test_mode);
    let allow_spawn = !test_mode && !paths::in_automation();
    let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
    let paths_sel = collect_selected_paths(st, hit_id);

    if let Some(cmd) = act.strip_prefix("open_with:") {
        if allow_spawn {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_command_with_path(cmd, p);
            }
        }
        return out;
    }

    if let Some(stars_s) = act.strip_prefix("item_rate:") {
        if allow_mut {
            if let Ok(stars) = stars_s.parse::<u8>() {
                for p in &paths_sel {
                    let _ = item_ops::set_rating(p, stars);
                }
            }
        }
        return out;
    }

    if let Some(dest_s) = act.strip_prefix("item_copy_to:") {
        let dest_dir = PathBuf::from(dest_s);
        dispatch_copy_move_job(false, &dest_dir, paths_sel, bg_wake, test_mode);
        return out;
    }

    if let Some(dest_s) = act.strip_prefix("item_move_to:") {
        let dest_dir = PathBuf::from(dest_s);
        if allow_mut {
            dispatch_copy_move_job(true, &dest_dir, paths_sel, bg_wake, test_mode);
        }
        return out;
    }

    match act {
        "item_open" => {
            if let Some(hid) = hit_id {
                if let Some(&idx) = st.by_id.get(hid) {
                    let mut open_ui = DesktopOpenUi {
                        conn,
                        screen_num,
                        win,
                        gc,
                        depth,
                        surface,
                        text_engine,
                        scale,
                        shell_text_mode,
                    };
                    if open_desktop_item(&st.items[idx], &mut open_ui, test_mode) {
                        out.need_rescan = true;
                    }
                }
            }
        }
        "item_open_with_choose" => {
            if let (Some(p), Some(eng)) = (paths_sel.first(), text_engine.as_mut()) {
                eng.set_mode(shell_text_mode);
                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                if let Some(cmd) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    i18n::tr("Open with"),
                    i18n::tr("Command or application binary to open with:"),
                    "",
                    i18n::tr("Open"),
                    &mut repaint,
                ) {
                    if allow_spawn {
                        let _ = item_ops::launch_command_with_path(&cmd, p);
                    }
                }
            }
        }
        "item_quick_look" => {
            if !paths_sel.is_empty() {
                if let Some(eng) = text_engine.as_mut() {
                    eng.set_mode(shell_text_mode);
                    let quick_open = {
                        let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                        item_dialogs::show_quick_look_dialog(
                            conn,
                            screen_num,
                            win,
                            eng,
                            icon_loader,
                            st.explorer_icons.as_deref(),
                            &st.folder_style,
                            scale,
                            &paths_sel,
                            0,
                            &mut repaint,
                        )
                    };
                    if let Some(open_p) = quick_open {
                        let mut open_ui = DesktopOpenUi {
                            conn,
                            screen_num,
                            win,
                            gc,
                            depth,
                            surface,
                            text_engine,
                            scale,
                            shell_text_mode,
                        };
                        if open_desktop_file_path(&open_p, open_p.is_dir(), &mut open_ui, test_mode) {
                            out.need_rescan = true;
                        }
                    }
                }
            }
        }
        "item_edit_notepad" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_editor_notepad(p);
            }
        }
        "item_edit_paint" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_editor_paint(p);
            }
        }
        "set_wallpaper" => {
            if let Some(p) = paths_sel.first() {
                let ps = p.to_string_lossy().to_string();
                persist_config_key("wallpaper.image", json!(ps));
                persist_config_key("wallpaper.mode", json!("picture"));
                persist_config_key("wallpaper.live", json!("off"));
                out.cfg_changed = true;
            }
        }
        "item_extract_here" if allow_mut => {
            for p in &paths_sel {
                if p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(item_ops::is_archive_name)
                {
                    let parent_d = p.parent().unwrap_or(&st.cfg.desktop_dir);
                    let dest = item_ops::smart_extract_here_dest(p, parent_d);
                    if item_ops::run_extract_sync(p, &dest).is_ok() {
                        if dest != parent_d {
                            st.undo.push(DesktopUndoAction::Create { path: dest });
                        }
                        out.need_rescan = true;
                    }
                }
            }
        }
        "item_extract_folder" if allow_mut => {
            for p in &paths_sel {
                if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                    if item_ops::is_archive_name(fname) {
                        let parent_d = p.parent().unwrap_or(&st.cfg.desktop_dir);
                        let dest = unique_path(parent_d, &item_ops::archive_stem(fname));
                        if item_ops::run_extract_sync(p, &dest).is_ok() {
                            st.undo.push(DesktopUndoAction::Create { path: dest });
                            out.need_rescan = true;
                        }
                    }
                }
            }
        }
        "item_extract_all" if allow_mut => {
            if let (Some(p), Some(eng)) = (paths_sel.first(), text_engine.as_mut()) {
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("archive");
                let parent_d = p.parent().unwrap_or(&st.cfg.desktop_dir);
                let def_dest = parent_d.join(item_ops::archive_stem(fname));
                eng.set_mode(shell_text_mode);
                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                if let Some(dest_s) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    i18n::tr("Extract All"),
                    i18n::tr("Files will be extracted to this folder:"),
                    &def_dest.display().to_string(),
                    i18n::tr("Extract"),
                    &mut repaint,
                ) {
                    let dest = PathBuf::from(dest_s);
                    if allow_file_mutation(&dest, test_mode)
                        && item_ops::run_extract_sync(p, &dest).is_ok()
                    {
                        out.need_rescan = true;
                    }
                }
            }
        }
        "item_iso_mount" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                if let Ok(mp) = item_ops::mount_disk_image(p) {
                    let mps = mp.to_string_lossy().to_string();
                    spawn_detached("nfua-explorer", &[&mps], Some(&paths::home_dir()));
                }
            }
        }
        "item_iso_unmount" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::unmount_disk_image(p);
            }
        }
        "item_iso_write_usb" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_write_to_usb(p);
            }
        }
        "item_terminal" if allow_spawn => {
            let cwd = paths_sel
                .first()
                .map(|p| if p.is_dir() { p.as_path() } else { p.parent().unwrap_or(&st.cfg.desktop_dir) })
                .unwrap_or(&st.cfg.desktop_dir);
            spawn_detached("nfua-terminal", &[], Some(cwd));
        }
        "item_checksums" => {
            if let (Some(p), Some(eng)) = (paths_sel.first(), text_engine.as_mut()) {
                eng.set_mode(shell_text_mode);
                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                if let Some(hash_to_copy) = item_dialogs::show_checksums_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    p,
                    &mut repaint,
                ) {
                    if let Some(cm) = clipboard.as_mut() {
                        cm.set_text(conn, win, hash_to_copy);
                    }
                }
            }
        }
        "item_compress_zip" | "item_compress_targz" | "item_compress_7z" if allow_mut => {
            if let Some(first_p) = paths_sel.first() {
                let (fmt, ext) = match act {
                    "item_compress_targz" => ("tar.gz", "tar.gz"),
                    "item_compress_7z" => ("7z", "7z"),
                    _ => ("zip", "zip"),
                };
                let stem = if paths_sel.len() == 1 {
                    first_p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Archive")
                        .to_string()
                } else {
                    "Archive".to_string()
                };
                let out_arc = unique_path(&st.cfg.desktop_dir, &format!("{stem}.{ext}"));
                if item_ops::run_compress_sync(fmt, &paths_sel, &out_arc).is_ok() {
                    st.undo.push(DesktopUndoAction::Create { path: out_arc });
                    out.need_rescan = true;
                }
            }
        }
        "item_share" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_sharing(p, false);
            }
        }
        "item_run_terminal" if allow_spawn => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::launch_run_in_terminal(p);
            }
        }
        "item_make_exec" if allow_mut => {
            if let Some(p) = paths_sel.first() {
                let _ = item_ops::make_executable(p);
            }
        }
        "item_shortcut_desktop" | "item_create_shortcut" if allow_mut => {
            for src in &paths_sel {
                if let Ok(dst) = item_ops::create_shortcut_in(src, &st.cfg.desktop_dir) {
                    st.undo.push(DesktopUndoAction::Create { path: dst });
                    out.need_rescan = true;
                }
            }
        }
        "item_create_link_in" if allow_mut => {
            if let Some(eng) = text_engine.as_mut() {
                eng.set_mode(shell_text_mode);
                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                if let Some(dest_s) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    i18n::tr("Create link in..."),
                    i18n::tr("Target folder for symbolic link:"),
                    &st.cfg.desktop_dir.display().to_string(),
                    i18n::tr("Create"),
                    &mut repaint,
                ) {
                    let dest_dir = PathBuf::from(dest_s);
                    if allow_file_mutation(&dest_dir, test_mode) {
                        let _ = fs::create_dir_all(&dest_dir);
                        for src in &paths_sel {
                            if let Ok(dst) = item_ops::create_symlink_in(src, &dest_dir) {
                                if dest_dir == st.cfg.desktop_dir {
                                    st.undo.push(DesktopUndoAction::Create { path: dst });
                                    out.need_rescan = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        "item_copy_to_choose" => {
            if let Some(eng) = text_engine.as_mut() {
                eng.set_mode(shell_text_mode);
                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                if let Some(dest_s) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    i18n::tr("Copy to"),
                    i18n::tr("Destination folder:"),
                    &paths::home_dir().display().to_string(),
                    i18n::tr("Copy"),
                    &mut repaint,
                ) {
                    let dest_dir = PathBuf::from(dest_s);
                    dispatch_copy_move_job(false, &dest_dir, paths_sel, bg_wake, test_mode);
                }
            }
        }
        "item_move_to_choose" if allow_mut => {
            if let Some(eng) = text_engine.as_mut() {
                eng.set_mode(shell_text_mode);
                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                if let Some(dest_s) = item_dialogs::show_path_prompt_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    i18n::tr("Move to"),
                    i18n::tr("Destination folder:"),
                    &paths::home_dir().display().to_string(),
                    i18n::tr("Move"),
                    &mut repaint,
                ) {
                    let dest_dir = PathBuf::from(dest_s);
                    dispatch_copy_move_job(true, &dest_dir, paths_sel, bg_wake, test_mode);
                }
            }
        }
        "item_duplicate" if allow_mut => {
            if !paths_sel.is_empty() {
                let dest_dir = paths_sel[0]
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| st.cfg.desktop_dir.clone());
                if !test_mode && !paths::in_automation() {
                    dispatch_copy_move_job(false, &dest_dir, paths_sel, bg_wake, test_mode);
                } else {
                    let wake_c = bg_wake.clone();
                    std::thread::spawn(move || {
                        let mut undo_creates = Vec::new();
                        for src in &paths_sel {
                            if let Ok(dst) = item_ops::duplicate_path(src) {
                                undo_creates.push(dst);
                            }
                        }
                        wake_c.notify(BgJobDone {
                            need_rescan: true,
                            undo_creates,
                            ..BgJobDone::default()
                        });
                    });
                }
            }
        }
        "item_copy" | "item_cut" => {
            if !paths_sel.is_empty() {
                let is_cut = act == "item_cut";
                if let Some(cm) = clipboard.as_mut() {
                    cm.set_file_uris(conn, win, format_uri_list(&paths_sel), is_cut);
                }
                if is_cut {
                    st.cut_paths = paths_sel.into_iter().collect();
                } else {
                    st.cut_paths.clear();
                }
            }
        }
        "item_paste_into" => {
            if let Some(dir) = paths_sel.first().filter(|p| p.is_dir()).cloned() {
                let _ = paste_from_clipboard(conn, win, st, clipboard, &dir, None, false, bg_wake, test_mode);
            }
        }
        "item_copy_path" => {
            if !paths_sel.is_empty() {
                let txt = item_ops::format_copy_as_path(&paths_sel);
                if let Some(cm) = clipboard.as_mut() {
                    cm.set_text(conn, win, txt);
                }
            }
        }
        "item_rename" => {
            if let Some(hid) = hit_id {
                if let Some(&idx) = st.by_id.get(hid) {
                    st.rename = Some(InlineRename::start(&st.items[idx]));
                    cursors.set(conn, win, CursorKind::Text);
                }
            }
        }
        "item_edit_menu" | "item_arrange_menu" => {
            if let (Some(hid), Some(eng)) = (hit_id, text_engine.as_mut()) {
                if let Some(&idx) = st.by_id.get(hid) {
                    let it_clone = st.items[idx].clone();
                    eng.set_mode(shell_text_mode);
                    let raw = build_desktop_item_menu_raw(st, &it_clone, has_clip, light_menu);
                    let defaults = menu_order::default_menu_keys(&raw);
                    let start = menu_order::merge_order_keys(
                        st.menu_custom.order_for("items"),
                        &defaults,
                    );
                    let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                    if let Some(res) = menu_order::show_menu_arranger_dialog_titled(
                        conn,
                        screen_num,
                        win,
                        eng,
                        scale,
                        i18n::tr("Arrange menu — Desktop Items"),
                        i18n::tr("Arrange Desktop item right-click menu"),
                        &start,
                        &defaults,
                        st.menu_custom.hidden_for("items"),
                        &mut repaint,
                    ) {
                        if res.reset_default {
                            st.menu_custom.set_surface("items", Vec::new(), Vec::new());
                        } else {
                            st.menu_custom.set_surface("items", res.order, res.hidden);
                        }
                        let _ = st.menu_custom.save_to(&config_path());
                    }
                }
            }
        }
        "item_delete" => {
            if let Some(hid) = hit_id {
                if hid.starts_with("::") {
                    let ok = if let Some(eng) = text_engine.as_mut() {
                        eng.set_mode(shell_text_mode);
                        let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                        let lbl = st
                            .by_id
                            .get(hid)
                            .map(|&i| st.items[i].label.clone())
                            .unwrap_or_default();
                        let body = format!("{}: {lbl}?", i18n::tr("Hide built-in desktop icon?"));
                        dialogs::show_confirm_dialog(
                            conn,
                            screen_num,
                            win,
                            eng,
                            scale,
                            light_menu,
                            &ConfirmOpts {
                                title: i18n::tr("Delete"),
                                heading: i18n::tr("Hide built-in desktop icon?"),
                                body: &body,
                                confirm_label: i18n::tr("Remove"),
                                cancel_label: i18n::t(MsgKey::Cancel),
                                danger: true,
                            },
                            &mut repaint,
                        )
                    } else {
                        false
                    };
                    if ok {
                        let k = match hid {
                            "::pc" => "special.pc",
                            "::home" => "special.home",
                            "::trash" => "special.trash",
                            "::network" => "special.network",
                            "::control_panel" => "special.control_panel",
                            _ => "",
                        };
                        if !k.is_empty() {
                            persist_config_key(k, json!(false));
                            out.cfg_changed = true;
                        }
                    }
                } else if allow_mut && !paths_sel.is_empty() {
                    let ok = if let Some(eng) = text_engine.as_mut() {
                        eng.set_mode(shell_text_mode);
                        let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                        let body = format_trash_confirm_body(&paths_sel);
                        dialogs::show_confirm_dialog(
                            conn,
                            screen_num,
                            win,
                            eng,
                            scale,
                            light_menu,
                            &ConfirmOpts {
                                title: i18n::tr("Delete File"),
                                heading: i18n::tr("Move to Recycle Bin?"),
                                body: &body,
                                confirm_label: i18n::tr("Move to Recycle Bin"),
                                cancel_label: i18n::t(MsgKey::Cancel),
                                danger: false,
                            },
                            &mut repaint,
                        )
                    } else {
                        false
                    };
                    if ok {
                        trash_in_background(paths_sel, true, bg_wake);
                    }
                }
            }
        }
        "empty_trash" if allow_mut => {
            let ok = if let Some(eng) = text_engine.as_mut() {
                eng.set_mode(shell_text_mode);
                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    eng,
                    scale,
                    light_menu,
                    &ConfirmOpts {
                        title: i18n::tr("Empty Recycle Bin"),
                        heading: i18n::tr("Permanently delete all items in Recycle Bin?"),
                        body: i18n::tr("This action cannot be undone."),
                        confirm_label: i18n::tr("Empty"),
                        cancel_label: i18n::t(MsgKey::Cancel),
                        danger: true,
                    },
                    &mut repaint,
                )
            } else {
                false
            };
            if ok {
                let _ = empty_trash_in_background(bg_wake);
            }
        }
        "home_terminal" if allow_spawn => {
            spawn_detached("nfua-terminal", &[], Some(&paths::home_dir()));
        }
        "home_paste" => {
            let home_d = paths::home_dir();
            let _ = paste_from_clipboard(conn, win, st, clipboard, &home_d, None, false, bg_wake, test_mode);
        }
        "pc_manage" if allow_spawn => {
            spawn_detached("nfua-compmgmt", &[], Some(&paths::home_dir()));
        }
        "pc_map_drive" if allow_spawn => {
            spawn_detached("nfua-explorer", &["--map-drive"], Some(&paths::home_dir()));
        }
        "pc_disconnect_drive" if allow_spawn => {
            spawn_detached("nfua-explorer", &["--disconnect-drive"], Some(&paths::home_dir()));
        }
        "pc_pin_start" if !test_mode && !paths::in_automation() => {
            let _ = item_ops::pin_to_start("nfua-explorer");
        }
        "item_props" => {
            if let Some(hid) = hit_id {
                if let Some(&idx) = st.by_id.get(hid) {
                    let it = st.items[idx].clone();
                    if it.id == "::pc" {
                        if allow_spawn {
                            spawn_detached("nfua-settings", &["--system"], Some(&paths::home_dir()));
                        }
                    } else if it.id == "::network" {
                        if allow_spawn {
                            if let Some(bin) = item_ops::find_nfua_binary(&["nfua-network-rs", "nfua-network"]) {
                                spawn_detached(&bin.to_string_lossy(), &[], Some(&paths::home_dir()));
                            } else {
                                spawn_detached("nfua-settings", &["--page", "network"], Some(&paths::home_dir()));
                            }
                        }
                    } else if it.id == "::trash" {
                        if let Some(eng) = text_engine.as_mut() {
                            eng.set_mode(shell_text_mode);
                            let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                            let mut do_empty = || empty_trash_in_background(bg_wake);
                            if item_dialogs::show_recycle_bin_properties_dialog(
                                conn,
                                screen_num,
                                win,
                                eng,
                                icon_loader,
                                st.explorer_icons.as_deref(),
                                &st.folder_style,
                                scale,
                                allow_mut,
                                &mut do_empty,
                                &mut repaint,
                            ) {
                                out.need_rescan = true;
                            }
                        }
                    } else {
                        let prop_paths = if it.id == "::home" {
                            vec![paths::home_dir()]
                        } else if !paths_sel.is_empty() {
                            paths_sel
                        } else if let Some(p) = it.path {
                            vec![p]
                        } else {
                            Vec::new()
                        };
                        if !prop_paths.is_empty() {
                            if let Some(eng) = text_engine.as_mut() {
                                eng.set_mode(shell_text_mode);
                                let mut repaint = || present_repaint_synced(conn, surface, win, gc, depth);
                                let can_mod = prop_paths
                                    .iter()
                                    .all(|p| allow_file_mutation(p, test_mode));
                                let res = item_dialogs::show_file_properties_dialog(
                                    conn,
                                    screen_num,
                                    win,
                                    eng,
                                    icon_loader,
                                    st.explorer_icons.as_deref(),
                                    &st.folder_style,
                                    scale,
                                    &prop_paths,
                                    can_mod,
                                    &mut repaint,
                                );
                                if let Some((from, to)) = res.renamed {
                                    st.undo.push(DesktopUndoAction::Rename { from, to });
                                    out.need_rescan = true;
                                } else if res.shortcut_changed || res.perms_changed {
                                    out.need_rescan = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

struct DesktopAtoms {
    wm_type: Atom,
    wm_type_desktop: Atom,
    wm_type_dock: Atom,
    wm_state: Atom,
    state_below: Atom,
    state_sticky: Atom,
    state_skip_taskbar: Atom,
    state_skip_pager: Atom,
    state_fullscreen: Atom,
    state_max_h: Atom,
    state_max_v: Atom,
    state_hidden: Atom,
    wm_desktop: Atom,
    client_list: Atom,
    net_workarea: Atom,
    nfua_fullscreen_active: Atom,
    nfua_wallpaper_blur_seq: Atom,
    nfua_glass_live_users: Atom,
}

impl DesktopAtoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let a = |n: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, n)
                .map_err(|e| format!("{e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("{e}"))
        };
        Ok(Self {
            wm_type: a(b"_NET_WM_WINDOW_TYPE")?,
            wm_type_desktop: a(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
            wm_type_dock: a(b"_NET_WM_WINDOW_TYPE_DOCK")?,
            wm_state: a(b"_NET_WM_STATE")?,
            state_below: a(b"_NET_WM_STATE_BELOW")?,
            state_sticky: a(b"_NET_WM_STATE_STICKY")?,
            state_skip_taskbar: a(b"_NET_WM_STATE_SKIP_TASKBAR")?,
            state_skip_pager: a(b"_NET_WM_STATE_SKIP_PAGER")?,
            state_fullscreen: a(b"_NET_WM_STATE_FULLSCREEN")?,
            state_max_h: a(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            state_max_v: a(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            state_hidden: a(b"_NET_WM_STATE_HIDDEN")?,
            wm_desktop: a(b"_NET_WM_DESKTOP")?,
            client_list: a(b"_NET_CLIENT_LIST")?,
            net_workarea: a(b"_NET_WORKAREA")?,
            nfua_fullscreen_active: a(b"_NFUA_FULLSCREEN_ACTIVE")?,
            nfua_wallpaper_blur_seq: a(ATOM_WALLPAPER_BLUR_SEQ)?,
            nfua_glass_live_users: a(ATOM_GLASS_LIVE_USERS)?,
        })
    }
}

/// Resolve which procedural [`LiveScene`] the screensaver should render.
/// `"same"` follows `desktop_live_mode` when it is procedural, falling back to `AuroraSilk`.
pub(crate) fn resolve_screensaver_scene(ss_scene: &str, desktop_live_mode: &str) -> LiveScene {
    let trimmed = ss_scene.trim();
    let candidate = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("same") {
        LiveScene::parse(desktop_live_mode, "off")
    } else {
        LiveScene::parse(trimmed, "off")
    };
    if candidate.is_procedural() {
        candidate
    } else {
        LiveScene::AuroraSilk
    }
}

/// Whether the root window reports `_NFUA_FULLSCREEN_ACTIVE == 1`.
fn is_nfua_fullscreen_active(conn: &RustConnection, root: Window, atom: Atom) -> bool {
    conn.get_property(false, root, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32()?.next())
        .is_some_and(|v| v == 1)
}

/// Auto-inhibit the screensaver whenever `_NFUA_FULLSCREEN_ACTIVE == 1`, Game Mode is active,
/// or the session is locked.
fn is_screensaver_inhibited(conn: &RustConnection, root: Window, atoms: &DesktopAtoms) -> bool {
    is_game_mode_active()
        || is_session_locked_full()
        || is_nfua_fullscreen_active(conn, root, atoms.nfua_fullscreen_active)
}

/// Query X11 `MIT-SCREEN-SAVER` idle time in milliseconds on `root`.
/// Returns `None` gracefully if the extension is unavailable or the query fails.
fn query_x11_idle_ms(conn: &RustConnection, root: Window) -> Option<u32> {
    use x11rb::protocol::screensaver::ConnectionExt as _;
    conn.screensaver_query_info(root)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.ms_since_user_input)
}

/// Minimum pointer travel in pixels required to dismiss the screensaver (ignores sub-8 px jitter).
const SCREENSAVER_DISMISS_MOTION_PX: i32 = 8;
/// Initial grace window during `--preview-screensaver` so releasing the Preview button doesn't
/// immediately dismiss the preview via mouse jitter.
const SCREENSAVER_PREVIEW_GRACE: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreensaverInput {
    KeyPress,
    ButtonPress,
    Motion { dx: i32, dy: i32 },
}

/// Pure decision function for screensaver dismissal on user input.
fn screensaver_should_dismiss(input: ScreensaverInput, is_preview: bool, elapsed: Duration) -> bool {
    let past_grace = !is_preview || elapsed >= SCREENSAVER_PREVIEW_GRACE;
    match input {
        ScreensaverInput::KeyPress => true,
        ScreensaverInput::ButtonPress => past_grace,
        ScreensaverInput::Motion { dx, dy } => {
            if !past_grace {
                return false;
            }
            let dist2 = i64::from(dx) * i64::from(dx) + i64::from(dy) * i64::from(dy);
            dist2 > i64::from(SCREENSAVER_DISMISS_MOTION_PX) * i64::from(SCREENSAVER_DISMISS_MOTION_PX)
        }
    }
}

/// Create a 1x1 blank/invisible X11 cursor so the mouse pointer is hidden during screensaver.
fn create_blank_cursor(conn: &RustConnection, root: Window) -> Option<u32> {
    let pix = conn.generate_id().ok()?;
    let cid = conn.generate_id().ok()?;
    if conn.create_pixmap(1, pix, root, 1, 1).is_err() {
        return None;
    }
    let ok = conn.create_cursor(cid, pix, pix, 0, 0, 0, 0, 0, 0, 0, 0).is_ok();
    let _ = conn.free_pixmap(pix);
    if ok {
        Some(cid)
    } else {
        None
    }
}

/// Present a fullscreen borderless `override_redirect` screensaver overlay above all windows,
/// animating the configured procedural `live_engine` scene until the first keypress, button press,
/// or pointer movement > 8 px (with a 300 ms mouse-jitter grace when `is_preview` is true).
fn run_screensaver_overlay(
    conn: &RustConnection,
    screen_num: usize,
    cfg: &DesktopConfig,
    is_preview: bool,
) {
    use x11rb::protocol::xproto::{CreateGCAux, GrabMode};

    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scr_w = u32::from(screen.width_in_pixels).max(1);
    let scr_h = u32::from(screen.height_in_pixels).max(1);

    let Ok(ss_win) = conn.generate_id() else {
        return;
    };
    let Ok(ss_gc) = conn.generate_id() else {
        return;
    };
    let blank_cursor = create_blank_cursor(conn, root);

    let mut cw_aux = CreateWindowAux::new()
        .background_pixel(0)
        .override_redirect(1)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::KEY_PRESS
                | EventMask::BUTTON_PRESS
                | EventMask::POINTER_MOTION
                | EventMask::STRUCTURE_NOTIFY,
        );
    if let Some(cid) = blank_cursor {
        cw_aux = cw_aux.cursor(cid);
    }
    if conn
        .create_window(
            depth,
            ss_win,
            root,
            0,
            0,
            scr_w.min(u32::from(u16::MAX)) as u16,
            scr_h.min(u32::from(u16::MAX)) as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &cw_aux,
        )
        .is_err()
    {
        if let Some(cid) = blank_cursor {
            let _ = conn.free_cursor(cid);
        }
        return;
    }
    let _ = conn.create_gc(ss_gc, ss_win, &CreateGCAux::new());
    let _ = conn.configure_window(ss_win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    let _ = conn.map_window(ss_win);
    let _ = conn.flush();

    // Best-effort input grabs so the first key/click/motion dismisses immediately.
    let grab_mask = EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION;
    let _ = conn.grab_keyboard(false, ss_win, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC);
    let _ = conn.grab_pointer(
        false,
        ss_win,
        grab_mask,
        GrabMode::ASYNC,
        GrabMode::ASYNC,
        x11rb::NONE,
        blank_cursor.unwrap_or(x11rb::NONE),
        x11rb::CURRENT_TIME,
    );
    let _ = conn.flush();

    let mut anchor: Option<(i32, i32)> = conn
        .query_pointer(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (i32::from(r.root_x), i32::from(r.root_y)));

    let scene = resolve_screensaver_scene(&cfg.screensaver_scene, &cfg.live_mode);
    let mut engines = LiveEngines::new();
    apply_live_color(cfg, &mut engines);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, scr_w, scr_h);
    let mut adaptive = AdaptiveFps::new();
    let base_fps = cfg.live_fps.clamp(MIN_LIVE_FPS as u32, MAX_LIVE_FPS as u32);
    let mut clock = PhaseClock::default();
    let mut phase = clock.get();
    let started = Instant::now();
    let mut last_tick = Instant::now();
    let mut next_deadline = last_tick;
    let mut last_lock_check = Instant::now();
    let mut pending_sync = false;

    // Paint initial frame immediately so there is no black flash.
    engines.render_bgra(&scene, surf.pixels_mut(), scr_w, scr_h, phase);
    present_full_tracked(conn, &surf, ss_win, ss_gc, depth, &mut pending_sync);
    let _ = conn.flush();
    let mut surface_valid = true;

    let xfd = conn.stream().as_raw_fd();
    let mut dismissed = false;
    while !dismissed && !STOP_REQUESTED.load(Ordering::Relaxed) {
        let elapsed = started.elapsed();
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::KeyPress(_) => {
                    if screensaver_should_dismiss(ScreensaverInput::KeyPress, is_preview, elapsed) {
                        dismissed = true;
                        break;
                    }
                }
                Event::ButtonPress(_) => {
                    if screensaver_should_dismiss(ScreensaverInput::ButtonPress, is_preview, elapsed) {
                        dismissed = true;
                        break;
                    }
                }
                Event::MotionNotify(e) => {
                    let rx = i32::from(e.root_x);
                    let ry = i32::from(e.root_y);
                    if is_preview && elapsed < SCREENSAVER_PREVIEW_GRACE {
                        anchor = Some((rx, ry));
                    } else if let Some((ax, ay)) = anchor {
                        if screensaver_should_dismiss(
                            ScreensaverInput::Motion { dx: rx - ax, dy: ry - ay },
                            is_preview,
                            elapsed,
                        ) {
                            dismissed = true;
                            break;
                        }
                    } else {
                        anchor = Some((rx, ry));
                    }
                }
                Event::Expose(e) if e.window == ss_win && e.count == 0 => {
                    sync_shm_if_pending(conn, &mut pending_sync);
                    present_full_tracked(conn, &surf, ss_win, ss_gc, depth, &mut pending_sync);
                    let _ = conn.flush();
                }
                _ => {}
            }
        }
        if dismissed {
            break;
        }
        if last_lock_check.elapsed() >= Duration::from_millis(500) {
            last_lock_check = Instant::now();
            if is_session_locked_full() {
                break;
            }
        }

        let fps = adaptive.fps(base_fps).max(1) as u64;
        let interval = fps_interval(fps);
        // Software-timer pacing: tight timer slack for sub-2 ms frames.
        display_hz::set_frame_timerslack(Some(interval));
        let now = Instant::now();
        if now >= next_deadline {
            let dt_s = now.saturating_duration_since(last_tick).as_secs_f64().min(0.25);
            last_tick = now;
            next_deadline = if now.saturating_duration_since(next_deadline) > interval.saturating_mul(2) {
                now + interval
            } else {
                next_deadline + interval
            };
            let ideal_dt = interval.as_secs_f64();
            let step_dt = if dt_s >= ideal_dt * 0.5 && dt_s <= ideal_dt * 1.5 {
                ideal_dt
            } else {
                dt_s
            };
            phase = clock.advance(step_dt, cfg.live_speed);
            let t0 = Instant::now();
            sync_shm_if_pending(conn, &mut pending_sync);
            let dirty = engines.render_bgra_dirty(&scene, surf.pixels_mut(), scr_w, scr_h, phase, surface_valid);
            let cpu_ms = t0.elapsed().as_secs_f64() * 1000.0;
            adaptive.record(cpu_ms as f32, base_fps);
            present_live_dirty(conn, &surf, ss_win, ss_gc, depth, &dirty, scr_w, scr_h, &mut pending_sync);
            let _ = conn.flush();
            surface_valid = true;
        }

        let rem = next_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        if !rem.is_zero() {
            let mut pfd = libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            };
            let _ = display_hz::ppoll_ns(std::slice::from_mut(&mut pfd), Some(rem));
        }
    }
    display_hz::set_frame_timerslack(None);

    sync_shm_if_pending(conn, &mut pending_sync);
    let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
    let _ = conn.unmap_window(ss_win);
    let _ = conn.destroy_window(ss_win);
    if let Some(cid) = blank_cursor {
        let _ = conn.free_cursor(cid);
    }
    let _ = conn.free_gc(ss_gc);
    surf.release(conn);
    let _ = conn.flush();
    shm_surface::trim_heap();
}

/// Standalone `--preview-screensaver` entry point when `nfua-desktop` daemon is not running.
fn run_screensaver_standalone() -> i32 {
    let _lock_watch = if !paths::in_test() {
        Some(start_lockwatch())
    } else {
        None
    };
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{APP}: cannot open X11 display for screensaver preview");
        return 1;
    };
    let cfg = load_config();
    run_screensaver_overlay(&conn, screen_num, &cfg, true);
    0
}

/// How long `SparseOverlayCache` RAM is retained after entering `live_paused` so brief
/// Alt+Tab / maximize / unmaximize cycles resume with zero 30-60 ms rebuild hitch.
const SPARSE_OVERLAY_PAUSE_KEEP: Duration = Duration::from_secs(10);

/// Only root `_NET_CLIENT_LIST` / `_NFUA_FULLSCREEN_ACTIVE` property updates affect covered-window
/// auto-pause; ignoring unrelated root / own-window property churn avoids pointless X11 scans.
#[inline]
fn property_notify_triggers_pause_recheck(
    window: Window,
    root: Window,
    atom: Atom,
    atoms: &DesktopAtoms,
) -> bool {
    window == root && (atom == atoms.client_list || atom == atoms.nfua_fullscreen_active)
}

/// Exact remaining sleep duration until the 350 ms pause-recheck debounce expires (1 wakeup
/// instead of triple 120 ms wakeups).
#[inline]
fn pause_recheck_timeout_ms(elapsed: Duration) -> i32 {
    Duration::from_millis(350)
        .saturating_sub(elapsed)
        .as_millis()
        .clamp(1, 350) as i32
}

/// Whether the periodic screensaver idle poll should be suppressed because the desktop is already
/// paused for `game_mode` or `locked` (both always inhibit the screensaver).
#[inline]
fn screensaver_poll_suppressed_by_pause(live_paused: bool, pause_reason: Option<&str>) -> bool {
    live_paused && matches!(pause_reason, Some("game_mode" | "locked"))
}

/// Whether `SparseOverlayCache` RAM should be freed after being continuously paused.
#[inline]
fn should_evict_sparse_overlay_on_pause(paused_since: Option<Instant>, now: Instant) -> bool {
    paused_since.is_some_and(|t| now.saturating_duration_since(t) >= SPARSE_OVERLAY_PAUSE_KEEP)
}

/// Whether a window may pause the live wallpaper as "covering" it: only mapped, managed windows.
/// Override-redirect windows (the desktop's own context menu, tooltips, drag ghosts, OSDs) are
/// transient overlays, never covering ones, whatever their size.
fn may_cover_desktop(viewable: bool, override_redirect: bool) -> bool {
    viewable && !override_redirect
}

/// Fast non-X11 auto-pause reasons (`game_mode`, `locked`, `battery`) — all cached/non-blocking,
/// zero X11 round trips. Safe to run on the 1.5 s heartbeat without stalling the live render loop.
fn detect_fast_pause_reason(
    pause_on_battery: bool,
    pause_in_games: bool,
) -> Option<&'static str> {
    if pause_in_games && is_game_mode_active() {
        return Some("game_mode");
    }
    if is_session_locked_full() {
        return Some("locked");
    }
    if pause_on_battery && is_on_battery_power() {
        return Some("battery");
    }
    None
}

/// X11 covered-window auto-pause scan (`fullscreen`, `maximized`, `covered`).
/// Only run on initial start, explicit IPC queries, or actual window map/unmap/configure/stacking
/// events — never on the 1.5 s heartbeat.
fn detect_covered_pause_reason(
    conn: &RustConnection,
    root: Window,
    self_win: Window,
    atoms: &DesktopAtoms,
    scr_w: i32,
    scr_h: i32,
    pause_on_covered: bool,
) -> Option<&'static str> {
    if !pause_on_covered {
        return None;
    }

    let mut wins: Vec<Window> = conn
        .get_property(false, root, atoms.client_list, AtomEnum::ANY, 0, 2048)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().map(|it| it.filter(|&w| w != 0).collect()))
        .unwrap_or_default();
    if wins.is_empty() {
        if let Ok(Ok(rep)) = conn.query_tree(root).map(|c| c.reply()) {
            wins = rep.children;
        }
    }
    // Batched: send every window's 4 requests first, then collect the replies in stacking order
    // (one pipelined round trip instead of 4 per window).
    let pending: Vec<_> = wins
        .into_iter()
        .filter(|&w| w != self_win && w != 0)
        .filter_map(|w| {
            let c_attr = conn.get_window_attributes(w).ok()?;
            let c_geom = conn.get_geometry(w).ok()?;
            let c_state = conn.get_property(false, w, atoms.wm_state, AtomEnum::ANY, 0, 16).ok()?;
            let c_type = conn.get_property(false, w, atoms.wm_type, AtomEnum::ANY, 0, 8).ok()?;
            Some((c_attr, c_geom, c_state, c_type))
        })
        .collect();
    let _ = conn.flush();
    for (c_attr, c_geom, c_state, c_type) in pending {
        let Ok(attr) = c_attr.reply() else {
            continue;
        };
        if !may_cover_desktop(attr.map_state == MapState::VIEWABLE, attr.override_redirect) {
            continue;
        }
        let types: Vec<u32> = c_type
            .reply()
            .ok()
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        if types.contains(&atoms.wm_type_desktop) || types.contains(&atoms.wm_type_dock) {
            continue;
        }
        let states: Vec<u32> = c_state
            .reply()
            .ok()
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        if states.contains(&atoms.state_hidden) {
            continue;
        }
        if states.contains(&atoms.state_fullscreen) {
            return Some("fullscreen");
        }
        if states.contains(&atoms.state_max_h) && states.contains(&atoms.state_max_v) {
            return Some("maximized");
        }
        if let Ok(g) = c_geom.reply() {
            if (g.width as i32) >= (scr_w * 95 / 100) && (g.height as i32) >= (scr_h * 95 / 100) {
                return Some("covered");
            }
        }
    }
    None
}

fn save_surface_png(surface: &ShmSurface, path: &Path) -> Result<(), String> {
    if surface.width() == 0 || surface.height() == 0 {
        return Err("surface empty".into());
    }
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let file = File::create(path).map_err(|e| format!("create png: {e}"))?;
    let mut enc = png::Encoder::new(BufWriter::new(file), surface.width(), surface.height());
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
    let bgra = surface.pixels();
    let mut rgba = vec![0u8; bgra.len()];
    for (dst, src) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(bgra.as_chunks::<4>().0.iter()) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }
    writer
        .write_image_data(&rgba)
        .map_err(|e| format!("png write: {e}"))
}

// ---------------------------------------------------------------------------
// Lazy Clean Wallpaper Tile Cache (Sub-ms Redraws Without 4K PNG Re-decode!)
// ---------------------------------------------------------------------------

const TILE_SZ: u32 = 128;

/// Freed heap bytes after which the next idle moment calls `malloc_trim(0)`.
const TRIM_AFTER_FREED: usize = 1 << 20;

/// Compact premultiplied-alpha cache of the desktop icons/labels/selection overlay, extracted via
/// exact 2-pass black/white difference matting. Rebuilt ONLY when icons/hover/selection/marquee
/// change, allowing 4K procedural live wallpapers (`aurora-silk` / `starfield`) to composite 200+
/// desktop icons + 3-pass drop shadows in < 0.8 ms (enabling silky 144 FPS at native 4K!).
struct SparseOverlayCache {
    valid: bool,
    w: u32,
    h: u32,
    thumb_gen: u64,
    static_sig: u64,
    /// Sorted by byte offset (built in scan order).
    pixels: Vec<OverlayPx>,
    /// `row_start[y]` = first entry of `pixels` on row `y` or later (`h + 1` entries).
    row_start: Vec<u32>,
}

impl SparseOverlayCache {
    fn new() -> Self {
        Self {
            valid: false,
            w: 0,
            h: 0,
            thumb_gen: 0,
            static_sig: 0,
            pixels: Vec::new(),
            row_start: Vec::new(),
        }
    }

    fn has_ram(&self) -> bool {
        self.valid || self.pixels.capacity() > 0 || self.row_start.capacity() > 0
    }

    fn clear_ram(&mut self) {
        if !self.has_ram() {
            return;
        }
        self.valid = false;
        self.pixels.clear();
        self.pixels.shrink_to_fit();
        self.row_start.clear();
        self.row_start.shrink_to_fit();
    }

    #[cfg(test)]
    fn compute_static_sig(st: &DesktopState) -> u64 {
        Self::compute_static_sig_ex(st, false)
    }

    fn compute_static_sig_ex(st: &DesktopState, ignore_selection: bool) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x100000001b3);
        };
        mix(st.cfg.show_icons as u64);
        mix(st.cfg.icon_size as u64);
        mix(st.cfg.shortcut_arrow as u64);
        mix(st.cfg.label_shadow as u64);
        mix(st.cfg.label_smooth as u64);
        mix(st.cfg.thumbnails as u64);
        mix(st.window_active as u64);
        mix(st.kbd_focus as u64);
        mix(st.trash_full as u64);
        mix(st.scale.to_bits() as u64);
        mix(st.items.len() as u64);
        mix(if ignore_selection { 0 } else { st.selected.len() as u64 });
        mix(st.cut_paths.len() as u64);
        let mut cut_xor: u64 = 0;
        for p in &st.cut_paths {
            let mut ph: u64 = 0xcbf29ce484222325;
            for &b in p.as_os_str().as_bytes() {
                ph ^= u64::from(b);
                ph = ph.wrapping_mul(0x100000001b3);
            }
            cut_xor ^= ph;
        }
        mix(cut_xor);
        for &b in st.folder_style.as_bytes() {
            mix(u64::from(b));
        }
        mix(0xfc);
        for b in st.editing_id().unwrap_or("").bytes() {
            mix(u64::from(b));
        }
        mix(0xfd);
        mix(st.area.x.to_bits());
        mix(st.area.y.to_bits());
        mix(st.area.w.to_bits());
        mix(st.area.h.to_bits());
        mix(st.cw.to_bits());
        mix(st.ch.to_bits());
        mix(st.icon_top.to_bits());
        mix(st.cfg.label_lines as u64);
        mix(st.cfg.label_size_pt.to_bits() as u64);
        mix(st.cfg.label_line_height.to_bits());
        if !ignore_selection {
            if let Some(ref cur) = st.current {
                for b in cur.as_bytes() {
                    mix(*b as u64);
                }
            }
        }
        for it in &st.items {
            for b in it.id.as_bytes() {
                mix(*b as u64);
            }
            mix(0xff);
            for b in it.label.as_bytes() {
                mix(*b as u64);
            }
            mix(0xfe);
            mix(((it.is_hidden as u64) << 2) | ((it.arrow as u64) << 1) | (it.is_dir as u64));
            if let Some(icon) = it
                .launcher
                .as_ref()
                .filter(|l| l.trusted)
                .and_then(|l| l.icon.as_deref())
            {
                for &b in icon.as_bytes() {
                    mix(u64::from(b));
                }
            }
            mix(0xfb);
            if let Some(&(gx, gy)) = st.layout.pos.get(&it.id) {
                mix(gx.to_bits());
                mix(gy.to_bits());
            }
            if !ignore_selection && st.selected.contains(&it.id) {
                mix(0x9e3779b97f4a7c15);
            }
        }
        h
    }

    /// Rebuild the cache when stale. Returns `true` when it was rebuilt: the rebuild draws on
    /// `surface`, so its pixels must be repainted in full afterwards.
    fn ensure_built(
        &mut self,
        surface: &mut ShmSurface,
        st: &mut DesktopState,
        eng: &mut Option<TextEngine>,
        icon_loader: &mut IconLoader,
        shell_text_mode: TextMode,
    ) -> bool {
        self.ensure_built_ex(surface, st, eng, icon_loader, shell_text_mode, false)
    }

    /// Like [`Self::ensure_built`], optionally ignoring `st.selected` / `st.current` so active
    /// rubber-band lasso highlighting never triggers 4K dual-pass overlay rebuilds per icon crossed.
    fn ensure_built_ex(
        &mut self,
        surface: &mut ShmSurface,
        st: &mut DesktopState,
        eng: &mut Option<TextEngine>,
        icon_loader: &mut IconLoader,
        shell_text_mode: TextMode,
        ignore_selection: bool,
    ) -> bool {
        let cur_gen = crate::icons::video_thumb_generation();
        let sig = Self::compute_static_sig_ex(st, ignore_selection);
        if self.valid
            && self.w == surface.width()
            && self.h == surface.height()
            && self.thumb_gen == cur_gen
            && self.static_sig == sig
        {
            return false;
        }
        self.w = surface.width();
        self.h = surface.height();
        self.thumb_gen = cur_gen;
        self.static_sig = sig;
        self.pixels.clear();
        self.row_start.clear();
        if !st.cfg.show_icons {
            self.row_start = vec![0; self.h as usize + 1];
            self.valid = true;
            return false;
        }
        let saved_sel = if ignore_selection {
            Some((std::mem::take(&mut st.selected), st.current.take()))
        } else {
            None
        };
        // Pass 1: render static icons (no hover/drag/lasso!) over solid black -> C_black = alpha * C_fg
        surface.clear((0, 0, 0));
        draw_desktop_base_icons(surface, st, eng, icon_loader, shell_text_mode, false, None);
        let over_black = surface.pixels().to_vec();

        // Pass 2: render static icons over solid white -> C_white = alpha * C_fg + (1 - alpha) * 255
        surface.clear((255, 255, 255));
        draw_desktop_base_icons(surface, st, eng, icon_loader, shell_text_mode, false, None);
        let over_white = surface.pixels();
        if let Some((sel, cur)) = saved_sel {
            st.selected = sel;
            st.current = cur;
        }

        let len = over_black.len().min(over_white.len());
        let mut off = 0usize;
        while off + 3 < len {
            let bb = over_black[off];
            let bg = over_black[off + 1];
            let br = over_black[off + 2];
            let wb = over_white[off];
            let wg = over_white[off + 1];
            let wr = over_white[off + 2];
            if bb != 0 || bg != 0 || br != 0 || wb != 255 || wg != 255 || wr != 255 {
                let inv_b = wb.saturating_sub(bb) as u16;
                let inv_g = wg.saturating_sub(bg) as u16;
                let inv_r = wr.saturating_sub(br) as u16;
                let inv_a = ((inv_b + inv_g + inv_r + 1) / 3).min(255) as u8;
                self.pixels.push(OverlayPx {
                    off: off as u32,
                    pb: bb,
                    pg: bg,
                    pr: br,
                    inv_a,
                });
            }
            off += 4;
        }
        drop(over_black);
        self.row_start = build_overlay_row_index(&self.pixels, self.w as usize * 4, self.h as usize);
        self.valid = true;
        true
    }

    fn composite_into(&self, dst: &mut [u8]) {
        composite_overlay_all(dst, &self.pixels);
    }

    /// Composite only rows `[y0, y1)` (ribbon-band frames).
    fn composite_rows(&self, dst: &mut [u8], y0: u32, y1: u32) {
        composite_overlay_rows(dst, &self.pixels, &self.row_start, y0 as usize, y1 as usize);
    }

    /// Composite only inside `r` (dirty-rect frames).
    fn composite_rect(&self, dst: &mut [u8], r: DirtyRect) {
        composite_overlay_rect(dst, &self.pixels, &self.row_start, self.w as usize * 4, r);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HoverStamp {
    id: String,
    selected: bool,
    rect: DirtyRect,
}

/// Preserves the clean (wallpaper + static icon) pixels beneath the single hovered icon cell so
/// moving the cursor over desktop icons during an active procedural live wallpaper updates only
/// the 1–2 touched cells incrementally (~0.4% of 4K) without triggering a full-frame redraw.
struct HoverLayer {
    active: Option<HoverStamp>,
    clean_bgra: Vec<u8>,
}

impl HoverLayer {
    fn new() -> Self {
        Self {
            active: None,
            clean_bgra: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.active = None;
        self.clean_bgra.clear();
    }

    fn restore(&mut self, surface: &mut ShmSurface) -> Option<HoverStamp> {
        let prev = self.active.take()?;
        let r = prev.rect;
        let sw = surface.width() as i32;
        let sh = surface.height() as i32;
        let rw = (r.x1 - r.x0).max(0) as usize;
        let rh = (r.y1 - r.y0).max(0) as usize;
        if r.x0 >= 0 && r.y0 >= 0 && r.x1 <= sw && r.y1 <= sh && self.clean_bgra.len() == rw * rh * 4 {
            let stride = sw as usize * 4;
            let row_bytes = rw * 4;
            let pixels = surface.pixels_mut();
            for row in 0..rh {
                let dst_off = (r.y0 as usize + row) * stride + r.x0 as usize * 4;
                let src_off = row * row_bytes;
                pixels[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&self.clean_bgra[src_off..src_off + row_bytes]);
            }
        }
        Some(prev)
    }

    fn apply(
        &mut self,
        surface: &mut ShmSurface,
        st: &mut DesktopState,
        eng: &mut Option<TextEngine>,
    ) -> Option<HoverStamp> {
        self.active = None;
        if !st.cfg.show_icons || dynamic_overlay_active(st) {
            return None;
        }
        let hid = st.hover.as_deref()?.to_string();
        if !st.by_id.contains_key(&hid) {
            return None;
        }
        let sel = st.selected.contains(&hid);
        let full = st.full_ids().contains(&hid);
        let fr = st.frame_rect(&hid, full, None, eng.as_mut());
        let dpr = st.scale as f64;
        let to_px = |v: f64| (v * dpr).round() as i32;
        let fx = to_px(fr.x);
        let fy = to_px(fr.y);
        let fw = to_px(fr.w);
        let fh = to_px(fr.h);
        let sw = surface.width() as i32;
        let sh = surface.height() as i32;
        let r = DirtyRect {
            x0: fx.clamp(0, sw),
            y0: fy.clamp(0, sh),
            x1: (fx + fw).clamp(0, sw),
            y1: (fy + fh).clamp(0, sh),
        };
        if r.is_empty() {
            return None;
        }
        let rw = (r.x1 - r.x0) as usize;
        let rh = (r.y1 - r.y0) as usize;
        let stride = sw as usize * 4;
        let row_bytes = rw * 4;
        self.clean_bgra.clear();
        self.clean_bgra.resize(row_bytes * rh, 0);
        {
            let pixels = surface.pixels();
            for row in 0..rh {
                let src_off = (r.y0 as usize + row) * stride + r.x0 as usize * 4;
                let dst_off = row * row_bytes;
                self.clean_bgra[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&pixels[src_off..src_off + row_bytes]);
            }
        }
        let (fill, edge) = if sel {
            (SELHOT_FILL, SELHOT_EDGE)
        } else {
            (HOT_FILL, HOT_EDGE)
        };
        let border_t = st.scale.round().max(1.0) as i32;
        blend_fill(surface, fx, fy, fw, fh, fill.0, fill.1);
        blend_stroke_rect(surface, fx, fy, fw, fh, border_t, edge.0, edge.1);
        let stamp = HoverStamp {
            id: hid,
            selected: sel,
            rect: r,
        };
        self.active = Some(stamp.clone());
        Some(stamp)
    }
}

/// Dynamic overlays that require a full dynamic redraw (excluding lasso, which uses
/// [`LiveLassoLayer`] incrementally over procedural live wallpapers).
fn non_lasso_dynamic_overlay_active(st: &DesktopState) -> bool {
    st.drop_hot.is_some()
        || st.drag.as_ref().is_some_and(|d| d.active)
        || st.rename.is_some()
}

/// Anything drawn per frame on top of the cached icon overlay that requires a full dynamic pass
/// (drop target highlight, active drag ghosts, rename box, rubber band). Single-item hover uses
/// [`HoverLayer`] incrementally so hovering desktop icons stays partial-rect at 4K!
fn dynamic_overlay_active(st: &DesktopState) -> bool {
    non_lasso_dynamic_overlay_active(st) || st.lasso.is_some()
}

/// Incremental rubber-band + selection layer over procedural live wallpapers.
///
/// Holds a temporary clean frame (animated live wallpaper + cached unselected static icons,
/// allocated ONLY while dragging a rubber band and freed immediately on release) so:
/// 1. Crossing icons never triggers 4K dual-pass `SparseOverlayCache` rebuilds (~35 ms stall).
/// 2. Live wallpaper stays 100% incremental instead of falling back to full 4K redraws.
/// 3. Even a large 4K rubber band only updates `wp_dirty ∪ band_dirty ∪ toggled_icons`.
struct LiveLassoLayer {
    clean_bgra: Vec<u8>,
    w: u32,
    h: u32,
    shown_band: Option<PxRect>,
    shown_sel: HashMap<String, PxRect>,
    valid: bool,
}

impl LiveLassoLayer {
    fn new() -> Self {
        Self {
            clean_bgra: Vec::new(),
            w: 0,
            h: 0,
            shown_band: None,
            shown_sel: HashMap::new(),
            valid: false,
        }
    }

    fn is_active(&self) -> bool {
        self.valid
    }

    fn clear(&mut self) {
        self.valid = false;
        self.w = 0;
        self.h = 0;
        self.shown_band = None;
        self.shown_sel.clear();
        self.clean_bgra = Vec::new();
    }

    fn copy_rect_from_clean(clean: &[u8], surface: &mut ShmSurface, r: PxRect) {
        let sw = surface.width() as i32;
        let sh = surface.height() as i32;
        let r = r.clip(sw, sh);
        if r.is_empty() {
            return;
        }
        let stride = sw as usize * 4;
        let row_bytes = (r.x1 - r.x0) as usize * 4;
        let x_off = r.x0 as usize * 4;
        let dst = surface.pixels_mut();
        if clean.len() < sh as usize * stride || dst.len() < sh as usize * stride {
            return;
        }
        for y in r.y0 as usize..r.y1 as usize {
            let off = y * stride + x_off;
            dst[off..off + row_bytes].copy_from_slice(&clean[off..off + row_bytes]);
        }
    }

    fn draw_sel_frame_clipped(surface: &mut ShmSurface, fr: PxRect, border_t: i32, clip: PxRect) {
        let part = fr.intersect(clip);
        if part.is_empty() {
            return;
        }
        blend_fill(
            surface,
            part.x0,
            part.y0,
            part.x1 - part.x0,
            part.y1 - part.y0,
            SEL_FILL.0,
            SEL_FILL.1,
        );
        let t = border_t.max(1);
        let edges = [
            PxRect { x0: fr.x0, y0: fr.y0, x1: fr.x1, y1: (fr.y0 + t).min(fr.y1) },
            PxRect { x0: fr.x0, y0: (fr.y1 - t).max(fr.y0), x1: fr.x1, y1: fr.y1 },
            PxRect {
                x0: fr.x0,
                y0: (fr.y0 + t).min(fr.y1),
                x1: (fr.x0 + t).min(fr.x1),
                y1: (fr.y1 - t).max(fr.y0),
            },
            PxRect {
                x0: (fr.x1 - t).max(fr.x0),
                y0: (fr.y0 + t).min(fr.y1),
                x1: fr.x1,
                y1: (fr.y1 - t).max(fr.y0),
            },
        ];
        for er in edges {
            let ep = er.intersect(clip);
            if !ep.is_empty() {
                blend_fill(
                    surface,
                    ep.x0,
                    ep.y0,
                    ep.x1 - ep.x0,
                    ep.y1 - ep.y0,
                    SEL_EDGE.0,
                    SEL_EDGE.1,
                );
            }
        }
    }

    fn finish_and_restore(&mut self, surface: &mut ShmSurface) -> Vec<DirtyRect> {
        let mut restored = Vec::new();
        if self.valid && self.w == surface.width() && self.h == surface.height() {
            if let Some(b) = self.shown_band {
                Self::copy_rect_from_clean(&self.clean_bgra, surface, b);
                restored.push(DirtyRect { x0: b.x0, y0: b.y0, x1: b.x1, y1: b.y1 });
            }
            for &r in self.shown_sel.values() {
                Self::copy_rect_from_clean(&self.clean_bgra, surface, r);
                restored.push(DirtyRect { x0: r.x0, y0: r.y0, x1: r.x1, y1: r.y1 });
            }
        }
        self.clear();
        restored
    }

    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        surface: &mut ShmSurface,
        engines: &mut LiveEngines,
        scene: &LiveScene,
        overlay: &SparseOverlayCache,
        hover_layer: &mut HoverLayer,
        st: &mut DesktopState,
        eng: &mut Option<TextEngine>,
        scr_w: u32,
        scr_h: u32,
        phase: f32,
        can_seed_from_surface: bool,
    ) -> LiveDirty {
        let need_len = (scr_w as usize).saturating_mul(scr_h as usize).saturating_mul(4);
        let sw = scr_w as i32;
        let sh = scr_h as i32;
        let full_px = PxRect::sized(0, 0, sw, sh);

        let mut extra_rects: Vec<PxRect> = Vec::new();
        let wp_dirty =
            if self.valid && self.w == scr_w && self.h == scr_h && self.clean_bgra.len() == need_len {
                let raw = engines.render_bgra_dirty(scene, &mut self.clean_bgra, scr_w, scr_h, phase, true);
                let d = normalize_live_dirty(raw, true, scr_w, scr_h);
                composite_live_dirty_overlay_slice(&mut self.clean_bgra, overlay, &d);
                d
            } else {
                self.w = scr_w;
                self.h = scr_h;
                self.shown_band = None;
                self.shown_sel.clear();
                if can_seed_from_surface && surface.pixels().len() == need_len {
                    if let Some(prev_hover) = hover_layer.restore(surface) {
                        let hr = prev_hover.rect;
                        extra_rects.push(PxRect { x0: hr.x0, y0: hr.y0, x1: hr.x1, y1: hr.y1 });
                    }
                    self.clean_bgra.clear();
                    self.clean_bgra.extend_from_slice(surface.pixels());
                    let raw = engines.render_bgra_dirty(scene, &mut self.clean_bgra, scr_w, scr_h, phase, true);
                    let d = normalize_live_dirty(raw, true, scr_w, scr_h);
                    composite_live_dirty_overlay_slice(&mut self.clean_bgra, overlay, &d);
                    self.valid = true;
                    d
                } else {
                    hover_layer.clear();
                    self.clean_bgra.resize(need_len, 0);
                    let raw = engines.render_bgra_dirty(scene, &mut self.clean_bgra, scr_w, scr_h, phase, false);
                    let d = normalize_live_dirty(raw, false, scr_w, scr_h);
                    composite_live_dirty_overlay_slice(&mut self.clean_bgra, overlay, &d);
                    self.valid = true;
                    LiveDirty::Full
                }
            };

        let cur_band = st.lasso_px().map(|r| r.clip(sw, sh)).filter(|r| !r.is_empty());
        let edge = st.band_px();
        let dpr = st.scale as f64;
        let border_t = st.scale.round().max(1.0) as i32;

        let mut cur_sel: HashMap<String, PxRect> = HashMap::new();
        if st.cfg.show_icons {
            let sel_ids: Vec<String> = st.selected.iter().cloned().collect();
            for id in sel_ids {
                if st.by_id.contains_key(&id) {
                    let fr = st.frame_rect(&id, false, None, eng.as_mut());
                    let r = PxRect::sized(
                        (fr.x * dpr).round() as i32,
                        (fr.y * dpr).round() as i32,
                        (fr.w * dpr).round() as i32,
                        (fr.h * dpr).round() as i32,
                    )
                    .clip(sw, sh);
                    if !r.is_empty() {
                        cur_sel.insert(id, r);
                    }
                }
            }
        }

        if wp_dirty == LiveDirty::Full {
            if surface.pixels().len() == self.clean_bgra.len() {
                surface.pixels_mut().copy_from_slice(&self.clean_bgra);
            }
            for &sr in cur_sel.values() {
                Self::draw_sel_frame_clipped(surface, sr, border_t, full_px);
            }
            if let Some(b) = cur_band {
                lasso::draw_band(surface, b, edge, full_px);
            }
            self.shown_band = cur_band;
            self.shown_sel = cur_sel;
            return LiveDirty::Full;
        }

        let mut update_rects: Vec<PxRect> = extra_rects;
        match &wp_dirty {
            LiveDirty::Band { y0, y1 } => {
                if *y1 > *y0 {
                    update_rects.push(PxRect { x0: 0, y0: *y0 as i32, x1: sw, y1: *y1 as i32 });
                }
            }
            LiveDirty::Rects(rects) => {
                for &r in rects {
                    let pr = PxRect { x0: r.x0, y0: r.y0, x1: r.x1, y1: r.y1 }.clip(sw, sh);
                    if !pr.is_empty() {
                        update_rects.push(pr);
                    }
                }
            }
            LiveDirty::Full => {}
        }
        for br in lasso::band_dirty(self.shown_band, cur_band, edge) {
            let pr = br.clip(sw, sh);
            if !pr.is_empty() {
                update_rects.push(pr);
            }
        }
        for (id, &old_r) in &self.shown_sel {
            if cur_sel.get(id) != Some(&old_r) {
                update_rects.push(old_r);
            }
        }
        for (id, &new_r) in &cur_sel {
            if self.shown_sel.get(id) != Some(&new_r) {
                update_rects.push(new_r);
            }
        }

        let sel_list: Vec<PxRect> = cur_sel.values().copied().collect();
        for &r in &update_rects {
            Self::copy_rect_from_clean(&self.clean_bgra, surface, r);
            for &sr in &sel_list {
                if !sr.intersect(r).is_empty() {
                    Self::draw_sel_frame_clipped(surface, sr, border_t, r);
                }
            }
            if let Some(b) = cur_band {
                lasso::draw_band(surface, b, edge, r);
            }
        }

        self.shown_band = cur_band;
        self.shown_sel = cur_sel;

        let dirty_rects: Vec<DirtyRect> = update_rects
            .into_iter()
            .map(|r| DirtyRect { x0: r.x0, y0: r.y0, x1: r.x1, y1: r.y1 })
            .collect();
        normalize_live_dirty(LiveDirty::Rects(dirty_rects), true, scr_w, scr_h)
    }
}

/// Events that never draw on the backbuffer while a live wallpaper runs (window stacking,
/// properties, exposures, pointer motion: anything they change sets `need_full_redraw`).
fn live_benign_event(ev: &Event, win: Window, root: Window) -> bool {
    match ev {
        Event::ConfigureNotify(c) => c.window != root && c.window != win,
        Event::Expose(_)
        | Event::MapNotify(_)
        | Event::UnmapNotify(_)
        | Event::DestroyNotify(_)
        | Event::PropertyNotify(_)
        | Event::CreateNotify(_)
        | Event::ReparentNotify(_)
        | Event::GravityNotify(_)
        | Event::CirculateNotify(_)
        | Event::MotionNotify(_)
        | Event::EnterNotify(_)
        | Event::LeaveNotify(_)
        | Event::FocusIn(_)
        | Event::FocusOut(_) => true,
        _ => false,
    }
}

/// IPC commands that only read state and never draw: a parked desktop answers them without
/// reading its frame back from the X server.
fn ipc_is_read_only(line: &str) -> bool {
    let verb = line.split_whitespace().next().unwrap_or("");
    matches!(verb, "STATUS" | "GET" | "KEYS" | "PING" | "ping")
}

/// `true` when `fd` has input waiting (non-blocking).
fn fd_readable(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, 0) > 0 && p.revents != 0 }
}

/// Keys of the tiles `r` touches (`r` already clipped to the surface).
fn tiles_of(r: PxRect) -> impl Iterator<Item = (u32, u32)> {
    let span = |a: i32, b: i32| if a < b { a as u32 / TILE_SZ..(b as u32).div_ceil(TILE_SZ) } else { 0..0 };
    let xs = span(r.x0, r.x1);
    span(r.y0, r.y1).flat_map(move |ty| xs.clone().map(move |tx| (tx, ty)))
}

/// Events a parked desktop can sleep through: the X server repaints exposures from the parked
/// pixmap itself, and other windows moving only matter to live wallpapers, which never park.
fn parked_noop_event(ev: &Event, win: Window, root: Window, workarea: u32, ghost: Option<Window>) -> bool {
    match ev {
        Event::Expose(e) => e.window == win,
        Event::ConfigureNotify(c) => c.window != root && c.window != win && Some(c.window) != ghost,
        Event::MapNotify(m) => m.window != win && Some(m.window) != ghost,
        Event::UnmapNotify(u) => u.window != win && Some(u.window) != ghost,
        Event::DestroyNotify(d) => d.window != win && Some(d.window) != ghost,
        Event::PropertyNotify(p) => p.window == root && p.atom != workarea,
        // Root substructure noise the loop never handles.
        Event::CreateNotify(_) | Event::ReparentNotify(_) | Event::GravityNotify(_) | Event::CirculateNotify(_) => true,
        _ => false,
    }
}

struct CleanTileCache {
    tiles: HashMap<(u32, u32), CleanTile>,
    dirty: HashSet<(u32, u32)>,
}

impl CleanTileCache {
    fn new() -> Self {
        Self {
            tiles: HashMap::new(),
            dirty: HashSet::new(),
        }
    }

    fn clear(&mut self) {
        self.tiles = HashMap::new();
        self.dirty = HashSet::new();
    }

    /// Pixel bytes the cached tiles keep on the heap.
    fn heap_bytes(&self) -> usize {
        self.tiles.values().map(CleanTile::heap_bytes).sum()
    }

    /// Drop every tile that is not dirty: right after [`Self::mark_overlay_regions`] on a clean
    /// surface those are the tiles nothing covers any more (an old rubber band, a moved icon).
    /// Returns the pixel bytes freed.
    fn retain_dirty(&mut self) -> usize {
        let before = self.heap_bytes();
        let dirty = &self.dirty;
        self.tiles.retain(|k, _| dirty.contains(k));
        if self.tiles.capacity() > self.tiles.len() * 2 + 16 {
            self.tiles.shrink_to_fit();
        }
        before - self.heap_bytes()
    }

    fn restore_dirty(&mut self, surface: &mut ShmSurface) {
        if self.dirty.is_empty() {
            return;
        }
        let sw = surface.width() as usize;
        let dst = surface.pixels_mut();
        for (tx, ty) in self.dirty.drain() {
            let Some(tile) = self.tiles.get(&(tx, ty)) else {
                continue;
            };
            let x0 = (tx * TILE_SZ) as usize;
            let y0 = (ty * TILE_SZ) as usize;
            let row_bytes = (tile.width() as usize) * 4;
            for r in 0..(tile.height() as usize) {
                let d_off = ((y0 + r) * sw + x0) * 4;
                if d_off + row_bytes <= dst.len() {
                    tile.read_span(r, 0, &mut dst[d_off..d_off + row_bytes]);
                }
            }
        }
    }

    /// Put the cached pixels inside `r` back. Tiles that were never captured stay as they are.
    fn restore_rect(&self, surface: &mut ShmSurface, r: PxRect) {
        let sw = surface.width() as usize;
        let r = r.clip(surface.width() as i32, surface.height() as i32);
        let dst = surface.pixels_mut();
        for key @ (tx, ty) in tiles_of(r) {
            let Some(tile) = self.tiles.get(&key) else {
                continue;
            };
            let (tx0, ty0) = ((tx * TILE_SZ) as i32, (ty * TILE_SZ) as i32);
            let x0 = r.x0.max(tx0);
            let len = (r.x1.min(tx0 + tile.width() as i32) - x0) as usize * 4;
            for y in r.y0.max(ty0)..r.y1.min(ty0 + tile.height() as i32) {
                let d = (y as usize * sw + x0 as usize) * 4;
                tile.read_span((y - ty0) as usize, (x0 - tx0) as usize, &mut dst[d..d + len]);
            }
        }
    }

    /// Take the pixels inside `r` from the surface into the captured tiles.
    fn update_rect(&mut self, surface: &ShmSurface, r: PxRect) {
        let sw = surface.width() as usize;
        let r = r.clip(surface.width() as i32, surface.height() as i32);
        let src = surface.pixels();
        for key @ (tx, ty) in tiles_of(r) {
            let Some(tile) = self.tiles.get_mut(&key) else {
                continue;
            };
            let (tx0, ty0) = ((tx * TILE_SZ) as i32, (ty * TILE_SZ) as i32);
            let x0 = r.x0.max(tx0);
            let len = (r.x1.min(tx0 + tile.width() as i32) - x0) as usize * 4;
            for y in r.y0.max(ty0)..r.y1.min(ty0 + tile.height() as i32) {
                let s = (y as usize * sw + x0 as usize) * 4;
                tile.write_span((y - ty0) as usize, (x0 - tx0) as usize, &src[s..s + len]);
            }
        }
    }

    fn mark_rect(&mut self, surface: &ShmSurface, x0: i32, y0: i32, x1: i32, y1: i32) {
        let sw = surface.width() as i32;
        let sh = surface.height() as i32;
        if sw <= 0 || sh <= 0 {
            return;
        }
        let cx0 = x0.clamp(0, sw);
        let cy0 = y0.clamp(0, sh);
        let cx1 = x1.clamp(0, sw);
        let cy1 = y1.clamp(0, sh);
        if cx0 >= cx1 || cy0 >= cy1 {
            return;
        }
        let tx0 = (cx0 as u32) / TILE_SZ;
        let ty0 = (cy0 as u32) / TILE_SZ;
        let tx1 = ((cx1 - 1) as u32) / TILE_SZ;
        let ty1 = ((cy1 - 1) as u32) / TILE_SZ;
        let src = surface.pixels();
        let stride = sw as usize;

        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                self.tiles.entry((tx, ty)).or_insert_with(|| {
                    let px0 = tx * TILE_SZ;
                    let py0 = ty * TILE_SZ;
                    let tw = TILE_SZ.min(surface.width() - px0);
                    let th = TILE_SZ.min(surface.height() - py0);
                    
                    CleanTile::capture(src, stride, px0 as usize, py0 as usize, tw, th)
                });
                self.dirty.insert((tx, ty));
            }
        }
    }

    fn mark_overlay_regions(
        &mut self,
        surface: &ShmSurface,
        st: &mut DesktopState,
        eng: &mut Option<TextEngine>,
    ) {
        let dpr = st.scale as f64;
        let pad = (8.0 * dpr).round() as i32;
        if st.cfg.show_icons {
            for id in &st.live_order() {
                let r = st.paint_rect(id, eng.as_mut());
                self.mark_rect(surface, r.x0, r.y0, r.x1, r.y1);
            }
            if let Some(drag) = st.drag.clone() {
                if drag.active && !drag.over_external {
                    for (gid, gpos) in st.moved_ghost_positions(&drag) {
                        let c = st.cell_rect(&gid, Some(gpos));
                        self.mark_rect(
                            surface,
                            (c.x * dpr).floor() as i32 - pad,
                            (c.y * dpr).floor() as i32 - pad,
                            ((c.x + c.w) * dpr).ceil() as i32 + pad,
                            ((c.y + c.h) * dpr).ceil() as i32 + pad * 4,
                        );
                    }
                }
            }
            if let Some(r) = st.active_rename_box(eng.as_mut()) {
                self.mark_rect(
                    surface,
                    (r.x * dpr).floor() as i32 - pad,
                    (r.y * dpr).floor() as i32 - pad,
                    ((r.x + r.w) * dpr).ceil() as i32 + pad,
                    ((r.y + r.h) * dpr).ceil() as i32 + pad,
                );
            }
        }
        // Always mark the rubber-band region even when desktop icons are hidden!
        if let Some((sx, sy, cx, cy)) = st.lasso {
            self.mark_rect(
                surface,
                (sx.min(cx) * dpr).floor() as i32 - pad,
                (sy.min(cy) * dpr).floor() as i32 - pad,
                (sx.max(cx) * dpr).ceil() as i32 + pad,
                (sy.max(cy) * dpr).ceil() as i32 + pad,
            );
        }
        if let Some(r) = st.lasso_px() {
            self.mark_rect(surface, r.x0, r.y0, r.x1, r.y1);
        }
    }
}

// ---------------------------------------------------------------------------
// Directory inotify watcher
// ---------------------------------------------------------------------------

struct DirAnyWatcher {
    fd: OwnedFd,
}

impl DirAnyWatcher {
    fn new(dirs: &[PathBuf]) -> Option<Self> {
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_CLOSE_WRITE;
        let mut added = false;
        for dir in dirs {
            let _ = fs::create_dir_all(dir);
            if let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) {
                let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c_dir.as_ptr(), mask) };
                if wd >= 0 {
                    added = true;
                }
            }
        }
        if added { Some(Self { fd }) } else { None }
    }

    fn as_raw_fd(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    fn drain_any(&self) -> bool {
        let mut buf = [0u8; 4096];
        let mut any = false;
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                any = true;
            } else {
                break;
            }
        }
        any
    }
}

// ---------------------------------------------------------------------------
// Daemon Loop
// ---------------------------------------------------------------------------
// External XDND drag-out + floating drag-ghost helpers
// ---------------------------------------------------------------------------

/// Collect our own desktop window, any WM frame ancestors, and optional ghost popup window
/// so XDND hit-testing never matches our own windows.
fn desktop_ignore_windows(
    conn: &RustConnection,
    root: Window,
    win: Window,
    ghost_win: Option<Window>,
) -> Vec<Window> {
    let mut ignore = vec![win];
    if let Some(gw) = ghost_win {
        if gw != 0 && !ignore.contains(&gw) {
            ignore.push(gw);
        }
    }
    let mut cur = win;
    for _ in 0..8 {
        let Ok(Ok(tree)) = conn.query_tree(cur).map(|c| c.reply()) else {
            break;
        };
        if tree.parent == 0 || tree.parent == root {
            break;
        }
        if !ignore.contains(&tree.parent) {
            ignore.push(tree.parent);
        }
        cur = tree.parent;
    }
    ignore
}

/// Returns `true` if a viewable InputOutput window other than our desktop/ghost windows
/// sits above the desktop at `(rx, ry)`.
fn is_pointer_over_external_window(
    conn: &RustConnection,
    root: Window,
    desktop_wins: &[Window],
    ghost_win: Option<Window>,
    rx: i32,
    ry: i32,
) -> bool {
    let Ok(Ok(tree)) = conn.query_tree(root).map(|c| c.reply()) else {
        return false;
    };
    for &child in tree.children.iter().rev() {
        if Some(child) == ghost_win {
            continue;
        }
        if desktop_wins.contains(&child) {
            return false;
        }
        let Ok(Ok(attrs)) = conn.get_window_attributes(child).map(|c| c.reply()) else {
            continue;
        };
        if attrs.map_state != MapState::VIEWABLE || attrs.class == WindowClass::INPUT_ONLY {
            continue;
        }
        let Ok(Ok(geom)) = conn.get_geometry(child).map(|c| c.reply()) else {
            continue;
        };
        let cx = i32::from(geom.x);
        let cy = i32::from(geom.y);
        let cw = i32::from(geom.width);
        let ch = i32::from(geom.height);
        if rx >= cx && rx < cx + cw && ry >= cy && ry < cy + ch {
            return true;
        }
    }
    false
}

/// Collect real filesystem `PathBuf`s for an outgoing XDND drag (skipping virtual-only
/// special icons like My PC / Recycle Bin / Network that have no filesystem path).
fn collect_drag_paths(st: &DesktopState, ids: &[String]) -> Vec<PathBuf> {
    ids.iter()
        .filter_map(|id| {
            st.by_id
                .get(id)
                .and_then(|&i| st.items.get(i))
                .and_then(|it| it.path.clone())
        })
        .collect()
}

/// Snapshot the lead dragged item metadata needed to render the floating drag ghost card.
fn build_drag_ghost_payload(st: &DesktopState, ids: &[String]) -> Option<DragGhostPayload> {
    let lead_id = ids.first()?;
    let idx = *st.by_id.get(lead_id)?;
    let it = st.items.get(idx)?;
    Some(DragGhostPayload {
        special_id: if it.is_special {
            Some(it.id.clone())
        } else {
            None
        },
        is_dir: it.is_dir,
        is_launcher: it.launcher.as_ref().is_some_and(|l| l.trusted),
        launcher_icon: it
            .launcher
            .as_ref()
            .filter(|l| l.trusted)
            .and_then(|l| l.icon.clone()),
        launcher_is_link: it
            .launcher
            .as_ref()
            .is_some_and(|l| l.trusted && l.is_link),
        path: it.path.clone(),
        arrow: it.arrow,
        count: ids.len().max(1),
        icon_size_lpx: st.cfg.icon_size,
        explorer_icons: st.explorer_icons.clone(),
        folder_style: st.folder_style.clone(),
        trash_full: st.trash_full,
        thumbnails: st.cfg.thumbnails,
        shortcut_arrow: st.cfg.shortcut_arrow,
    })
}

// ---------------------------------------------------------------------------

/// Whether a live-wallpaper (`aurora-silk` / `starfield`) frame was uploaded as the WHOLE
/// screen. With SHM, `Band` / `Rects` frames upload only their changed strips through
/// `present_rect`, so pixels outside them (an `Expose` left by a window dragged over the
/// desktop) were not repainted. Empty `Rects` upload nothing at all.
fn live_present_is_full(dirty: &LiveDirty, uses_shm: bool) -> bool {
    match dirty {
        LiveDirty::Full => true,
        LiveDirty::Band { .. } => !uses_shm,
        LiveDirty::Rects(rects) => !uses_shm && !rects.is_empty(),
    }
}

/// Exact frame interval of a software FPS cap, rounded to the nanosecond (60 → 16 666 667 ns,
/// 1024 → 976 563 ns). `0` is treated as 1 FPS.
fn fps_interval(fps: u64) -> Duration {
    let fps = fps.max(1);
    Duration::from_nanos((1_000_000_000 + fps / 2) / fps)
}

/// Frame rate the live wallpaper really reaches the screen at (2 decimals): the VBlank-locked
/// rate when paced on a refresh divisor (a 60 cap on 144 Hz → 48.00), else the software `fps`.
fn live_paced_fps(fps: u64, vblank_interval: Option<Duration>) -> f64 {
    let hz = match vblank_interval {
        Some(iv) if !iv.is_zero() => 1e9 / iv.as_nanos() as f64,
        _ => fps as f64,
    };
    (hz * 100.0).round() / 100.0
}

/// How often an open desktop context menu ticks the live wallpaper behind it: every frame of a
/// procedural scene (the VBlank-locked `vblank_interval` when the main loop paces on the monitor,
/// else the adaptive `fps`), the same interval but at least one band gap for the hue shift (its
/// steps are 333 ms+ apart, uploaded in bands), `None` when nothing animates (off, video: its own
/// process).
fn menu_live_tick_interval(
    scene: &LiveScene,
    paused: bool,
    fps: u32,
    vblank_interval: Option<Duration>,
) -> Option<Duration> {
    if paused {
        return None;
    }
    let frame = vblank_interval.unwrap_or_else(|| fps_interval(u64::from(fps)));
    match scene {
        LiveScene::HueShift => Some(frame.max(hue_pace::BAND_GAP)),
        LiveScene::Off | LiveScene::Video(_) => None,
        _ => Some(frame),
    }
}

/// Present one hue-shift band and immediately sync so the backbuffer stays safe to mutate.
#[inline]
#[allow(clippy::too_many_arguments)]
fn present_band_synced(
    conn: &RustConnection,
    surface: &ShmSurface,
    win: Window,
    gc: u32,
    depth: u8,
    y: u32,
    rows: u32,
    scr_w: u32,
    pending_shm_sync: &mut bool,
) {
    let _ = surface.present_rect(conn, win, gc, depth, 0, y as i32, scr_w as i32, rows as i32);
    let _ = conn.sync();
    *pending_shm_sync = false;
}

/// Wait for any in-flight `XShmPutImage` before mutating the shared surface pixels.
#[inline]
fn sync_shm_if_pending(conn: &RustConnection, pending_shm_sync: &mut bool) {
    if *pending_shm_sync {
        let _ = conn.sync();
        *pending_shm_sync = false;
    }
}

/// Smallest VBlank divisor whose rate `hz / div` does not exceed `cap` (`1` when unknown).
fn vblank_divisor(hz: u64, cap: u64) -> u64 {
    if hz == 0 || cap == 0 {
        1
    } else {
        hz.div_ceil(cap).max(1)
    }
}

/// [`vblank_divisor`] with hysteresis for `AdaptiveFps` jitter: the previous divisor is kept while
/// its rate stays within 5 % of the requested `fps` and never above `hard_cap` (the user / drag
/// cap), so e.g. 341 ↔ 342 FPS on a 1024 Hz panel does not flip between ÷3 and ÷4.
fn vblank_divisor_hysteresis(hz: u64, fps: u64, hard_cap: u64, prev: Option<u64>) -> u64 {
    let ideal = vblank_divisor(hz, fps);
    match prev {
        Some(p) if p >= 1 && p != ideal && hz > 0 && fps > 0 => {
            let rate = hz as f64 / p as f64;
            let close = (rate - fps as f64).abs() * 20.0 <= fps as f64;
            if close && hz <= hard_cap.saturating_mul(p) {
                p
            } else {
                ideal
            }
        }
        _ => ideal,
    }
}

/// Drift-free `f64` phase accumulator of the procedural live scenes (`0..1000`, scaled by the
/// speed multiplier). An `f32` accumulator above 512 rounds every 4000 Hz step of speed 0.1 to
/// zero and freezes the scene.
#[derive(Debug, Default, Clone, Copy)]
struct PhaseClock {
    acc: f64,
}

impl PhaseClock {
    /// Advance by `dt_s` seconds at `speed` and return the new phase.
    fn advance(&mut self, dt_s: f64, speed: f32) -> f32 {
        self.acc = (self.acc + dt_s * 0.45 * f64::from(speed)).rem_euclid(1000.0);
        self.acc as f32
    }

    /// Jump by a raw phase amount (benchmarks).
    fn nudge(&mut self, by: f64) -> f32 {
        self.acc = (self.acc + by).rem_euclid(1000.0);
        self.acc as f32
    }

    fn get(&self) -> f32 {
        self.acc as f32
    }
}

/// Advance `clock` to wall-clock `target`, keeping wall-clock animation speed 1.0x even when
/// `Glass` blur/SHM work causes missed VBlanks (no slow-motion, no speed-up on menu open).
///
/// When `interval` is `Some(iv)` and `raw_dt >= 0.5 * iv`, quantizes `raw_dt` to the nearest
/// integer VBlank multiple `k * iv` and advances `clock_at` by exact `k * iv` (zero cumulative
/// drift, zero sub-ms jitter). Clamped to `<= 0.25 s`.
fn step_live_clock(
    clock: &mut PhaseClock,
    clock_at: &mut Instant,
    target: Instant,
    interval: Option<Duration>,
    speed: f32,
) -> f32 {
    let raw = target.saturating_duration_since(*clock_at);
    if raw.is_zero() {
        return clock.get();
    }
    let raw_s = raw.as_secs_f64();
    if raw_s > 0.25 {
        *clock_at = target;
        return clock.advance(0.25, speed);
    }
    if let Some(iv) = interval {
        let iv_s = iv.as_secs_f64();
        if iv_s > 0.0 && raw_s >= iv_s * 0.5 {
            let k = (raw_s / iv_s).round().max(1.0) as u32;
            let step_iv = iv.saturating_mul(k);
            *clock_at += step_iv;
            return clock.advance(step_iv.as_secs_f64(), speed);
        }
    }
    *clock_at = target;
    clock.advance(raw_s, speed)
}

/// Hardware VBlank-locked frame pacer using X11 `Present` (`PresentNotifyMSC`).
///
/// Aligns uncomposited procedural live wallpaper frames directly to the monitor's exact hardware
/// refresh crystal (60.00078 Hz, 144.00 Hz, 1024 Hz, 4000 Hz, etc.): any FPS cap becomes the
/// smallest refresh divisor that does not exceed it (144 Hz with a 60 cap → ÷3 = 48 FPS), so
/// frames never judder between refreshes. Falls back to nanosecond `ppoll` timers on headless
/// Xvfb or DPMS standby. The refresh period comes from the RandR mode timings in exact
/// nanoseconds and is corrected by measured vblank timestamps when they disagree by over 1 %
/// (pixel clocks above 4.29 GHz wrap in RandR's 32-bit field).
struct VBlankPacer {
    supported: bool,
    /// Whole-Hz refresh rate (divisor math), `0` when unknown.
    monitor_hz: u64,
    /// Exact refresh period (ns) currently paced on, `0` when unknown.
    period_ns: u64,
    /// Period read from the RandR mode timings.
    randr_period_ns: Option<u64>,
    measured: display_hz::MeasuredPeriod,
    /// Divisor of the last `divisor_for` call (hysteresis).
    last_div: Option<u64>,
    serial: u32,
    last_msc: u64,
    armed: bool,
    armed_at: Instant,
    /// Frame interval of the armed divisor (bounds the safety timeout).
    armed_interval: Duration,
    due: bool,
    due_at: Option<Instant>,
    phase_offset: Duration,
    active_now: bool,
    confirmed_events: u64,
    consecutive_timeouts: u32,
}

/// Delay between a VBlank and the frame submit: `NFUA_DESKTOP_VBLANK_PHASE_MS` when set (bounded
/// by one refresh period minus 50 µs), else 66 % of the period on 24-75 Hz panels and none above.
fn default_vblank_phase_offset(monitor_hz: u64, env_override_ms: Option<&str>) -> Duration {
    let period = fps_interval(monitor_hz);
    if let Some(raw) = env_override_ms {
        if let Ok(ms) = raw.trim().parse::<f64>() {
            if ms.is_finite() && ms >= 0.0 {
                return Duration::from_nanos((ms * 1e6).round() as u64)
                    .min(period.saturating_sub(Duration::from_micros(50)));
            }
        }
    }
    // On 60-75 Hz uncomposited X11 (e.g. Intel modesetting + glamor), submitting the pre-rendered
    // dirty rects at ~66% of the frame period (~11.0 ms at 60 Hz) lets the ~4-5 ms GPU blit land
    // inside the bottom taskbar + vertical blanking dead zone instead of tearing mid-screen.
    // On >75 Hz displays (120/144/160 Hz+), submit immediately at VBlank (+30 µs).
    if (24..=75).contains(&monitor_hz) {
        Duration::from_nanos(660_000_000 / monitor_hz)
    } else {
        Duration::ZERO
    }
}

/// Safety timeout of an armed `PresentNotifyMSC` (DPMS standby, dropped MSC).
fn vblank_timeout_limit(frame_interval: Duration) -> Duration {
    (frame_interval.saturating_mul(2) + Duration::from_millis(12)).min(Duration::from_millis(80))
}

impl VBlankPacer {
    fn init(conn: &RustConnection, win: Window, test_mode: bool) -> Self {
        let now = Instant::now();
        let disabled = test_mode || env::var_os("NFUA_DESKTOP_NO_VBLANK").is_some();
        let randr_period_ns = primary_monitor_period_ns();
        let monitor_hz = randr_period_ns.map_or(0, display_hz::hz_from_period);
        let supported = if disabled || monitor_hz < 24 {
            false
        } else {
            let ver_ok = conn
                .present_query_version(1, 0)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some();
            if ver_ok {
                if let Ok(eid) = conn.generate_id() {
                    conn.present_select_input(eid, win, present::EventMask::COMPLETE_NOTIFY)
                        .is_ok()
                } else {
                    false
                }
            } else {
                false
            }
        };
        let mut pacer = Self {
            supported,
            monitor_hz: 0,
            period_ns: 0,
            randr_period_ns,
            measured: display_hz::MeasuredPeriod::default(),
            last_div: None,
            serial: 0,
            last_msc: 0,
            armed: false,
            armed_at: now,
            armed_interval: Duration::ZERO,
            due: false,
            due_at: None,
            phase_offset: Duration::ZERO,
            active_now: false,
            confirmed_events: 0,
            consecutive_timeouts: 0,
        };
        pacer.apply_period(randr_period_ns);
        pacer
    }

    /// Pace on `period_ns` (whole-Hz rate, phase offset and divisor history follow it).
    fn apply_period(&mut self, period_ns: Option<u64>) {
        let p = sane_monitor_period(period_ns).unwrap_or(0);
        self.period_ns = p;
        self.monitor_hz = if p == 0 { 0 } else { display_hz::hz_from_period(p) };
        let phase_env = env::var("NFUA_DESKTOP_VBLANK_PHASE_MS").ok();
        self.phase_offset = default_vblank_phase_offset(self.monitor_hz, phase_env.as_deref());
        self.last_div = None;
    }

    /// Re-read the primary monitor's mode (RandR change, even without a size change). Measured
    /// vblank history is dropped only when the RandR period really changed. Returns whether the
    /// paced period changed.
    fn refresh_hz(&mut self) -> bool {
        let old = (self.monitor_hz, self.period_ns);
        let randr = primary_monitor_period_ns();
        if randr != self.randr_period_ns {
            self.randr_period_ns = randr;
            self.measured.reset();
            self.apply_period(randr);
        }
        self.disarm();
        (self.monitor_hz, self.period_ns) != old
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.due = false;
        self.due_at = None;
        self.active_now = false;
        self.last_msc = 0;
    }

    /// VBlank divisor for `fps` (never above `hard_cap` FPS) as [`Self::divisor_for`] would pick
    /// it, without touching the hysteresis history. `None` without hardware VBlank pacing.
    fn peek_divisor(&self, fps: u64, hard_cap: u64) -> Option<u64> {
        (self.supported && self.monitor_hz >= 24 && fps > 0)
            .then(|| vblank_divisor_hysteresis(self.monitor_hz, fps, hard_cap, self.last_div))
    }

    /// VBlank divisor for `fps` (never above `hard_cap` FPS), with hysteresis across calls.
    fn divisor_for(&mut self, fps: u64, hard_cap: u64) -> Option<u64> {
        let div = self.peek_divisor(fps, hard_cap);
        self.last_div = div;
        div
    }

    /// Exact duration of `div` refreshes.
    fn interval_for(&self, div: u64) -> Duration {
        Duration::from_nanos(self.period_ns.saturating_mul(div.max(1)))
    }

    fn arm(&mut self, conn: &RustConnection, win: Window, divisor: u64) {
        if self.armed || !self.supported {
            return;
        }
        let divisor = divisor.max(1);
        self.serial = self.serial.wrapping_add(1);
        let res = if self.last_msc == 0 {
            // Seed current MSC immediately so the very next frame targets `current_msc + divisor`.
            conn.present_notify_msc(win, self.serial, 0, 1, 0)
        } else {
            let (target, div, rem) = vblank_notify_target(self.last_msc, divisor);
            conn.present_notify_msc(win, self.serial, target, div, rem)
        };
        if res.is_ok() {
            let _ = conn.flush();
            self.armed = true;
            self.armed_at = Instant::now();
            self.armed_interval = self.interval_for(divisor);
            self.active_now = true;
        } else {
            self.supported = false;
            self.disarm();
        }
    }

    fn on_complete(&mut self, ev: &present::CompleteNotifyEvent, win: Window) {
        if ev.window != win || ev.kind != present::CompleteKind::NOTIFY_MSC {
            return;
        }
        let was_seed = self.last_msc == 0;
        if ev.msc == 0 {
            // Dummy / headless server returning MSC 0: disable VBlank and use ppoll timer.
            self.supported = false;
            self.disarm();
            return;
        }
        self.note_vblank(ev.ust, ev.msc);
        self.last_msc = ev.msc;
        self.armed = false;
        self.consecutive_timeouts = 0;
        if !was_seed {
            self.confirmed_events += 1;
            if self.phase_offset.is_zero() {
                self.due = true;
            } else {
                self.due_at = Some(Instant::now() + self.phase_offset);
            }
        }
    }

    /// Feed one vblank timestamp (`ust` µs, `msc`) into the measured period and follow it when it
    /// disagrees with RandR by more than 1 %.
    fn note_vblank(&mut self, ust_us: u64, msc: u64) {
        if ust_us == 0 {
            return;
        }
        self.measured.note(ust_us.saturating_mul(1000), msc);
        if let Some(p) = self.measured.reconcile(self.randr_period_ns) {
            if p != self.period_ns && sane_monitor_period(Some(p)).is_some() {
                let last_div = self.last_div;
                self.apply_period(Some(p));
                self.last_div = last_div;
            }
        }
    }

    fn is_due(&mut self, now: Instant) -> bool {
        if self.due {
            return true;
        }
        if let Some(at) = self.due_at {
            if now >= at {
                self.due_at = None;
                self.due = true;
                return true;
            }
        }
        false
    }

    /// Safety timeout of the currently armed request.
    fn timeout_limit(&self) -> Duration {
        vblank_timeout_limit(self.armed_interval)
    }

    fn check_timeout(&mut self) -> bool {
        if !self.armed {
            return false;
        }
        if self.armed_at.elapsed() >= self.timeout_limit() {
            self.armed = false;
            self.last_msc = 0;
            self.consecutive_timeouts += 1;
            if self.confirmed_events == 0 && self.consecutive_timeouts >= 3 {
                self.supported = false;
                self.active_now = false;
            }
            return true;
        }
        false
    }
}

/// `PresentNotifyMSC` arguments `(target, divisor, remainder)` for the frame after `last_msc`.
/// Divisor / remainder matter when the target already passed (a 4K pre-render longer than a 1 ms
/// refresh): the server then waits for the next MSC on the same divisor grid instead of
/// completing at once at an arbitrary scanline.
fn vblank_notify_target(last_msc: u64, divisor: u64) -> (u64, u64, u64) {
    let divisor = divisor.max(1);
    let target = last_msc.saturating_add(divisor);
    (target, divisor, target % divisor)
}

/// Present the entire surface asynchronously and record whether a shared-memory upload is now tracked.
#[inline]
fn present_full_tracked(
    conn: &RustConnection,
    surface: &ShmSurface,
    win: Window,
    gc: u32,
    depth: u8,
    pending_shm_sync: &mut bool,
) {
    let _ = surface.present_async(conn, win, gc, depth);
    *pending_shm_sync = surface.uses_shm();
}

/// Present during a modal dialog expose callback and sync SHM immediately so no untracked upload
/// can stay in flight after returning to `run_daemon`.
#[inline]
fn present_repaint_synced(
    conn: &RustConnection,
    surface: &ShmSurface,
    win: Window,
    gc: u32,
    depth: u8,
) {
    let _ = surface.present(conn, win, gc, depth);
    if surface.uses_shm() {
        let _ = conn.sync();
    } else {
        let _ = conn.flush();
    }
}

/// Present a clipped surface sub-rectangle and record `pending_shm_sync` when using SHM.
#[inline]
#[allow(clippy::too_many_arguments)]
fn present_rect_tracked(
    conn: &RustConnection,
    surface: &ShmSurface,
    win: Window,
    gc: u32,
    depth: u8,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    pending_shm_sync: &mut bool,
) {
    let x0 = x.clamp(0, surface.width() as i32);
    let y0 = y.clamp(0, surface.height() as i32);
    let x1 = (x + w).clamp(0, surface.width() as i32);
    let y1 = (y + h).clamp(0, surface.height() as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let _ = surface.present_rect(conn, win, gc, depth, x0, y0, x1 - x0, y1 - y0);
    if surface.uses_shm() {
        *pending_shm_sync = true;
    }
}

/// Clamp dirty regions to `(scr_w, scr_h)` and force `Full` whenever the frame wasn't incremental.
fn normalize_live_dirty(dirty: LiveDirty, incremental: bool, scr_w: u32, scr_h: u32) -> LiveDirty {
    if !incremental {
        return LiveDirty::Full;
    }
    match dirty {
        LiveDirty::Full => LiveDirty::Full,
        LiveDirty::Band { y0, y1 } => {
            let a = y0.min(scr_h);
            let b = y1.min(scr_h).max(a);
            LiveDirty::Band { y0: a, y1: b }
        }
        LiveDirty::Rects(mut rects) => {
            let (w, h) = (scr_w as i32, scr_h as i32);
            for r in &mut rects {
                r.x0 = r.x0.clamp(0, w);
                r.y0 = r.y0.clamp(0, h);
                r.x1 = r.x1.clamp(0, w);
                r.y1 = r.y1.clamp(0, h);
            }
            rects.retain(|r| !r.is_empty());
            LiveDirty::Rects(rects)
        }
    }
}

/// Composite cached static desktop icons back over every pixel modified by a procedural frame.
fn composite_live_dirty_overlay_slice(
    dst: &mut [u8],
    overlay: &SparseOverlayCache,
    dirty: &LiveDirty,
) {
    match dirty {
        LiveDirty::Band { y0, y1 } => overlay.composite_rows(dst, *y0, *y1),
        LiveDirty::Rects(rects) => {
            for &r in rects {
                overlay.composite_rect(dst, r);
            }
        }
        LiveDirty::Full => overlay.composite_into(dst),
    }
}

fn composite_live_dirty_overlay(
    surface: &mut ShmSurface,
    overlay: &SparseOverlayCache,
    dirty: &LiveDirty,
) {
    composite_live_dirty_overlay_slice(surface.pixels_mut(), overlay, dirty);
}

/// Normalize X11 desktop pointer coordinates to `[0.0, 1.0]` with a zero-dimension guard.
#[inline]
fn normalize_live_pointer(x: i32, y: i32, scr_w: u32, scr_h: u32) -> (f32, f32) {
    let nx = (x as f32 / scr_w.max(1) as f32).clamp(0.0, 1.0);
    let ny = (y as f32 / scr_h.max(1) as f32).clamp(0.0, 1.0);
    (nx, ny)
}

/// Render one procedural live-wallpaper frame and re-composite all covered cached icon rows/rects.
#[allow(clippy::too_many_arguments)]
fn render_live_frame_with_overlay(
    surface: &mut ShmSurface,
    engines: &mut LiveEngines,
    scene: &LiveScene,
    overlay: &SparseOverlayCache,
    scr_w: u32,
    scr_h: u32,
    phase: f32,
    incremental: bool,
) -> LiveDirty {
    let raw = engines.render_bgra_dirty(scene, surface.pixels_mut(), scr_w, scr_h, phase, incremental);
    let dirty = normalize_live_dirty(raw, incremental, scr_w, scr_h);
    composite_live_dirty_overlay(surface, overlay, &dirty);
    dirty
}

fn merge_hover_dirty(
    dirty: &mut LiveDirty,
    prev: Option<&HoverStamp>,
    cur: Option<&HoverStamp>,
    scr_w: u32,
    scr_h: u32,
) {
    if prev == cur {
        return;
    }
    let mut extra = Vec::with_capacity(2);
    if let Some(p) = prev {
        if cur.is_none_or(|c| c.rect != p.rect) {
            extra.push(p.rect);
        }
    }
    if let Some(c) = cur {
        extra.push(c.rect);
    }
    if extra.is_empty() {
        return;
    }
    match dirty {
        LiveDirty::Full => {}
        LiveDirty::Band { y0, y1 } => {
            let iy0 = *y0 as i32;
            let iy1 = *y1 as i32;
            let mut rects = Vec::new();
            if iy1 > iy0 {
                rects.push(DirtyRect {
                    x0: 0,
                    y0: iy0,
                    x1: scr_w as i32,
                    y1: iy1,
                });
            }
            rects.extend(extra);
            *dirty = LiveDirty::Rects(rects);
        }
        LiveDirty::Rects(ref mut rects) => {
            rects.extend(extra);
        }
    }
    let _ = scr_h;
}

/// Render one procedural live-wallpaper frame, update the cached overlay and incremental hover
/// highlight, and return the dirty upload region.
#[allow(clippy::too_many_arguments)]
fn step_procedural_live_frame(
    surface: &mut ShmSurface,
    engines: &mut LiveEngines,
    scene: &LiveScene,
    overlay: &SparseOverlayCache,
    hover_layer: &mut HoverLayer,
    st: &mut DesktopState,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    shell_text_mode: TextMode,
    scr_w: u32,
    scr_h: u32,
    phase: f32,
    incremental: bool,
    dyn_overlay: bool,
) -> LiveDirty {
    let prev_hover = if incremental {
        hover_layer.restore(surface)
    } else {
        hover_layer.clear();
        None
    };
    let mut dirty = render_live_frame_with_overlay(
        surface,
        engines,
        scene,
        overlay,
        scr_w,
        scr_h,
        phase,
        incremental,
    );
    if dirty == LiveDirty::Full {
        hover_layer.clear();
        if dyn_overlay {
            draw_desktop_dynamic_overlay(surface, st, eng, icon_loader, shell_text_mode, true);
        } else {
            let _ = hover_layer.apply(surface, st, eng);
        }
    } else if !dyn_overlay {
        let cur_hover = hover_layer.apply(surface, st, eng);
        merge_hover_dirty(&mut dirty, prev_hover.as_ref(), cur_hover.as_ref(), scr_w, scr_h);
    }
    normalize_live_dirty(dirty, incremental, scr_w, scr_h)
}

/// Present a normalized [`LiveDirty`] region to X11 while tracking `pending_shm_sync`.
#[allow(clippy::too_many_arguments)]
fn present_live_dirty(
    conn: &RustConnection,
    surface: &ShmSurface,
    win: Window,
    gc: u32,
    depth: u8,
    dirty: &LiveDirty,
    scr_w: u32,
    scr_h: u32,
    pending_shm_sync: &mut bool,
) {
    let shm = surface.uses_shm();
    match dirty {
        LiveDirty::Band { y0, y1 } => {
            if *y1 > *y0 {
                if shm {
                    present_rect_tracked(
                        conn,
                        surface,
                        win,
                        gc,
                        depth,
                        0,
                        *y0 as i32,
                        scr_w as i32,
                        (*y1 - *y0) as i32,
                        pending_shm_sync,
                    );
                } else {
                    present_full_tracked(conn, surface, win, gc, depth, pending_shm_sync);
                }
            }
        }
        LiveDirty::Rects(rects) => {
            if shm {
                let strips = coalesce_present_rects(rects, scr_w, scr_h, MAX_PRESENT_STRIPS);
                for r in &strips {
                    present_rect_tracked(
                        conn,
                        surface,
                        win,
                        gc,
                        depth,
                        r.x0,
                        r.y0,
                        r.x1 - r.x0,
                        r.y1 - r.y0,
                        pending_shm_sync,
                    );
                }
            } else if !rects.is_empty() {
                present_full_tracked(conn, surface, win, gc, depth, pending_shm_sync);
            }
        }
        LiveDirty::Full => {
            present_full_tracked(conn, surface, win, gc, depth, pending_shm_sync);
        }
    }
}

/// Demand-gating predicate for `desktop-live.shm`: zero extra memcpy (`0.00%` overhead)
/// whenever glass is off, live wallpaper is static, fullscreen game suspend is active, or
/// no glass popup is currently open.
#[inline]
pub(crate) fn should_publish_desktop_live(
    glass_cfg: GlassConfig,
    fullscreen_active: bool,
    has_live_users: bool,
    menu_ticker_active: bool,
) -> bool {
    glass::should_refresh_glass(glass_cfg.glass_enabled, fullscreen_active)
        && glass_cfg.glass_live_wallpaper == GlassLiveMode::Live144Hz
        && (has_live_users || menu_ticker_active)
}

/// Keeps the live wallpaper animating behind an open (modal) desktop context menu: the menu's
/// `poll(2)` loop calls [`MenuLiveTicker::on_event`] on every tick / host expose.
struct MenuLiveTicker<'a> {
    conn: &'a RustConnection,
    root: Window,
    atom_blur_seq: Atom,
    win: Window,
    gc: u32,
    depth: u8,
    surface: &'a mut ShmSurface,
    scene: &'a LiveScene,
    engines: &'a mut LiveEngines,
    /// Cached icon overlay, built before the menu opened.
    overlay: &'a SparseOverlayCache,
    phase: &'a mut PhaseClock,
    last_tick: &'a mut Instant,
    speed: f32,
    hue: Option<(&'a HueBboxCache, Duration, f64)>,
    hue_deg: &'a mut f64,
    hue_pacer: &'a mut hue_pace::HuePacer,
    wp_color: (u8, u8, u8),
    frames: &'a mut u64,
    scr_w: u32,
    scr_h: u32,
    /// The backbuffer holds this ticker's previous procedural frame (incremental redraw is safe).
    incremental: bool,
    /// A partial SHM upload may still be read by the server: sync before drawing over it.
    pending_sync: &'a mut bool,
    /// Last known normalized desktop pointer `(x, y, active)` for cursor-reactive scenes.
    live_ptr: (f32, f32, bool),
    glass_cfg: GlassConfig,
    fullscreen_active: bool,
    blur_pub: &'a mut WallpaperBlurPublisher,
    live_pub: &'a mut DesktopLivePublisher,
}

impl MenuLiveTicker<'_> {
    fn publish_glass_frames(&mut self) {
        if should_publish_desktop_live(self.glass_cfg, self.fullscreen_active, false, true) {
            let _ = self.live_pub.publish(
                self.surface.pixels(),
                self.scr_w,
                self.scr_h,
                DESKTOP_LIVE_FLAG_LIVE,
            );
            if let Ok(seq) = self.blur_pub.publish_full(
                self.surface.pixels(),
                self.scr_w,
                self.scr_h,
                self.glass_cfg.glass_strength,
                WALLPAPER_BLUR_FLAG_LIVE,
            ) {
                WallpaperBlurPublisher::notify_x11_seq(
                    self.conn,
                    self.root,
                    self.atom_blur_seq,
                    seq,
                );
            }
        }
    }

    fn on_event(&mut self, ev: context_menu::PopupHostEvent) {
        match ev {
            context_menu::PopupHostEvent::Expose => {
                present_full_tracked(
                    self.conn,
                    self.surface,
                    self.win,
                    self.gc,
                    self.depth,
                    self.pending_sync,
                );
            }
            context_menu::PopupHostEvent::Tick => match self.scene {
                LiveScene::HueShift => self.hue_frame(),
                s if s.is_procedural() => self.procedural_frame(),
                _ => {}
            },
        }
    }

    /// The backbuffer was drawn over (overlay cache rebuild): paint and present a whole frame.
    fn repaint_full(&mut self) {
        match self.scene {
            s if s.is_procedural() => {
                self.incremental = false;
                self.procedural_frame();
            }
            LiveScene::HueShift => {
                if let Some((hc, ..)) = self.hue {
                    sync_shm_if_pending(self.conn, self.pending_sync);
                    paint_hue_frame(self.surface, hc, self.wp_color, self.scr_w, self.scr_h, *self.hue_deg);
                    self.overlay.composite_into(self.surface.pixels_mut());
                    self.publish_glass_frames();
                    present_full_tracked(
                        self.conn,
                        self.surface,
                        self.win,
                        self.gc,
                        self.depth,
                        self.pending_sync,
                    );
                    self.hue_pacer.frame_presented();
                }
            }
            _ => {}
        }
    }

    fn procedural_frame(&mut self) {
        let now = Instant::now();
        let dt_s = now.saturating_duration_since(*self.last_tick).as_secs_f64().min(0.25);
        if now > *self.last_tick {
            *self.last_tick = now;
        }
        let phase = self.phase.advance(dt_s, self.speed);
        sync_shm_if_pending(self.conn, self.pending_sync);
        self.engines
            .set_pointer(self.live_ptr.0, self.live_ptr.1, self.live_ptr.2);
        let (w, h, inc) = (self.scr_w, self.scr_h, self.incremental);
        let dirty = render_live_frame_with_overlay(
            self.surface,
            self.engines,
            self.scene,
            self.overlay,
            w,
            h,
            phase,
            inc,
        );
        present_live_dirty(
            self.conn,
            self.surface,
            self.win,
            self.gc,
            self.depth,
            &dirty,
            w,
            h,
            self.pending_sync,
        );
        self.publish_glass_frames();
        let _ = self.conn.flush();
        self.incremental = true;
        *self.frames += 1;
    }

    fn hue_frame(&mut self) {
        let Some((hc, interval, step_deg)) = self.hue else {
            return;
        };
        let now = Instant::now();
        if self.hue_pacer.step_due(now, interval, false) {
            sync_shm_if_pending(self.conn, self.pending_sync);
            *self.hue_deg = (*self.hue_deg + step_deg) % 360.0;
            paint_hue_frame(self.surface, hc, self.wp_color, self.scr_w, self.scr_h, *self.hue_deg);
            self.overlay.composite_into(self.surface.pixels_mut());
            self.publish_glass_frames();
            if self.surface.uses_shm() {
                self.hue_pacer.begin(now, self.scr_w, self.scr_h);
            } else {
                present_full_tracked(
                    self.conn,
                    self.surface,
                    self.win,
                    self.gc,
                    self.depth,
                    self.pending_sync,
                );
            }
            *self.frames += 1;
        }
        if let Some((y, rows)) = self.hue_pacer.next_band(Instant::now(), false) {
            present_band_synced(
                self.conn,
                self.surface,
                self.win,
                self.gc,
                self.depth,
                y,
                rows,
                self.scr_w,
                self.pending_sync,
            );
        }
    }
}

/// Merge an `Expose` rectangle into an accumulated bounding box.
#[inline]
fn merge_expose_bbox(
    bbox: Option<(i32, i32, i32, i32)>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> Option<(i32, i32, i32, i32)> {
    if w <= 0 || h <= 0 {
        return bbox;
    }
    let (x1, y1) = (x + w, y + h);
    Some(match bbox {
        Some((bx0, by0, bx1, by1)) => (bx0.min(x), by0.min(y), bx1.max(x1), by1.max(y1)),
        None => (x, y, x1, y1),
    })
}

/// Atomic present strategy for a live-wallpaper frame when exposures or window unmaps occur.
/// Never flushes partial dirty strips ahead of an `Expose` / `UnmapNotify` repaint, eliminating
/// patchwork mosaics when minimizing or closing windows over an uncomposited live desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivePresentPlan {
    Full,
    ExposeThenDirty((i32, i32, i32, i32)),
    DirtyOnly,
}

#[inline]
fn choose_live_present_plan(
    full_presented: bool,
    expose_bbox: Option<(i32, i32, i32, i32)>,
    force_full_once: bool,
) -> LivePresentPlan {
    if full_presented || force_full_once {
        LivePresentPlan::Full
    } else if let Some(bbox) = expose_bbox {
        LivePresentPlan::ExposeThenDirty(bbox)
    } else {
        LivePresentPlan::DirtyOnly
    }
}

/// The live pass covers this tick's `Expose` area only when it presented the full screen;
/// a partial strip present must never suppress the `expose_bbox` blit.
#[allow(dead_code)]
fn live_pass_covers_expose(full_presented: bool) -> bool {
    full_presented
}

fn run_daemon(standalone: bool) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();

    let test_mode = env::var("NFUA_DESKTOP_TEST").as_deref() == Ok("1")
        || env::var("NFUA_COMMON_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
    // Start a single background D-Bus lock listener so `is_session_locked_full()` never opens
    // synchronous system D-Bus sockets on the live wallpaper render thread.
    let _lock_watch = if !test_mode && !paths::in_test() {
        Some(start_lockwatch())
    } else {
        None
    };

    let sock = socket_path();
    let lpath = lock_path();
    let lock = if standalone {
        None
    } else {
        match InstanceLock::acquire_at(&lpath, Duration::from_secs(2)) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                println!("{APP}: already running on this display");
                return 0;
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                return 1;
            }
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 connect failed: {e}");
            return 75;
        }
    };
    keytext::announce_xkb(&conn);
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let mut scr_w = screen.width_in_pixels as u32;
    let mut scr_h = screen.height_in_pixels as u32;

    let atoms = match DesktopAtoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{APP}: atoms: {e}");
            return 1;
        }
    };

    // Watch root SubstructureNotify + StructureNotify + PropertyChange + RandR screen/output changes
    let _ = conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(
            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE,
        ),
    );
    {
        use x11rb::protocol::randr::{ConnectionExt as RandrExt, NotifyMask};
        let _ = conn.randr_select_input(
            root,
            NotifyMask::SCREEN_CHANGE | NotifyMask::OUTPUT_CHANGE | NotifyMask::CRTC_CHANGE,
        );
    }

    let (win, gc) = match (conn.generate_id(), conn.generate_id()) {
        (Ok(w), Ok(g)) => (w, g),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("{APP}: X11 id allocation failed: {e}");
            return 1;
        }
    };
    let _ = conn.create_window(
        depth,
        win,
        root,
        0,
        0,
        scr_w as u16,
        scr_h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | EventMask::FOCUS_CHANGE
                    | EventMask::PROPERTY_CHANGE,
            ),
    );
    let _ = conn.create_gc(
        gc,
        win,
        &x11rb::protocol::xproto::CreateGCAux::new().graphics_exposures(0),
    );

    let _ = i18n::reload_active_locale();
    window_geom::set_window_title(&conn, win, i18n::tr("Desktop"));
    window_geom::set_wm_class(&conn, win, APP, APP);

    let _ = conn.change_property(
        PropMode::REPLACE,
        win,
        atoms.wm_type,
        AtomEnum::ATOM,
        32,
        1,
        &atoms.wm_type_desktop.to_ne_bytes(),
    );
    let states = [
        atoms.state_below,
        atoms.state_sticky,
        atoms.state_skip_taskbar,
        atoms.state_skip_pager,
    ];
    let st_raw: Vec<u8> = states.iter().flat_map(|a| a.to_ne_bytes()).collect();
    let _ = conn.change_property(
        PropMode::REPLACE,
        win,
        atoms.wm_state,
        AtomEnum::ATOM,
        32,
        states.len() as u32,
        &st_raw,
    );
    let _ = conn.change_property(
        PropMode::REPLACE,
        win,
        atoms.wm_desktop,
        AtomEnum::CARDINAL,
        32,
        1,
        &0xFFFF_FFFFu32.to_ne_bytes(),
    );

    let mut xdnd = XdndTarget::new(&conn).ok();
    if let Some(ref dnd) = xdnd {
        let _ = dnd.advertise(&conn, win);
    }
    let mut xdnd_source = XdndSource::new(&conn).ok();
    let mut drag_ghost = DragGhostPopup::new(&conn);
    let mut clipboard = ClipboardManager::new(&conn).ok();
    let mut wheel = WheelCoalescer::new();

    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => Some(s),
        Ok(None) if standalone => None,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{APP}: bind socket: {e}");
            return 1;
        }
    };

    let mut scale = detect_scale_strict(Some(&conn), screen_num);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let phys_keys = PhysicalKeys::from_connection(&conn);
    let mut text_keys = keytext::TextKeymap::from_connection(&conn);
    let keys = key_table();
    let cfg = load_config();
    let _ = fs::create_dir_all(&cfg.desktop_dir);

    let tb_geom_file = paths::app_dir(XdgKind::Config, "taskbar")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("taskbar"))
        .join("geometry.json");
    let mut watcher = FileWatcher::new(&[
        paths::shell_file("theme.json"),
        paths::shell_file("fonts.json"),
        i18n::locale_file(),
        config_path(),
        tb_geom_file,
    ])
    .ok();

    let trash_files_dir = paths::xdg_base(XdgKind::Data).join("Trash").join("files");
    let desk_dir_watch = DirAnyWatcher::new(&[cfg.desktop_dir.clone(), trash_files_dir]);

    let mut shell_text_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let mut text_engine = TextEngine::new(None);
    if let Some(ref mut eng) = text_engine {
        eng.set_mode(shell_text_mode);
    }

    let mut st = DesktopState::new(&conn, screen_num, scr_w, scr_h, scale, cfg);
    let mut surface = ShmSurface::new(&conn);
    surface.ensure_size(&conn, scr_w, scr_h);

    let mut live_scene = LiveScene::parse(&st.cfg.live_mode, &st.cfg.hue_shift);
    let mut live_engines = LiveEngines::new();
    apply_live_color(&st.cfg, &mut live_engines);
    let mut live_ptr_x: f32 = 0.5;
    let mut live_ptr_y: f32 = 0.5;
    let mut live_ptr_active = false;
    let mut mpv_guard: Option<MpvWallpaperGuard> = None;
    let mut mpv_error = String::new();
    let mut live_clock = PhaseClock::default();
    let mut live_frames: u64 = 0;
    let mut live_partial_frames: u64 = 0;
    let mut last_live_ms: f64 = 0.0;
    let mut last_live_tick = Instant::now();
    let mut next_live_deadline = last_live_tick;
    let mut pending_shm_sync = false;
    let mut vblank = VBlankPacer::init(&conn, win, test_mode);
    // Pre-rendered dirty rect batch staged in `surface` during the idle window before VBlank so
    // `PresentCompleteNotify` fires `XShmPutImage` within ~30 µs of line 0 (racing the scanout beam).
    let mut prerendered_dirty: Option<LiveDirty> = None;
    // Timer slack starts at the kernel default (50 µs); the live tick tightens it to 1 ns only
    // while software-timer pacing sub-2 ms frames and restores it when paced by VBlank or idle.
    display_hz::set_frame_timerslack(None);

    let mut hue_cache: Option<HueBboxCache> = None;
    let mut wp_loaded = match &live_scene {
        s if s.is_procedural() => live_engines.render_bgra(s, surface.pixels_mut(), scr_w, scr_h, live_clock.get()),
        LiveScene::Video(vpath) => {
            let img = st.effective_wallpaper_image();
            let ok = render_wallpaper_into_surface(
                &mut surface,
                st.cfg.effective_wp_mode(),
                &img,
                &st.cfg.wp_style,
                st.cfg.wp_color,
            )
            .unwrap_or(false);
            match MpvWallpaperGuard::spawn(win, vpath, &paths::runtime_dir()) {
                Ok(g) => mpv_guard = Some(g),
                Err(e) => mpv_error = e,
            }
            ok
        }
        _ => {
            let img = st.effective_wallpaper_image();
            let ok = render_wallpaper_into_surface(
                &mut surface,
                st.cfg.effective_wp_mode(),
                &img,
                &st.cfg.wp_style,
                st.cfg.wp_color,
            )
            .unwrap_or(false);
            if matches!(live_scene, LiveScene::HueShift) {
                hue_cache = hue_cache_from_clean_surface(
                    &surface,
                    st.cfg.effective_wp_mode(),
                    st.cfg.wp_color,
                    scr_w,
                    scr_h,
                );
            }
            ok
        }
    };

    let mut hue_deg: f64 = 0.0;
    let mut hue_frames: u64 = 0;
    let mut last_hue_ms: f64 = 0.0;
    let mut hue_pacer = hue_pace::HuePacer::new(Instant::now());
    let mut glass_cfg = glass::current_config();
    let mut blur_pub = WallpaperBlurPublisher::new();
    let mut live_pub = DesktopLivePublisher::new();
    let mut blur_static_published = false;
    let mut fullscreen_active = is_nfua_fullscreen_active(&conn, root, atoms.nfua_fullscreen_active);
    let mut glass_live_users = glass::prune_dead_glass_live_users(&conn, root, atoms.nfua_glass_live_users);
    if !glass_cfg.glass_enabled || glass_cfg.glass_live_wallpaper != GlassLiveMode::Live144Hz {
        live_pub.cleanup();
    }
    if glass_cfg.glass_enabled {
        let flags = if live_scene.is_procedural()
            && glass_cfg.glass_live_wallpaper == GlassLiveMode::Live144Hz
        {
            WALLPAPER_BLUR_FLAG_LIVE
        } else {
            WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT
        };
        if let Ok(seq) = blur_pub.publish_full(
            surface.pixels(),
            scr_w,
            scr_h,
            glass_cfg.glass_strength,
            flags,
        ) {
            WallpaperBlurPublisher::notify_x11_seq(&conn, root, atoms.nfua_wallpaper_blur_seq, seq);
            blur_static_published = true;
        }
    } else {
        blur_pub.cleanup();
    }
    let mut covered_pause_reason = if matches!(live_scene, LiveScene::Off) {
        None
    } else {
        detect_covered_pause_reason(
            &conn,
            root,
            win,
            &atoms,
            scr_w as i32,
            scr_h as i32,
            st.cfg.pause_on_covered,
        )
    };
    let mut covered_stale = false;
    let mut pause_reason = if matches!(live_scene, LiveScene::Off) {
        None
    } else {
        detect_fast_pause_reason(st.cfg.pause_on_battery, st.cfg.pause_in_games)
            .or(covered_pause_reason)
    };
    let mut live_paused = pause_reason.is_some();
    let mut paused_since: Option<Instant> = if live_paused { Some(Instant::now()) } else { None };
    let mut need_pause_recheck = false;
    let mut last_pause_check = Instant::now();
    let mut last_heartbeat_check = Instant::now();
    let mut drag_pause_until: Option<Instant> = None;
    if let Some(ref mut g) = mpv_guard {
        g.set_paused(live_paused);
    }
    // The backbuffer still holds the last procedural live frame + cached icon overlay, untouched:
    // the next frame may redraw only what moved (ribbon band / star boxes).
    let mut live_surface_valid = false;
    let mut prev_dyn_overlay = true;
    let mut prev_frame_was_full = false;
    let mut adaptive_fps = AdaptiveFps::new();
    // Re-evaluate auto-pause reasons:
    // - `scan_x11 == false` (1.5 s heartbeat): checks ONLY non-X11 fast/cached state
    //   (`game_mode`, `locked`, `battery` — zero X11 round trips).
    // - `scan_x11 == true` (window map/unmap/configure/stacking or IPC): also runs the
    //   batched X11 covered-window scan when not already paused by a fast reason.
    // - Skipped completely when `LiveScene::Off`.
    macro_rules! refresh_pause {
        ($scan_x11:expr) => {{
            if matches!(live_scene, LiveScene::Off) {
                drag_pause_until = None;
                need_pause_recheck = false;
                covered_pause_reason = None;
                covered_stale = false;
                pause_reason = None;
                live_paused = false;
                paused_since = None;
            } else {
                let fast = detect_fast_pause_reason(st.cfg.pause_on_battery, st.cfg.pause_in_games);
                let want_x11: bool = $scan_x11;
                if want_x11 {
                    last_pause_check = Instant::now();
                }
                if fast.is_some() {
                    if want_x11 {
                        covered_stale = true;
                    }
                } else if want_x11 || covered_stale {
                    last_pause_check = Instant::now();
                    covered_pause_reason = detect_covered_pause_reason(
                        &conn,
                        root,
                        win,
                        &atoms,
                        scr_w as i32,
                        scr_h as i32,
                        st.cfg.pause_on_covered,
                    );
                    covered_stale = false;
                }
                last_heartbeat_check = Instant::now();
                pause_reason = fast.or(covered_pause_reason);
                let now_paused = pause_reason.is_some();
                if now_paused != live_paused {
                    live_paused = now_paused;
                    paused_since = if now_paused { Some(Instant::now()) } else { None };
                    adaptive_fps.reset();
                }
                if let Some(ref mut g) = mpv_guard {
                    g.set_paused(live_paused);
                }
            }
        }};
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let ifd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let dfd = desk_dir_watch.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let bg_wake = BgWakeChannel::new();
    let bg_wake_handle = bg_wake.handle();
    let wfd = bg_wake.read_fd();
    let _thumb_wake_guard = crate::icons::install_thumb_wake(bg_wake.write_end_handle());
    let mut last_seen_thumb_gen = crate::icons::video_thumb_generation();

    let mut icon_loader = IconLoader::new();
    let mut clean_tiles = CleanTileCache::new();
    let mut idle_park = idle_park::IdlePark::new();
    let park_after = idle_park::park_after();
    // The parked frame could not be read back: paint everything again.
    let mut repaint_after_unpark = false;
    // Big buffers were freed: give the heap pages back at the next idle moment.
    let mut trim_pending = false;
    let mut sparse_overlay = SparseOverlayCache::new();
    let mut hover_layer = HoverLayer::new();
    let mut live_lasso = LiveLassoLayer::new();
    let mut lasso_layer = lasso::LassoLayer::new();
    // Modal desktop context menu that keeps the live wallpaper animating behind it: the menu's
    // `poll(2)` loop ticks `MenuLiveTicker` at the scene's frame interval. -> `Option<String>`.
    macro_rules! show_desktop_menu {
        ($items:expr, $x:expr, $y:expr, $light:expr, $need_repaint:expr) => {{
            sync_shm_if_pending(&conn, &mut pending_shm_sync);
            let menu_base_fps = st.cfg.live_fps.clamp(MIN_LIVE_FPS as u32, MAX_LIVE_FPS as u32);
            let menu_fps = adaptive_fps.fps(menu_base_fps);
            let tick = menu_live_tick_interval(
                &live_scene,
                live_paused,
                menu_fps,
                vblank
                    .peek_divisor(u64::from(menu_fps), u64::from(menu_base_fps))
                    .map(|d| vblank.interval_for(d)),
            );
            display_hz::set_frame_timerslack(tick);
            let mut drawn_over = false;
            let mut hue_params = None;
            if tick.is_some() {
                prerendered_dirty = None;
                if last_live_tick.elapsed() > Duration::from_millis(250) {
                    last_live_tick = Instant::now();
                }
                if matches!(live_scene, LiveScene::HueShift) {
                    if hue_cache.is_none() {
                        hue_cache = clean_hue_cache(
                            &mut surface,
                            st.cfg.effective_wp_mode(),
                            &st.effective_wallpaper_image(),
                            &st.cfg.wp_style,
                            st.cfg.wp_color,
                            scr_w,
                            scr_h,
                        );
                        drawn_over = true;
                    }
                    let mode_key = if st.cfg.hue_shift == "off" { "slow" } else { st.cfg.hue_shift.as_str() };
                    hue_params = hue_interval_and_step(mode_key);
                }
                drawn_over |= sparse_overlay.ensure_built(
                    &mut surface,
                    &mut st,
                    &mut text_engine,
                    &mut icon_loader,
                    shell_text_mode,
                );
            }
            let need_menu_repaint = drawn_over || ($need_repaint && tick.is_some());
            let picked = if let Some(ref mut eng) = text_engine {
                eng.set_mode(shell_text_mode);
                let mut ticker = MenuLiveTicker {
                    conn: &conn,
                    root,
                    atom_blur_seq: atoms.nfua_wallpaper_blur_seq,
                    win,
                    gc,
                    depth,
                    surface: &mut surface,
                    scene: &live_scene,
                    engines: &mut live_engines,
                    overlay: &sparse_overlay,
                    phase: &mut live_clock,
                    last_tick: &mut last_live_tick,
                    speed: st.cfg.live_speed,
                    hue: hue_cache.as_ref().zip(hue_params).map(|(hc, (iv, step))| (hc, iv, step)),
                    hue_deg: &mut hue_deg,
                    hue_pacer: &mut hue_pacer,
                    wp_color: st.cfg.wp_color,
                    frames: &mut live_frames,
                    scr_w,
                    scr_h,
                    incremental: false,
                    pending_sync: &mut pending_shm_sync,
                    live_ptr: (live_ptr_x, live_ptr_y, live_ptr_active),
                    glass_cfg,
                    fullscreen_active,
                    blur_pub: &mut blur_pub,
                    live_pub: &mut live_pub,
                };
                if need_menu_repaint {
                    ticker.repaint_full();
                }
                let mut on_host = |ev: context_menu::PopupHostEvent, _t: &mut TextEngine, _i: &mut IconLoader| {
                    ticker.on_event(ev)
                };
                context_menu::show_popup_with_tick_interval(
                    &conn,
                    screen_num,
                    eng,
                    &mut icon_loader,
                    &$items,
                    $x,
                    $y,
                    scale,
                    None,
                    Some($light),
                    tick,
                    Some(&mut on_host),
                )
            } else {
                None
            };
            // The main loop re-tightens the slack on its next tick if it still needs it.
            display_hz::set_frame_timerslack(None);
            sync_shm_if_pending(&conn, &mut pending_shm_sync);
            if tick.is_some() {
                // The backbuffer holds the in-menu frames: the main loop starts over with a full one.
                live_surface_valid = false;
                hover_layer.clear();
                live_lasso.clear();
            }
            picked
        }};
    }

    if matches!(live_scene, LiveScene::Off | LiveScene::Video(_)) {
        clean_tiles.mark_overlay_regions(&surface, &mut st, &mut text_engine);
    }
    draw_desktop_overlay(
        &mut surface,
        &mut st,
        &mut text_engine,
        &mut icon_loader,
        shell_text_mode,
    );
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::BELOW));
    let _ = conn.map_window(win);
    present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
    sync_shm_if_pending(&conn, &mut pending_shm_sync);
    shm_surface::trim_heap();

    // Track last XDND hover position for external drop placement
    let mut xdnd_hover_logical: Option<(f64, f64)> = None;
    let mut deferred_events: Vec<Event> = Vec::new();
    let mut live_full_present_once = false;
    let mut restart_after = false;
    let mut middle_click_armed = false;
    let mut solar_orbit_drag: Option<(f64, f64)> = None;
    let mut solar_last_empty_click: Option<(Instant, f64, f64)> = None;
    let mut last_screensaver_poll = Instant::now();
    let mut screensaver_cooldown_until: Option<Instant> = None;
    let mut preview_screensaver_requested = false;
    let mut idle_screensaver_requested = false;

    // poll(2) set: X, IPC listener, inotify, Desktop dir, background wake, then every accepted IPC
    // client still waiting for its line (a client accepted before its bytes arrived must wake the
    // loop too, or its reply would wait for the next unrelated wake-up).
    const PFD_IPC_CLIENTS: usize = 5;
    macro_rules! build_pollfds {
        () => {{
            let pfd = |fd: i32| libc::pollfd {
                fd,
                events: if fd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            };
            let mut v = vec![pfd(xfd), pfd(sfd), pfd(ifd), pfd(dfd), pfd(wfd)];
            if let Some(ref srv) = server {
                v.extend(srv.client_fds().into_iter().map(pfd));
            }
            v
        }};
    }
    // Sleep while parked until something happens. `true`: only IPC is waiting (listener or a
    // client), nothing else needs the backbuffer. `false`: X events, file watches, background
    // work or a stop request: the caller unparks.
    macro_rules! parked_wait {
        () => {{
            let mut pfds = build_pollfds!();
            let mut ipc_only = false;
            loop {
                for p in pfds.iter_mut() {
                    p.revents = 0;
                }
                let ss_poll_ms = if st.cfg.screensaver_minutes > 0 && !test_mode && !paths::in_automation() {
                    5000
                } else {
                    -1
                };
                let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, ss_poll_ms) };
                if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
                if n == 0 && ss_poll_ms > 0 {
                    last_screensaver_poll = Instant::now();
                    let cooled = screensaver_cooldown_until.is_none_or(|t| Instant::now() >= t);
                    let thresh_ms = u64::from(st.cfg.screensaver_minutes) * 60_000;
                    if cooled
                        && !is_screensaver_inhibited(&conn, root, &atoms)
                        && query_x11_idle_ms(&conn, root).is_some_and(|ms| u64::from(ms) >= thresh_ms)
                    {
                        idle_screensaver_requested = true;
                        ipc_only = true;
                        break;
                    }
                    continue;
                }
                if STOP_REQUESTED.load(Ordering::Relaxed) || pfds[2..PFD_IPC_CLIENTS].iter().any(|p| p.revents != 0) {
                    break;
                }
                if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    break;
                }
                let mut dropped = false;
                loop {
                    match conn.poll_for_event() {
                        Ok(Some(ev)) => {
                            if parked_noop_event(&ev, win, root, atoms.net_workarea, drag_ghost.window()) {
                                dropped = true;
                            } else {
                                deferred_events.push(ev);
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            STOP_REQUESTED.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                // Window stacking changed under a parked desktop: re-check the pause state later.
                if !matches!(live_scene, LiveScene::Off) {
                    need_pause_recheck |= dropped;
                }
                if !deferred_events.is_empty() || STOP_REQUESTED.load(Ordering::Relaxed) {
                    break;
                }
                if pfds[1].revents != 0 || pfds[PFD_IPC_CLIENTS..].iter().any(|p| p.revents != 0) {
                    ipc_only = true;
                    break;
                }
            }
            ipc_only
        }};
    }

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        let mut need_full_redraw = false;
        let mut need_lasso_redraw = false;
        let mut need_wp_reload = false;
        let mut need_glass_reblur = false;
        let mut need_rescan = false;
        let mut need_screen_resize = false;
        let mut cfg_changed = false;
        if std::mem::take(&mut repaint_after_unpark) {
            need_wp_reload = true;
        }

        // Socket commands (shared by the parked fast path below and the normal path).
        let mut quit_after = false;
        macro_rules! serve_ipc {
            () => {
                if let Some(ref mut srv) = server {
                    let _ = srv.poll_once(|line, peer| {
                        let trimmed = line.trim();
                        if !test_mode
                            && !paths::in_test()
                            && !ipc_is_read_only(trimmed)
                            && ipc::peer_is_automation(peer)
                        {
                            return Some("error: mutating IPC blocked for automation peer".into());
                        }
                        // Only read-only commands are answered from a parked frame: anything that may draw
                        // brings the backbuffer back first (a failed read-back repaints it whole).
                        if idle_park.is_parked() && !ipc_is_read_only(trimmed) {
                            sync_shm_if_pending(&conn, &mut pending_shm_sync);
                            if !idle_park.unpark(&conn, win, &mut surface) {
                                need_wp_reload = true;
                            }
                        }
                        if let Some(r) = cli::serve_hook(
                            trimmed,
                            &keys,
                            || keys.effective(&config::read(&config_path())),
                            |k, v| {
                                if matches!(k, "middle_click" | "display_settings") {
                                    return Err("read-only command key".into());
                                }
                                let mut root_map = config::read(&config_path());
                                config::set_in(&mut root_map, k, v);
                                config::atomic_write_json(&config_path(), &root_map)
                                    .map_err(|e| e.to_string())?;
                                cfg_changed = true;
                                Ok(())
                            },
                            || {
                                let items_json = st.status_items_json(text_engine.as_mut());
                                let mut m = Map::new();
                                m.insert("items".into(), items_json);
                                m.insert("item_count".into(), json!(st.items.len()));
                                let mut sel_vec: Vec<String> = st.selected.iter().cloned().collect();
                                sel_vec.sort();
                                m.insert("selected".into(), json!(sel_vec));
                                m.insert("current".into(), json!(st.current));
                                m.insert("icons_shown".into(), json!(st.cfg.show_icons));
                                m.insert("show_icons".into(), json!(st.cfg.show_icons));
                                m.insert("icon_size".into(), json!(st.cfg.icon_size));
                                m.insert(
                                    "grid".into(),
                                    json!({
                                        "cols": st.layout.cols,
                                        "rows": st.layout.rows,
                                        "cell": [st.cw, st.ch],
                                        "key": st.layout.key,
                                        "area": [st.area.x, st.area.y, st.area.w, st.area.h],
                                    }),
                                );
                                m.insert("scale".into(), json!(scale));
                                m.insert("editing".into(), json!(st.rename.is_some()));
                                m.insert("auto_arrange".into(), json!(st.cfg.auto_arrange));
                                m.insert("align_to_grid".into(), json!(st.cfg.align_to_grid));
                                m.insert("sort".into(), json!([st.cfg.sort_by, st.cfg.sort_desc]));
                                m.insert(
                                    "wallpaper".into(),
                                    json!({
                                        "mode": st.cfg.wp_mode,
                                        "mode_in_force": st.cfg.effective_wp_mode(),
                                        "style": st.cfg.wp_style,
                                        "image": st.cfg.wp_image,
                                        "shown": st.effective_wallpaper_image(),
                                        "color": st.cfg.wp_color_hex,
                                        "loaded": wp_loaded,
                                    }),
                                );
                                m.insert("wallpaper_image".into(), json!(st.cfg.wp_image));
                                m.insert("wallpaper_hue_shift".into(), json!(st.cfg.hue_shift));
                                m.insert("live_mode".into(), json!(live_scene.label()));
                                m.insert("live_fps".into(), json!(st.cfg.live_fps));
                                m.insert("live_speed".into(), json!(st.cfg.live_speed));
                                m.insert("live_color".into(), json!(st.cfg.live_color.key()));
                                {
                                    // `live_fps_target`: the adaptive cap; `live_fps_effective` /
                                    // `live_fps_paced`: what reaches the screen (a 60 cap on 144 Hz
                                    // runs VBlank-locked at 144 / 3 = 48 FPS).
                                    let base = st.cfg.live_fps.clamp(MIN_LIVE_FPS as u32, MAX_LIVE_FPS as u32);
                                    let target = adaptive_fps.fps(base).max(1);
                                    let div = vblank.peek_divisor(u64::from(target), u64::from(base));
                                    let paced = live_paced_fps(u64::from(target), div.map(|d| vblank.interval_for(d)));
                                    m.insert("live_fps_target".into(), json!(target));
                                    m.insert("live_fps_effective".into(), json!(paced.round() as u64));
                                    m.insert("live_fps_paced".into(), json!(paced));
                                    m.insert("live_monitor_hz".into(), json!(vblank.monitor_hz));
                                    m.insert("live_vblank_divisor".into(), json!(div.unwrap_or(0)));
                                }
                                m.insert("live_paused".into(), json!(live_paused));
                                m.insert("pause_reason".into(), json!(pause_reason));
                                m.insert("pause_on_covered".into(), json!(st.cfg.pause_on_covered));
                                m.insert("pause_in_games".into(), json!(st.cfg.pause_in_games));
                                m.insert(
                                    "screensaver".into(),
                                    json!({
                                        "minutes": st.cfg.screensaver_minutes,
                                        "scene": st.cfg.screensaver_scene,
                                    }),
                                );
                                m.insert("thumbnails".into(), json!(st.cfg.thumbnails));
                                m.insert("drop_text".into(), json!(st.cfg.drop_text));
                                m.insert("live_frames".into(), json!(live_frames));
                                m.insert("live_partial_frames".into(), json!(live_partial_frames));
                                m.insert("last_live_ms".into(), json!(last_live_ms));
                                m.insert("live_vblank".into(), json!(vblank.active_now));
                                m.insert("live_vblank_events".into(), json!(vblank.confirmed_events));
                                m.insert(
                                    "mpv_running".into(),
                                    json!(mpv_guard.as_mut().map(|g| g.is_alive()).unwrap_or(false)),
                                );
                                m.insert(
                                    "mpv_paused".into(),
                                    json!(mpv_guard.as_ref().map(|g| g.is_paused()).unwrap_or(false)),
                                );
                                m.insert("mpv_error".into(), json!(mpv_error));
                                m.insert("hue_paused".into(), json!(live_paused));
                                m.insert("hue_frames".into(), json!(hue_frames));
                                m.insert("last_hue_ms".into(), json!(last_hue_ms));
                                m.insert(
                                    "memory".into(),
                                    json!({
                                        "surface_bytes": surface.pixels().len(),
                                        "tile_cache_bytes": clean_tiles.heap_bytes(),
                                        "hue_cache_bytes": hue_cache.as_ref().map_or(0, HueBboxCache::heap_bytes),
                                        "parked": idle_park.is_parked(),
                                        "parks": idle_park.parks(),
                                        "park_after_ms": park_after.map(|d| d.as_millis() as u64),
                                    }),
                                );
                                m.insert("socket".into(), json!(sock.to_string_lossy()));
                                m.insert("window".into(), json!(win));
                                m
                            },
                        ) {
                            return Some(r);
                        }

                        let mut parts = trimmed.splitn(2, ' ');
                        let cmd = parts.next().unwrap_or("");
                        let arg = parts.next().unwrap_or("").trim();
                        match cmd {
                            "PING" | "ping" => Some("PONG".into()),
                            "QUIT" | "quit" => {
                                let _force = arg == "force" || arg == "--force";
                                quit_after = true;
                                Some("ok".into())
                            }
                            "restart" => {
                                let _force = arg == "force" || arg == "--force";
                                restart_after = true;
                                quit_after = true;
                                Some("ok".into())
                            }
                            "import" => {
                                let xfce_dir = xfce_desktop_dir();
                                let imported = layout::import_xfdesktop_from_dir(
                                    &xfce_dir,
                                    &st.cfg.desktop_dir,
                                    &paths::home_dir(),
                                    Some(scr_w),
                                    Some(scr_h),
                                );
                                if imported.is_empty() {
                                    Some("error: no xfdesktop icon layout found".into())
                                } else {
                                    st.snapshot("Before xfdesktop import", None);
                                    let mut count = 0usize;
                                    let live_set: HashSet<String> =
                                        st.layout.live.iter().cloned().collect();
                                    for (id, (gx, gy)) in imported {
                                        if live_set.contains(&id) {
                                            let (cx, cy) = st.layout.clamp(gx, gy);
                                            st.layout.set_pos(&id, cx, cy);
                                            count += 1;
                                        }
                                    }
                                    let _ = st.store.save(&st.layout);
                                    need_full_redraw = true;
                                    Some(format!("ok: imported {count} icons"))
                                }
                            }
                            "reload" => {
                                cfg_changed = true;
                                need_rescan = true;
                                Some("ok".into())
                            }
                            "refresh" => {
                                icon_loader.clear();
                                need_wp_reload = true;
                                need_rescan = true;
                                Some("ok".into())
                            }
                            "personalize" => {
                                if !test_mode && !paths::in_automation() {
                                    let _ = paths::spawn_reaped(
                                        paths::self_command(APP)
                                            .arg("--personalize")
                                            .stdin(Stdio::null())
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null()),
                                    );
                                }
                                Some("ok".into())
                            }
                            "PREVIEW-SCREENSAVER" | "preview-screensaver" => {
                                if !test_mode && !paths::in_automation() {
                                    preview_screensaver_requested = true;
                                }
                                Some("ok".into())
                            }
                            "icons" => {
                                st.cfg.show_icons = match arg {
                                    "on" => true,
                                    "off" => false,
                                    _ => !st.cfg.show_icons,
                                };
                                persist_config_key("show_icons", json!(st.cfg.show_icons));
                                sparse_overlay.clear_ram();
                                live_surface_valid = false;
                                need_full_redraw = true;
                                Some(if st.cfg.show_icons {
                                    "shown".into()
                                } else {
                                    "hidden".into()
                                })
                            }
                            "arrange" => {
                                let by = if arg.is_empty() { None } else { Some(arg) };
                                if let Some(b) = by {
                                    if !matches!(b, "name" | "size" | "type" | "date") {
                                        return Some("error: name, size, type or date".into());
                                    }
                                }
                                st.arrange(by, by.map(|_| false));
                                need_full_redraw = true;
                                Some("ok".into())
                            }
                            "select" => {
                                if let Ok(names) = serde_json::from_str::<Vec<String>>(arg) {
                                    st.selected.clear();
                                    for n in &names {
                                        if st.by_id.contains_key(n) {
                                            st.selected.insert(n.clone());
                                        }
                                    }
                                    if let Some(first) = names.first().filter(|n| st.by_id.contains_key(*n)) {
                                        st.current = Some(first.clone());
                                        st.anchor = Some(first.clone());
                                    }
                                    need_full_redraw = true;
                                    Some("ok".into())
                                } else {
                                    Some("error: bad arguments".into())
                                }
                            }
                            "nextbg" => {
                                if st.cfg.effective_wp_mode() == "slideshow" && st.slideshow.advance() {
                                    need_wp_reload = true;
                                    Some("ok".into())
                                } else {
                                    Some("error: no slideshow running".into())
                                }
                            }
                            "wallpaper" => {
                                if arg.starts_with('{') {
                                    if let Ok(v) = serde_json::from_str::<Value>(arg) {
                                        if let Some(img) = v.get("image").and_then(Value::as_str) {
                                            st.cfg.wp_image = img.to_string();
                                            st.cfg.wp_mode = if img.is_empty() {
                                                "color".into()
                                            } else {
                                                "picture".into()
                                            };
                                            persist_config_key("wallpaper.image", json!(img));
                                            persist_config_key("wallpaper.mode", json!(st.cfg.wp_mode));
                                        }
                                        if let Some(stl) = v.get("style").and_then(Value::as_str) {
                                            if !stl.is_empty() {
                                                st.cfg.wp_style = stl.to_string();
                                                persist_config_key("wallpaper.style", json!(stl));
                                            }
                                        }
                                        if let Some(col) = v.get("color").and_then(Value::as_str) {
                                            if !col.is_empty() {
                                                st.cfg.wp_color = parse_hex_rgb(col);
                                                st.cfg.wp_color_hex = col.to_string();
                                                persist_config_key("wallpaper.color", json!(col));
                                            }
                                        }
                                        need_wp_reload = true;
                                        Some("ok".into())
                                    } else {
                                        Some("error: bad arguments".into())
                                    }
                                } else {
                                    let mut wp_parts = arg.split_whitespace();
                                    if let Some(img) = wp_parts.next() {
                                        st.cfg.wp_image = img.to_string();
                                        st.cfg.wp_mode = "picture".into();
                                        if let Some(stl) = wp_parts.next() {
                                            st.cfg.wp_style = stl.to_string();
                                        }
                                        need_wp_reload = true;
                                        Some("ok".into())
                                    } else {
                                        Some("error: missing wallpaper path".into())
                                    }
                                }
                            }
                            "hue-bench" => {
                                live_surface_valid = false;
                                sync_shm_if_pending(&conn, &mut pending_shm_sync);
                                if hue_cache.is_none() {
                                    clean_tiles.clear();
                                    hue_cache = clean_hue_cache(
                                        &mut surface,
                                        st.cfg.effective_wp_mode(),
                                        &st.effective_wallpaper_image(),
                                        &st.cfg.wp_style,
                                        st.cfg.wp_color,
                                        scr_w,
                                        scr_h,
                                    );
                                }
                                let t0 = Instant::now();
                                let mut compute_ms = 0.0;
                                if let Some(ref hc) = hue_cache {
                                    hue_deg = (hue_deg + 15.0) % 360.0;
                                    paint_hue_frame(&mut surface, hc, st.cfg.wp_color, scr_w, scr_h, hue_deg);
                                    compute_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                                    draw_desktop_overlay(
                                        &mut surface,
                                        &mut st,
                                        &mut text_engine,
                                        &mut icon_loader,
                                        shell_text_mode,
                                    );
                                    present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
                                }
                                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                                last_hue_ms = (dt * 100.0).round() / 100.0;
                                hue_frames += 1;
                                let bbox_px = hue_cache.as_ref().map(|h| h.w * h.h).unwrap_or(0);
                                Some(
                                    json!({
                                        "ok": true,
                                        "frame_ms": last_hue_ms,
                                        "compute_ms": compute_ms,
                                        "bbox_pixels": bbox_px,
                                        "full_pixels": scr_w * scr_h,
                                    })
                                    .to_string(),
                                )
                            }
                            "live-bench" => {
                                live_surface_valid = false;
                                sync_shm_if_pending(&conn, &mut pending_shm_sync);
                                let scene_name = if arg.is_empty() { "aurora-silk" } else { arg };
                                let t0 = Instant::now();
                                live_clock.nudge(0.12);
                                let bench_scene = match LiveScene::parse(scene_name, "off") {
                                    s if s.is_procedural() => s,
                                    _ => LiveScene::AuroraSilk,
                                };
                                live_engines.set_pointer(live_ptr_x, live_ptr_y, live_ptr_active);
                                live_engines.render_bgra(&bench_scene, surface.pixels_mut(), scr_w, scr_h, live_clock.get());
                                let compute_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                                draw_desktop_overlay(
                                    &mut surface,
                                    &mut st,
                                    &mut text_engine,
                                    &mut icon_loader,
                                    shell_text_mode,
                                );
                                present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
                                let dt = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                                last_live_ms = dt;
                                live_frames += 1;
                                Some(
                                    json!({
                                        "ok": true,
                                        "scene": scene_name,
                                        "frame_ms": dt,
                                        "compute_ms": compute_ms,
                                        "width": scr_w,
                                        "height": scr_h,
                                    })
                                    .to_string(),
                                )
                            }
                            "menu-shot" if test_mode => {
                                let mut mp = arg.splitn(2, ' ');
                                let kind = mp.next().unwrap_or("empty");
                                if let Some(out) = mp.next().map(str::trim).filter(|s| !s.is_empty()) {
                                    let has_clip = clipboard
                                        .as_ref()
                                        .map(|cm| cm.has_owner(&conn, win))
                                        .unwrap_or(false);
                                    let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
                                    let m = if let Some(want_id) = kind.strip_prefix("item:") {
                                        if let Some(&idx) = st.by_id.get(want_id) {
                                            build_desktop_item_menu_opts(&st, &st.items[idx], has_clip, light_menu, false)
                                        } else if let Some(it) = st.items.iter().find(|i| !i.is_special) {
                                            build_desktop_item_menu_opts(&st, it, has_clip, light_menu, false)
                                        } else {
                                            build_desktop_empty_menu(&st, has_clip, &live_scene)
                                        }
                                    } else if kind == "item" && !st.items.is_empty() {
                                        let target = st
                                            .items
                                            .iter()
                                            .find(|i| !i.is_special)
                                            .unwrap_or(&st.items[0]);
                                        build_desktop_item_menu_opts(&st, target, has_clip, light_menu, false)
                                    } else {
                                        build_desktop_empty_menu(&st, has_clip, &live_scene)
                                    };
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        match context_menu::save_menu_png_themed(
                                            &conn,
                                            eng,
                                            &mut icon_loader,
                                            &m,
                                            None,
                                            scale,
                                            Some(light_menu),
                                            Path::new(out),
                                        ) {
                                            Ok(()) => Some("ok".into()),
                                            Err(e) => Some(format!("error: {e}")),
                                        }
                                    } else {
                                        Some("error: no text engine".into())
                                    }
                                } else {
                                    Some("error: missing path".into())
                                }
                            }
                            "shot" if test_mode => {
                                if !arg.is_empty() {
                                    match save_surface_png(&surface, Path::new(arg)) {
                                        Ok(()) => Some("ok".into()),
                                        Err(e) => Some(format!("error: {e}")),
                                    }
                                } else {
                                    Some("error: missing path".into())
                                }
                            }
                            _ => Some("error: unknown command".into()),
                        }
                    });
                }

            };
        }

        // A parked desktop woken only by its IPC socket answers read-only commands (STATUS, GET,
        // PING, KEYS) straight from the parked state: reading a whole 4K frame back from the X
        // server costs 50-120 ms and those commands never draw. Anything else unparks first.
        if idle_park.is_parked() {
            loop {
                refresh_pause!(false);
                serve_ipc!();
                let wants_work = need_full_redraw
                    || need_lasso_redraw
                    || need_wp_reload
                    || need_rescan
                    || cfg_changed
                    || quit_after
                    || !idle_park.is_parked()
                    || STOP_REQUESTED.load(Ordering::Relaxed);
                if wants_work || !parked_wait!() {
                    break;
                }
            }
            if quit_after {
                break;
            }
            if idle_park.is_parked() {
                sync_shm_if_pending(&conn, &mut pending_shm_sync);
                if !idle_park.unpark(&conn, win, &mut surface) {
                    need_wp_reload = true;
                }
            }
        }

        // Drain completed background copy/move/duplicate/template jobs without blocking X11!
        for done in bg_wake.drain() {
            for p in done.undo_creates {
                st.undo.push(DesktopUndoAction::Create { path: p });
            }
            if !done.undo_deletes.is_empty() {
                st.undo.push(DesktopUndoAction::Delete { items: done.undo_deletes });
            }
            if let Some((df, spot)) = done.hint_spot {
                st.layout.hint(&df, spot.0, spot.1, 30);
            }
            if let Some(df) = done.select_and_rename {
                st.rescan();
                if let Some(&idx) = st.by_id.get(&df) {
                    st.selected.clear();
                    st.selected.insert(df.clone());
                    st.current = Some(df);
                    st.rename = Some(InlineRename::start(&st.items[idx]));
                    cursors.set(&conn, win, CursorKind::Text);
                }
                need_full_redraw = true;
            } else if done.need_rescan {
                need_rescan = true;
            }
        }

        // Repaint automatically when async folder previews or video thumbnails finish!
        let cur_thumb_gen = crate::icons::video_thumb_generation();
        if cur_thumb_gen != last_seen_thumb_gen {
            last_seen_thumb_gen = cur_thumb_gen;
            need_full_redraw = true;
            // A thumbnail batch finished: its decode buffers are free now.
            if !crate::icons::has_pending_thumb_work() {
                trim_pending = true;
            }
        }

        // Expire any deferred XDND drop waiting on XdndStatus after 250 ms.
        if let Some(ref mut src) = xdnd_source {
            src.poll_pending_drop(&conn);
        }

        // Fire pending slow second-click rename timer
        if let Some((rid, fire_at)) = st.pending_slow_rename.clone() {
            if Instant::now() >= fire_at {
                st.pending_slow_rename = None;
                if st.rename.is_none()
                    && st.selected.len() == 1
                    && st.selected.contains(&rid)
                    && st.window_active
                {
                    if let Some(&idx) = st.by_id.get(&rid) {
                        st.rename = Some(InlineRename::start(&st.items[idx]));
                        cursors.set(&conn, win, CursorKind::Text);
                        need_full_redraw = true;
                    }
                }
            }
        }

        // Helper: commit active inline rename
        // Returns (redraw, rescan, conflict): `conflict` carries the closed rename box plus the
        // taken name and a free suggestion so the caller can ask instead of silently dropping it.
        let commit_rename = |st: &mut DesktopState| -> (bool, bool, Option<RenameConflict>) {
            let Some(ren) = st.rename.take() else {
                return (false, false, None);
            };
            let new_name = ren.text.trim().replace('/', " ");
            if new_name.is_empty() {
                return (true, false, None);
            }
            let Some(&idx) = st.by_id.get(&ren.item_id) else {
                return (true, false, None);
            };
            let it = st.items[idx].clone();
            if it.is_special {
                let key = match it.id.as_str() {
                    "::pc" => "pc",
                    "::home" => "home",
                    "::trash" => "trash",
                    "::network" => "network",
                    "::control_panel" => "control_panel",
                    _ => return (true, false, None),
                };
                if new_name != it.label {
                    st.cfg.special_names.insert(key.into(), new_name.clone());
                    let mut obj = Map::new();
                    for (k, v) in &st.cfg.special_names {
                        obj.insert(k.clone(), json!(v));
                    }
                    persist_config_key("special_names", Value::Object(obj));
                    return (true, true, None);
                }
                return (true, false, None);
            }
            if !allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
                return (true, false, None);
            }
            if it.launcher.as_ref().is_some_and(|l| l.trusted) {
                if let Some(ref p) = it.path {
                    if new_name != it.label && rename_desktop_entry_name(p, &new_name).is_ok() {
                        return (true, true, None);
                    }
                }
                return (true, false, None);
            }
            if let Some(ref old_p) = it.path {
                let dir = st.cfg.desktop_dir.clone();
                match item_ops::plan_rename(&dir, &it.id, &new_name) {
                    item_ops::RenamePlan::Rename(new_p) => {
                        return (true, st.apply_file_rename(&it.id, old_p, &new_p), None);
                    }
                    item_ops::RenamePlan::Conflict { name, suggested } => {
                        let mut kept = ren.clone();
                        kept.text = new_name.clone();
                        return (
                            true,
                            false,
                            Some(RenameConflict {
                                edit: kept,
                                old_path: old_p.clone(),
                                taken: name,
                                suggested,
                            }),
                        );
                    }
                    item_ops::RenamePlan::Invalid(_) | item_ops::RenamePlan::Unchanged => {}
                }
            }
            (true, false, None)
        };

        // Helper: paste files from clipboard (copy or cut) into dest_dir (non-blocking!)
        let do_paste = |st: &mut DesktopState,
                        clip: &mut Option<ClipboardManager>,
                        dest_dir: &Path,
                        spot: Option<(f64, f64)>,
                        as_shortcut: bool|
         -> bool {
            paste_from_clipboard(
                &conn,
                win,
                st,
                clip,
                dest_dir,
                spot,
                as_shortcut,
                &bg_wake_handle,
                test_mode,
            )
        };

        // Coalesce rapid MotionNotify so uncomposited X11 stays silky-smooth at 160 Hz!
        // Tuple: (event_x, event_y, root_x, root_y, state, time)
        let mut pending_motion: Option<(i32, i32, i32, i32, KeyButMask, u32)> = None;
        let mut expose_bbox: Option<(i32, i32, i32, i32)> = None;

        while let Ok(Some(ev)) = conn.poll_for_event() {
            deferred_events.push(ev);
        }
        for ev in deferred_events.drain(..) {
            if !live_benign_event(&ev, win, root) {
                live_surface_valid = false;
            }
            match ev {
                Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                    need_screen_resize = true;
                    if !matches!(live_scene, LiveScene::Off) {
                        need_pause_recheck = true;
                    }
                }
                Event::PresentCompleteNotify(ev) => {
                    vblank.on_complete(&ev, win);
                }
                Event::Expose(e) if e.window == win => {
                    expose_bbox = merge_expose_bbox(
                        expose_bbox,
                        i32::from(e.x),
                        i32::from(e.y),
                        i32::from(e.width),
                        i32::from(e.height),
                    );
                }
                Event::Expose(e) if Some(e.window) == drag_ghost.window() && e.count == 0 => {
                    drag_ghost.present_if_visible(&conn, depth);
                }
                Event::FocusIn(e) if e.event == win => {
                    if !st.window_active {
                        st.window_active = true;
                        need_full_redraw = true;
                    }
                }
                Event::FocusOut(e) if e.event == win => {
                    if st.window_active {
                        st.window_active = false;
                        need_full_redraw = true;
                    }
                    if st.lasso.take().is_some() {
                        need_full_redraw = true;
                    }
                }
                Event::EnterNotify(e) if e.event == win => {
                    let (nx, ny) = normalize_live_pointer(
                        i32::from(e.event_x),
                        i32::from(e.event_y),
                        scr_w,
                        scr_h,
                    );
                    live_ptr_x = nx;
                    live_ptr_y = ny;
                    live_ptr_active = true;
                }
                Event::LeaveNotify(e) if e.event == win => {
                    live_ptr_active = false;
                    if st.hover.is_some() {
                        st.hover = None;
                        if !live_scene.is_procedural() || live_paused {
                            need_full_redraw = true;
                        }
                    }
                }
                Event::ConfigureNotify(cn) => {
                    if cn.window == root {
                        need_screen_resize = true;
                        if !matches!(live_scene, LiveScene::Off) {
                            need_pause_recheck = true;
                        }
                    } else if cn.window == win {
                        if u32::from(cn.width) != scr_w || u32::from(cn.height) != scr_h {
                            need_screen_resize = true;
                        }
                    } else if Some(cn.window) != drag_ghost.window() {
                        // Pause live wallpaper briefly during foreground window drags on uncomposited
                        // X11 AND never run heavy synchronous pause checks on 160 Hz ConfigureNotify storms!
                        if !matches!(live_scene, LiveScene::Off) {
                            drag_pause_until = Some(Instant::now() + Duration::from_millis(180));
                            need_pause_recheck = true;
                        }
                        if drag_ghost.is_visible() {
                            drag_ghost.raise(&conn);
                        }
                    }
                }
                Event::MapNotify(mn) => {
                    if Some(mn.window) != drag_ghost.window() {
                        if !matches!(live_scene, LiveScene::Off) {
                            need_pause_recheck = true;
                        }
                        if drag_ghost.is_visible() {
                            drag_ghost.raise(&conn);
                        }
                    }
                }
                Event::UnmapNotify(un) => {
                    if Some(un.window) != drag_ghost.window() {
                        if !matches!(live_scene, LiveScene::Off) {
                            need_pause_recheck = true;
                        }
                        live_full_present_once = true;
                    }
                }
                Event::DestroyNotify(dn) => {
                    if glass_live_users.contains(&dn.window) {
                        glass_live_users =
                            glass::prune_dead_glass_live_users(&conn, root, atoms.nfua_glass_live_users);
                    }
                    if Some(dn.window) != drag_ghost.window() {
                        if !matches!(live_scene, LiveScene::Off) {
                            need_pause_recheck = true;
                        }
                        live_full_present_once = true;
                    }
                }
                Event::PropertyNotify(pn) => {
                    if let Some(ref mut dnd) = xdnd {
                        if dnd.is_incr_active() {
                            if let Some(dropped_paths) = dnd.handle_property_notify(&conn, win, &pn) {
                                let drop_pt = xdnd_hover_logical.take();
                                apply_desktop_xdnd_drop(
                                    &mut st,
                                    dropped_paths,
                                    drop_pt,
                                    &bg_wake_handle,
                                    test_mode,
                                );
                                need_full_redraw = true;
                            }
                        }
                    }
                    if pn.window == root && pn.atom == atoms.nfua_fullscreen_active {
                        fullscreen_active =
                            is_nfua_fullscreen_active(&conn, root, atoms.nfua_fullscreen_active);
                    }
                    if pn.window == root && pn.atom == atoms.nfua_glass_live_users {
                        glass_live_users =
                            glass::prune_dead_glass_live_users(&conn, root, atoms.nfua_glass_live_users);
                    }
                    if !matches!(live_scene, LiveScene::Off)
                        && property_notify_triggers_pause_recheck(pn.window, root, pn.atom, &atoms)
                    {
                        need_pause_recheck = true;
                    }
                    if pn.window == root && pn.atom == atoms.net_workarea
                        && st.apply_geometry(&conn, screen_num, scr_w, scr_h) {
                            need_full_redraw = true;
                        }
                }
                Event::SelectionRequest(req) => {
                    let handled_xdnd = xdnd_source
                        .as_ref()
                        .is_some_and(|src| src.handle_selection_request(&conn, &req));
                    if !handled_xdnd {
                        if let Some(ref cm) = clipboard {
                            cm.handle_selection_request(&conn, &req);
                        }
                    }
                }
                Event::SelectionClear(ev_sc) => {
                    if let Some(ref mut cm) = clipboard {
                        cm.handle_selection_clear(&ev_sc);
                        if ev_sc.selection == cm.clipboard && !st.cut_paths.is_empty() {
                            st.cut_paths.clear();
                            need_full_redraw = true;
                        }
                    }
                }
                Event::ClientMessage(cm_ev) => {
                    let mut xdnd_status_changed = false;
                    if let Some(ref mut src) = xdnd_source {
                        let prev_accepts = src.target_accepts();
                        let prev_action = src.accepted_action();
                        if src.handle_client_message_with_conn(&conn, win, &cm_ev)
                            && (src.target_accepts() != prev_accepts
                                || src.accepted_action() != prev_action)
                        {
                            xdnd_status_changed = true;
                        }
                    }
                    if xdnd_status_changed && drag_ghost.is_visible() {
                        let new_badge = if let Some(ref src) = xdnd_source {
                            if src.current_target().is_some() {
                                if src.target_accepts() {
                                    if src.accepted_action() == src.xdnd_action_move {
                                        GhostBadge::Move
                                    } else {
                                        GhostBadge::OpenInApp
                                    }
                                } else {
                                    GhostBadge::Copy
                                }
                            } else {
                                GhostBadge::None
                            }
                        } else {
                            GhostBadge::None
                        };
                        drag_ghost.update_badge(
                            &conn,
                            screen_num,
                            depth,
                            scr_w as i32,
                            scr_h as i32,
                            scale,
                            new_badge,
                            &mut icon_loader,
                            text_engine.as_mut(),
                            shell_text_mode,
                        );
                    }
                    if let Some(ref mut dnd) = xdnd {
                        match dnd.handle_client_message(&conn, win, &cm_ev) {
                            XdndEvent::Hover { root_x, root_y } => {
                                let lx = root_x as f64 / scale as f64;
                                let ly = root_y as f64 / scale as f64;
                                xdnd_hover_logical = Some((lx, ly));
                                let hot = st.drop_target_at(lx, ly, &[], text_engine.as_mut());
                                if hot != st.drop_hot {
                                    st.drop_hot = hot;
                                    need_full_redraw = true;
                                }
                            }
                            XdndEvent::Leave => {
                                xdnd_hover_logical = None;
                                if st.drop_hot.is_some() {
                                    st.drop_hot = None;
                                    need_full_redraw = true;
                                }
                            }
                            XdndEvent::DropRequested | XdndEvent::None => {}
                        }
                    }
                }
                Event::SelectionNotify(sn_ev) => {
                    if let Some(ref mut dnd) = xdnd {
                        if let Some(dropped_paths) = dnd.handle_selection_notify(&conn, win, &sn_ev) {
                            let drop_pt = xdnd_hover_logical.take();
                            apply_desktop_xdnd_drop(
                                &mut st,
                                dropped_paths,
                                drop_pt,
                                &bg_wake_handle,
                                test_mode,
                            );
                            need_full_redraw = true;
                        }
                    }
                }
                Event::ButtonPress(e) if e.event == win => {
                    pending_motion = None;
                    st.window_active = true;
                    st.pending_slow_rename = None;
                    let lx = e.event_x as f64 / scale as f64;
                    let ly = e.event_y as f64 / scale as f64;
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let shift = e.state.contains(KeyButMask::SHIFT);

                    // Ctrl+MouseWheel -> icon size step via WheelCoalescer
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        if ctrl && wheel.accept(dir, e.time) {
                            let cur_idx = SIZES
                                .iter()
                                .enumerate()
                                .min_by_key(|&(_, &sz)| (sz - st.cfg.icon_size).abs())
                                .map(|(i, _)| i)
                                .unwrap_or(1);
                            let next_idx = (cur_idx as i32 + dir)
                                .clamp(0, (SIZES.len() - 1) as i32)
                                as usize;
                            let next_sz = SIZES[next_idx];
                            if next_sz != st.cfg.icon_size {
                                st.snapshot("Before icon size change", None);
                                st.cfg.icon_size = next_sz;
                                persist_config_key("icon_size", json!(next_sz));
                                st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                need_full_redraw = true;
                            }
                        }
                        continue;
                    }

                    // If inline rename is open: click inside places caret / selects word / triple-clicks all / starts drag;
                    // click outside commits it!
                    if st.rename.is_some() {
                        let lay_opt = st.rename_layout(text_engine.as_mut());
                        let inside_box = lay_opt.as_ref().is_some_and(|l| l.rect.contains(lx, ly));
                        if !inside_box {
                            let (redr, resc, conflict) = commit_rename(&mut st);
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw |= redr;
                            need_rescan |= resc;
                            if let Some(c) = conflict {
                                let mut ui = DesktopOpenUi {
                                    conn: &conn,
                                    screen_num,
                                    win,
                                    gc,
                                    depth,
                                    surface: &mut surface,
                                    text_engine: &mut text_engine,
                                    scale,
                                    shell_text_mode,
                                };
                                let (r2, s2) = resolve_rename_conflict(&mut st, c, &mut ui);
                                need_full_redraw |= r2;
                                need_rescan |= s2;
                                if st.rename.is_some() {
                                    // Back to editing: this click only closed the question.
                                    cursors.set(&conn, win, CursorKind::Text);
                                    continue;
                                }
                            }
                        } else {
                            if e.detail == 1 {
                                if let Some(lay) = lay_opt {
                                    let lpx = st.cfg.label_logical_px();
                                    let dpr = st.scale as f64;
                                    let ci = {
                                        let txt = st.rename.as_ref().map(|r| r.text.as_str()).unwrap_or("");
                                        rename_char_index_at(txt, &lay, lx, ly, |s| {
                                            if let Some(ref mut eng) = text_engine {
                                                eng.measure_width(s, lpx, st.scale, FontRole::UiRegular) as f64 / dpr
                                            } else {
                                                s.chars().count() as f64 * (lpx as f64 * 0.55)
                                            }
                                        })
                                    };
                                    if let Some(ref mut ren) = st.rename {
                                        ren.click_at(ci, shift, Instant::now());
                                    }
                                    cursors.set(&conn, win, CursorKind::Text);
                                    need_full_redraw = true;
                                }
                            }
                            continue;
                        }
                    }

                    if st.kbd_focus {
                        st.kbd_focus = false;
                        need_full_redraw = true;
                    }

                    let hit = st.item_at(lx, ly, text_engine.as_mut());

                    if e.detail == 2 {
                        // Arm on press and spawn on ButtonRelease so the implicit X11 pointer grab
                        // is already released before `nfua-presets --wheel` maps!
                        middle_click_armed = hit.is_none()
                            && !st.cfg.middle_click.is_empty()
                            && !paths::in_automation()
                            && !test_mode;
                    } else if e.detail == 3 {
                        middle_click_armed = false;
                        if st.drag.as_ref().is_some_and(|d| d.active) {
                            st.drag = None;
                            st.drop_hot = None;
                            drag_ghost.hide(&conn);
                            if let Some(ref mut src) = xdnd_source {
                                src.cancel(&conn, win);
                            }
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw = true;
                            continue;
                        }
                        if let Some(ref hid) = hit {
                            if !st.selected.contains(hid) {
                                st.selected.clear();
                                st.selected.insert(hid.clone());
                                st.current = Some(hid.clone());
                                st.anchor = Some(hid.clone());
                            }
                        } else {
                            st.selected.clear();
                            st.current = None;
                        }
                        // Paint selection state before popping up modal context menu
                        if !matches!(live_scene, LiveScene::Video(_)) {
                            sync_shm_if_pending(&conn, &mut pending_shm_sync);
                            let img = st.effective_wallpaper_image();
                            match live_scene {
                                ref s if s.is_procedural() => {
                                    live_engines.set_pointer(live_ptr_x, live_ptr_y, live_ptr_active);
                                    live_engines.render_bgra(s, surface.pixels_mut(), scr_w, scr_h, live_clock.get());
                                }
                                LiveScene::HueShift => {
                                    if let Some(ref hc) = hue_cache {
                                        paint_hue_frame(&mut surface, hc, st.cfg.wp_color, scr_w, scr_h, hue_deg);
                                    } else {
                                        let _ = render_wallpaper_into_surface(
                                            &mut surface,
                                            st.cfg.effective_wp_mode(),
                                            &img,
                                            &st.cfg.wp_style,
                                            st.cfg.wp_color,
                                        );
                                    }
                                }
                                _ => {
                                    clean_tiles.restore_dirty(&mut surface);
                                    clean_tiles.mark_overlay_regions(&surface, &mut st, &mut text_engine);
                                }
                            }
                            draw_desktop_overlay(
                                &mut surface,
                                &mut st,
                                &mut text_engine,
                                &mut icon_loader,
                                shell_text_mode,
                            );
                            present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
                            sync_shm_if_pending(&conn, &mut pending_shm_sync);
                            need_full_redraw = false;
                        }

                        let has_clip = clipboard
                            .as_ref()
                            .map(|cm| cm.has_owner(&conn, win))
                            .unwrap_or(false);
                        let has_gpu_tool = find_gpu_driver_settings().is_some();
                        let shift_held = (u16::from(e.state) & 1) != 0;
                        let light_menu = theme::current_theme().apps_mode == ThemeMode::Light;
                        let menu_items = if let Some(ref hid) = hit {
                            if let Some(&idx) = st.by_id.get(hid) {
                                build_desktop_item_menu_opts(&st, &st.items[idx], has_clip, light_menu, shift_held)
                            } else {
                                build_desktop_empty_menu_opts(&st, has_clip, &live_scene, has_gpu_tool, shift_held)
                            }
                        } else {
                            build_desktop_empty_menu_opts(&st, has_clip, &live_scene, has_gpu_tool, shift_held)
                        };

                        let (gx, gy) = st.grid_pos(lx, ly);
                        let click_spot = if st.cfg.align_to_grid {
                            (gx.floor(), gy.floor())
                        } else {
                            (gx - 0.5, gy - 0.5)
                        };

                        let picked =
                            show_desktop_menu!(menu_items, e.root_x as i32, e.root_y as i32, light_menu, need_full_redraw);

                        if let Some(act) = picked {
                            match act.as_str() {
                                "refresh" => {
                                    icon_loader.clear();
                                    need_wp_reload = true;
                                    need_rescan = true;
                                }
                                "view_large" => {
                                    if st.cfg.icon_size != 96 {
                                        st.snapshot("Before icon size change", None);
                                    }
                                    st.cfg.icon_size = 96;
                                    persist_config_key("icon_size", json!(96));
                                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                }
                                "view_medium" => {
                                    if st.cfg.icon_size != 48 {
                                        st.snapshot("Before icon size change", None);
                                    }
                                    st.cfg.icon_size = 48;
                                    persist_config_key("icon_size", json!(48));
                                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                }
                                "view_small" => {
                                    if st.cfg.icon_size != 32 {
                                        st.snapshot("Before icon size change", None);
                                    }
                                    st.cfg.icon_size = 32;
                                    persist_config_key("icon_size", json!(32));
                                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                }
                                "auto_arrange" => {
                                    let on = !st.cfg.auto_arrange;
                                    if on {
                                        st.snapshot("Before Auto arrange", None);
                                        st.undo_arrange = Some(UndoArrange {
                                            pos: st.layout.pos.clone(),
                                            layout_key: st.layout.key.clone(),
                                        });
                                    }
                                    st.cfg.auto_arrange = on;
                                    persist_config_key("auto_arrange", json!(on));
                                    if on {
                                        let ord = st.live_order();
                                        if st.layout.arrange(&ord) {
                                            let _ = st.store.save(&st.layout);
                                        }
                                    }
                                }
                                "align_grid" => {
                                    let on = !st.cfg.align_to_grid;
                                    if on {
                                        st.snapshot("Before Align to grid", None);
                                        st.undo_arrange = Some(UndoArrange {
                                            pos: st.layout.pos.clone(),
                                            layout_key: st.layout.key.clone(),
                                        });
                                    }
                                    st.cfg.align_to_grid = on;
                                    persist_config_key("align_to_grid", json!(on));
                                    if on && st.layout.snap_all() {
                                        let _ = st.store.save(&st.layout);
                                    }
                                }
                                "toggle_icons" => {
                                    st.cfg.show_icons = !st.cfg.show_icons;
                                    persist_config_key("show_icons", json!(st.cfg.show_icons));
                                    // Hide / show at once on every wallpaper kind: drop the cached
                                    // icon overlay (the whole desktop is repainted after the menu).
                                    sparse_overlay.clear_ram();
                                    live_surface_valid = false;
                                }
                                "save_layout" => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let mut repaint = || present_repaint_synced(&conn, &surface, win, gc, depth);
                                        if let Some(name) = item_dialogs::show_path_prompt_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            i18n::tr("Save icon layout"),
                                            i18n::tr("Name of this layout:"),
                                            i18n::tr("My layout"),
                                            i18n::tr("Save"),
                                            &mut repaint,
                                        ) {
                                            let trimmed = name.trim();
                                            if !trimmed.is_empty() {
                                                st.snapshot("Saved", Some(trimmed));
                                            }
                                        }
                                    }
                                }
                                "restore_layout_more" => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let mut repaint = || present_repaint_synced(&conn, &surface, win, gc, depth);
                                        if let Some(snap) = item_dialogs::show_layouts_manager_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            &config_dir(),
                                            &mut repaint,
                                        ) {
                                            st.snapshot("Before restore", None);
                                            let prev_pos = st.layout.pos.clone();
                                            let prev_key = st.layout.key.clone();
                                            st.undo_arrange = Some(UndoArrange {
                                                pos: prev_pos.clone(),
                                                layout_key: prev_key.clone(),
                                            });
                                            st.undo.push(DesktopUndoAction::Arrange {
                                                pos: prev_pos,
                                                layout_key: prev_key,
                                            });
                                            if st.cfg.auto_arrange {
                                                st.cfg.auto_arrange = false;
                                                persist_config_key("auto_arrange", json!(false));
                                            }
                                            let live: Vec<String> = st.layout.live.clone();
                                            snapshots::restore_snapshot(&snap, &mut st.layout, &live);
                                            let _ = st.store.save(&st.layout);
                                        }
                                    }
                                }
                                other if other.starts_with("restore_layout:") => {
                                    if let Some(fname) = other.strip_prefix("restore_layout:") {
                                        let snaps = snapshots::list_snapshots(&config_dir());
                                        if let Some(snap) = snaps.into_iter().find(|s| {
                                            s.path.file_name().and_then(|f| f.to_str()) == Some(fname)
                                        }) {
                                            st.snapshot("Before restore", None);
                                            let prev_pos = st.layout.pos.clone();
                                            let prev_key = st.layout.key.clone();
                                            st.undo_arrange = Some(UndoArrange {
                                                pos: prev_pos.clone(),
                                                layout_key: prev_key.clone(),
                                            });
                                            st.undo.push(DesktopUndoAction::Arrange {
                                                pos: prev_pos,
                                                layout_key: prev_key,
                                            });
                                            if st.cfg.auto_arrange {
                                                st.cfg.auto_arrange = false;
                                                persist_config_key("auto_arrange", json!(false));
                                            }
                                            let live: Vec<String> = st.layout.live.clone();
                                            snapshots::restore_snapshot(&snap, &mut st.layout, &live);
                                            let _ = st.store.save(&st.layout);
                                        }
                                    }
                                }
                                "undo_arrange" => {
                                    st.undo_arrange();
                                }
                                "undo" => {
                                    if st.undo_last() {
                                        need_rescan = true;
                                    }
                                }
                                "redo" => {
                                    if st.redo_last() {
                                        need_rescan = true;
                                    }
                                }
                                "arrange_menu" => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let raw = build_desktop_empty_menu_raw(&st, has_clip, &live_scene, has_gpu_tool);
                                        let defaults = menu_order::default_menu_keys(&raw);
                                        let start = menu_order::merge_order_keys(
                                            st.menu_custom.order_for("desktop"),
                                            &defaults,
                                        );
                                        let mut repaint = || present_repaint_synced(&conn, &surface, win, gc, depth);
                                        if let Some(out) = menu_order::show_menu_arranger_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            &start,
                                            &defaults,
                                            st.menu_custom.hidden_for("desktop"),
                                            &mut repaint,
                                        ) {
                                            if out.reset_default {
                                                st.menu_custom.set_surface("desktop", Vec::new(), Vec::new());
                                            } else {
                                                st.menu_custom.set_surface("desktop", out.order, out.hidden);
                                            }
                                            let _ = st.menu_custom.save_to(&config_path());
                                        }
                                    }
                                }
                                "gpu_driver_settings" if !test_mode && !paths::in_automation() => {
                                    if let Some(nv) = find_gpu_driver_settings() {
                                        spawn_detached(&nv.to_string_lossy(), &[], Some(&paths::home_dir()));
                                    }
                                }
                                "gpu_tuning" if !test_mode && !paths::in_automation() => {
                                    let (prog, args) = GPU_TUNING_LAUNCH;
                                    spawn_detached(prog, args, Some(&paths::home_dir()));
                                }
                                "sort_name" => st.arrange(Some("name"), None),
                                "sort_size" => st.arrange(Some("size"), None),
                                "sort_type" => st.arrange(Some("type"), None),
                                "sort_date" => st.arrange(Some("date"), None),
                                "paste" => {
                                    let desk_dir = st.cfg.desktop_dir.clone();
                                    if do_paste(&mut st, &mut clipboard, &desk_dir, Some(click_spot), false) {
                                        need_rescan = true;
                                    }
                                }
                                "paste_shortcut" => {
                                    let desk_dir = st.cfg.desktop_dir.clone();
                                    if do_paste(&mut st, &mut clipboard, &desk_dir, Some(click_spot), true) {
                                        need_rescan = true;
                                    }
                                }
                                "new_folder" if allow_file_mutation(&st.cfg.desktop_dir, test_mode) => {
                                    let p = unique_path(&st.cfg.desktop_dir, i18n::tr("New folder"));
                                    if fs::create_dir(&p).is_ok() {
                                        st.undo.push(DesktopUndoAction::Create { path: p.clone() });
                                        let fname = p.file_name().unwrap().to_string_lossy().to_string();
                                        st.layout.hint(&fname, click_spot.0, click_spot.1, 30);
                                        st.rescan();
                                        if let Some(&idx) = st.by_id.get(&fname) {
                                            st.selected.clear();
                                            st.selected.insert(fname.clone());
                                            st.current = Some(fname);
                                            st.rename = Some(InlineRename::start(&st.items[idx]));
                                            cursors.set(&conn, win, CursorKind::Text);
                                        }
                                    }
                                }
                                "new_shortcut" if allow_file_mutation(&st.cfg.desktop_dir, test_mode) => {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let mut repaint = || present_repaint_synced(&conn, &surface, win, gc, depth);
                                        if let Some(target) = item_dialogs::show_path_prompt_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            i18n::tr("Create Shortcut"),
                                            i18n::tr("Target path or URL:"),
                                            "",
                                            i18n::tr("Next"),
                                            &mut repaint,
                                        ) {
                                            let suggested = suggest_shortcut_name(&target);
                                            if let Some(name) = item_dialogs::show_path_prompt_dialog(
                                                &conn,
                                                screen_num,
                                                win,
                                                eng,
                                                scale,
                                                i18n::tr("Create Shortcut"),
                                                i18n::tr("Shortcut name:"),
                                                &suggested,
                                                i18n::tr("Create"),
                                                &mut repaint,
                                            ) {
                                                if let Ok(p) = create_desktop_shortcut(
                                                    &st.cfg.desktop_dir,
                                                    &target,
                                                    Some(&name),
                                                ) {
                                                    st.undo.push(DesktopUndoAction::Create {
                                                        path: p.clone(),
                                                    });
                                                    if let Some(fname) =
                                                        p.file_name().and_then(|s| s.to_str())
                                                    {
                                                        st.layout.hint(
                                                            fname,
                                                            click_spot.0,
                                                            click_spot.1,
                                                            30,
                                                        );
                                                        st.rescan();
                                                        st.selected.clear();
                                                        st.selected.insert(fname.to_string());
                                                        st.current = Some(fname.to_string());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                other if other.starts_with("new_template:")
                                    && allow_file_mutation(&st.cfg.desktop_dir, test_mode) =>
                                {
                                    if let (Some(fname), Some(tdir)) =
                                        (other.strip_prefix("new_template:"), templates_dir())
                                    {
                                        if !fname.contains('/') && !fname.contains("..") {
                                            let src = tdir.join(fname);
                                            if src.is_file() {
                                                let dst = unique_path(&st.cfg.desktop_dir, fname);
                                                let df = dst
                                                    .file_name()
                                                    .and_then(|s| s.to_str())
                                                    .map(str::to_string);
                                                let wake_c = bg_wake_handle.clone();
                                                let spot = click_spot;
                                                std::thread::spawn(move || {
                                                    if fs::copy(&src, &dst).is_ok() {
                                                        wake_c.notify(BgJobDone {
                                                            need_rescan: true,
                                                            undo_creates: vec![dst],
                                                            hint_spot: df.as_ref().map(|n| (n.clone(), spot)),
                                                            select_and_rename: df,
                                                            ..BgJobDone::default()
                                                        });
                                                    }
                                                });
                                            }
                                        }
                                    }
                                }
                                "new_text" if allow_file_mutation(&st.cfg.desktop_dir, test_mode) => {
                                    let p = unique_path(&st.cfg.desktop_dir, "New Text Document.txt");
                                    if fs::write(&p, b"").is_ok() {
                                        st.undo.push(DesktopUndoAction::Create { path: p.clone() });
                                        let fname = p.file_name().unwrap().to_string_lossy().to_string();
                                        st.layout.hint(&fname, click_spot.0, click_spot.1, 30);
                                        st.rescan();
                                        if let Some(&idx) = st.by_id.get(&fname) {
                                            st.selected.clear();
                                            st.selected.insert(fname.clone());
                                            st.current = Some(fname);
                                            st.rename = Some(InlineRename::start(&st.items[idx]));
                                            cursors.set(&conn, win, CursorKind::Text);
                                        }
                                    }
                                }
                                "next_bg" => {
                                    if st.slideshow.advance() {
                                        need_wp_reload = true;
                                    }
                                }
                                "live_off" => {
                                    persist_config_key("wallpaper.live", json!("off"));
                                    persist_config_key("wallpaper_hue_shift", json!("off"));
                                    cfg_changed = true;
                                }
                                "live_hue" => {
                                    persist_config_key("wallpaper.live", json!("hue-shift"));
                                    persist_config_key("wallpaper_hue_shift", json!("slow"));
                                    cfg_changed = true;
                                }
                                "live_aurora" => {
                                    persist_config_key("wallpaper.live", json!("aurora-silk"));
                                    cfg_changed = true;
                                }
                                "live_starfield" => {
                                    persist_config_key("wallpaper.live", json!("starfield"));
                                    cfg_changed = true;
                                }
                                "live_polyhedra" => {
                                    persist_config_key("wallpaper.live", json!("polyhedra"));
                                    cfg_changed = true;
                                }
                                "live_midnight_rain" => {
                                    persist_config_key("wallpaper.live", json!("midnight-rain"));
                                    cfg_changed = true;
                                }
                                "live_sakura_night" => {
                                    persist_config_key("wallpaper.live", json!("sakura-night"));
                                    cfg_changed = true;
                                }
                                "live_twilight_comets" => {
                                    persist_config_key("wallpaper.live", json!("twilight-comets"));
                                    cfg_changed = true;
                                }
                                "terminal" if !test_mode && !paths::in_automation() => {
                                    spawn_detached("nfua-terminal", &[], Some(&st.cfg.desktop_dir));
                                }
                                "display" if !test_mode && !paths::in_automation() => {
                                    if !st.cfg.display_settings.is_empty() {
                                        spawn_detached(
                                            "/bin/sh",
                                            &["-c", &st.cfg.display_settings],
                                            Some(&paths::home_dir()),
                                        );
                                    } else {
                                        spawn_detached("nfua-settings", &["--page", "display"], Some(&paths::home_dir()));
                                    }
                                }
                                "personalize" => {
                                    // Launch standalone `nfua-desktop --personalize` so the desktop
                                    // daemon's live wallpaper loop keeps animating smoothly behind it!
                                    let spawned_detached = if !test_mode && !paths::in_automation() {
                                        paths::spawn_reaped(
                                            paths::self_command(APP)
                                                .arg("--personalize")
                                                .stdin(Stdio::null())
                                                .stdout(Stdio::null())
                                                .stderr(Stdio::null()),
                                        )
                                        .is_ok()
                                    } else {
                                        false
                                    };
                                    if !spawned_detached {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let mut on_ev = |ev: personalize::PersonalizeEvent,
                                                         dlg_eng: &mut TextEngine| {
                                            match ev {
                                                personalize::PersonalizeEvent::RepaintParent => {
                                                    present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
                                                }
                                                personalize::PersonalizeEvent::DesktopChanged => {
                                                    sync_shm_if_pending(&conn, &mut pending_shm_sync);
                                                    st.cfg = load_config();
                                                    st.folder_style = explorer_folder_style();
                                                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                                                    st.rescan();
                                                    icon_loader.clear();
                                                    st.label_cache.clear();
                                                    live_scene = LiveScene::parse(
                                                        &st.cfg.live_mode,
                                                        &st.cfg.hue_shift,
                                                    );
                                                    let img = st.effective_wallpaper_image();
                                                    apply_live_color(&st.cfg, &mut live_engines);
                                                    match live_scene {
                                                        ref s if s.is_procedural() => {
                                                            live_engines.set_pointer(
                                                                live_ptr_x,
                                                                live_ptr_y,
                                                                live_ptr_active,
                                                            );
                                                            live_engines.render_bgra(
                                                                s,
                                                                surface.pixels_mut(),
                                                                scr_w,
                                                                scr_h,
                                                                live_clock.get(),
                                                            );
                                                        }
                                                        _ => {
                                                            let _ = render_wallpaper_into_surface(
                                                                &mut surface,
                                                                st.cfg.effective_wp_mode(),
                                                                &img,
                                                                &st.cfg.wp_style,
                                                                st.cfg.wp_color,
                                                            );
                                                        }
                                                    }
                                                    clean_tiles.clear();
                                                    if st.cfg.show_icons {
                                                        let label_mode = if st.cfg.label_smooth {
                                                            TextMode::Smooth
                                                        } else {
                                                            TextMode::HardPixel
                                                        };
                                                        dlg_eng.set_mode(label_mode);
                                                        let dpr = st.scale as f64;
                                                        let lpx = st.cfg.label_logical_px();
                                                        let order = st.live_order();
                                                        for id in &order {
                                                            if let Some(&idx) = st.by_id.get(id) {
                                                                let it = st.items[idx].clone();
                                                                let ir = st.icon_rect(id, None);
                                                                let ix = (ir.x * dpr).round() as i32;
                                                                let iy = (ir.y * dpr).round() as i32;
                                                                let iw = (ir.w * dpr).round() as i32;
                                                                let special_id = if it.is_special {
                                                                    Some(it.id.as_str())
                                                                } else {
                                                                    None
                                                                };
                                                                let l_icon = it.launcher.as_ref().and_then(|l| l.icon.as_deref());
                                                                let l_link = it.launcher.as_ref().map(|l| l.is_link).unwrap_or(false);
                                                                if let Some(pix) = load_desktop_icon(
                                                                    &mut icon_loader,
                                                                    st.explorer_icons.as_deref(),
                                                                    &st.folder_style,
                                                                    st.trash_full,
                                                                    st.cfg.thumbnails,
                                                                    special_id,
                                                                    it.is_dir,
                                                                    l_icon,
                                                                    l_link,
                                                                    it.path.as_deref(),
                                                                    iw.max(16) as u32,
                                                                ) {
                                                                    blit_icon_centered_alpha(&mut surface, ix, iy, iw, pix, 255);
                                                                }
                                                                if it.arrow && st.cfg.shortcut_arrow {
                                                                    draw_shortcut_arrow(&mut surface, ix, iy, iw.max(16), 255);
                                                                }
                                                                let cell = st.cell_rect(id, None);
                                                                let lines = st.lines_for(id, false, Some(dlg_eng));
                                                                let base = cell.y + st.icon_top + st.cfg.icon_size as f64 + LABEL_BASE;
                                                                let cell_x_px = cell.x * dpr;
                                                                let cell_w_px = st.cw * dpr;
                                                                let clip_x = (cell_x_px + cell_w_px).round() as i32 + 2;
                                                                for (n, line) in lines.iter().enumerate() {
                                                                    let tw = dlg_eng.measure_width(line, lpx, scale, FontRole::UiRegular);
                                                                    let tx = (cell_x_px + (cell_w_px - tw as f64) * 0.5).round() as i32;
                                                                    let ty = ((base + n as f64 * st.cfg.label_line_height) * dpr).round() as i32;
                                                                    st.label_scratch.draw_shadowed_line(
                                                                        &mut surface,
                                                                        dlg_eng,
                                                                        tx,
                                                                        ty,
                                                                        clip_x,
                                                                        line,
                                                                        lpx,
                                                                        scale,
                                                                        st.cfg.label_shadow,
                                                                        (255, 255, 255),
                                                                        255,
                                                                    );
                                                                }
                                                            }
                                                        }
                                                        dlg_eng.set_mode(shell_text_mode);
                                                    }
                                                    present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
                                                }
                                            }
                                        };
                                        personalize::show_personalize_dialog(
                                            &conn,
                                            screen_num,
                                            Some(win),
                                            eng,
                                            scale,
                                            &mut on_ev,
                                        );
                                        // The dialog's event loop consumed any RandR change on
                                        // this connection: re-read the size and refresh rate.
                                        need_screen_resize = true;
                                        cfg_changed = true;
                                        need_wp_reload = true;
                                        need_rescan = true;
                                    }
                                    }
                                }
                                "open_settings" if !test_mode && !paths::in_automation() => {
                                    spawn_detached("nfua-settings", &[], Some(&paths::home_dir()));
                                }
                                other => {
                                    let res = dispatch_item_menu_action(
                                        other,
                                        hit.as_deref(),
                                        &mut st,
                                        &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut icon_loader,
                                        &mut clipboard,
                                        &mut cursors,
                                        scale,
                                        shell_text_mode,
                                        has_clip,
                                        &bg_wake_handle,
                                        test_mode,
                                    );
                                    if res.need_rescan {
                                        need_rescan = true;
                                    }
                                    if res.cfg_changed {
                                        cfg_changed = true;
                                    }
                                }
                            }
                        }
                        need_full_redraw = true;
                    } else if e.detail == 1 {
                        middle_click_armed = false;
                        if let Some(hid) = hit {
                            solar_orbit_drag = None;
                            solar_last_empty_click = None;
                            // Double-click check!
                            let is_dbl = st.last_click.as_ref().is_some_and(|(lid, t)| {
                                lid == &hid && t.elapsed() <= Duration::from_millis(400)
                            });
                            if is_dbl && !ctrl && !shift {
                                st.last_click = None;
                                st.drag = None;
                                drag_ghost.hide(&conn);
                                if let Some(ref mut src) = xdnd_source {
                                    if src.is_active() {
                                        src.cancel(&conn, win);
                                    }
                                }
                                st.selected.clear();
                                st.selected.insert(hid.clone());
                                st.current = Some(hid.clone());
                                if let Some(&idx) = st.by_id.get(&hid) {
                                    let mut open_ui = DesktopOpenUi {
                                        conn: &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        surface: &mut surface,
                                        text_engine: &mut text_engine,
                                        scale,
                                        shell_text_mode,
                                    };
                                    if open_desktop_item(&st.items[idx], &mut open_ui, test_mode) {
                                        need_rescan = true;
                                    }
                                }
                                need_full_redraw = true;
                                continue;
                            }
                            st.last_click = Some((hid.clone(), Instant::now()));

                            let was_only_selected =
                                st.selected.len() == 1 && st.selected.contains(&hid);
                            let on_label = {
                                let c = st.cell_rect(&hid, None);
                                ly >= c.y + st.icon_top + st.cfg.icon_size as f64
                            };

                            if shift {
                                let anchor = st
                                    .anchor
                                    .clone()
                                    .filter(|a| st.by_id.contains_key(a))
                                    .unwrap_or_else(|| hid.clone());
                                let ra = st.cell_rect(&anchor, None);
                                let rb = st.cell_rect(&hid, None);
                                let box_r = ra.united(&rb);
                                if !ctrl {
                                    st.selected.clear();
                                }
                                for id in st.live_order() {
                                    let (cx, cy) = st.cell_rect(&id, None).center();
                                    if box_r.contains(cx, cy) {
                                        st.selected.insert(id);
                                    }
                                }
                                st.current = Some(hid.clone());
                            } else if ctrl {
                                if st.selected.contains(&hid) {
                                    st.selected.remove(&hid);
                                } else {
                                    st.selected.insert(hid.clone());
                                }
                                st.current = Some(hid.clone());
                                st.anchor = Some(hid.clone());
                            } else {
                                if !st.selected.contains(&hid) {
                                    st.selected.clear();
                                    st.selected.insert(hid.clone());
                                } else if was_only_selected && on_label && !st.cfg.single_click {
                                    st.pending_slow_rename = Some((
                                        hid.clone(),
                                        Instant::now() + Duration::from_millis(480),
                                    ));
                                }
                                st.current = Some(hid.clone());
                                st.anchor = Some(hid.clone());
                            }

                            // Prepare drag state for all selected icons (lead = clicked icon)
                            let mut drag_ids: Vec<String> = st
                                .live_order()
                                .into_iter()
                                .filter(|id| st.selected.contains(id))
                                .collect();
                            drag_ids.retain(|id| id != &hid);
                            drag_ids.insert(0, hid);
                            st.drag = Some(DragState {
                                ids: drag_ids,
                                start_x: lx,
                                start_y: ly,
                                cur_x: lx,
                                cur_y: ly,
                                active: false,
                                over_external: false,
                            });
                            st.lasso = None;
                        } else {
                            st.last_click = None;
                            st.drag = None;
                            drag_ghost.hide(&conn);
                            if let Some(ref mut src) = xdnd_source {
                                if src.is_active() {
                                    src.cancel(&conn, win);
                                }
                            }
                            let alt_held = e.state.contains(KeyButMask::MOD1);
                            let can_solar_orbit = matches!(live_scene, LiveScene::SolarSystem)
                                && (alt_held || !st.cfg.show_icons);
                            if can_solar_orbit {
                                let is_dbl = solar_last_empty_click.is_some_and(|(t, ox, oy)| {
                                    t.elapsed() <= Duration::from_millis(450)
                                        && (lx - ox).abs() + (ly - oy).abs() <= 16.0
                                });
                                st.lasso = None;
                                if is_dbl {
                                    solar_last_empty_click = None;
                                    solar_orbit_drag = None;
                                    live_engines.reset_solar_orbit();
                                    cursors.set(&conn, win, CursorKind::Arrow);
                                    last_live_tick = Instant::now() - Duration::from_secs(1);
                                } else {
                                    solar_last_empty_click = Some((Instant::now(), lx, ly));
                                    solar_orbit_drag = Some((lx, ly));
                                    cursors.set(&conn, win, CursorKind::Grabbing);
                                }
                            } else {
                                solar_orbit_drag = None;
                                solar_last_empty_click = None;
                                let had_selection = !st.selected.is_empty() || st.current.is_some();
                                if !ctrl && !shift {
                                    st.selected.clear();
                                    st.current = None;
                                }
                                st.lasso_base = if ctrl || shift {
                                    st.selected.clone()
                                } else {
                                    HashSet::new()
                                };
                                st.lasso = Some((lx, ly, lx, ly));
                                if live_scene.is_procedural() && !live_paused && !had_selection {
                                    need_lasso_redraw = true;
                                    continue;
                                }
                            }
                        }
                        need_full_redraw = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win => {
                    let (nx, ny) = normalize_live_pointer(
                        i32::from(e.event_x),
                        i32::from(e.event_y),
                        scr_w,
                        scr_h,
                    );
                    live_ptr_x = nx;
                    live_ptr_y = ny;
                    live_ptr_active = true;
                    pending_motion = Some((
                        e.event_x as i32,
                        e.event_y as i32,
                        e.root_x as i32,
                        e.root_y as i32,
                        e.state,
                        e.time,
                    ));
                }
                Event::ButtonRelease(e) if e.event == win && e.detail == 2 => {
                    if std::mem::take(&mut middle_click_armed)
                        && !st.cfg.middle_click.is_empty()
                        && !paths::in_automation()
                        && !test_mode
                    {
                        spawn_detached(
                            "/bin/sh",
                            &["-c", &st.cfg.middle_click],
                            Some(&paths::home_dir()),
                        );
                    }
                }
                Event::ButtonRelease(e) if e.event == win && e.detail == 1 => {
                    let lx = e.event_x as f64 / scale as f64;
                    let ly = e.event_y as f64 / scale as f64;
                    let rx = e.root_x as i32;
                    let ry = e.root_y as i32;
                    let rel_time = e.time;
                    let rel_ctrl = e.state.contains(KeyButMask::CONTROL);
                    let rel_shift = e.state.contains(KeyButMask::SHIFT);
                    if st.rename.as_ref().is_some_and(|r| r.dragging) {
                        pending_motion = None;
                        if let Some(lay) = st.rename_layout(text_engine.as_mut()) {
                            let lpx = st.cfg.label_logical_px();
                            let dpr = st.scale as f64;
                            let ci = {
                                let txt = st.rename.as_ref().map(|r| r.text.as_str()).unwrap_or("");
                                rename_char_index_at(txt, &lay, lx, ly, |s| {
                                    if let Some(ref mut eng) = text_engine {
                                        eng.measure_width(s, lpx, st.scale, FontRole::UiRegular) as f64 / dpr
                                    } else {
                                        s.chars().count() as f64 * (lpx as f64 * 0.55)
                                    }
                                })
                            };
                            if let Some(ref mut ren) = st.rename {
                                ren.drag_to(ci);
                                ren.dragging = false;
                            }
                        } else if let Some(ref mut ren) = st.rename {
                            ren.dragging = false;
                        }
                        need_full_redraw = true;
                        continue;
                    }
                    if let Some((prev_x, prev_y)) = solar_orbit_drag.take() {
                        pending_motion = None;
                        let dx = lx - prev_x;
                        let dy = ly - prev_y;
                        if dx.abs() + dy.abs() > 0.0 {
                            let rad_per_lpx = std::f32::consts::PI
                                / ((scr_h.max(360) as f32 / scale.max(1.0)) * 0.55);
                            live_engines.adjust_solar_orbit((dx as f32) * rad_per_lpx, (dy as f32) * rad_per_lpx);
                            last_live_tick = Instant::now() - Duration::from_secs(1);
                        }
                        cursors.set(&conn, win, CursorKind::Arrow);
                        continue;
                    }
                    // Flush any coalesced MotionNotify before finalizing drag / marquee!
                    let mut last_flushed_root: Option<(i32, i32)> = None;
                    if let Some((pmx, pmy, prx, pry, pstate, ptime)) = pending_motion.take() {
                        let plx = pmx as f64 / scale as f64;
                        let ply = pmy as f64 / scale as f64;
                        if st.lasso.is_some() {
                            let toggle = pstate.contains(KeyButMask::CONTROL);
                            st.move_lasso(plx, ply, toggle, text_engine.as_mut());
                        } else if let Some((active_after, dragged_ids)) = st.drag.as_mut().map(|drag| {
                            drag.cur_x = plx;
                            drag.cur_y = ply;
                            if (plx - drag.start_x).abs() + (ply - drag.start_y).abs() >= 6.0 {
                                drag.active = true;
                            }
                            (drag.active, drag.ids.clone())
                        }) {
                            if active_after {
                                ensure_desktop_xdnd_started(
                                    &conn,
                                    root,
                                    win,
                                    &st,
                                    &dragged_ids,
                                    drag_ghost.window(),
                                    &mut xdnd_source,
                                    ptime,
                                );
                                if let Some(ref mut src) = xdnd_source {
                                    if src.is_active() {
                                        let act = desktop_xdnd_action(
                                            src,
                                            pstate.contains(KeyButMask::CONTROL),
                                            pstate.contains(KeyButMask::SHIFT),
                                        );
                                        src.update_motion_with_action(
                                            &conn, root, win, prx, pry, ptime, act,
                                        );
                                        last_flushed_root = Some((prx, pry));
                                    }
                                }
                            }
                        }
                    }
                    let ghost_win_before_hide = drag_ghost.window();
                    drag_ghost.hide(&conn);
                    if let Some(mut drag) = st.drag.take() {
                        cursors.set(&conn, win, CursorKind::Arrow);
                        if !drag.active
                            && (lx - drag.start_x).abs() + (ly - drag.start_y).abs() >= 6.0
                        {
                            drag.cur_x = lx;
                            drag.cur_y = ly;
                            drag.active = true;
                        }
                        let drop_tgt = st.drop_hot.take();
                        if drag.active {
                            st.pending_slow_rename = None;
                            // Fast-drag guarantee: if the drag crossed the threshold in a single
                            // coalesced burst or moved onto an external window right before release,
                            // ensure XdndSource is initialized and probed at the exact release point!
                            let need_release_probe = xdnd_source
                                .as_ref()
                                .is_some_and(|s| !s.is_active())
                                || last_flushed_root != Some((rx, ry));
                            if need_release_probe {
                                ensure_desktop_xdnd_started(
                                    &conn,
                                    root,
                                    win,
                                    &st,
                                    &drag.ids,
                                    ghost_win_before_hide,
                                    &mut xdnd_source,
                                    rel_time,
                                );
                                if let Some(ref mut src) = xdnd_source {
                                    if src.is_active() {
                                        let act = desktop_xdnd_action(src, rel_ctrl, rel_shift);
                                        src.update_motion_with_action(
                                            &conn, root, win, rx, ry, rel_time, act,
                                        );
                                    }
                                }
                            }
                            let has_xdnd_target = xdnd_source
                                .as_ref()
                                .is_some_and(|s| s.is_active() && s.current_target().is_some());
                            if has_xdnd_target {
                                let _dropped_externally = xdnd_source
                                    .as_mut()
                                    .is_some_and(|s| s.finish_drop(&conn, win, rel_time));
                                // Released over an external XdndAware window (Taskbar or app):
                                // never move/teleport the desktop icon on the grid!
                                need_full_redraw = true;
                            } else {
                                if let Some(ref mut src) = xdnd_source {
                                    if src.is_active() {
                                        src.cancel(&conn, win);
                                    }
                                }
                                let desktop_wins = desktop_ignore_windows(&conn, root, win, None);
                                let over_external = is_pointer_over_external_window(
                                    &conn,
                                    root,
                                    &desktop_wins,
                                    ghost_win_before_hide,
                                    rx,
                                    ry,
                                );
                                if over_external {
                                    // Released over a non-XdndAware external window: cancel cleanly
                                    // without moving the desktop icon!
                                    need_full_redraw = true;
                                } else if let Some(tid) = drop_tgt {
                                    // Drop real files into folder / ::home / ::trash
                                    if allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
                                        let file_paths: Vec<PathBuf> = drag
                                            .ids
                                            .iter()
                                            .filter(|id| !id.starts_with("::"))
                                            .filter_map(|id| {
                                                st.by_id
                                                    .get(id)
                                                    .and_then(|&i| st.items[i].path.clone())
                                            })
                                            .collect();
                                        if !file_paths.is_empty() {
                                            if tid == "::trash" {
                                                // Undoable like Delete: otherwise Ctrl+Z would skip
                                                // this and revert an older, unrelated action.
                                                trash_in_background(file_paths, true, &bg_wake_handle);
                                            } else {
                                                let dest = if tid == "::home" {
                                                    Some(paths::home_dir())
                                                } else {
                                                    st.by_id
                                                        .get(&tid)
                                                        .and_then(|&i| st.items[i].path.clone())
                                                        .filter(|p| p.is_dir())
                                                };
                                                if let Some(dest_dir) = dest {
                                                    dispatch_copy_move_job(
                                                        true,
                                                        &dest_dir,
                                                        file_paths,
                                                        &bg_wake_handle,
                                                        test_mode,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    need_full_redraw = true;
                                } else {
                                    // Reposition icons on the desktop grid!
                                    st.undo_arrange = None;
                                    if st.cfg.auto_arrange {
                                        let (gx, gy) = st.grid_pos(lx, ly);
                                        let idx = st.layout.index_at(gx - 0.5, gy - 0.5);
                                        st.layout.reinsert(&drag.ids, idx);
                                    } else {
                                        let dx = (lx - drag.start_x) / st.cw;
                                        let dy = (ly - drag.start_y) / st.ch;
                                        st.layout.move_ids(&drag.ids, dx, dy, st.cfg.align_to_grid);
                                    }
                                    let _ = st.store.save(&st.layout);
                                    need_full_redraw = true;
                                }
                            }
                        } else {
                            if let Some(ref mut src) = xdnd_source {
                                if src.is_active() {
                                    src.cancel(&conn, win);
                                }
                            }
                            if st.cfg.single_click
                                && !e.state.contains(KeyButMask::CONTROL)
                                && !e.state.contains(KeyButMask::SHIFT)
                            {
                                if let Some(first) = drag.ids.first() {
                                    if let Some(&idx) = st.by_id.get(first) {
                                        let mut open_ui = DesktopOpenUi {
                                            conn: &conn,
                                            screen_num,
                                            win,
                                            gc,
                                            depth,
                                            surface: &mut surface,
                                            text_engine: &mut text_engine,
                                            scale,
                                            shell_text_mode,
                                        };
                                        if open_desktop_item(&st.items[idx], &mut open_ui, test_mode) {
                                            need_rescan = true;
                                        }
                                    }
                                }
                            }
                        }
                    } else if let Some(ref mut src) = xdnd_source {
                        if src.is_active() {
                            src.cancel(&conn, win);
                        }
                    }
                    if st.lasso.is_some() {
                        st.lasso = None;
                        if !st.selected.is_empty()
                            && st.current.as_ref().is_none_or(|c| !st.selected.contains(c))
                        {
                            st.current = st.selected.iter().next().cloned();
                        }
                        need_lasso_redraw = true;
                    }
                }
                ref ev if keytext::is_keymap_change(ev) => {
                    // Layouts changed at runtime (e.g. a second layout added): re-read the full
                    // keymap so typed text keeps following the active layout.
                    text_keys = keytext::TextKeymap::from_connection(&conn);
                }
                Event::KeyPress(e) if e.event == win => {
                    let kc = e.detail;
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    let sym0 = phys_keys.group0_keysym(kc);

                    // Active inline F2 rename mode!
                    if st.rename.is_some() {
                        if phys_keys.is_keycode(kc, XK_RETURN) || sym0 == XK_KP_ENTER {
                            let (redr, resc, conflict) = commit_rename(&mut st);
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw |= redr;
                            need_rescan |= resc;
                            if let Some(c) = conflict {
                                let mut ui = DesktopOpenUi {
                                    conn: &conn,
                                    screen_num,
                                    win,
                                    gc,
                                    depth,
                                    surface: &mut surface,
                                    text_engine: &mut text_engine,
                                    scale,
                                    shell_text_mode,
                                };
                                let (r2, s2) = resolve_rename_conflict(&mut st, c, &mut ui);
                                need_full_redraw |= r2;
                                need_rescan |= s2;
                                if st.rename.is_some() {
                                    cursors.set(&conn, win, CursorKind::Text);
                                }
                            }
                        } else if phys_keys.is_keycode(kc, XK_ESCAPE) {
                            st.rename = None;
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw = true;
                        } else if sym0 == XK_BACKSPACE {
                            if let Some(ref mut ren) = st.rename {
                                if ctrl {
                                    ren.backspace_word();
                                } else {
                                    ren.backspace();
                                }
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_DELETE) || sym0 == XK_KP_DELETE {
                            if let Some(ref mut ren) = st.rename {
                                if ctrl {
                                    ren.delete_word_forward();
                                } else {
                                    ren.delete_forward();
                                }
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_LEFT) || sym0 == XK_KP_LEFT {
                            if let Some(ref mut ren) = st.rename {
                                ren.move_left(ctrl, shift);
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_RIGHT) || sym0 == XK_KP_RIGHT {
                            if let Some(ref mut ren) = st.rename {
                                ren.move_right(ctrl, shift);
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_HOME) || sym0 == XK_KP_HOME {
                            if let Some(ref mut ren) = st.rename {
                                ren.move_home(shift);
                            }
                            need_full_redraw = true;
                        } else if phys_keys.is_keycode(kc, XK_END) || sym0 == XK_KP_END {
                            if let Some(ref mut ren) = st.rename {
                                ren.move_end(shift);
                            }
                            need_full_redraw = true;
                        } else if ctrl && (sym0 == b'a' as u32 || sym0 == b'A' as u32) {
                            if let Some(ref mut ren) = st.rename {
                                ren.select_all();
                            }
                            need_full_redraw = true;
                        } else if ctrl && (sym0 == b'c' as u32 || sym0 == b'C' as u32) {
                            if let (Some(ref ren), Some(ref mut cm)) = (&st.rename, &mut clipboard) {
                                cm.set_text(&conn, win, ren.selected_text());
                            }
                        } else if ctrl && (sym0 == b'x' as u32 || sym0 == b'X' as u32) {
                            if let (Some(ref mut ren), Some(ref mut cm)) = (&mut st.rename, &mut clipboard) {
                                if let Some(cut) = ren.cut_selected() {
                                    cm.set_text(&conn, win, cut);
                                    need_full_redraw = true;
                                }
                            }
                        } else if ctrl && (sym0 == b'v' as u32 || sym0 == b'V' as u32) {
                            if let Some(ref mut cm) = clipboard {
                                if let Some(txt) = cm.read_text(&conn, win, false, Duration::from_millis(150)) {
                                    if let Some(ref mut ren) = st.rename {
                                        ren.insert_str(&txt);
                                        need_full_redraw = true;
                                    }
                                }
                            }
                        } else if !ctrl && !alt {
                            if let Some(ch) = text_keys.typed_char(kc, u16::from(e.state)) {
                                if let Some(ref mut ren) = st.rename {
                                    let mut buf = [0u8; 4];
                                    ren.insert_str(ch.encode_utf8(&mut buf));
                                    need_full_redraw = true;
                                }
                            }
                        }
                        continue;
                    }

                    // Escape cancels any active drag or pending XDND drop immediately
                    if phys_keys.is_keycode(kc, XK_ESCAPE)
                        && (st.drag.is_some()
                            || xdnd_source
                                .as_ref()
                                .is_some_and(|s| s.is_active() || s.has_pending_drop()))
                    {
                        st.drag = None;
                        st.drop_hot = None;
                        drag_ghost.hide(&conn);
                        if let Some(ref mut src) = xdnd_source {
                            src.cancel(&conn, win);
                        }
                        cursors.set(&conn, win, CursorKind::Arrow);
                        need_full_redraw = true;
                        continue;
                    }

                    // Global Alt+C: toggle show desktop icons!
                    if alt && (sym0 == b'c' as u32 || sym0 == b'C' as u32) {
                        st.cfg.show_icons = !st.cfg.show_icons;
                        persist_config_key("show_icons", json!(st.cfg.show_icons));
                        need_full_redraw = true;
                        continue;
                    }

                    if ctrl && !shift && (sym0 == b'z' as u32 || sym0 == b'Z' as u32) {
                        if st.undo_last() {
                            need_full_redraw = true;
                        }
                        continue;
                    }
                    if ctrl && ((shift && (sym0 == b'z' as u32 || sym0 == b'Z' as u32)) || (!shift && (sym0 == b'y' as u32 || sym0 == b'Y' as u32))) {
                        if st.redo_last() {
                            need_full_redraw = true;
                        }
                        continue;
                    }

                    if phys_keys.is_keycode(kc, XK_F5)
                        || (ctrl && (sym0 == b'r' as u32 || sym0 == b'R' as u32))
                    {
                        icon_loader.clear();
                        need_wp_reload = true;
                        need_rescan = true;
                        continue;
                    }

                    if !st.cfg.show_icons {
                        continue;
                    }

                    if phys_keys.is_keycode(kc, XK_ESCAPE) {
                        if st.drag.is_some() {
                            st.drag = None;
                            st.drop_hot = None;
                            drag_ghost.hide(&conn);
                            if let Some(ref mut src) = xdnd_source {
                                src.cancel(&conn, win);
                            }
                            cursors.set(&conn, win, CursorKind::Arrow);
                            need_full_redraw = true;
                        } else {
                            st.typed.clear();
                            st.cut_paths.clear();
                            st.selected.clear();
                            st.kbd_focus = false;
                            need_full_redraw = true;
                        }
                    } else if matches!(
                        sym0,
                        XK_LEFT | XK_RIGHT | XK_UP | XK_DOWN | XK_HOME | XK_END
                    ) && !alt
                    {
                        st.navigate(sym0, ctrl, shift);
                        need_full_redraw = true;
                    } else if phys_keys.is_keycode(kc, XK_SPACE) && !alt {
                        if ctrl {
                            let cur_id = st
                                .current
                                .clone()
                                .or_else(|| st.selected.iter().next().cloned());
                            let _ = dispatch_item_menu_action(
                                "item_quick_look",
                                cur_id.as_deref(),
                                &mut st,
                                &conn,
                                screen_num,
                                win,
                                gc,
                                depth,
                                &mut surface,
                                &mut text_engine,
                                &mut icon_loader,
                                &mut clipboard,
                                &mut cursors,
                                scale,
                                shell_text_mode,
                                false,
                                &bg_wake_handle,
                                test_mode,
                            );
                            need_full_redraw = true;
                        } else if let Some(cur) = st.current.clone() {
                            st.kbd_focus = true;
                            st.selected.clear();
                            st.selected.insert(cur);
                            need_full_redraw = true;
                        }
                    } else if ctrl && !shift && (sym0 == b'd' as u32 || sym0 == b'D' as u32) {
                        let cur_id = st
                            .current
                            .clone()
                            .or_else(|| st.selected.iter().next().cloned());
                        let res = dispatch_item_menu_action(
                            "item_duplicate",
                            cur_id.as_deref(),
                            &mut st,
                            &conn,
                            screen_num,
                            win,
                            gc,
                            depth,
                            &mut surface,
                            &mut text_engine,
                            &mut icon_loader,
                            &mut clipboard,
                            &mut cursors,
                            scale,
                            shell_text_mode,
                            false,
                            &bg_wake_handle,
                            test_mode,
                        );
                        if res.need_rescan {
                            need_rescan = true;
                        }
                        need_full_redraw = true;
                    } else if alt && (phys_keys.is_keycode(kc, XK_RETURN) || sym0 == XK_KP_ENTER) {
                        let cur_id = st
                            .current
                            .clone()
                            .or_else(|| st.selected.iter().next().cloned());
                        let res = dispatch_item_menu_action(
                            "item_props",
                            cur_id.as_deref(),
                            &mut st,
                            &conn,
                            screen_num,
                            win,
                            gc,
                            depth,
                            &mut surface,
                            &mut text_engine,
                            &mut icon_loader,
                            &mut clipboard,
                            &mut cursors,
                            scale,
                            shell_text_mode,
                            false,
                            &bg_wake_handle,
                            test_mode,
                        );
                        if res.need_rescan {
                            need_rescan = true;
                        }
                        if res.cfg_changed {
                            cfg_changed = true;
                        }
                        need_full_redraw = true;
                    } else if ctrl && (sym0 == b'a' as u32 || sym0 == b'A' as u32) {
                        st.selected = st.live_order().into_iter().collect();
                        need_full_redraw = true;
                    } else if ctrl && shift && (sym0 == b'n' as u32 || sym0 == b'N' as u32) {
                        if allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
                            let p = unique_path(&st.cfg.desktop_dir, "New folder");
                            if fs::create_dir(&p).is_ok() {
                                let fname = p.file_name().unwrap().to_string_lossy().to_string();
                                st.rescan();
                                if let Some(&idx) = st.by_id.get(&fname) {
                                    st.selected.clear();
                                    st.selected.insert(fname.clone());
                                    st.current = Some(fname);
                                    st.rename = Some(InlineRename::start(&st.items[idx]));
                                    cursors.set(&conn, win, CursorKind::Text);
                                    need_full_redraw = true;
                                }
                            }
                        }
                    } else if ctrl && (sym0 == b'c' as u32 || sym0 == b'C' as u32) {
                        let paths_sel: Vec<PathBuf> = st
                            .selected
                            .iter()
                            .filter_map(|id| {
                                st.by_id
                                    .get(id)
                                    .and_then(|&i| st.items[i].path.clone())
                                    .filter(|_| !id.starts_with("::"))
                            })
                            .collect();
                        if !paths_sel.is_empty() {
                            if let Some(ref mut cm) = clipboard {
                                cm.set_file_uris(&conn, win, format_uri_list(&paths_sel), false);
                            }
                            st.cut_paths.clear();
                            need_full_redraw = true;
                        }
                    } else if ctrl && (sym0 == b'x' as u32 || sym0 == b'X' as u32) {
                        let paths_sel: Vec<PathBuf> = st
                            .selected
                            .iter()
                            .filter_map(|id| {
                                st.by_id
                                    .get(id)
                                    .and_then(|&i| st.items[i].path.clone())
                                    .filter(|_| !id.starts_with("::"))
                            })
                            .collect();
                        if !paths_sel.is_empty() {
                            if let Some(ref mut cm) = clipboard {
                                cm.set_file_uris(&conn, win, format_uri_list(&paths_sel), true);
                            }
                            st.cut_paths = paths_sel.into_iter().collect();
                            need_full_redraw = true;
                        }
                    } else if ctrl && (sym0 == b'v' as u32 || sym0 == b'V' as u32) {
                        let desk_dir = st.cfg.desktop_dir.clone();
                        if do_paste(&mut st, &mut clipboard, &desk_dir, None, false) {
                            need_rescan = true;
                            need_full_redraw = true;
                        }
                    } else if sym0 == XK_F2 {
                        let target = if st.selected.len() == 1 {
                            st.selected.iter().next().cloned()
                        } else {
                            st.current.clone()
                        };
                        if let Some(tid) = target {
                            if let Some(&idx) = st.by_id.get(&tid) {
                                st.selected.clear();
                                st.selected.insert(tid.clone());
                                st.current = Some(tid);
                                st.rename = Some(InlineRename::start(&st.items[idx]));
                                cursors.set(&conn, win, CursorKind::Text);
                                need_full_redraw = true;
                            }
                        }
                    } else if phys_keys.is_keycode(kc, XK_DELETE) {
                        if allow_file_mutation(&st.cfg.desktop_dir, test_mode) {
                            let targets: Vec<PathBuf> = st
                                .selected
                                .iter()
                                .filter_map(|id| {
                                    st.by_id
                                        .get(id)
                                        .and_then(|&i| st.items[i].path.clone())
                                        .filter(|_| !id.starts_with("::"))
                                })
                                .collect();
                            if !targets.is_empty() {
                                if shift {
                                    let ok = if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let light = theme::current_theme().apps_mode == ThemeMode::Light;
                                        let mut repaint = || present_repaint_synced(&conn, &surface, win, gc, depth);
                                        let body = format!(
                                            "{} ({})",
                                            i18n::tr("Permanently delete?"),
                                            targets.len()
                                        );
                                        dialogs::show_confirm_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            light,
                                            &ConfirmOpts {
                                                title: i18n::tr("Delete Permanently"),
                                                heading: i18n::tr("Permanently delete?"),
                                                body: &body,
                                                confirm_label: i18n::tr("Delete"),
                                                cancel_label: i18n::t(MsgKey::Cancel),
                                                danger: true,
                                            },
                                            &mut repaint,
                                        )
                                    } else {
                                        false
                                    };
                                    if ok {
                                        spawn_bg_file_job(&bg_wake_handle, move || {
                                            for p in targets {
                                                if p.is_dir() && !fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                                                    let _ = fs::remove_dir_all(&p);
                                                } else {
                                                    let _ = fs::remove_file(&p);
                                                }
                                            }
                                            BgJobDone {
                                                need_rescan: true,
                                                ..BgJobDone::default()
                                            }
                                        });
                                    }
                                } else {
                                    let ok = if let Some(ref mut eng) = text_engine {
                                        eng.set_mode(shell_text_mode);
                                        let light = theme::current_theme().apps_mode == ThemeMode::Light;
                                        let mut repaint = || present_repaint_synced(&conn, &surface, win, gc, depth);
                                        let body = format_trash_confirm_body(&targets);
                                        dialogs::show_confirm_dialog(
                                            &conn,
                                            screen_num,
                                            win,
                                            eng,
                                            scale,
                                            light,
                                            &ConfirmOpts {
                                                title: i18n::tr("Delete File"),
                                                heading: i18n::tr("Move to Recycle Bin?"),
                                                body: &body,
                                                confirm_label: i18n::tr("Move to Recycle Bin"),
                                                cancel_label: i18n::t(MsgKey::Cancel),
                                                danger: false,
                                            },
                                            &mut repaint,
                                        )
                                    } else {
                                        false
                                    };
                                    if ok {
                                        trash_in_background(targets, true, &bg_wake_handle);
                                    }
                                }
                            }
                        }
                    } else if (phys_keys.is_keycode(kc, XK_RETURN) || sym0 == XK_KP_ENTER) && !alt {
                        let to_open: Vec<DesktopItem> = st
                            .live_order()
                            .into_iter()
                            .filter(|id| st.selected.contains(id))
                            .filter_map(|id| st.by_id.get(&id).map(|&i| st.items[i].clone()))
                            .collect();
                        for it in &to_open {
                            let mut open_ui = DesktopOpenUi {
                                conn: &conn,
                                screen_num,
                                win,
                                gc,
                                depth,
                                surface: &mut surface,
                                text_engine: &mut text_engine,
                                scale,
                                shell_text_mode,
                            };
                            if open_desktop_item(it, &mut open_ui, test_mode) {
                                need_rescan = true;
                            }
                        }
                    } else if sym0 == XK_MENU || (shift && sym0 == XK_F10) {
                        // Keyboard context menu at current item
                        if let Some(cur) = st.current.clone() {
                            if let Some(&idx) = st.by_id.get(&cur) {
                                let (cx, cy) = st.icon_rect(&cur, None).center();
                                let has_clip = clipboard
                                    .as_ref()
                                    .map(|cm| cm.has_owner(&conn, win))
                                    .unwrap_or(false);
                                let light_menu =
                                    theme::current_theme().apps_mode == ThemeMode::Light;
                                let menu_items = build_desktop_item_menu_opts(
                                    &st,
                                    &st.items[idx],
                                    has_clip,
                                    light_menu,
                                    shift,
                                );
                                let picked = show_desktop_menu!(
                                    menu_items,
                                    (cx * scale as f64).round() as i32,
                                    (cy * scale as f64).round() as i32,
                                    light_menu,
                                    need_full_redraw
                                );
                                if let Some(act) = picked {
                                    let res = dispatch_item_menu_action(
                                        &act,
                                        Some(cur.as_str()),
                                        &mut st,
                                        &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut icon_loader,
                                        &mut clipboard,
                                        &mut cursors,
                                        scale,
                                        shell_text_mode,
                                        has_clip,
                                        &bg_wake_handle,
                                        test_mode,
                                    );
                                    if res.need_rescan {
                                        need_rescan = true;
                                    }
                                    if res.cfg_changed {
                                        cfg_changed = true;
                                    }
                                }
                                need_full_redraw = true;
                            }
                        }
                    } else if !ctrl && !alt {
                        if let Some(ch) = text_keys.typed_char(kc, u16::from(e.state)) {
                            if !ch.is_control() {
                                st.type_ahead(ch);
                                need_full_redraw = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Handle coalesced pointer motion (zero drag/hover flicker!)
        if let Some((mx, my, rx, ry, state, time)) = pending_motion {
            let lx = mx as f64 / scale as f64;
            let ly = my as f64 / scale as f64;
            let left_down = state.contains(KeyButMask::BUTTON1);

            if let Some((prev_x, prev_y)) = solar_orbit_drag {
                if left_down && matches!(live_scene, LiveScene::SolarSystem) {
                    let dx = lx - prev_x;
                    let dy = ly - prev_y;
                    if dx.abs() + dy.abs() > 0.0 {
                        let rad_per_lpx = std::f32::consts::PI
                            / ((scr_h.max(360) as f32 / scale.max(1.0)) * 0.55);
                        live_engines.adjust_solar_orbit((dx as f32) * rad_per_lpx, (dy as f32) * rad_per_lpx);
                        solar_orbit_drag = Some((lx, ly));
                        last_live_tick = Instant::now() - Duration::from_secs(1);
                        if live_paused {
                            need_full_redraw = true;
                        }
                    }
                } else {
                    solar_orbit_drag = None;
                    cursors.set(&conn, win, CursorKind::Arrow);
                }
            } else if st.lasso.is_some() {
                if left_down {
                    let toggle = state.contains(KeyButMask::CONTROL);
                    st.move_lasso(lx, ly, toggle, text_engine.as_mut());
                    need_lasso_redraw = true;
                } else {
                    st.lasso = None;
                    need_lasso_redraw = true;
                }
            } else if st.drag.is_some() {
                if !left_down {
                    st.drag = None;
                    st.drop_hot = None;
                    drag_ghost.hide(&conn);
                    if let Some(ref mut src) = xdnd_source {
                        src.cancel(&conn, win);
                    }
                    cursors.set(&conn, win, CursorKind::Arrow);
                    need_full_redraw = true;
                } else {
                    let (just_started, is_active, dragged_ids, prev_over_external) = {
                        let drag = st.drag.as_mut().unwrap();
                        drag.cur_x = lx;
                        drag.cur_y = ly;
                        let dist = (lx - drag.start_x).abs() + (ly - drag.start_y).abs();
                        let js = !drag.active && dist >= 6.0;
                        if js {
                            drag.active = true;
                        }
                        (js, drag.active, drag.ids.clone(), drag.over_external)
                    };
                    if just_started {
                        st.pending_slow_rename = None;
                        cursors.set(&conn, win, CursorKind::Grabbing);
                        if let Some(payload) = build_drag_ghost_payload(&st, &dragged_ids) {
                            drag_ghost.begin(
                                &conn,
                                screen_num,
                                depth,
                                scr_w as i32,
                                scr_h as i32,
                                scale,
                                rx,
                                ry,
                                payload,
                                &mut icon_loader,
                                text_engine.as_mut(),
                                shell_text_mode,
                            );
                        }
                        ensure_desktop_xdnd_started(
                            &conn,
                            root,
                            win,
                            &st,
                            &dragged_ids,
                            drag_ghost.window(),
                            &mut xdnd_source,
                            time,
                        );
                    }
                    if is_active {
                        let drag_ctrl = state.contains(KeyButMask::CONTROL);
                        let drag_shift = state.contains(KeyButMask::SHIFT);
                        let ext_target = if let Some(ref mut src) = xdnd_source {
                            if src.is_active() {
                                if let Some(gw) = drag_ghost.window() {
                                    src.add_ignore_window(gw);
                                }
                                let act = desktop_xdnd_action(src, drag_ctrl, drag_shift);
                                src.update_motion_with_action(&conn, root, win, rx, ry, time, act)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let ext_accepts = xdnd_source.as_ref().is_some_and(|s| s.target_accepts());
                        let ext_is_move = xdnd_source
                            .as_ref()
                            .is_some_and(|s| s.accepted_action() == s.xdnd_action_move);
                        let desktop_wins = desktop_ignore_windows(&conn, root, win, None);
                        let over_external = ext_target.is_some()
                            || is_pointer_over_external_window(
                                &conn,
                                root,
                                &desktop_wins,
                                drag_ghost.window(),
                                rx,
                                ry,
                            );
                        let hot = if over_external {
                            None
                        } else {
                            st.drop_target_at(lx, ly, &dragged_ids, text_engine.as_mut())
                        };
                        let badge = if ext_target.is_some() {
                            if ext_accepts {
                                if ext_is_move {
                                    GhostBadge::Move
                                } else {
                                    GhostBadge::OpenInApp
                                }
                            } else {
                                GhostBadge::Copy
                            }
                        } else if let Some(ref tid) = hot {
                            if tid == "::trash" {
                                GhostBadge::Trash
                            } else {
                                GhostBadge::Move
                            }
                        } else {
                            GhostBadge::None
                        };
                        drag_ghost.update_motion(
                            &conn,
                            screen_num,
                            depth,
                            scr_w as i32,
                            scr_h as i32,
                            scale,
                            rx,
                            ry,
                            badge,
                            &mut icon_loader,
                            text_engine.as_mut(),
                            shell_text_mode,
                        );
                        let prev_drop_hot = st.drop_hot.clone();
                        st.drop_hot = hot;
                        if let Some(ref mut drag) = st.drag {
                            drag.over_external = over_external;
                        }
                        if (!over_external
                            || prev_over_external != over_external
                            || prev_drop_hot != st.drop_hot
                            || just_started)
                            && (!live_scene.is_procedural() || live_paused)
                        {
                            need_full_redraw = true;
                        }
                    }
                }
            } else if st.rename.is_some() {
                if st.rename.as_ref().is_some_and(|r| r.dragging) {
                    if !left_down {
                        if let Some(ref mut ren) = st.rename {
                            ren.dragging = false;
                        }
                    } else if let Some(lay) = st.rename_layout(text_engine.as_mut()) {
                        let lpx = st.cfg.label_logical_px();
                        let dpr = st.scale as f64;
                        let ci = {
                            let txt = st.rename.as_ref().map(|r| r.text.as_str()).unwrap_or("");
                            rename_char_index_at(txt, &lay, lx, ly, |s| {
                                if let Some(ref mut eng) = text_engine {
                                    eng.measure_width(s, lpx, st.scale, FontRole::UiRegular) as f64 / dpr
                                } else {
                                    s.chars().count() as f64 * (lpx as f64 * 0.55)
                                }
                            })
                        };
                        if let Some(ref mut ren) = st.rename {
                            if ren.cursor != ci {
                                ren.drag_to(ci);
                                need_full_redraw = true;
                            }
                        }
                        cursors.set(&conn, win, CursorKind::Text);
                    }
                } else {
                    let over_box = st
                        .active_rename_box(text_engine.as_mut())
                        .is_some_and(|r| r.contains(lx, ly));
                    cursors.set(
                        &conn,
                        win,
                        if over_box {
                            CursorKind::Text
                        } else {
                            CursorKind::Arrow
                        },
                    );
                }
            } else {
                let new_hover = st.item_at(lx, ly, text_engine.as_mut());
                if new_hover != st.hover {
                    st.hover = new_hover;
                    if !live_scene.is_procedural() || live_paused {
                        need_full_redraw = true;
                    }
                }
            }
        }

        if need_screen_resize {
            // A refresh-only mode switch (240 → 540 Hz at the same size) must re-pace too.
            prerendered_dirty = None;
            if vblank.refresh_hz() {
                adaptive_fps.reset();
            }
            if let Ok(Ok(geom)) = conn.get_geometry(root).map(|c| c.reply()) {
                let new_w = u32::from(geom.width).max(1);
                let new_h = u32::from(geom.height).max(1);
                let new_scale = detect_scale_strict(Some(&conn), screen_num);
                if new_w != scr_w || new_h != scr_h || (new_scale - scale).abs() > 0.001 {
                    sync_shm_if_pending(&conn, &mut pending_shm_sync);
                    scr_w = new_w;
                    scr_h = new_h;
                    scale = new_scale;
                    st.scale = scale;
                    let _ = conn.configure_window(
                        win,
                        &ConfigureWindowAux::new().x(0).y(0).width(scr_w).height(scr_h),
                    );
                    surface.ensure_size(&conn, scr_w, scr_h);
                    blur_pub.invalidate_cached_source();
                    clean_tiles.clear();
                    sparse_overlay.clear_ram();
                    hover_layer.clear();
                    live_lasso.clear();
                    hue_cache = None;
                    st.label_cache.clear();
                    st.apply_geometry(&conn, screen_num, scr_w, scr_h);
                    live_surface_valid = false;
                    need_wp_reload = true;
                    need_full_redraw = true;
                    need_pause_recheck = true;
                }
            }
        }

        // Refresh live pause status before answering socket commands so STATUS is always current!
        // Not during a rubber band over a still wallpaper: asking every window costs more than the frame.
        // Only when a command is actually waiting: the per-frame check runs on the throttled path.
        let band_only = need_lasso_redraw && !need_full_redraw && matches!(live_scene, LiveScene::Off);
        let ipc_waiting = fd_readable(sfd) || server.as_ref().is_some_and(|srv| !srv.client_fds().is_empty());
        if !band_only && ipc_waiting && !matches!(live_scene, LiveScene::Off) {
            refresh_pause!(true);
        }

        // Socket commands
        serve_ipc!();

        if quit_after {
            break;
        }

        // Inotify watches (config, theme/fonts, taskbar geometry, Desktop & Trash dirs)
        if let Some(ref mut w) = watcher {
            let changed = w.drain_changes();
            if !changed.is_empty() {
                cfg_changed = true;
                need_rescan = true;
                let new_mode = match theme::font_smoothing() {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                };
                if new_mode != shell_text_mode {
                    shell_text_mode = new_mode;
                    if let Some(ref mut eng) = text_engine {
                        eng.set_mode(new_mode);
                    }
                }
            }
        }
        if let Some(ref dw) = desk_dir_watch {
            if dw.drain_any() {
                need_rescan = true;
            }
        }

        if cfg_changed {
            let _ = i18n::reload_active_locale();
            window_geom::set_window_title(&conn, win, i18n::tr("Desktop"));
            sparse_overlay.clear_ram();
            need_rescan = true;
            let old_img = st.cfg.wp_image.clone();
            let old_style = st.cfg.wp_style.clone();
            let old_col = st.cfg.wp_color;
            let old_mode = st.cfg.wp_mode.clone();
            let old_hue = st.cfg.hue_shift.clone();
            let old_live = live_scene.clone();
            let old_icon_sz = st.cfg.icon_size;
            let old_show_icons = st.cfg.show_icons;
            let old_pause_cfg = (
                st.cfg.pause_on_covered,
                st.cfg.pause_on_battery,
                st.cfg.pause_in_games,
            );
            st.cfg = load_config();
            if st.cfg.show_icons != old_show_icons {
                sparse_overlay.clear_ram();
            }
            if st.cfg.effective_wp_mode() == "slideshow" {
                st.slideshow.configure(
                    &st.cfg.slide_folder,
                    st.cfg.slide_interval_min,
                    st.cfg.slide_shuffle,
                );
            }
            if st.cfg.icon_size != old_icon_sz {
                st.snapshot("Before icon size change", None);
            }
            if st.apply_geometry(&conn, screen_num, scr_w, scr_h) {
                st.label_cache.clear();
            }
            st.label_cache.clear();
            live_scene = LiveScene::parse(&st.cfg.live_mode, &st.cfg.hue_shift);
            // `theme.json` is watched too: a new shell accent reaches `Follow Accent` here.
            apply_live_color(&st.cfg, &mut live_engines);
            live_surface_valid = false;
            prerendered_dirty = None;
            let new_pause_cfg = (
                st.cfg.pause_on_covered,
                st.cfg.pause_on_battery,
                st.cfg.pause_in_games,
            );
            if live_scene != old_live {
                adaptive_fps.reset();
                prev_frame_was_full = false;
            }
            if live_scene != old_live || new_pause_cfg != old_pause_cfg {
                covered_stale = true;
                refresh_pause!(true);
            }
            if st.cfg.wp_image != old_img
                || st.cfg.wp_style != old_style
                || st.cfg.wp_color != old_col
                || st.cfg.wp_mode != old_mode
            {
                need_wp_reload = true;
                blur_pub.invalidate_cached_source();
            }
            if live_scene != old_live {
                blur_pub.invalidate_cached_source();
            }
            let next_glass = glass::current_config();
            if next_glass != glass_cfg || live_scene != old_live {
                glass_cfg = next_glass;
                if !glass_cfg.glass_enabled
                    || glass_cfg.glass_live_wallpaper != GlassLiveMode::Live144Hz
                {
                    live_pub.cleanup();
                }
                blur_static_published = false;
                let surface_ready = !old_live.is_procedural()
                    && !(matches!(live_scene, LiveScene::Off) && matches!(old_live, LiveScene::HueShift))
                    && surface.width() == scr_w
                    && surface.height() == scr_h;
                match plan_glass_reload(
                    glass_cfg.glass_enabled,
                    live_scene.is_procedural(),
                    need_wp_reload,
                    blur_pub.has_cached_source(scr_w, scr_h),
                    surface_ready,
                ) {
                    GlassReloadAction::Disable => {
                        need_glass_reblur = false;
                        blur_pub.cleanup();
                        WallpaperBlurPublisher::notify_x11_seq(
                            &conn,
                            root,
                            atoms.nfua_wallpaper_blur_seq,
                            0,
                        );
                    }
                    GlassReloadAction::ReblurCachedSmall => {
                        if let Some(Ok(seq)) = blur_pub.republish_cached(
                            glass_cfg.glass_strength,
                            WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT,
                        ) {
                            WallpaperBlurPublisher::notify_x11_seq(
                                &conn,
                                root,
                                atoms.nfua_wallpaper_blur_seq,
                                seq,
                            );
                            blur_static_published = true;
                            need_glass_reblur = false;
                        } else {
                            need_glass_reblur = true;
                        }
                    }
                    GlassReloadAction::ReblurCleanSurface => {
                        need_glass_reblur = true;
                    }
                    GlassReloadAction::DecodeWallpaper => {
                        need_wp_reload = true;
                        need_glass_reblur = false;
                    }
                    GlassReloadAction::None => {
                        need_glass_reblur = false;
                    }
                }
            }
            if live_scene != old_live {
                let keep_mpv = match (&live_scene, &mpv_guard) {
                    (LiveScene::Video(p), Some(g)) => g.video_path() == p.as_path(),
                    _ => false,
                };
                if !keep_mpv {
                    mpv_guard = None;
                    mpv_error.clear();
                }
                match &live_scene {
                    LiveScene::Video(vpath) => {
                        if mpv_guard.is_none() {
                            match MpvWallpaperGuard::spawn(win, vpath, &paths::runtime_dir()) {
                                Ok(mut g) => {
                                    g.set_paused(live_paused);
                                    mpv_guard = Some(g);
                                }
                                Err(e) => mpv_error = e,
                            }
                        }
                    }
                    LiveScene::HueShift => {
                        if hue_cache.is_none() {
                            sync_shm_if_pending(&conn, &mut pending_shm_sync);
                            hue_cache = clean_hue_cache(
                                &mut surface,
                                st.cfg.effective_wp_mode(),
                                &st.effective_wallpaper_image(),
                                &st.cfg.wp_style,
                                st.cfg.wp_color,
                                scr_w,
                                scr_h,
                            );
                        }
                    }
                    LiveScene::Off => {
                        hue_cache = None;
                        need_wp_reload = true;
                    }
                    _ => {
                        // Procedural scenes paint their own backdrop.
                        hue_cache = None;
                    }
                }
            } else if st.cfg.hue_shift != old_hue {
                if st.cfg.hue_shift == "off" && st.cfg.live_mode == "off" {
                    hue_cache = None;
                    need_wp_reload = true;
                } else if hue_cache.is_none() {
                    sync_shm_if_pending(&conn, &mut pending_shm_sync);
                    hue_cache = clean_hue_cache(
                        &mut surface,
                        st.cfg.effective_wp_mode(),
                        &st.effective_wallpaper_image(),
                        &st.cfg.wp_style,
                        st.cfg.wp_color,
                        scr_w,
                        scr_h,
                    );
                }
            }
            need_full_redraw = true;
        }

        if st.cfg.effective_wp_mode() == "slideshow" && st.slideshow.tick() {
            need_wp_reload = true;
        }

        if need_rescan {
            st.rescan();
            need_full_redraw = true;
        }

        if need_wp_reload {
            need_glass_reblur = false;
            sync_shm_if_pending(&conn, &mut pending_shm_sync);
            clean_tiles.clear();
            let img = st.effective_wallpaper_image();
            wp_loaded = render_wallpaper_into_surface(
                &mut surface,
                st.cfg.effective_wp_mode(),
                &img,
                &st.cfg.wp_style,
                st.cfg.wp_color,
            )
            .unwrap_or(false);
            hue_cache = if matches!(live_scene, LiveScene::HueShift) {
                // The surface holds only the wallpaper rendered just above: no icons yet.
                hue_cache_from_clean_surface(
                    &surface,
                    st.cfg.effective_wp_mode(),
                    st.cfg.wp_color,
                    scr_w,
                    scr_h,
                )
            } else {
                None
            };
            if glass_cfg.glass_enabled {
                if let Ok(seq) = blur_pub.publish_full(
                    surface.pixels(),
                    scr_w,
                    scr_h,
                    glass_cfg.glass_strength,
                    WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT,
                ) {
                    WallpaperBlurPublisher::notify_x11_seq(
                        &conn,
                        root,
                        atoms.nfua_wallpaper_blur_seq,
                        seq,
                    );
                    blur_static_published = true;
                }
            }
            trim_pending = true;
            need_full_redraw = true;
        }

        // Only the rubber band moved: repaint what it changed. Procedural live wallpapers draw
        // dynamic overlays inside their `frame_interval`-paced tick instead of redrawing every event.
        if need_lasso_redraw && !(live_scene.is_procedural() && !live_paused) {
            if need_full_redraw
                || !matches!(live_scene, LiveScene::Off)
                || {
                    sync_shm_if_pending(&conn, &mut pending_shm_sync);
                    !lasso_layer.advance(
                        &mut surface,
                        &mut st,
                        &mut text_engine,
                        &mut icon_loader,
                        shell_text_mode,
                        &mut clean_tiles,
                    )
                }
            {
                need_full_redraw = true;
            }
            if !need_full_redraw {
                present_dirty(&conn, &surface, win, gc, depth, lasso_layer.dirty());
                pending_shm_sync = false;
            }
        }

        if matches!(live_scene, LiveScene::Off) {
            drag_pause_until = None;
            need_pause_recheck = false;
        }
        let drag_active = drag_pause_until.is_some_and(|until| Instant::now() < until);
        if !drag_active {
            drag_pause_until = None;
        }

        // Auto-pause recheck: event-driven X11 covered-window scan (at most once per 350 ms)
        // plus a 1.5 s fast-only heartbeat (Game Mode / lock / battery — zero X11 round trips).
        // Completely skipped when `LiveScene::Off`, and deferred while dragging so X11 queries
        // never stall 160 Hz window drags!
        if !matches!(live_scene, LiveScene::Off) && !drag_active {
            let event_due =
                need_pause_recheck && last_pause_check.elapsed() >= Duration::from_millis(350);
            let heartbeat_due =
                !band_only && last_heartbeat_check.elapsed() >= Duration::from_millis(1500);
            if event_due {
                need_pause_recheck = false;
                refresh_pause!(true);
            } else if heartbeat_due {
                refresh_pause!(false);
            }
        }

        let mut presented_this_iter = false;

        // Procedural Live Wallpaper tick: stays smoothly animated even during foreground window
        // drags (capped at <= 60 FPS during active drags so window motion stays buttery smooth),
        // without wiping `sparse_overlay` / `hover_layer` / `live_surface_valid`.
        if live_scene.is_procedural() && !live_paused {
            let base_fps = st.cfg.live_fps.clamp(MIN_LIVE_FPS as u32, MAX_LIVE_FPS as u32);
            let drag_cap_fps = if drag_active { base_fps.min(60) } else { base_fps };
            let fps = adaptive_fps.fps(drag_cap_fps).max(1) as u64;
            let now = Instant::now();
            // Any cap paces on the smallest refresh divisor that does not exceed it (exact ns).
            let vblank_div = vblank.divisor_for(fps, u64::from(drag_cap_fps));
            let frame_interval = vblank_div.map_or_else(|| fps_interval(fps), |d| vblank.interval_for(d));
            // Software-timer fallback needs tight timer slack for sub-2 ms frames; the
            // Present-driven path wakes on the server's event.
            display_hz::set_frame_timerslack(vblank_div.is_none().then_some(frame_interval));
            let vblank_timed_out = if vblank_div.is_some() {
                vblank.check_timeout()
            } else {
                vblank.disarm();
                prerendered_dirty = None;
                false
            };
            let vblank_ready = if vblank_div.is_some() {
                vblank.is_due(now) || vblank_timed_out
            } else {
                now >= next_live_deadline
            };
            if vblank_ready
                || need_full_redraw
                || (need_lasso_redraw && live_lasso.is_active() && st.lasso.is_none())
            {
                vblank.due = false;
                let lasso_mode_now = st.lasso.is_some() && !non_lasso_dynamic_overlay_active(&st);
                let non_lasso_dyn_now = non_lasso_dynamic_overlay_active(&st);
                let fast_vblank_submit = vblank_div.is_some()
                    && !need_full_redraw
                    && !lasso_mode_now
                    && !non_lasso_dyn_now
                    && !(need_lasso_redraw && live_lasso.is_active() && st.lasso.is_none())
                    && prerendered_dirty.is_some();

                if fast_vblank_submit {
                    // 1. Instant ~30 µs VBlank submit of the already-rendered frame in `surface`!
                    if let Some(dirty) = prerendered_dirty.take() {
                        let full_presented = live_present_is_full(&dirty, surface.uses_shm());
                        let present_plan = choose_live_present_plan(
                            full_presented,
                            expose_bbox,
                            live_full_present_once,
                        );
                        prev_frame_was_full =
                            matches!(present_plan, LivePresentPlan::Full) && surface.uses_shm();
                        match present_plan {
                            LivePresentPlan::Full => {
                                present_full_tracked(
                                    &conn,
                                    &surface,
                                    win,
                                    gc,
                                    depth,
                                    &mut pending_shm_sync,
                                );
                                live_full_present_once = false;
                                presented_this_iter = true;
                            }
                            LivePresentPlan::ExposeThenDirty((ex0, ey0, ex1, ey1)) => {
                                present_rect_tracked(
                                    &conn,
                                    &surface,
                                    win,
                                    gc,
                                    depth,
                                    ex0,
                                    ey0,
                                    ex1 - ex0,
                                    ey1 - ey0,
                                    &mut pending_shm_sync,
                                );
                                present_live_dirty(
                                    &conn,
                                    &surface,
                                    win,
                                    gc,
                                    depth,
                                    &dirty,
                                    scr_w,
                                    scr_h,
                                    &mut pending_shm_sync,
                                );
                                presented_this_iter = true;
                            }
                            LivePresentPlan::DirtyOnly => {
                                present_live_dirty(
                                    &conn,
                                    &surface,
                                    win,
                                    gc,
                                    depth,
                                    &dirty,
                                    scr_w,
                                    scr_h,
                                    &mut pending_shm_sync,
                                );
                            }
                        }
                        if let Some(div) = vblank_div {
                            vblank.arm(&conn, win, div);
                        }
                        let _ = conn.flush();
                        if glass_cfg.glass_enabled && !live_paused && !fullscreen_active {
                            if glass_cfg.glass_live_wallpaper == GlassLiveMode::Live144Hz {
                                if should_publish_desktop_live(
                                    glass_cfg,
                                    fullscreen_active,
                                    !glass_live_users.is_empty(),
                                    false,
                                ) {
                                    let _ = live_pub.publish(
                                        surface.pixels(),
                                        scr_w,
                                        scr_h,
                                        DESKTOP_LIVE_FLAG_LIVE,
                                    );
                                }
                                if let Ok(seq) = blur_pub.publish_full(
                                    surface.pixels(),
                                    scr_w,
                                    scr_h,
                                    glass_cfg.glass_strength,
                                    WALLPAPER_BLUR_FLAG_LIVE,
                                ) {
                                    WallpaperBlurPublisher::notify_x11_seq(
                                        &conn,
                                        root,
                                        atoms.nfua_wallpaper_blur_seq,
                                        seq,
                                    );
                                }
                            } else if !blur_static_published {
                                if let Ok(seq) = blur_pub.publish_full(
                                    surface.pixels(),
                                    scr_w,
                                    scr_h,
                                    glass_cfg.glass_strength,
                                    WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT,
                                ) {
                                    WallpaperBlurPublisher::notify_x11_seq(
                                        &conn,
                                        root,
                                        atoms.nfua_wallpaper_blur_seq,
                                        seq,
                                    );
                                    blur_static_published = true;
                                }
                            }
                        }
                        live_frames += 1;
                        if dirty != LiveDirty::Full {
                            live_partial_frames += 1;
                        }
                        next_live_deadline = now + frame_interval;
                    }

                    // 2. Immediately pre-render the NEXT frame during the idle window before the
                    //    next hardware VBlank so it sits ready in SHM RAM.
                    if st.cfg.screensaver_minutes > 0
                        && !test_mode
                        && !paths::in_automation()
                        && last_screensaver_poll.elapsed() >= Duration::from_secs(5)
                    {
                        sync_shm_if_pending(&conn, &mut pending_shm_sync);
                        last_screensaver_poll = Instant::now();
                        let cooled = screensaver_cooldown_until.is_none_or(|t| Instant::now() >= t);
                        let thresh_ms = u64::from(st.cfg.screensaver_minutes) * 60_000;
                        if cooled
                            && !is_screensaver_inhibited(&conn, root, &atoms)
                            && query_x11_idle_ms(&conn, root).is_some_and(|ms| u64::from(ms) >= thresh_ms)
                        {
                            idle_screensaver_requested = true;
                        }
                    }
                    if !idle_screensaver_requested {
                    if let Some(_div) = vblank_div {
                        let live_phase = step_live_clock(
                            &mut live_clock,
                            &mut last_live_tick,
                            now + frame_interval,
                            Some(frame_interval),
                            st.cfg.live_speed,
                        );
                        let t0 = Instant::now();
                        sync_shm_if_pending(&conn, &mut pending_shm_sync);
                        let rebuilt = sparse_overlay.ensure_built_ex(
                            &mut surface,
                            &mut st,
                            &mut text_engine,
                            &mut icon_loader,
                            shell_text_mode,
                            false,
                        );
                        live_engines.set_pointer(live_ptr_x, live_ptr_y, live_ptr_active);
                        let incremental = live_surface_valid && !rebuilt && !prev_dyn_overlay;
                        let next_dirty = step_procedural_live_frame(
                            &mut surface,
                            &mut live_engines,
                            &live_scene,
                            &sparse_overlay,
                            &mut hover_layer,
                            &mut st,
                            &mut text_engine,
                            &mut icon_loader,
                            shell_text_mode,
                            scr_w,
                            scr_h,
                            live_phase,
                            incremental,
                            false,
                        );
                        let cpu_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        if !rebuilt && !prev_frame_was_full {
                            adaptive_fps.record(cpu_ms as f32, base_fps);
                        }
                        last_live_ms = (cpu_ms * 100.0).round() / 100.0;
                        live_surface_valid = true;
                        prev_dyn_overlay = false;
                        prerendered_dirty = Some(next_dirty);
                    }
                    }
                } else {
                prerendered_dirty = None;
                // Drift-free cumulative pacing: absorb sub-millisecond wakeup jitter instead of
                // accumulating +0.6 ms/frame drift (which dragged 144 FPS down to ~133 FPS).
                next_live_deadline = if need_full_redraw
                    || vblank_div.is_some()
                    || now.saturating_duration_since(next_live_deadline) > frame_interval.saturating_mul(2)
                {
                    now + frame_interval
                } else {
                    next_live_deadline + frame_interval
                };
                // Smooth out sub-millisecond wakeup jitter on normal on-time frames AND catch up on
                // missed VBlanks in exact integer multiples so wall-clock speed is always 1.0x.
                let live_phase = step_live_clock(
                    &mut live_clock,
                    &mut last_live_tick,
                    now,
                    (!need_full_redraw).then_some(frame_interval),
                    st.cfg.live_speed,
                );
                // When screensaver monitoring is enabled during continuous live animation, run the
                // 5 s idle query right after the previous frame's SHM sync finishes (never right
                // after `present_live_dirty` while `pending_shm_sync == true`, and outside `t0`).
                if st.cfg.screensaver_minutes > 0
                    && !test_mode
                    && !paths::in_automation()
                    && last_screensaver_poll.elapsed() >= Duration::from_secs(5)
                {
                    sync_shm_if_pending(&conn, &mut pending_shm_sync);
                    last_screensaver_poll = Instant::now();
                    let cooled = screensaver_cooldown_until.is_none_or(|t| Instant::now() >= t);
                    let thresh_ms = u64::from(st.cfg.screensaver_minutes) * 60_000;
                    if cooled
                        && !is_screensaver_inhibited(&conn, root, &atoms)
                        && query_x11_idle_ms(&conn, root).is_some_and(|ms| u64::from(ms) >= thresh_ms)
                    {
                        idle_screensaver_requested = true;
                    }
                }
                if !idle_screensaver_requested {
                // Measure total frame work including Xorg SHM sync wait so `AdaptiveFps` sees
                // real upload backpressure!
                let t0 = Instant::now();
                sync_shm_if_pending(&conn, &mut pending_shm_sync);
                let lasso_mode = st.lasso.is_some() && !non_lasso_dynamic_overlay_active(&st);
                let mut cleared_lasso: Vec<DirtyRect> = Vec::new();
                if !lasso_mode && live_lasso.is_active() {
                    cleared_lasso = live_lasso.finish_and_restore(&mut surface);
                    trim_pending = true;
                }
                let rebuilt = sparse_overlay.ensure_built_ex(
                    &mut surface,
                    &mut st,
                    &mut text_engine,
                    &mut icon_loader,
                    shell_text_mode,
                    lasso_mode,
                );
                let non_lasso_dyn = non_lasso_dynamic_overlay_active(&st);
                live_engines.set_pointer(live_ptr_x, live_ptr_y, live_ptr_active);
                let mut dirty = if lasso_mode {
                    let can_seed =
                        live_surface_valid && !need_full_redraw && !rebuilt && !prev_dyn_overlay;
                    live_lasso.step(
                        &mut surface,
                        &mut live_engines,
                        &live_scene,
                        &sparse_overlay,
                        &mut hover_layer,
                        &mut st,
                        &mut text_engine,
                        scr_w,
                        scr_h,
                        live_phase,
                        can_seed,
                    )
                } else {
                    let incremental = live_surface_valid
                        && !need_full_redraw
                        && !rebuilt
                        && !non_lasso_dyn
                        && !prev_dyn_overlay;
                    step_procedural_live_frame(
                        &mut surface,
                        &mut live_engines,
                        &live_scene,
                        &sparse_overlay,
                        &mut hover_layer,
                        &mut st,
                        &mut text_engine,
                        &mut icon_loader,
                        shell_text_mode,
                        scr_w,
                        scr_h,
                        live_phase,
                        incremental,
                        non_lasso_dyn,
                    )
                };
                if !cleared_lasso.is_empty() {
                    match &mut dirty {
                        LiveDirty::Full => {}
                        LiveDirty::Rects(rects) => {
                            rects.extend(cleared_lasso);
                            dirty = normalize_live_dirty(dirty, true, scr_w, scr_h);
                        }
                        LiveDirty::Band { y0, y1 } => {
                            let mut rects = Vec::with_capacity(cleared_lasso.len() + 1);
                            if *y1 > *y0 {
                                rects.push(DirtyRect {
                                    x0: 0,
                                    y0: *y0 as i32,
                                    x1: scr_w as i32,
                                    y1: *y1 as i32,
                                });
                            }
                            rects.extend(cleared_lasso);
                            dirty = normalize_live_dirty(LiveDirty::Rects(rects), true, scr_w, scr_h);
                        }
                    }
                }
                let dyn_overlay = non_lasso_dyn;
                if dirty != LiveDirty::Full {
                    live_partial_frames += 1;
                }
                let cpu_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if !rebuilt && !prev_frame_was_full {
                    adaptive_fps.record(cpu_ms as f32, base_fps);
                }
                // Catch any Expose / Unmap / Destroy that arrived during the 1-3 ms live frame
                // render BEFORE presenting partial strips, so minimizing/closing a window over
                // uncomposited X11 never flashes partial starry rectangles over stale pixels.
                while let Ok(Some(ev)) = conn.poll_for_event() {
                    match ev {
                        Event::PresentCompleteNotify(ev) => {
                    vblank.on_complete(&ev, win);
                }
                Event::Expose(e) if e.window == win => {
                            expose_bbox = merge_expose_bbox(
                                expose_bbox,
                                i32::from(e.x),
                                i32::from(e.y),
                                i32::from(e.width),
                                i32::from(e.height),
                            );
                        }
                        Event::UnmapNotify(un) if Some(un.window) != drag_ghost.window() => {
                            live_full_present_once = true;
                            deferred_events.push(Event::UnmapNotify(un));
                        }
                        Event::DestroyNotify(dn) if Some(dn.window) != drag_ghost.window() => {
                            live_full_present_once = true;
                            deferred_events.push(Event::DestroyNotify(dn));
                        }
                        other => deferred_events.push(other),
                    }
                }
                let full_presented = live_present_is_full(&dirty, surface.uses_shm());
                let present_plan =
                    choose_live_present_plan(full_presented, expose_bbox, live_full_present_once);
                prev_frame_was_full =
                    matches!(present_plan, LivePresentPlan::Full) && surface.uses_shm();
                match present_plan {
                    LivePresentPlan::Full => {
                        present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
                        live_full_present_once = false;
                        presented_this_iter = true;
                    }
                    LivePresentPlan::ExposeThenDirty((ex0, ey0, ex1, ey1)) => {
                        // Single atomic X11 batch: repaint the full exposed window footprint FIRST,
                        // then any animated live strips, then flush ONCE.
                        present_rect_tracked(
                            &conn,
                            &surface,
                            win,
                            gc,
                            depth,
                            ex0,
                            ey0,
                            ex1 - ex0,
                            ey1 - ey0,
                            &mut pending_shm_sync,
                        );
                        present_live_dirty(
                            &conn,
                            &surface,
                            win,
                            gc,
                            depth,
                            &dirty,
                            scr_w,
                            scr_h,
                            &mut pending_shm_sync,
                        );
                        presented_this_iter = true;
                    }
                    LivePresentPlan::DirtyOnly => {
                        present_live_dirty(
                            &conn,
                            &surface,
                            win,
                            gc,
                            depth,
                            &dirty,
                            scr_w,
                            scr_h,
                            &mut pending_shm_sync,
                        );
                    }
                }
                let _ = conn.flush();
                if glass_cfg.glass_enabled && !live_paused && !fullscreen_active {
                    if glass_cfg.glass_live_wallpaper == GlassLiveMode::Live144Hz {
                        if should_publish_desktop_live(
                            glass_cfg,
                            fullscreen_active,
                            !glass_live_users.is_empty(),
                            false,
                        ) {
                            let _ = live_pub.publish(
                                surface.pixels(),
                                scr_w,
                                scr_h,
                                DESKTOP_LIVE_FLAG_LIVE,
                            );
                        }
                        if let Ok(seq) = blur_pub.publish_full(
                            surface.pixels(),
                            scr_w,
                            scr_h,
                            glass_cfg.glass_strength,
                            WALLPAPER_BLUR_FLAG_LIVE,
                        ) {
                            WallpaperBlurPublisher::notify_x11_seq(
                                &conn,
                                root,
                                atoms.nfua_wallpaper_blur_seq,
                                seq,
                            );
                        }
                    } else if !blur_static_published {
                        if let Ok(seq) = blur_pub.publish_full(
                            surface.pixels(),
                            scr_w,
                            scr_h,
                            glass_cfg.glass_strength,
                            WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT,
                        ) {
                            WallpaperBlurPublisher::notify_x11_seq(
                                &conn,
                                root,
                                atoms.nfua_wallpaper_blur_seq,
                                seq,
                            );
                            blur_static_published = true;
                        }
                    }
                }
                let frame_ms = t0.elapsed().as_secs_f64() * 1000.0;
                last_live_ms = (frame_ms * 100.0).round() / 100.0;
                live_frames += 1;
                live_surface_valid = true;
                prev_dyn_overlay = dyn_overlay;
                need_full_redraw = false;

                // Seed the pre-rendered buffer for the very next VBlank so subsequent ticks submit
                // within ~30 µs of line 0!
                if let Some(div) = vblank_div {
                    if !lasso_mode && !dyn_overlay && surface.uses_shm() {
                        vblank.arm(&conn, win, div);
                        let live_phase = step_live_clock(
                            &mut live_clock,
                            &mut last_live_tick,
                            now + frame_interval,
                            Some(frame_interval),
                            st.cfg.live_speed,
                        );
                        sync_shm_if_pending(&conn, &mut pending_shm_sync);
                        live_engines.set_pointer(live_ptr_x, live_ptr_y, live_ptr_active);
                        let next_dirty = step_procedural_live_frame(
                            &mut surface,
                            &mut live_engines,
                            &live_scene,
                            &sparse_overlay,
                            &mut hover_layer,
                            &mut st,
                            &mut text_engine,
                            &mut icon_loader,
                            shell_text_mode,
                            scr_w,
                            scr_h,
                            live_phase,
                            true,
                            false,
                        );
                        prerendered_dirty = Some(next_dirty);
                    }
                }
                }
                }
            }
            if let Some(div) = vblank_div {
                if vblank.due_at.is_none() {
                    vblank.arm(&conn, win, div);
                }
            }
        } else if !live_scene.is_procedural() && !matches!(live_scene, LiveScene::HueShift) {
            display_hz::set_frame_timerslack(None);
            vblank.disarm();
            prerendered_dirty = None;
            sparse_overlay.clear_ram();
            hover_layer.clear();
            live_lasso.clear();
            live_surface_valid = false;
        } else if live_paused {
            display_hz::set_frame_timerslack(None);
            vblank.disarm();
            prerendered_dirty = None;
            // Keep `sparse_overlay` warm for 10 s across brief Alt+Tab / maximize pauses so
            // resuming avoids a 30-60 ms full icon+label rebuild; free RAM on long pauses.
            if should_evict_sparse_overlay_on_pause(paused_since, Instant::now())
                && sparse_overlay.has_ram()
            {
                sparse_overlay.clear_ram();
                trim_pending = true;
            }
            hover_layer.clear();
            live_lasso.clear();
            live_surface_valid = false;
        } else {
            // Hue shift: millisecond band pacing, the default timer slack is plenty.
            display_hz::set_frame_timerslack(None);
        }

        // R18 Slow Ambient Hue-Shift tick
        if matches!(live_scene, LiveScene::HueShift) {
            let mode_key = if st.cfg.hue_shift == "off" {
                "slow"
            } else {
                st.cfg.hue_shift.as_str()
            };
            if let Some((interval, step_deg)) = hue_interval_and_step(mode_key) {
                // A step repaints the whole screen: never while a window is being dragged (see
                // `hue_pace`), and it goes to the server band by band below.
                if !live_paused && hue_pacer.step_due(Instant::now(), interval, drag_active) {
                    sync_shm_if_pending(&conn, &mut pending_shm_sync);
                    if hue_cache.is_none() {
                        hue_cache = clean_hue_cache(
                            &mut surface,
                            st.cfg.effective_wp_mode(),
                            &st.effective_wallpaper_image(),
                            &st.cfg.wp_style,
                            st.cfg.wp_color,
                            scr_w,
                            scr_h,
                        );
                    }
                    if let Some(ref hc) = hue_cache {
                        let t0 = Instant::now();
                        hue_deg = (hue_deg + step_deg) % 360.0;
                        // Idle desktop: reuse the cached icon overlay instead of drawing every icon
                        // and label again. Hover / drag / rename / rubber band: the exact old path.
                        let use_cache = !dynamic_overlay_active(&st) && st.hover.is_none();
                        if use_cache {
                            // A rebuild draws on the surface; the hue pass below repaints all of it.
                            sparse_overlay.ensure_built(
                                &mut surface,
                                &mut st,
                                &mut text_engine,
                                &mut icon_loader,
                                shell_text_mode,
                            );
                        }
                        paint_hue_frame(&mut surface, hc, st.cfg.wp_color, scr_w, scr_h, hue_deg);
                        let mut deferred_blur_seq: Option<u64> = None;
                        if glass_cfg.glass_enabled && !live_paused && !fullscreen_active {
                            if glass_cfg.glass_live_wallpaper == GlassLiveMode::Live144Hz {
                                if let Ok(seq) = blur_pub.publish_full(
                                    surface.pixels(),
                                    scr_w,
                                    scr_h,
                                    glass_cfg.glass_strength,
                                    WALLPAPER_BLUR_FLAG_LIVE,
                                ) {
                                    deferred_blur_seq = Some(seq);
                                }
                            } else if !blur_static_published {
                                if let Ok(seq) = blur_pub.publish_full(
                                    surface.pixels(),
                                    scr_w,
                                    scr_h,
                                    glass_cfg.glass_strength,
                                    WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT,
                                ) {
                                    deferred_blur_seq = Some(seq);
                                    blur_static_published = true;
                                }
                            }
                        }
                        if use_cache {
                            sparse_overlay.composite_into(surface.pixels_mut());
                        } else {
                            draw_desktop_overlay(
                                &mut surface,
                                &mut st,
                                &mut text_engine,
                                &mut icon_loader,
                                shell_text_mode,
                            );
                        }
                        if !live_paused
                            && should_publish_desktop_live(
                                glass_cfg,
                                fullscreen_active,
                                !glass_live_users.is_empty(),
                                false,
                            )
                        {
                            let _ = live_pub.publish(
                                surface.pixels(),
                                scr_w,
                                scr_h,
                                DESKTOP_LIVE_FLAG_LIVE,
                            );
                        }
                        if let Some(seq) = deferred_blur_seq {
                            WallpaperBlurPublisher::notify_x11_seq(
                                &conn,
                                root,
                                atoms.nfua_wallpaper_blur_seq,
                                seq,
                            );
                        }
                        live_surface_valid = false;
                        if surface.uses_shm() {
                            hue_pacer.begin(Instant::now(), scr_w, scr_h);
                        } else {
                            // Without SHM a rectangle is the whole frame anyway.
                            present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
                        }
                        last_hue_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                        last_live_ms = last_hue_ms;
                        hue_frames += 1;
                        live_frames += 1;
                        need_full_redraw = false;
                    }
                }
            }
        }
        // The painted hue step goes to the server one band at a time, never during a drag.
        if let Some((y, rows)) = hue_pacer.next_band(Instant::now(), drag_active) {
            present_band_synced(
                &conn,
                &surface,
                win,
                gc,
                depth,
                y,
                rows,
                scr_w,
                &mut pending_shm_sync,
            );
        }

        if need_full_redraw {
            sync_shm_if_pending(&conn, &mut pending_shm_sync);
            hover_layer.clear();
            live_lasso.clear();
            if !need_wp_reload {
                let img = st.effective_wallpaper_image();
                match live_scene {
                    ref s if s.is_procedural() => {
                        clean_tiles.clear();
                        live_engines.set_pointer(live_ptr_x, live_ptr_y, live_ptr_active);
                        live_engines.render_bgra(s, surface.pixels_mut(), scr_w, scr_h, live_clock.get());
                    }
                    LiveScene::HueShift => {
                        clean_tiles.clear();
                        if let Some(ref hc) = hue_cache {
                            paint_hue_frame(&mut surface, hc, st.cfg.wp_color, scr_w, scr_h, hue_deg);
                        } else {
                            let _ = render_wallpaper_into_surface(
                                &mut surface,
                                st.cfg.effective_wp_mode(),
                                &img,
                                &st.cfg.wp_style,
                                st.cfg.wp_color,
                            );
                        }
                    }
                    _ => {
                        // Off / video: the clean wallpaper tiles hold the picture.
                        clean_tiles.restore_dirty(&mut surface);
                    }
                }
            }
            if need_glass_reblur && glass_cfg.glass_enabled && !live_scene.is_procedural() {
                if let Ok(seq) = blur_pub.publish_full(
                    surface.pixels(),
                    scr_w,
                    scr_h,
                    glass_cfg.glass_strength,
                    WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT,
                ) {
                    WallpaperBlurPublisher::notify_x11_seq(
                        &conn,
                        root,
                        atoms.nfua_wallpaper_blur_seq,
                        seq,
                    );
                    blur_static_published = true;
                }
            }
            if matches!(live_scene, LiveScene::Off | LiveScene::Video(_)) {
                clean_tiles.mark_overlay_regions(&surface, &mut st, &mut text_engine);
                // Tiles an old rubber band or a moved icon left behind: give them back.
                if st.lasso.is_none() && clean_tiles.retain_dirty() >= TRIM_AFTER_FREED {
                    trim_pending = true;
                }
            }
            // The band goes on last, over a desktop the following frames can restore.
            let band = st.lasso.take();
            draw_desktop_overlay(
                &mut surface,
                &mut st,
                &mut text_engine,
                &mut icon_loader,
                shell_text_mode,
            );
            st.lasso = band;
            if matches!(live_scene, LiveScene::Off | LiveScene::Video(_)) {
                if let Some(r) = st.lasso_px() {
                    clean_tiles.mark_rect(&surface, r.x0, r.y0, r.x1, r.y1);
                }
            }
            lasso_layer.restart(&mut surface, &st, matches!(live_scene, LiveScene::Off));
            live_surface_valid = false;
            present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);
            prev_frame_was_full = surface.uses_shm();
            hue_pacer.frame_presented();
            presented_this_iter = true;
        }
        if !presented_this_iter {
            if let Some((ex0, ey0, ex1, ey1)) = expose_bbox {
                present_rect_tracked(
                    &conn,
                    &surface,
                    win,
                    gc,
                    depth,
                    ex0,
                    ey0,
                    ex1 - ex0,
                    ey1 - ey0,
                    &mut pending_shm_sync,
                );
                let _ = conn.flush();
            }
        }

        // Screensaver trigger: immediate on IPC preview or when MIT-SCREEN-SAVER idle >= threshold.
        // Never collide with an in-flight `pending_shm_sync` right after `present_live_dirty`, and
        // skip polling completely while paused for `game_mode` or `locked`.
        let ss_paused_skip = screensaver_poll_suppressed_by_pause(live_paused, pause_reason);
        if !test_mode && !paths::in_automation() {
            let mut launch_ss: Option<bool> = None; // Some(is_preview)
            if std::mem::take(&mut preview_screensaver_requested) {
                launch_ss = Some(true);
            } else if std::mem::take(&mut idle_screensaver_requested) {
                if st.cfg.screensaver_minutes > 0 && !is_screensaver_inhibited(&conn, root, &atoms) {
                    launch_ss = Some(false);
                }
            } else if st.cfg.screensaver_minutes > 0
                && !ss_paused_skip
                && !pending_shm_sync
                && last_screensaver_poll.elapsed() >= Duration::from_secs(5)
            {
                last_screensaver_poll = Instant::now();
                let cooled = screensaver_cooldown_until.is_none_or(|t| Instant::now() >= t);
                let thresh_ms = u64::from(st.cfg.screensaver_minutes) * 60_000;
                if cooled
                    && !is_screensaver_inhibited(&conn, root, &atoms)
                    && query_x11_idle_ms(&conn, root).is_some_and(|ms| u64::from(ms) >= thresh_ms)
                {
                    launch_ss = Some(false);
                }
            }
            if let Some(is_preview) = launch_ss {
                sync_shm_if_pending(&conn, &mut pending_shm_sync);
                run_screensaver_overlay(&conn, screen_num, &st.cfg, is_preview);
                last_screensaver_poll = Instant::now();
                screensaver_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                last_live_tick = Instant::now();
                next_live_deadline = last_live_tick;
                if !matches!(live_scene, LiveScene::Off) {
                    need_pause_recheck = true;
                }
            }
        }

        // Strict 0.00% CPU contract: infinite ppoll(NULL) whenever paused or static!
        let mut live_wait_ns: Option<Duration> = None;
        let mut timeout_ms = if live_paused {
            let mut wait = if need_pause_recheck {
                let recheck = pause_recheck_timeout_ms(last_pause_check.elapsed());
                if let Some(until) = drag_pause_until {
                    recheck.max(
                        (until.saturating_duration_since(Instant::now()).as_millis() as i32)
                            .clamp(1, 200),
                    )
                } else {
                    recheck
                }
            } else {
                -1
            };
            if sparse_overlay.has_ram() {
                if let Some(since) = paused_since {
                    let rem = SPARSE_OVERLAY_PAUSE_KEEP
                        .saturating_sub(since.elapsed())
                        .as_millis()
                        .clamp(1, 10_000) as i32;
                    wait = if wait < 0 { rem } else { wait.min(rem) };
                }
            }
            wait
        } else {
            match live_scene {
                LiveScene::HueShift => {
                    let mode_key = if st.cfg.hue_shift == "off" {
                        "slow"
                    } else {
                        st.cfg.hue_shift.as_str()
                    };
                    // The next band or step; while a drag holds the hue back, the end of the drag.
                    let wake = hue_interval_and_step(mode_key)
                        .and_then(|(d, _)| hue_pacer.next_wake(d, drag_active))
                        .or_else(|| drag_pause_until.filter(|_| drag_active));
                    hue_pace::timeout_ms(wake, Instant::now())
                }
                LiveScene::Off => -1,
                LiveScene::Video(_) => {
                    if let Some(until) = drag_pause_until {
                        (until.saturating_duration_since(Instant::now()).as_millis() as i32)
                            .clamp(16, 200)
                    } else if need_pause_recheck {
                        pause_recheck_timeout_ms(last_pause_check.elapsed())
                    } else {
                        -1
                    }
                }
                _ => {
                    // Procedural live scenes (`live_scene.is_procedural() == true`).
                    if let Some(at) = vblank.due_at {
                        let rem = at.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            live_wait_ns = Some(Duration::ZERO);
                            0
                        } else {
                            live_wait_ns = Some(rem);
                            ((rem.as_nanos().div_ceil(1_000_000)) as i32).clamp(1, 50)
                        }
                    } else if vblank.armed {
                        // Hardware VBlank wakes `xfd` directly; set only a bounded safety fallback
                        // timeout in case the monitor enters DPMS standby or Xvfb drops MSC.
                        let cap = vblank.timeout_limit();
                        live_wait_ns = Some(cap);
                        (cap.as_millis() as i32).clamp(16, 80)
                    } else if vblank.due {
                        live_wait_ns = Some(Duration::ZERO);
                        0
                    } else {
                        let rem = next_live_deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            // Frame deadline already reached — render right away without sleeping 1 ms.
                            live_wait_ns = Some(Duration::ZERO);
                            0
                        } else {
                            let clamped = rem.min(Duration::from_secs(1));
                            live_wait_ns = Some(clamped);
                            // Ceiling in ms so `lw.min(timeout_ms)` preserves exact nanosecond `lw`
                            // unless another event timer explicitly demands an earlier wakeup.
                            ((clamped.as_nanos().div_ceil(1_000_000)) as i32).clamp(1, 1000)
                        }
                    }
                }
            }
        };
        if let Some((_, fire_at)) = st.pending_slow_rename {
            let rem = fire_at.saturating_duration_since(Instant::now()).as_millis() as i32;
            timeout_ms = if timeout_ms < 0 {
                rem.max(10)
            } else {
                timeout_ms.min(rem.max(10))
            };
        }

        // Never block in poll if an async folder preview / video thumbnail just finished,
        // and cap poll timeout to 100 ms while background thumbnail workers are in flight.
        if crate::icons::video_thumb_generation() != last_seen_thumb_gen {
            continue;
        }
        if crate::icons::has_pending_thumb_work() {
            timeout_ms = if timeout_ms < 0 {
                100
            } else {
                timeout_ms.min(100)
            };
        }
        if xdnd_source.as_ref().is_some_and(|s| s.has_pending_drop()) {
            timeout_ms = if timeout_ms < 0 {
                50
            } else {
                timeout_ms.min(50)
            };
        }

        // Wake every 5 s when screensaver idle monitoring is enabled (skip while paused for
        // `game_mode` or `locked`, which already inhibit the screensaver).
        let screensaver_poll_active = st.cfg.screensaver_minutes > 0
            && !test_mode
            && !paths::in_automation()
            && !ss_paused_skip;
        let xdnd_busy = xdnd_source.as_ref().is_some_and(desktop_xdnd_busy)
            || xdnd.as_ref().is_some_and(XdndTarget::is_incr_active);
        let park_eligible_idle = timeout_ms < 0 && !xdnd_busy;
        if screensaver_poll_active {
            let rem = Duration::from_secs(5)
                .saturating_sub(last_screensaver_poll.elapsed())
                .as_millis() as i32;
            let ss_wait = rem.max(100);
            timeout_ms = if timeout_ms < 0 {
                ss_wait
            } else {
                timeout_ms.min(ss_wait)
            };
        }

        // Never block in poll(xfd) if synchronous X11 replies already buffered events in x11rb!
        while let Ok(Some(ev)) = conn.poll_for_event() {
            deferred_events.push(ev);
        }
        if !deferred_events.is_empty() {
            continue;
        }

        let mut pfds = build_pollfds!();
        if std::mem::take(&mut trim_pending) {
            shm_surface::trim_heap();
        }
        // A still desktop waits `park_after` first: if nothing comes, its frame moves into an X
        // pixmap and the 4K backbuffer goes back to the OS until something needs drawing.
        let park_wait = match park_after {
            Some(d) if park_eligible_idle && matches!(live_scene, LiveScene::Off) && surface.is_allocated() => {
                Some(d.as_millis().min(i32::MAX as u128) as i32)
            }
            _ => None,
        };
        let effective_wait: Option<Duration> = if let Some(pw) = park_wait {
            Some(Duration::from_millis(pw.max(0) as u64))
        } else if let Some(lw) = live_wait_ns {
            let cap = if timeout_ms >= 0 {
                Duration::from_millis(timeout_ms as u64)
            } else {
                lw
            };
            Some(lw.min(cap))
        } else if timeout_ms >= 0 {
            Some(Duration::from_millis(timeout_ms as u64))
        } else {
            None
        };
        let ts = effective_wait.map(|d| libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as libc::c_long,
        });
        let ts_ptr = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        let ready = unsafe {
            libc::ppoll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, ts_ptr, std::ptr::null())
        };
        if park_wait.is_some() && ready == 0 && {
            sync_shm_if_pending(&conn, &mut pending_shm_sync);
            idle_park.park(&conn, win, gc, depth, &mut surface)
        } {
            // Woken only by IPC: stay parked, the next iteration answers it from the parked state.
            if parked_wait!() {
                continue;
            }
            if !idle_park.unpark(&conn, win, &mut surface) {
                repaint_after_unpark = true;
            }
        }
    }

    let _ = st.store.save(&st.layout);
    if let Some(ref mut src) = xdnd_source {
        if src.is_active() {
            src.cancel(&conn, win);
        }
    }
    live_pub.cleanup();
    drag_ghost.destroy(&conn);
    drop(mpv_guard);
    cursors.release(&conn);
    surface.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    drop(server);
    drop(lock);

    wait_bg_file_jobs(Duration::from_secs(10));
    if restart_after {
        use std::os::unix::process::CommandExt;
        let flag = if standalone { "--standalone" } else { "--daemon" };
        // By applet name, never by the raw executable: `exec` keeps the pid, so the multi-call
        // binary could not recognise its own applet from the inherited environment.
        let err = paths::self_command(APP).arg(flag).exec();
        eprintln!("{APP}: restart exec failed: {err}");
        return 1;
    }
    0
}

fn xfce_desktop_dir() -> PathBuf {
    if let Ok(ov) = env::var("NFUA_XFDESKTOP_DIR") {
        if !ov.is_empty() {
            return PathBuf::from(ov);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("xfce4")
        .join("desktop")
}

/// Resolve XDG `TEMPLATES` dir (`~/.config/user-dirs.dirs` `XDG_TEMPLATES_DIR`, fallback `~/Templates`).
pub(crate) fn templates_dir() -> Option<PathBuf> {
    let home = paths::home_dir();
    let mut cand = home.join("Templates");
    let ud = paths::xdg_base(XdgKind::Config).join("user-dirs.dirs");
    if let Ok(raw) = fs::read_to_string(&ud) {
        for line in raw.lines() {
            let s = line.trim();
            if let Some(rest) = s.strip_prefix("XDG_TEMPLATES_DIR=") {
                let v = rest.trim().trim_matches('"');
                if !v.is_empty() {
                    let expanded = if let Some(rel) = v.strip_prefix("$HOME/") {
                        home.join(rel)
                    } else if v == "$HOME" {
                        home.clone()
                    } else {
                        PathBuf::from(v)
                    };
                    cand = expanded;
                }
            }
        }
    }
    if cand.is_dir() {
        let real_c = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
        let real_h = fs::canonicalize(&home).unwrap_or(home);
        if real_c != real_h {
            return Some(cand);
        }
    }
    None
}

pub(crate) fn list_template_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    files.sort_by(|a, b| {
        let an = a.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
        let bn = b.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
        an.cmp(&bn)
    });
    files.truncate(20);
    files
}

fn sanitize_shortcut_filename(raw: &str) -> String {
    let mut s: String = raw
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
                || c.is_control()
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    s = s.trim_matches(|c| c == '.' || c == ' ' || c == '_').to_string();
    if s.is_empty() {
        "Shortcut".to_string()
    } else {
        s.chars().take(80).collect()
    }
}

pub(crate) fn suggest_shortcut_name(target_raw: &str) -> String {
    let t = target_raw.trim().trim_matches('"');
    if let Some((_, rest)) = t.split_once("://") {
        let host = rest.trim_end_matches('/').split('/').next().unwrap_or("Link");
        return sanitize_shortcut_filename(host);
    }
    let expanded = expand_tilde_path(t);
    let base = expanded
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Shortcut");
    sanitize_shortcut_filename(base)
}

pub(crate) fn expand_tilde_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        paths::home_dir()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else {
        PathBuf::from(trimmed)
    }
}

/// Expand `~` and resolve canonical absolute path for `--set-wallpaper FILE`.
pub(crate) fn expand_wallpaper_path(raw: &str) -> String {
    let p = expand_tilde_path(raw);
    let abs = if p.is_absolute() {
        p
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(&p))
            .unwrap_or(p)
    };
    fs::canonicalize(&abs)
        .unwrap_or(abs)
        .to_string_lossy()
        .into_owned()
}

fn sanitize_desktop_field(s: &str) -> String {
    s.chars()
        .filter(|&c| !matches!(c, '\r' | '\n' | '\0') && !c.is_control())
        .collect()
}

/// Create a `.desktop` shortcut launcher on `desktop_dir` for a target URL or local file/folder path.
pub(crate) fn create_desktop_shortcut(
    desktop_dir: &Path,
    target_raw: &str,
    name_override: Option<&str>,
) -> Result<PathBuf, String> {
    let target = sanitize_desktop_field(target_raw.trim().trim_matches('"'));
    if target.is_empty() {
        return Err("empty target".into());
    }
    let display_name = sanitize_desktop_field(
        &name_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| suggest_shortcut_name(&target)),
    );
    let display_name = if display_name.is_empty() {
        "Shortcut".to_string()
    } else {
        display_name
    };
    let fname_stem = sanitize_shortcut_filename(&display_name);
    let dest = unique_path(desktop_dir, &format!("{fname_stem}.desktop"));

    let is_url = target.contains("://") && !target.starts_with("file://");
    let content = if is_url {
        format!(
            "[Desktop Entry]\nType=Link\nName={display_name}\nURL={target}\nIcon=text-html\n"
        )
    } else {
        let local_str = target.strip_prefix("file://").unwrap_or(&target);
        let resolved = expand_tilde_path(local_str);
        let abs = fs::canonicalize(&resolved).unwrap_or(resolved);
        let icon = if abs.is_dir() {
            "folder"
        } else {
            "application-x-executable"
        };
        let url_encoded = percent_encode_path(&abs);
        format!(
            "[Desktop Entry]\nType=Link\nName={display_name}\nURL=file://{url_encoded}\nIcon={icon}\n"
        )
    };

    fs::write(&dest, content).map_err(|e| e.to_string())?;
    let _ = item_ops::trust_desktop_file(&dest);
    Ok(dest)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DesktopCliAction {
    Help,
    Hooks,
    Daemon,
    Standalone,
    Personalize,
    PersonalizeShot(PathBuf),
    PreviewScreensaver,
    Quit { force: bool },
    Restart { force: bool },
    ImportXfdesktop,
    Reload,
    Refresh,
    ToggleIcons,
    Icons(String),
    SetWallpaper { file: String, style: Option<String> },
    Color(String),
    Arrange(String),
    Select(Vec<String>),
    NextBackground,
    Unknown(String),
}

fn parse_desktop_cli(args: &[String]) -> Result<DesktopCliAction, String> {
    let a0 = args.first().map(|s| s.as_str()).unwrap_or("--daemon");
    if a0 == "-h" || a0 == "--help" {
        return Ok(DesktopCliAction::Help);
    }
    if matches!(a0, "--status" | "--get" | "--set" | "--keys") {
        return Ok(DesktopCliAction::Hooks);
    }
    match a0 {
        "--daemon" => Ok(DesktopCliAction::Daemon),
        "--standalone" => Ok(DesktopCliAction::Standalone),
        "--personalize" => Ok(DesktopCliAction::Personalize),
        "--preview-screensaver" => Ok(DesktopCliAction::PreviewScreensaver),
        "--personalize-shot" => {
            let Some(out) = args.get(1) else {
                return Err(format!("{APP}: --personalize-shot requires FILE"));
            };
            Ok(DesktopCliAction::PersonalizeShot(PathBuf::from(out)))
        }
        "--quit" => {
            let force = args.iter().skip(1).any(|a| a == "--force");
            Ok(DesktopCliAction::Quit { force })
        }
        "--restart" => {
            let force = args.iter().skip(1).any(|a| a == "--force");
            Ok(DesktopCliAction::Restart { force })
        }
        "--import-xfdesktop" => Ok(DesktopCliAction::ImportXfdesktop),
        "--reload" => Ok(DesktopCliAction::Reload),
        "--refresh" => Ok(DesktopCliAction::Refresh),
        "--toggle-icons" => Ok(DesktopCliAction::ToggleIcons),
        "--icons" => Ok(DesktopCliAction::Icons(
            args.get(1).cloned().unwrap_or_else(|| "toggle".into()),
        )),
        "--set-wallpaper" => {
            let Some(file) = args.get(1) else {
                return Err(format!("{APP}: --set-wallpaper requires FILE"));
            };
            let style = if args.get(2).map(|s| s.as_str()) == Some("--style") {
                match args.get(3) {
                    Some(s) if !s.is_empty() => Some(s.clone()),
                    _ => return Err(format!("{APP}: --style requires a style name")),
                }
            } else {
                None
            };
            Ok(DesktopCliAction::SetWallpaper {
                file: expand_wallpaper_path(file),
                style,
            })
        }
        "--color" => {
            let Some(col) = args.get(1) else {
                return Err(format!("{APP}: --color requires '#rrggbb'"));
            };
            Ok(DesktopCliAction::Color(col.clone()))
        }
        "--arrange" => Ok(DesktopCliAction::Arrange(
            args.get(1).cloned().unwrap_or_default(),
        )),
        "--select" => {
            if args.len() < 2 {
                return Err(format!("{APP}: --select requires at least one ID"));
            }
            Ok(DesktopCliAction::Select(args[1..].to_vec()))
        }
        "--next-background" => Ok(DesktopCliAction::NextBackground),
        other => Ok(DesktopCliAction::Unknown(other.to_string())),
    }
}

fn send_ipc_command(sock: &Path, cmd: &str, timeout: Duration, print_reply: bool) -> i32 {
    match ipc::ask(sock, cmd, timeout) {
        ipc::AskResult::Reply(r) => {
            if r.starts_with("error:") || r.starts_with("ERR") {
                eprintln!("{APP}: {r}");
                1
            } else {
                if print_reply && !r.is_empty() {
                    println!("{r}");
                }
                0
            }
        }
        ipc::AskResult::NoServer => {
            eprintln!("{APP}: not running");
            1
        }
        ipc::AskResult::NoReply => {
            eprintln!("{APP}: daemon did not reply in time");
            1
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let action = match parse_desktop_cli(&args) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    let keys = key_table();
    let sock = socket_path();

    match action {
        DesktopCliAction::Help => {
            println!(
                "usage: nfua-desktop-rs [--daemon | --standalone | --personalize | --preview-screensaver | --status | --get K | --set K=V | --keys [--json] | --reload | --refresh | --restart [--force] | --import-xfdesktop | --toggle-icons | --icons on|off|toggle | --set-wallpaper FILE [--style S] | --color '#rrggbb' | --arrange [name|size|type|date] | --select ID... | --next-background | --quit [--force]]"
            );
            std::process::exit(0);
        }
        DesktopCliAction::Hooks => {
            let mut out = io::stdout();
            let mut err = io::stderr();
            let rc = cli::run_hooks(
                &args,
                APP,
                &keys,
                Some(&sock),
                &config_path(),
                true,
                || {
                    let mut m = Map::new();
                    m.insert("items".into(), json!([]));
                    m.insert("item_count".into(), json!(0));
                    m.insert("socket".into(), json!(sock.to_string_lossy()));
                    m
                },
                || ipc::lock_pid_at(&lock_path()),
                &mut out,
                &mut err,
            )
            .unwrap_or(2);
            std::process::exit(rc);
        }
        DesktopCliAction::Daemon => std::process::exit(run_daemon(false)),
        DesktopCliAction::Standalone => std::process::exit(run_daemon(true)),
        DesktopCliAction::Personalize => {
            std::process::exit(personalize::run_personalize_standalone(None))
        }
        DesktopCliAction::PersonalizeShot(path) => {
            std::process::exit(personalize::run_personalize_standalone(Some(&path)))
        }
        DesktopCliAction::PreviewScreensaver => {
            match ipc::ask(&sock, "PREVIEW-SCREENSAVER", Duration::from_secs(2)) {
                ipc::AskResult::Reply(r) if !r.starts_with("error:") && !r.starts_with("ERR") => {
                    std::process::exit(0);
                }
                ipc::AskResult::NoServer => {
                    std::process::exit(run_screensaver_standalone());
                }
                ipc::AskResult::Reply(r) => {
                    eprintln!("{APP}: {r}");
                    std::process::exit(1);
                }
                ipc::AskResult::NoReply => {
                    eprintln!("{APP}: daemon did not reply in time");
                    std::process::exit(1);
                }
            }
        }
        DesktopCliAction::Quit { force } => {
            let cmd = if force { "quit force" } else { "quit" };
            std::process::exit(send_ipc_command(&sock, cmd, Duration::from_secs(3), false));
        }
        DesktopCliAction::Restart { force } => {
            let cmd = if force { "restart force" } else { "restart" };
            std::process::exit(send_ipc_command(&sock, cmd, Duration::from_secs(4), false));
        }
        DesktopCliAction::ImportXfdesktop => {
            std::process::exit(send_ipc_command(&sock, "import", Duration::from_secs(4), true));
        }
        DesktopCliAction::Reload => {
            std::process::exit(send_ipc_command(&sock, "reload", Duration::from_secs(3), false));
        }
        DesktopCliAction::Refresh => {
            std::process::exit(send_ipc_command(&sock, "refresh", Duration::from_secs(3), false));
        }
        DesktopCliAction::ToggleIcons => {
            std::process::exit(send_ipc_command(
                &sock,
                "icons toggle",
                Duration::from_secs(2),
                true,
            ));
        }
        DesktopCliAction::Icons(arg) => {
            std::process::exit(send_ipc_command(
                &sock,
                &format!("icons {arg}"),
                Duration::from_secs(2),
                true,
            ));
        }
        DesktopCliAction::SetWallpaper { file, style } => {
            let mut obj = Map::new();
            obj.insert("image".into(), json!(file));
            if let Some(s) = style {
                obj.insert("style".into(), json!(s));
            }
            let payload = Value::Object(obj).to_string();
            std::process::exit(send_ipc_command(
                &sock,
                &format!("wallpaper {payload}"),
                Duration::from_secs(4),
                false,
            ));
        }
        DesktopCliAction::Color(col) => {
            let payload = json!({"image": "", "color": col}).to_string();
            std::process::exit(send_ipc_command(
                &sock,
                &format!("wallpaper {payload}"),
                Duration::from_secs(4),
                false,
            ));
        }
        DesktopCliAction::Arrange(by) => {
            let msg = if by.is_empty() {
                "arrange".to_string()
            } else {
                format!("arrange {by}")
            };
            std::process::exit(send_ipc_command(&sock, &msg, Duration::from_secs(3), false));
        }
        DesktopCliAction::Select(ids) => {
            let payload = json!(&ids).to_string();
            std::process::exit(send_ipc_command(
                &sock,
                &format!("select {payload}"),
                Duration::from_secs(3),
                false,
            ));
        }
        DesktopCliAction::NextBackground => {
            std::process::exit(send_ipc_command(&sock, "nextbg", Duration::from_secs(3), false));
        }
        DesktopCliAction::Unknown(other) => {
            eprintln!("{APP}: unknown argument: {other}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
pub(crate) static I18N_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) struct LocaleTestGuard {
    prev_lang: Option<String>,
    prev_active: String,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl LocaleTestGuard {
    pub(crate) fn set(lang: &str) -> Self {
        let lock = I18N_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_lang = env::var("NFUA_LANG").ok();
        let prev_active = i18n::active_locale();
        env::set_var("NFUA_LANG", lang);
        let _ = i18n::set_active_locale(lang);
        Self {
            prev_lang,
            prev_active,
            _lock: lock,
        }
    }
}

#[cfg(test)]
impl Drop for LocaleTestGuard {
    fn drop(&mut self) {
        match &self.prev_lang {
            Some(v) => env::set_var("NFUA_LANG", v),
            None => env::remove_var("NFUA_LANG"),
        }
        let _ = i18n::set_active_locale(&self.prev_active);
    }
}

/// How a theme/glass reload should refresh `wallpaper-blur.shm` without re-decoding the
/// wallpaper JPEG from disk when the wallpaper itself did not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlassReloadAction {
    None,
    Disable,
    ReblurCachedSmall,
    ReblurCleanSurface,
    DecodeWallpaper,
}

fn plan_glass_reload(
    glass_enabled: bool,
    is_procedural: bool,
    need_wp_reload: bool,
    has_cached_small: bool,
    surface_has_clean_wallpaper: bool,
) -> GlassReloadAction {
    if !glass_enabled {
        return GlassReloadAction::Disable;
    }
    if is_procedural {
        return GlassReloadAction::None;
    }
    if need_wp_reload {
        return GlassReloadAction::DecodeWallpaper;
    }
    if has_cached_small {
        return GlassReloadAction::ReblurCachedSmall;
    }
    if surface_has_clean_wallpaper {
        return GlassReloadAction::ReblurCleanSurface;
    }
    GlassReloadAction::DecodeWallpaper
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_speed_key_parses_and_clamps() {
        let kt = key_table();
        for v in [0.25, 0.5, 1.0, 2.0] {
            assert!(kt.parse("wallpaper.live_speed", &json!(v)).is_ok(), "{v}");
        }
        assert!(kt.parse("wallpaper.live_speed", &json!(9.0)).is_err());
        for fps in [5, 20, 30, 60, 144, 160, 165, 240, 360, 500, 540, 1000, 1024, 1500, 2000] {
            assert!(kt.parse("wallpaper.live_fps", &json!(fps)).is_ok(), "{fps}");
        }
        for fps in [0, 4, 2001, 4000, 100_000] {
            assert!(kt.parse("wallpaper.live_fps", &json!(fps)).is_err(), "{fps}");
        }
        assert_eq!(MAX_LIVE_FPS, 2000);
        assert_eq!(clamp_live_fps(160), 160);
        assert_eq!(clamp_live_fps(360), 360);
        assert_eq!(clamp_live_fps(1024), 1024);
        assert_eq!(clamp_live_fps(2000), 2000);
        assert_eq!(clamp_live_fps(2001), 2000);
        assert_eq!(clamp_live_fps(1), MIN_LIVE_FPS);
        assert_eq!(clamp_live_fps(1_000_000), MAX_LIVE_FPS);
        assert_eq!(DEFAULT_LIVE_FPS, 60, "headless fallback default is 60 FPS");
        assert_eq!(sanitize_live_speed(0.5), 0.5);
        assert_eq!(sanitize_live_speed(2.0), 2.0);
        assert_eq!(sanitize_live_speed(0.0), 0.1);
        assert_eq!(sanitize_live_speed(100.0), 4.0);
        assert_eq!(sanitize_live_speed(f64::NAN), 1.0);
        assert_eq!(sanitize_live_speed(f64::INFINITY), 1.0);
    }

    #[test]
    fn partial_live_presents_never_suppress_expose() {
        let rects = vec![DirtyRect { x0: 0, y0: 0, x1: 10, y1: 10 }];
        // SHM partial uploads (strips only) must leave the Expose blit active.
        assert!(!live_pass_covers_expose(live_present_is_full(&LiveDirty::Band { y0: 0, y1: 40 }, true)));
        assert!(!live_pass_covers_expose(live_present_is_full(&LiveDirty::Rects(rects.clone()), true)));
        // Nothing presented at all.
        assert!(!live_pass_covers_expose(live_present_is_full(&LiveDirty::Rects(Vec::new()), true)));
        assert!(!live_pass_covers_expose(live_present_is_full(&LiveDirty::Rects(Vec::new()), false)));
        // Whole-screen uploads cover any Expose area.
        assert!(live_pass_covers_expose(live_present_is_full(&LiveDirty::Full, true)));
        assert!(live_pass_covers_expose(live_present_is_full(&LiveDirty::Full, false)));
        assert!(live_pass_covers_expose(live_present_is_full(&LiveDirty::Band { y0: 0, y1: 40 }, false)));
        assert!(live_pass_covers_expose(live_present_is_full(&LiveDirty::Rects(rects), false)));
    }

    /// A pacer on a monitor with the given exact period, as `VBlankPacer::init` builds it.
    fn test_pacer(period_ns: u64) -> VBlankPacer {
        let mut p = VBlankPacer {
            supported: true,
            monitor_hz: 0,
            period_ns: 0,
            randr_period_ns: Some(period_ns),
            measured: display_hz::MeasuredPeriod::default(),
            last_div: None,
            serial: 0,
            last_msc: 0,
            armed: false,
            armed_at: Instant::now(),
            armed_interval: Duration::ZERO,
            due: false,
            due_at: None,
            phase_offset: Duration::ZERO,
            active_now: false,
            confirmed_events: 0,
            consecutive_timeouts: 0,
        };
        p.apply_period(Some(period_ns));
        p
    }

    #[test]
    fn primary_monitor_period_accepts_any_sane_rate() {
        // Everything from 24 Hz up to the 100 kHz sanity bound paces; slower or corrupt modes do not.
        for p in [41_666_667u64, 16_666_667, 6_944_444, 1_851_852, 976_563, 500_000, 250_000, 10_000] {
            assert_eq!(sane_monitor_period(Some(p)), Some(p), "{p} ns");
        }
        assert_eq!(sane_monitor_period(Some(50_000_000)), None, "20 Hz");
        assert_eq!(sane_monitor_period(Some(9_999)), None, "above 100 kHz");
        assert_eq!(sane_monitor_period(None), None);
        // The mode period honours DoubleScan / Interlace like `xrandr`.
        let mode = |dot: u32, h: u16, v: u16, f: u32| x11rb::protocol::randr::ModeInfo {
            dot_clock: dot,
            htotal: h,
            vtotal: v,
            mode_flags: f.into(),
            ..Default::default()
        };
        let ds = u32::from(x11rb::protocol::randr::ModeFlag::DOUBLE_SCAN);
        let il = u32::from(x11rb::protocol::randr::ModeFlag::INTERLACE);
        assert_eq!(sane_monitor_period(display_hz::mode_period_ns(&mode(2_304_000_000, 2000, 1125, 0))), Some(976_563));
        assert_eq!(sane_monitor_period(display_hz::mode_period_ns(&mode(25_175_000, 800, 525, ds))), Some(33_366_435));
        assert_eq!(sane_monitor_period(display_hz::mode_period_ns(&mode(74_250_000, 2200, 1125, il))), Some(16_666_667));
        let src = include_str!("lib.rs");
        let body = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        assert!(!body.contains("(24..=MAX_LIVE_FPS).contains(&hz)"), "no product ceiling on detection");
    }

    #[test]
    fn vblank_divisor_never_exceeds_cap_and_is_minimal() {
        for hz in [24u64, 60, 144, 160, 240, 500, 540, 1000, 1024, 2000, 4000, 8000, 100_000] {
            for cap in [1u64, 5, 30, 60, 144, 240, 500, 1000, 1024, 2000, 4000, 100_000] {
                let d = vblank_divisor(hz, cap);
                assert!(hz <= cap * d, "{hz} Hz cap {cap}: ÷{d} exceeds the cap");
                assert!(d == 1 || hz > cap * (d - 1), "{hz} Hz cap {cap}: ÷{d} is not minimal");
            }
        }
        assert_eq!(vblank_divisor(1024, 500), 3);
        assert_eq!(vblank_divisor(4000, 240), 17);
        assert_eq!(vblank_divisor(144, 60), 3, "a 60 cap on 144 Hz runs VBlank-locked at 48 FPS");
        assert_eq!(vblank_divisor(144, 144), 1);
        assert_eq!(vblank_divisor(144, 2000), 1, "a cap above the monitor rate locks to every refresh");
        assert_eq!(vblank_divisor(2000, 144), 14);
        assert_eq!(vblank_divisor(0, 60), 1);
    }

    #[test]
    fn vblank_divisor_hysteresis_holds_against_adaptive_jitter() {
        // 341 <-> 342 FPS on 1024 Hz stays on ÷3 (341.33 FPS) instead of flipping to ÷4.
        let mut prev = None;
        let mut seen = Vec::new();
        for fps in [342u64, 341, 342, 341, 340, 342] {
            let d = vblank_divisor_hysteresis(1024, fps, 1024, prev);
            seen.push(d);
            prev = Some(d);
        }
        assert_eq!(seen, [3, 3, 3, 3, 3, 3]);
        // A real drop (> 5 %) moves on.
        assert_eq!(vblank_divisor_hysteresis(1024, 300, 1024, Some(3)), 4);
        // Never above the user's / drag cap: 140 on 144 Hz leaves ÷1 for ÷2 at once.
        assert_eq!(vblank_divisor_hysteresis(144, 140, 140, Some(1)), 2);
        assert_eq!(vblank_divisor_hysteresis(144, 60, 60, None), 3);
        assert_eq!(vblank_divisor_hysteresis(144, 144, 144, Some(3)), 1, "far from the old rate");
    }

    #[test]
    fn vblank_pacer_paces_exact_periods_at_any_rate() {
        // 144 Hz with a 60 cap: ÷3, 48 FPS VBlank-locked, and STATUS reports 48.
        let mut p = test_pacer(6_944_444);
        assert_eq!(p.monitor_hz, 144);
        assert_eq!(p.divisor_for(60, 60), Some(3));
        assert_eq!(p.interval_for(3), Duration::from_nanos(20_833_332));
        assert_eq!(live_paced_fps(60, Some(p.interval_for(3))), 48.0);
        assert_eq!(p.divisor_for(2000, 2000), Some(1), "cap >= monitor rate locks to every refresh");
        assert_eq!(live_paced_fps(144, Some(p.interval_for(1))), 144.0);
        // 1024 Hz: exact 976 563 ns refreshes, cap 500 -> ÷3.
        let mut p = test_pacer(976_563);
        assert_eq!(p.monitor_hz, 1024);
        assert_eq!(p.divisor_for(500, 500), Some(3));
        assert_eq!(p.interval_for(3), Duration::from_nanos(2_929_689));
        // 4000 Hz with the 2000 cap.
        let mut p = test_pacer(250_000);
        assert_eq!(p.monitor_hz, 4000);
        assert_eq!(p.divisor_for(2000, 2000), Some(2));
        assert_eq!(p.interval_for(2), Duration::from_micros(500));
        // Software timer: no divisor, the paced rate is the cap itself.
        p.supported = false;
        assert_eq!(p.divisor_for(60, 60), None);
        assert_eq!(live_paced_fps(60, None), 60.0);
        // Timeout is bounded by the armed interval, never below 12 ms nor above 80 ms.
        assert_eq!(vblank_timeout_limit(Duration::from_micros(250)), Duration::from_micros(12_500));
        assert_eq!(vblank_timeout_limit(Duration::from_millis(50)), Duration::from_millis(80));
    }

    #[test]
    fn vblank_pacer_follows_measured_vblanks_when_randr_is_wrong() {
        // RandR says 1024 Hz but the vblanks arrive every 500 µs (a wrapped 32-bit pixel clock).
        let mut p = test_pacer(976_563);
        p.last_div = Some(2);
        for i in 0..20u64 {
            p.note_vblank(1_000_000 + i * 500, 100 + i);
        }
        assert_eq!(p.period_ns, 500_000);
        assert_eq!(p.monitor_hz, 2000);
        assert_eq!(p.last_div, Some(2), "divisor history survives a period correction");
        // A matching RandR period stays authoritative (µs-quantised timestamps jitter by < 1 %).
        let mut p = test_pacer(976_563);
        for i in 0..40u64 {
            p.note_vblank(5_000_000 + (i * 976_563) / 1000, 7 + i);
        }
        assert_eq!(p.period_ns, 976_563);
        assert_eq!(p.monitor_hz, 1024);
        // Divided frames (÷3) still measure the single-refresh period.
        let mut p = test_pacer(6_944_444);
        for i in 0..20u64 {
            p.note_vblank(9_000_000 + i * 3 * 4_167, 50 + 3 * i); // a 240 Hz panel RandR calls 144
        }
        assert_eq!(p.monitor_hz, 240);
    }

    #[test]
    fn vblank_notify_target_keeps_late_frames_on_the_divisor_grid() {
        // Present's rule for a target that already passed with divisor > 0: the next MSC after
        // `current` with `msc % divisor == remainder`.
        let server = |current: u64, target: u64, div: u64, rem: u64| -> u64 {
            if target > current {
                target
            } else {
                let mut m = current - current % div + rem;
                if m <= current {
                    m += div;
                }
                m
            }
        };
        for last in [1u64, 7, 1000, 1 << 40] {
            for div in [1u64, 2, 3, 14, 17] {
                let (target, d, rem) = vblank_notify_target(last, div);
                assert_eq!((target, d), (last + div, div));
                assert_eq!(rem, target % div);
                // On time or up to several refreshes late: always a whole number of frames later.
                for late in 0..(3 * div + 2) {
                    let m = server(target + late, target, d, rem);
                    assert!(m > last && (m - last) % div == 0, "last {last} ÷{div} late {late}: msc {m}");
                }
            }
        }
        assert_eq!(vblank_notify_target(5, 0), (6, 1, 0), "÷0 is treated as ÷1");
    }

    #[test]
    fn vblank_phase_offset_is_bounded_by_the_period() {
        assert_eq!(default_vblank_phase_offset(60, None), Duration::from_millis(11));
        assert_eq!(default_vblank_phase_offset(75, None), Duration::from_nanos(8_800_000));
        assert_eq!(default_vblank_phase_offset(76, None), Duration::ZERO);
        for hz in [144u64, 1024, 2000, 4000] {
            assert_eq!(default_vblank_phase_offset(hz, None), Duration::ZERO, "{hz} Hz");
        }
        assert_eq!(default_vblank_phase_offset(60, Some("5")), Duration::from_millis(5));
        assert_eq!(default_vblank_phase_offset(60, Some(" 0.25 ")), Duration::from_micros(250));
        for hz in [60u64, 144, 1024, 2000, 4000] {
            let period = fps_interval(hz);
            let off = default_vblank_phase_offset(hz, Some("5"));
            assert!(off < period, "{hz} Hz: {off:?} not inside one {period:?} refresh");
        }
        assert_eq!(default_vblank_phase_offset(60, Some("-1")), Duration::from_millis(11), "negative ignored");
        assert_eq!(default_vblank_phase_offset(60, Some("NaN")), Duration::from_millis(11));
        assert_eq!(default_vblank_phase_offset(60, Some("soon")), Duration::from_millis(11));
    }

    #[test]
    fn phase_clock_does_not_drift_at_4000_hz() {
        let mut c = PhaseClock { acc: 900.0 };
        for _ in 0..4000 {
            c.advance(1.0 / 4000.0, 0.1);
        }
        assert!((c.acc - 900.045).abs() < 1e-9, "phase {}", c.acc);
        // The f32 accumulator it replaces froze here.
        let mut f = 900.0f32;
        for _ in 0..4000 {
            f = (f + (1.0f32 / 4000.0) * 0.45 * 0.1) % 1000.0;
        }
        assert_eq!(f, 900.0, "f32 would freeze at 4000 Hz speed 0.1");
        // Wraps at 1000 like before, never negative.
        let mut c = PhaseClock { acc: 999.9 };
        let ph = c.advance(1.0, 1.0);
        assert!((f64::from(ph) - 0.35).abs() < 1e-4, "{ph}");
        assert!((0.0..1000.0).contains(&c.nudge(-2.0)));
        assert_eq!(PhaseClock::default().get(), 0.0);
        // Every animation path advances the shared f64 clock.
        let src = include_str!("lib.rs");
        let body = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        assert!(!body.contains("% 1000.0"), "no f32 phase accumulation left");
        assert!(body.contains("phase: &'a mut PhaseClock"));
    }

    #[test]
    fn refresh_rate_is_reread_on_every_randr_change() {
        let src = include_str!("lib.rs");
        let body = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let block = &body[body.find("        if need_screen_resize {").expect("resize block")..];
        let refresh = block.find("vblank.refresh_hz()").expect("refresh_hz in the resize block");
        let size = block.find("new_w != scr_w").expect("size check");
        assert!(refresh < size, "the refresh rate must be re-read before (not only on) a size change");
    }

    #[test]
    fn open_context_menu_ticks_live_wallpaper_at_its_frame_rate() {
        let iv = |scene: &LiveScene, fps| menu_live_tick_interval(scene, false, fps, None);
        assert_eq!(iv(&LiveScene::Polyhedra, 60), Some(Duration::from_nanos(16_666_667)));
        assert_eq!(iv(&LiveScene::AuroraSilk, 30), Some(Duration::from_nanos(33_333_333)));
        assert_eq!(iv(&LiveScene::Starfield, 1024), Some(Duration::from_nanos(976_563)), "no 240 FPS ceiling");
        assert_eq!(iv(&LiveScene::Starfield, 2000), Some(Duration::from_nanos(500_000)));
        assert_eq!(iv(&LiveScene::Starfield, 4000), Some(Duration::from_nanos(250_000)));
        assert_eq!(iv(&LiveScene::Starfield, 0), Some(Duration::from_secs(1)));
        for scene in [LiveScene::MidnightRain, LiveScene::SakuraNight, LiveScene::TwilightComets] {
            assert_eq!(iv(&scene, 60), Some(Duration::from_nanos(16_666_667)), "{scene:?} animates behind menus");
        }
        // The hue shift ticks with the frame rate, never faster than its band gap.
        assert_eq!(iv(&LiveScene::HueShift, 60), Some(Duration::from_nanos(16_666_667)));
        assert_eq!(iv(&LiveScene::HueShift, 2000), Some(hue_pace::BAND_GAP));
        // VBlank-locked main loop: the menu ticks at the same divided refresh interval.
        let locked = Duration::from_nanos(20_833_332); // 144 Hz ÷ 3
        assert_eq!(menu_live_tick_interval(&LiveScene::Polyhedra, false, 60, Some(locked)), Some(locked));
        // Nothing to animate: the menu does not tick at all.
        assert_eq!(iv(&LiveScene::Off, 60), None);
        assert_eq!(iv(&LiveScene::Video(PathBuf::from("/tmp/loop.mp4")), 60), None);
        assert_eq!(menu_live_tick_interval(&LiveScene::Polyhedra, true, 60, None), None, "paused stays paused");

        // Both desktop menus (right click and the Menu key) go through the ticking popup.
        let src = include_str!("lib.rs");
        let body = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        assert_eq!(body.matches("show_desktop_menu!(").count(), 2);
        assert!(!body.contains("context_menu::show_context_menu_with_expose("));
        assert!(body.contains("context_menu::show_popup_with_tick_interval("));
    }

    #[test]
    fn live_mode_key_accepts_every_scene_and_the_legacy_starfield() {
        let kt = key_table();
        for (val, scene) in [
            ("aurora-silk", LiveScene::AuroraSilk),
            ("polyhedra", LiveScene::Polyhedra),
            ("midnight-rain", LiveScene::MidnightRain),
            ("sakura-night", LiveScene::SakuraNight),
            ("twilight-comets", LiveScene::TwilightComets),
            ("starfield", LiveScene::Starfield),
        ] {
            let v = kt.parse("wallpaper.live", &json!(val)).unwrap_or_else(|e| panic!("{val}: {e}"));
            let parsed = LiveScene::parse(v.as_str().unwrap(), "off");
            assert_eq!(parsed, scene, "{val}");
            assert!(parsed.is_procedural() && parsed.label() == val, "{val}");
        }
        assert!(!LiveScene::parse("hue-shift", "off").is_procedural());
        assert!(!LiveScene::parse("video:/tmp/loop.mp4", "off").is_procedural());
        // One handle renders every procedural scene; the theme reaches all of them.
        let mut engines = LiveEngines::new();
        engines.set_color(LiveColor::Accent, [200, 40, 90]);
        let (w, h) = (96u32, 54u32);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for scene in [LiveScene::MidnightRain, LiveScene::SakuraNight, LiveScene::TwilightComets, LiveScene::AuroraSilk] {
            buf.fill(0);
            assert!(engines.render_bgra(&scene, &mut buf, w, h, 3.0), "{scene:?}");
            assert!(buf.as_chunks::<4>().0.iter().all(|p| p[3] == 255), "{scene:?} paints every pixel");
        }
        assert!(!engines.render_bgra(&LiveScene::Off, &mut buf, w, h, 3.0));
    }

    #[test]
    fn live_color_key_parses_validates_and_defaults() {
        let kt = key_table();
        let spec = kt.get("wallpaper.live_color").expect("key registered");
        assert_eq!(spec.default_value(), json!("default"));
        for c in LiveColor::ALL {
            // Every theme the engines know is accepted, and the parsed value maps back to it.
            let v = kt.parse("wallpaper.live_color", &json!(c.key())).unwrap_or_else(|e| panic!("{}: {e}", c.key()));
            assert_eq!(LiveColor::parse(v.as_str().unwrap()), c);
        }
        for bad in ["rainbow", "hue-shifting", "", "#ff0000"] {
            assert!(kt.parse("wallpaper.live_color", &json!(bad)).is_err(), "{bad}");
        }
        assert_eq!(LiveColor::parse(spec.default_value().as_str().unwrap()), LiveColor::Default);
        // Anything a hand-edited config holds that the key table would refuse renders as Default.
        assert_eq!(LiveColor::parse("rainbow"), LiveColor::Default);
    }

    #[test]
    fn popup_menus_never_pause_the_live_wallpaper_as_covering() {
        // The desktop's own context menu is an override-redirect popup.
        assert!(!may_cover_desktop(true, true));
        assert!(!may_cover_desktop(false, false), "unmapped windows cover nothing");
        assert!(may_cover_desktop(true, false), "managed windows still count");
    }

    pub(crate) fn make_test_desktop_state(dir: &Path) -> DesktopState {
        let mut cfg = load_config();
        cfg.desktop_dir = dir.to_path_buf();
        let store = LayoutStore::load(&dir.join("positions.json"));
        let layout = store.layout("test-key", 16, 10);
        DesktopState {
            cfg,
            scale: 2.0,
            area: RectF {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1040.0,
            },
            cw: 100.0,
            ch: 100.0,
            icon_top: 8.0,
            items: Vec::new(),
            by_id: HashMap::new(),
            layout,
            store,
            selected: HashSet::new(),
            current: None,
            anchor: None,
            hover: None,
            drop_hot: None,
            kbd_focus: false,
            window_active: true,
            cut_paths: HashSet::new(),
            rename: None,
            lasso: None,
            lasso_base: HashSet::new(),
            drag: None,
            last_click: None,
            pending_slow_rename: None,
            typed: String::new(),
            typed_at: Instant::now(),
            undo_arrange: None,
            undo: DesktopUndoStack::default(),
            menu_custom: menu_order::MenuCustomization::default(),
            arranged_by: None,
            explorer_icons: None,
            folder_style: "classic".into(),
            trash_full: false,
            slideshow: SlideshowState::default(),
            label_cache: HashMap::new(),
            label_scratch: LabelRasterScratch::new(),
            image_thumb_sizes: HashMap::new(),
        }
    }

    fn top_labels(items: &[MenuItem]) -> Vec<String> {
        items
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => {
                    Some(label.clone())
                }
                MenuItem::Separator => None,
            })
            .collect()
    }

    #[test]
    fn test_desktop_bg_menu_has_undo_redo_arrange_and_gpu_driver_settings() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-menu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut st = make_test_desktop_state(&dir);
        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, false);
        let labels = top_labels(&menu);
        for req in [
            "View",
            "Sort by",
            "Refresh",
            "Paste",
            "Paste shortcut",
            "Undo",
            "Redo",
            "Open in Terminal",
            "Arrange this menu...",
            "Graphics Driver Settings",
            "GPU Tuning",
            "New",
            "Display settings",
            "Personalize",
        ] {
            assert!(
                labels.iter().any(|l| l == req),
                "desktop background menu missing '{req}': {labels:?}"
            );
        }

        // Empty stack -> Undo and Redo MUST be disabled
        for it in &menu {
            if let MenuItem::Action { id, enabled, .. } = it {
                if id == "undo" || id == "redo" {
                    assert!(!enabled, "'{id}' should be disabled when stack is empty");
                }
            }
        }

        // With a Delete action on stack -> "Undo Delete" enabled!
        st.undo.push(DesktopUndoAction::Delete { items: Vec::new() });
        let menu2 = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, false, false);
        let labels2 = top_labels(&menu2);
        assert!(labels2.iter().any(|l| l == "Undo Delete"), "expected 'Undo Delete': {labels2:?}");
        assert!(
            !labels2.iter().any(|l| l == "Graphics Driver Settings"),
            "driver settings entry should be omitted when its tool is absent"
        );
        let p_gpu2 = labels2.iter().position(|l| l == "GPU Tuning").unwrap_or_else(|| {
            panic!("GPU Tuning must stay in the menu without a vendor driver tool: {labels2:?}")
        });
        let p_disp2 = labels2.iter().position(|l| l == "Display settings").unwrap();
        assert!(p_gpu2 < p_disp2, "GPU Tuning should sit above Display settings: {labels2:?}");
        for it in &menu2 {
            if let MenuItem::Action { id, enabled, .. } = it {
                if id == "undo" {
                    assert!(*enabled, "'undo' should be enabled when undo stack is non-empty");
                }
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wide_image_thumb_hit_test_uses_the_drawn_thumbnail_box() {
        let dir = std::env::temp_dir().join(format!("nfua-desktop-thumb-hit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("shot.png"), b"not decoded in this test").unwrap();
        let mut st = make_test_desktop_state(&dir);
        st.cfg.show_icons = true;
        // 200% desktop: 76 lpx (152 px) cells, 48 lpx (96 px) icons.
        (st.cw, st.ch, st.icon_top) = (76.0, 101.0, 3.5);
        st.cfg.icon_size = 48;
        st.rescan();
        let id = st.items.iter().find(|it| it.label.starts_with("shot")).expect("shot item").id.clone();
        let c = st.cell_rect(&id, None);
        let cx = c.x + st.cw / 2.0;
        let icon_bottom = c.y + st.icon_top + 48.0;

        // Square icon (no thumbnail drawn yet): the far left of the cell is empty desktop.
        assert!(!st.item_contains(&id, false, c.x + 4.0, icon_bottom - 10.0, None));
        assert!(st.item_contains(&id, false, cx, c.y + st.icon_top + 2.0, None));

        // A drawn 140x79 px (70x39.5 lpx) preview: bottom-aligned, centered, full width hits.
        st.image_thumb_sizes.insert(id.clone(), (70.0, 39.5));
        assert!(st.item_contains(&id, false, cx - 34.0, icon_bottom - 10.0, None), "left edge of the wide thumb");
        assert!(st.item_contains(&id, false, cx + 34.0, icon_bottom - 38.0, None), "top-right of the thumb");
        assert!(
            !st.item_contains(&id, false, cx, c.y + st.icon_top + 2.0, None),
            "empty band above a 16:9 thumb stays desktop"
        );
        assert!(!st.item_contains(&id, false, c.x + 0.5, icon_bottom - 10.0, None), "cell gutter");

        // Portrait 54x96 px (27x48 lpx): full height hits, the sides don't.
        st.image_thumb_sizes.insert(id.clone(), (27.0, 48.0));
        assert!(st.item_contains(&id, false, cx, c.y + st.icon_top + 1.0, None));
        assert!(!st.item_contains(&id, false, cx - 20.0, icon_bottom - 10.0, None));
        let _ = fs::remove_dir_all(&dir);
    }

    fn action_index(items: &[MenuItem], want: &str) -> Option<usize> {
        items
            .iter()
            .position(|it| matches!(it, MenuItem::Action { id, .. } if id == want))
    }

    #[test]
    fn test_desktop_bg_menu_gpu_tuning_with_and_without_driver_tool() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-gputune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let st = make_test_desktop_state(&dir);

        // With the vendor driver tool: GPU Tuning sits right after it in one block.
        let with_tool = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, false);
        let p_drv = action_index(&with_tool, "gpu_driver_settings").expect("driver tool entry");
        let p_gpu = action_index(&with_tool, "gpu_tuning").expect("GPU Tuning with driver tool");
        assert_eq!(p_gpu, p_drv + 1, "GPU Tuning must follow Graphics Driver Settings");
        assert!(matches!(with_tool[p_drv - 1], MenuItem::Separator));
        assert!(matches!(with_tool[p_gpu + 1], MenuItem::Separator));

        // Without it (other GPU vendors): GPU Tuning keeps its own separator block.
        let no_tool = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, false, false);
        assert!(action_index(&no_tool, "gpu_driver_settings").is_none());
        let p_gpu = action_index(&no_tool, "gpu_tuning").expect("GPU Tuning without driver tool");
        assert!(matches!(no_tool[p_gpu - 1], MenuItem::Separator));
        assert!(matches!(no_tool[p_gpu + 1], MenuItem::Separator));
        assert!(p_gpu < action_index(&no_tool, "display").unwrap());

        for menu in [&with_tool, &no_tool] {
            let MenuItem::Action { label, icon, enabled, .. } = &menu[action_index(menu, "gpu_tuning").unwrap()]
            else {
                unreachable!()
            };
            assert_eq!(label, "GPU Tuning");
            assert!(*enabled, "GPU Tuning must always be clickable");
            let ic = icon.as_deref().expect("GPU Tuning must have an icon");
            assert!(ic.starts_with("tinted:#"), "GPU Tuning icon must be accent-tinted: {ic}");
            assert!(IconLoader::new().load(ic, 32).is_some(), "GPU Tuning icon must decode");
        }

        // Dispatch: opens the Settings GPU Tuning page.
        assert_eq!(GPU_TUNING_LAUNCH.0, "nfua-settings");
        assert_eq!(GPU_TUNING_LAUNCH.1, &["--page", "gpu-tuning"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_menu_arranger_persistence_reorder_and_hide() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-arranger-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");

        let mut custom = menu_order::MenuCustomization::default();
        custom.set_surface(
            "desktop",
            vec![
                "Personalize".into(),
                "Display settings".into(),
                "---".into(),
                "Refresh".into(),
                "View".into(),
            ],
            vec!["Paste shortcut".into(), "Arrange this menu...".into()],
        );
        custom.save_to(&cfg_file).unwrap();
        assert!(dir.join("menu_order.json").is_file());

        let mut st = make_test_desktop_state(&dir);
        st.menu_custom = menu_order::MenuCustomization::load_from(&cfg_file);

        let arranged = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, false);
        let labels = top_labels(&arranged);
        let p_pers = labels.iter().position(|l| l == "Personalize").unwrap();
        let p_disp = labels.iter().position(|l| l == "Display settings").unwrap();
        let p_ref = labels.iter().position(|l| l == "Refresh").unwrap();
        let p_view = labels.iter().position(|l| l == "View").unwrap();
        assert!(
            p_pers < p_disp && p_disp < p_ref && p_ref < p_view,
            "desktop custom order not applied: {labels:?}"
        );
        assert!(!labels.iter().any(|l| l == "Paste shortcut"), "hidden item leaked: {labels:?}");
        assert!(
            !labels.iter().any(|l| l == "Arrange this menu..."),
            "hidden arrange tool leaked without Shift: {labels:?}"
        );

        // Shift+right-click (show_tools = true) MUST reveal "Arrange this menu..."
        let shifted = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, true);
        assert!(
            top_labels(&shifted).iter().any(|l| l == "Arrange this menu..."),
            "Shift+right-click failed to show 'Arrange this menu...'"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_menu_icon_parity_and_no_live_wallpaper_clutter() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-icons-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let st = make_test_desktop_state(&dir);
        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, false);
        let labels = top_labels(&menu);

        // No raw Live Wallpaper top-level clutter (belongs inside Personalize!)
        assert!(
            !labels.iter().any(|l| l == "Live Wallpaper"),
            "top-level Live Wallpaper clutter should be removed: {labels:?}"
        );

        // Exact icon parity checks
        let mut loader = IconLoader::new();
        let mut saw_terminal = false;
        let mut saw_display = false;
        let mut saw_personalize = false;
        for it in &menu {
            if let MenuItem::Action { id, icon, shortcut, .. } = it {
                match id.as_str() {
                    "refresh" => {
                        assert!(shortcut.is_none(), "Refresh should not display F5 shortcut");
                    }
                    "terminal" => {
                        saw_terminal = true;
                        assert!(
                            icon.is_none(),
                            "Open in Terminal must NOT carry a stray icon, got: {icon:?}"
                        );
                    }
                    "display" => {
                        saw_display = true;
                        let ic = icon.as_deref().expect("Display settings must have an icon");
                        assert!(
                            ic.starts_with("tinted:#"),
                            "Display settings icon must be accent-tinted, got: {ic}"
                        );
                        let pix = loader
                            .load(ic, 32)
                            .expect("Display settings tinted SVG must decode cleanly");
                        let has_colored = pix
                            .rgba
                            .as_chunks::<4>().0.iter()
                            .any(|px| px[3] > 64 && (px[0] > 0 || px[1] > 0 || px[2] > 0));
                        assert!(
                            has_colored,
                            "Display settings icon must have visible accent pixels (not black)"
                        );
                    }
                    "personalize" => {
                        saw_personalize = true;
                        let ic = icon.as_deref().expect("Personalize must have an icon");
                        assert!(
                            ic.starts_with("tinted:#"),
                            "Personalize icon must be accent-tinted, got: {ic}"
                        );
                        let pix = loader
                            .load(ic, 32)
                            .expect("Personalize tinted SVG must decode cleanly");
                        let has_colored = pix
                            .rgba
                            .as_chunks::<4>().0.iter()
                            .any(|px| px[3] > 64 && (px[0] > 0 || px[1] > 0 || px[2] > 0));
                        assert!(
                            has_colored,
                            "Personalize icon must have visible accent pixels (not black)"
                        );
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_terminal && saw_display && saw_personalize);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cli_personalize_flag_and_settings_audit_keys() {
        assert_eq!(
            parse_desktop_cli(&["--personalize".into()]).unwrap(),
            DesktopCliAction::Personalize
        );
        assert_eq!(
            parse_desktop_cli(&["--personalize-shot".into(), "/tmp/p.png".into()]).unwrap(),
            DesktopCliAction::PersonalizeShot(PathBuf::from("/tmp/p.png"))
        );

        let kt = key_table();
        assert!(kt.parse("special.network", &json!(true)).is_ok());
        assert!(kt.parse("wallpaper.pause_on_covered", &json!(false)).is_ok());
        assert!(kt.parse("thumbnails", &json!(false)).is_ok());
        assert!(kt.parse("drop_text", &json!(false)).is_ok());

        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-net-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = load_config();
        cfg.desktop_dir = dir.clone();
        cfg.special_network = true;
        let items = scan_desktop_items(&cfg);
        assert!(
            items.iter().any(|it| it.id == "::network"),
            "special.network=true must expose ::network desktop item"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_item_menu_desktop_file_and_monochrome_icons() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-item-menu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let desk_file = dir.join("Notes App.desktop");
        fs::write(
            &desk_file,
            "[Desktop Entry]\nType=Application\nName=Notes App\nExec=nfua-notepad\nIcon=nfua-notepad\n",
        )
        .unwrap();

        let mut st = make_test_desktop_state(&dir);
        st.rescan();
        let it = st
            .items
            .iter()
            .find(|i| i.id == "Notes App.desktop")
            .expect(".desktop item must be scanned")
            .clone();
        st.selected.clear();
        st.selected.insert(it.id.clone());

        let menu = build_desktop_item_menu_opts(&st, &it, false, false, false);
        let labels = top_labels(&menu);
        for req in [
            "Open",
            "Open with",
            "Quick Look",
            "Edit with Notepad",
            "Actions",
            "Send to",
            "Rating",
            "Cut",
            "Copy",
            "Copy to",
            "Move to",
            "Duplicate",
            "Create link in...",
            "Create shortcut",
            "Delete",
            "Rename",
            "Edit this menu",
            "Arrange this menu...",
            "Copy as path",
            "Properties",
        ] {
            assert!(
                labels.iter().any(|l| l == req),
                ".desktop item menu missing '{req}': {labels:?}"
            );
        }

        // Verify exact shortcut discipline & crisp monochrome icons (NEVER black-on-dark!)
        let mut loader = IconLoader::new();
        for item in &menu {
            if let MenuItem::Action {
                id,
                shortcut,
                icon,
                danger,
                ..
            } = item
            {
                match id.as_str() {
                    "item_open" | "item_cut" | "item_copy" | "item_delete" | "item_rename"
                    | "item_props" | "item_copy_path" => {
                        assert!(
                            shortcut.is_none(),
                            "'{id}' must NOT show noisy shortcut clutter, got {shortcut:?}"
                        );
                    }
                    "item_quick_look" => {
                        assert_eq!(shortcut.as_deref(), Some("Ctrl+Space"));
                    }
                    "item_duplicate" => {
                        assert_eq!(shortcut.as_deref(), Some("Ctrl+D"));
                    }
                    _ => {}
                }
                if id == "item_delete" {
                    assert!(!danger, "Delete must use normal text color, NOT jarring red danger");
                }
                if matches!(
                    id.as_str(),
                    "item_quick_look" | "item_cut" | "item_copy" | "item_delete" | "item_rename"
                        | "item_props"
                ) {
                    let ic = icon.as_deref().unwrap_or("");
                    assert!(
                        ic.starts_with("tinted:#c8c8c8:"),
                        "dark mode monochrome glyph '{id}' must use #c8c8c8 tint, got: {ic}"
                    );
                    let pix = loader.load(ic, 32).expect("glyph SVG must decode cleanly");
                    let has_bright = pix
                        .rgba
                        .as_chunks::<4>().0.iter()
                        .any(|px| px[3] > 64 && px[0] >= 180 && px[1] >= 180 && px[2] >= 180);
                    assert!(
                        has_bright,
                        "dark mode monochrome glyph '{id}' must have crisp light-gray pixels"
                    );
                }
                if id == "item_edit_notepad" {
                    assert_eq!(icon.as_deref(), Some("nfua-notepad"));
                }
            }
        }

        // Light mode glyphs use #444444
        let menu_light = build_desktop_item_menu_opts(&st, &it, false, true, false);
        let cut_ic = menu_light
            .iter()
            .find_map(|m| match m {
                MenuItem::Action { id, icon, .. } if id == "item_cut" => icon.clone(),
                _ => None,
            })
            .unwrap();
        assert!(cut_ic.starts_with("tinted:#444444:"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_item_menu_variants_archive_iso_image_folder_and_specials() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-variants-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Projects")).unwrap();
        fs::write(dir.join("pack.tar.gz"), b"fake").unwrap();
        fs::write(dir.join("linux.iso"), b"fake").unwrap();
        fs::write(dir.join("photo.png"), b"fake").unwrap();

        let mut st = make_test_desktop_state(&dir);
        st.cfg.special_pc = true;
        st.cfg.special_trash = true;
        st.cfg.special_home = true;
        st.cfg.special_network = true;
        st.cfg.special_control_panel = true;
        st.rescan();

        // 1. Archive
        let arc = st.items.iter().find(|i| i.id == "pack.tar.gz").unwrap().clone();
        st.selected = [arc.id.clone()].into_iter().collect();
        let arc_labels = top_labels(&build_desktop_item_menu(&st, &arc, false));
        for req in ["Extract All...", "Extract here", "Extract to \"pack/\""] {
            assert!(arc_labels.iter().any(|l| l == req), "archive menu missing '{req}': {arc_labels:?}");
        }

        // 2. ISO
        let iso = st.items.iter().find(|i| i.id == "linux.iso").unwrap().clone();
        st.selected = [iso.id.clone()].into_iter().collect();
        let iso_labels = top_labels(&build_desktop_item_menu(&st, &iso, false));
        for req in ["Mount", "Write to USB...", "Quick Look", "Properties"] {
            assert!(iso_labels.iter().any(|l| l == req), "ISO menu missing '{req}': {iso_labels:?}");
        }

        // 3. Image
        let img = st.items.iter().find(|i| i.id == "photo.png").unwrap().clone();
        st.selected = [img.id.clone()].into_iter().collect();
        let img_labels = top_labels(&build_desktop_item_menu(&st, &img, false));
        assert!(img_labels.iter().any(|l| l == "Set as desktop background"));
        assert!(img_labels.iter().any(|l| l == "Edit with Paint"));
        assert!(!img_labels.iter().any(|l| l == "Edit with Notepad"));

        // 4. Folder
        let fld = st.items.iter().find(|i| i.id == "Projects").unwrap().clone();
        st.selected = [fld.id.clone()].into_iter().collect();
        let fld_labels = top_labels(&build_desktop_item_menu(&st, &fld, true));
        for req in ["Open", "Quick Look", "Actions", "Paste", "Copy to", "Move to", "Duplicate", "Properties"] {
            assert!(fld_labels.iter().any(|l| l == req), "folder menu missing '{req}': {fld_labels:?}");
        }
        assert!(!fld_labels.iter().any(|l| l == "Open with"));

        // 5. Special icons
        let pc = st.items.iter().find(|i| i.id == "::pc").unwrap().clone();
        let pc_labels = top_labels(&build_desktop_item_menu(&st, &pc, false));
        for req in [
            "Open",
            "Manage",
            "Map network drive...",
            "Disconnect network drive...",
            "Pin to Start",
            "Delete",
            "Properties",
        ] {
            assert!(pc_labels.iter().any(|l| l == req), "My PC menu missing '{req}': {pc_labels:?}");
        }

        let trash = st.items.iter().find(|i| i.id == "::trash").unwrap().clone();
        let trash_labels = top_labels(&build_desktop_item_menu(&st, &trash, false));
        assert_eq!(trash_labels, vec!["Open", "Empty Recycle Bin", "Properties"]);

        let home = st.items.iter().find(|i| i.id == "::home").unwrap().clone();
        let home_labels = top_labels(&build_desktop_item_menu(&st, &home, true));
        for req in ["Open", "Open in Terminal", "Paste", "Delete", "Properties"] {
            assert!(home_labels.iter().any(|l| l == req), "Home menu missing '{req}': {home_labels:?}");
        }

        let net = st.items.iter().find(|i| i.id == "::network").unwrap().clone();
        let net_labels = top_labels(&build_desktop_item_menu(&st, &net, false));
        for req in ["Open", "Map network drive...", "Delete", "Properties"] {
            assert!(net_labels.iter().any(|l| l == req), "Network menu missing '{req}': {net_labels:?}");
        }

        let cp = st.items.iter().find(|i| i.id == "::control_panel").unwrap().clone();
        let cp_labels = top_labels(&build_desktop_item_menu(&st, &cp, false));
        assert_eq!(cp_labels, vec!["Open", "Delete"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_duplicate_rating_copy_as_path_shortcut_edit_and_item_menu_arranger() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Duplicate + unique naming + DesktopUndoStack
        let src = dir.join("notes.txt");
        fs::write(&src, b"hello world").unwrap();
        let dup1 = item_ops::duplicate_path(&src).unwrap();
        assert_eq!(dup1.file_name().unwrap().to_str().unwrap(), "notes (copy).txt");
        let dup2 = item_ops::duplicate_path(&src).unwrap();
        assert_eq!(dup2.file_name().unwrap().to_str().unwrap(), "notes (copy 2).txt");

        let mut st = make_test_desktop_state(&dir);
        st.undo.push(DesktopUndoAction::Create { path: dup1.clone() });
        assert_eq!(st.undo.undo_label(), "Undo Create");

        // 2. Rating roundtrip (xattr / sidecar)
        item_ops::set_rating(&src, 4).unwrap();
        assert_eq!(item_ops::get_rating(&src), 4);
        item_ops::set_rating(&src, 0).unwrap();
        assert_eq!(item_ops::get_rating(&src), 0);

        // 3. Copy as path formatting
        let quoted = item_ops::format_copy_as_path(&[src.clone(), dup2.clone()]);
        assert_eq!(quoted, format!("\"{}\"\n\"{}\"", src.display(), dup2.display()));

        // 4. .desktop Shortcut Properties read/write roundtrip
        let dfile = dir.join("App.desktop");
        fs::write(
            &dfile,
            "[Desktop Entry]\nType=Application\nName=Old App\nExec=/usr/bin/old\nIcon=old-icon\nTerminal=false\n",
        )
        .unwrap();
        let mut flds = item_ops::read_desktop_entry_fields(&dfile).unwrap();
        assert_eq!(flds.name, "Old App");
        flds.name = "New App".into();
        flds.exec = "/usr/bin/new --flag".into();
        flds.path = "/tmp".into();
        flds.comment = "Fast tool".into();
        flds.terminal = true;
        item_ops::write_desktop_entry_fields(&dfile, &flds).unwrap();
        let flds2 = item_ops::read_desktop_entry_fields(&dfile).unwrap();
        assert_eq!(flds2, flds);

        // 5. Item menu arranger ordering + hiding + Shift reveal
        st.rescan();
        let it = st.items.iter().find(|i| i.id == "notes.txt").unwrap().clone();
        st.selected = [it.id.clone()].into_iter().collect();
        st.menu_custom.set_surface(
            "items",
            vec!["Properties".into(), "Duplicate".into(), "Open".into()],
            vec!["Create shortcut".into(), "Arrange this menu...".into()],
        );
        let arranged = build_desktop_item_menu_opts(&st, &it, false, false, false);
        let al = top_labels(&arranged);
        assert!(al.iter().position(|l| l == "Properties").unwrap() < al.iter().position(|l| l == "Duplicate").unwrap());
        assert!(al.iter().position(|l| l == "Duplicate").unwrap() < al.iter().position(|l| l == "Open").unwrap());
        assert!(!al.iter().any(|l| l == "Create shortcut"));
        assert!(!al.iter().any(|l| l == "Arrange this menu..."));
        let shifted = build_desktop_item_menu_opts(&st, &it, false, false, true);
        assert!(top_labels(&shifted).iter().any(|l| l == "Arrange this menu..."));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_my_pc_label_view_snapshots_and_overlay_sig_hardening() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-polish-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut st = make_test_desktop_state(&dir);
        st.cfg.special_pc = true;
        st.cfg.special_names.remove("pc");
        st.cfg.special_names.remove("::pc");
        st.rescan();
        let pc = st.items.iter().find(|i| i.id == "::pc").unwrap();
        assert_eq!(pc.label, "My PC");

        // View submenu exposes Save icon layout... + Restore icon layout
        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, false, false);
        let view_items = menu
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == "View" => Some(items),
                _ => None,
            })
            .expect("View submenu present");
        let vlabels = top_labels(view_items);
        assert!(vlabels.iter().any(|l| l == "Save icon layout..."));
        assert!(vlabels.iter().any(|l| l == "Restore icon layout"));

        // SparseOverlayCache::compute_static_sig reacts to label, area.w/h, label_lines, label_size_pt
        let s0 = SparseOverlayCache::compute_static_sig(&st);
        st.area.w += 40.0;
        let s_w = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s0, s_w, "sig must change on area.w change");

        st.area.h -= 48.0;
        let s_h = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_w, s_h, "sig must change on area.h change");

        st.cfg.label_lines = 3;
        let s_lines = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_h, s_lines, "sig must change on label_lines change");

        st.cfg.label_size_pt = 11.0;
        let s_pt = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_lines, s_pt, "sig must change on label_size_pt change");

        st.items[0].label = "Renamed Special".into();
        let s_lbl = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_pt, s_lbl, "sig must change on item label change");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cli_restart_quit_force_import_wallpaper_preserve_style_and_ipc_exit_code() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        assert_eq!(
            parse_desktop_cli(&s(&["--restart"])).unwrap(),
            DesktopCliAction::Restart { force: false }
        );
        assert_eq!(
            parse_desktop_cli(&s(&["--restart", "--force"])).unwrap(),
            DesktopCliAction::Restart { force: true }
        );
        assert_eq!(
            parse_desktop_cli(&s(&["--quit"])).unwrap(),
            DesktopCliAction::Quit { force: false }
        );
        assert_eq!(
            parse_desktop_cli(&s(&["--quit", "--force"])).unwrap(),
            DesktopCliAction::Quit { force: true }
        );
        assert_eq!(
            parse_desktop_cli(&s(&["--import-xfdesktop"])).unwrap(),
            DesktopCliAction::ImportXfdesktop
        );

        // --set-wallpaper without --style must leave style = None (preserve current style) and expand ~
        match parse_desktop_cli(&s(&["--set-wallpaper", "~/wall.png"])).unwrap() {
            DesktopCliAction::SetWallpaper { file, style } => {
                assert!(style.is_none(), "style must be None when --style is omitted");
                assert!(file.starts_with('/'), "tilde must be expanded to absolute path: {file}");
                assert!(file.ends_with("/wall.png"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        match parse_desktop_cli(&s(&["--set-wallpaper", "/tmp/w.jpg", "--style", "fit"])).unwrap() {
            DesktopCliAction::SetWallpaper { file, style } => {
                assert_eq!(style.as_deref(), Some("fit"));
                assert!(file.ends_with("/w.jpg"));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // send_ipc_command on missing socket must return exit code 1 (non-zero!)
        let missing = PathBuf::from(format!("/tmp/nfua-desktop-no-sock-{}.sock", std::process::id()));
        assert_eq!(send_ipc_command(&missing, "reload", Duration::from_millis(50), false), 1);
    }

    #[test]
    fn test_xfdesktop_import_shortcuts_templates_and_snapshot_rename_delete() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-p2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let desk = dir.join("Desktop");
        let xfce = dir.join("xfce");
        fs::create_dir_all(&desk).unwrap();
        fs::create_dir_all(&xfce).unwrap();

        // 1. xfdesktop icons.screen0.rc parsing & mapping
        let rc = format!(
            "[trash:/]\nrow=0\ncol=0\n\n[{}/report.txt]\nrow=3\ncol=2\n\n[{}]\nrow=1\ncol=0\n",
            desk.display(),
            dir.display()
        );
        fs::write(xfce.join("icons.screen0-1920x1080.rc"), rc).unwrap();
        let imported = layout::import_xfdesktop_from_dir(&xfce, &desk, &dir, Some(1920), Some(1080));
        assert_eq!(imported.get("::trash"), Some(&(0.0, 0.0)));
        assert_eq!(imported.get("::home"), Some(&(0.0, 1.0)));
        assert_eq!(imported.get("report.txt"), Some(&(2.0, 3.0)));

        // 2. New > Shortcut creates clean .desktop launcher for URL & local path
        let url_sc = create_desktop_shortcut(&desk, "https://example.org/docs", Some("Docs")).unwrap();
        assert_eq!(url_sc.file_name().unwrap().to_str().unwrap(), "Docs.desktop");
        let txt = fs::read_to_string(&url_sc).unwrap();
        assert!(txt.contains("Type=Link"));
        assert!(txt.contains("URL=https://example.org/docs"));

        let local_target = desk.join("notes.txt");
        fs::write(&local_target, "hi").unwrap();
        let file_sc = create_desktop_shortcut(&desk, &local_target.to_string_lossy(), None).unwrap();
        assert!(file_sc.to_string_lossy().ends_with(".desktop"));
        let ftxt = fs::read_to_string(&file_sc).unwrap();
        assert!(ftxt.contains("URL=file://"));

        // 3. New > menu includes Shortcut + Restore icon layout > More...
        let st = make_test_desktop_state(&desk);
        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, false, false);
        let new_items = menu
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == "New" => Some(items),
                _ => None,
            })
            .expect("New submenu");
        assert!(top_labels(new_items).iter().any(|l| l == "Shortcut"));
        let view_items = menu
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == "View" => Some(items),
                _ => None,
            })
            .expect("View submenu");
        let restore_items = view_items
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == "Restore icon layout" => Some(items),
                _ => None,
            })
            .expect("Restore icon layout submenu");
        assert!(top_labels(restore_items).iter().any(|l| l == "More..."));

        // 4. Snapshot rename & delete
        let mut pos = HashMap::new();
        pos.insert("::pc".to_string(), (0.0, 0.0));
        snapshots::take_snapshot(&dir, "16x10@76x101", 16, 10, &pos, "Auto", None).unwrap();
        let mut snaps = snapshots::list_snapshots(&dir);
        assert_eq!(snaps.len(), 1);
        assert!(snapshots::rename_snapshot(&mut snaps[0], "Work Setup"));
        assert!(snaps[0].path.to_string_lossy().ends_with("-named.json"));
        let snaps2 = snapshots::list_snapshots(&dir);
        assert_eq!(snaps2[0].name.as_deref(), Some("Work Setup"));
        assert!(snapshots::delete_snapshot(&snaps2[0]));
        assert!(snapshots::list_snapshots(&dir).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desktop_copy_job_argv_and_bg_wake_channel() {
        let dest = Path::new("/tmp/nfua-desktop-target");
        let srcs = vec![
            PathBuf::from("/mnt/share/movie.mkv"),
            PathBuf::from("/mnt/share/notes.txt"),
        ];

        let copy_argv = build_copy_job_argv(false, dest, &srcs);
        assert_eq!(
            copy_argv,
            vec![
                "--copy-job",
                "copy",
                "/tmp/nfua-desktop-target",
                "/mnt/share/movie.mkv",
                "/mnt/share/notes.txt",
            ]
        );

        let move_argv = build_copy_job_argv(true, dest, &srcs);
        assert_eq!(
            move_argv,
            vec![
                "--copy-job",
                "move",
                "/tmp/nfua-desktop-target",
                "/mnt/share/movie.mkv",
                "/mnt/share/notes.txt",
            ]
        );

        let wake = BgWakeChannel::new();
        assert!(wake.read_fd() >= 0);
        let handle = wake.handle();
        let t = std::thread::spawn(move || {
            handle.notify(BgJobDone {
                need_rescan: true,
                undo_creates: vec![PathBuf::from("/tmp/nfua-desktop-target/movie.mkv")],
                ..BgJobDone::default()
            });
        });
        t.join().unwrap();

        let mut pfd = libc::pollfd {
            fd: wake.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 200) };
        assert!(ready > 0 && (pfd.revents & libc::POLLIN) != 0);
        let drained = wake.drain();
        assert_eq!(drained.len(), 1);
        assert!(drained[0].need_rescan);
        assert_eq!(drained[0].undo_creates.len(), 1);
    }

    #[test]
    fn test_background_trash_reports_undo_and_empties_off_thread() {
        let root = env::temp_dir().join(format!("nfua-desk-bgtrash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim.txt");
        fs::write(&victim, b"x").unwrap();
        let wake = BgWakeChannel::new();
        let gone = victim.clone();
        spawn_bg_file_job(&wake.handle(), move || {
            fs::remove_file(&gone).unwrap();
            BgJobDone {
                need_rescan: true,
                undo_deletes: vec![(gone, PathBuf::from("t"), PathBuf::from("i"))],
                ..BgJobDone::default()
            }
        });
        wait_bg_file_jobs(Duration::from_secs(5));
        let done = wake.drain();
        assert_eq!(done.len(), 1);
        assert!(done[0].need_rescan && done[0].undo_deletes.len() == 1);
        assert!(!victim.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_menu_icon_tint_is_visible_for_extreme_accents() {
        for (accent, bg) in [
            ("#000000", (43, 43, 43)),
            ("#ffffff", (242, 242, 242)),
            ("not a colour", (43, 43, 43)),
        ] {
            let tint = theme::hex_to_rgb(&visible_menu_tint(accent, bg)).unwrap();
            assert!(theme::contrast_ratio_rgb(tint, bg) >= 3.5, "{accent} on {bg:?}");
        }
    }

    #[test]
    fn test_trash_confirm_prompt_formatting() {
        let _lg = LocaleTestGuard::set("en");
        let single = vec![PathBuf::from("/tmp/Desktop/New Text Document.txt")];
        assert_eq!(
            format_trash_confirm_body(&single),
            "Are you sure you want to move 'New Text Document.txt' to the Recycle Bin?"
        );
        let multi = vec![
            PathBuf::from("/tmp/Desktop/a.txt"),
            PathBuf::from("/tmp/Desktop/b.txt"),
            PathBuf::from("/tmp/Desktop/c.txt"),
        ];
        assert_eq!(
            format_trash_confirm_body(&multi),
            "Are you sure you want to move these 3 items to the Recycle Bin?"
        );
    }

    #[test]
    fn test_desktop_uk_i18n_menus_special_items_and_menu_order_persistence() {
        let _lg = LocaleTestGuard::set("uk");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-uk-i18n-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");

        let mut custom = menu_order::MenuCustomization::default();
        custom.set_surface(
            "desktop",
            vec!["Personalize".into(), "Display settings".into(), "Refresh".into(), "View".into()],
            vec!["Paste shortcut".into()],
        );
        custom.save_to(&cfg_file).unwrap();

        let mut st = make_test_desktop_state(&dir);
        st.cfg.special_pc = true;
        st.cfg.special_trash = true;
        st.cfg.special_network = true;
        st.cfg.special_control_panel = true;
        st.cfg.special_names.clear();
        st.menu_custom = menu_order::MenuCustomization::load_from(&cfg_file);
        st.rescan();

        assert_eq!(st.items.iter().find(|i| i.id == "::pc").unwrap().label, i18n::tr("My PC"));
        assert_eq!(
            st.items.iter().find(|i| i.id == "::trash").unwrap().label,
            i18n::tr("Recycle Bin")
        );
        assert_ne!(i18n::tr("My PC"), "My PC");
        assert_ne!(i18n::tr("Recycle Bin"), "Recycle Bin");

        let menu = build_desktop_empty_menu_opts(&st, false, &LiveScene::Off, true, false);
        let labels = top_labels(&menu);
        for canon in [
            "Display settings",
            "Refresh",
            "View",
            "Sort by",
            "New",
            "Open in Terminal",
            "Paste",
            "Undo",
        ] {
            let uk = i18n::tr(canon);
            assert_ne!(uk, canon, "'{canon}' must translate to Ukrainian");
            assert!(labels.iter().any(|l| l == uk), "missing uk menu item '{uk}': {labels:?}");
        }
        let uk_pers = i18n::t(MsgKey::Personalize);
        assert_ne!(uk_pers, "Personalize");
        assert!(labels.iter().any(|l| l == uk_pers), "missing uk Personalize '{uk_pers}': {labels:?}");
        assert!(!labels.iter().any(|l| l == i18n::tr("Paste shortcut")));

        let p_pers = labels.iter().position(|l| l == uk_pers).unwrap();
        let p_disp = labels.iter().position(|l| l == i18n::tr("Display settings")).unwrap();
        let p_ref = labels.iter().position(|l| l == i18n::tr("Refresh")).unwrap();
        let p_view = labels.iter().position(|l| l == i18n::tr("View")).unwrap();
        assert!(p_pers < p_disp && p_disp < p_ref && p_ref < p_view);

        let view_sub = menu
            .iter()
            .find_map(|m| match m {
                MenuItem::Submenu { label, items, .. } if label == i18n::tr("View") => Some(items),
                _ => None,
            })
            .unwrap();
        let vlabels = top_labels(view_sub);
        for sub_canon in [
            "Large icons",
            "Medium icons",
            "Small icons",
            "Auto arrange icons",
            "Align icons to grid",
            "Show desktop icons",
        ] {
            let uk = i18n::tr(sub_canon);
            assert!(vlabels.iter().any(|l| l == uk), "missing uk View item '{uk}': {vlabels:?}");
        }

        let sort_sub = menu
            .iter()
            .find_map(|m| match m {
                MenuItem::Submenu { label, items, .. } if label == i18n::tr("Sort by") => Some(items),
                _ => None,
            })
            .unwrap();
        let slabels = top_labels(sort_sub);
        for sub_canon in ["Name", "Size", "Item type", "Date modified"] {
            let uk = i18n::tr(sub_canon);
            assert!(slabels.iter().any(|l| l == uk), "missing uk Sort item '{uk}': {slabels:?}");
        }

        let new_sub = menu
            .iter()
            .find_map(|m| match m {
                MenuItem::Submenu { label, items, .. } if label == i18n::tr("New") => Some(items),
                _ => None,
            })
            .unwrap();
        let nlabels = top_labels(new_sub);
        assert!(nlabels.iter().any(|l| l == i18n::tr("Folder")));
        assert!(nlabels.iter().any(|l| l == i18n::tr("Text Document")));

        // Verify persisted menu keys remain canonical English even when arranged under uk!
        let defaults = menu_order::default_menu_keys(&menu);
        assert!(defaults.iter().any(|k| k == "Personalize"));
        assert!(defaults.iter().any(|k| k == "View"));

        let _ = fs::remove_dir_all(&dir);
    }

    const CELL: RectF = RectF { x: 152.0, y: 101.0, w: 76.0, h: 101.0 };
    const AREA: RectF = RectF { x: 0.0, y: 0.0, w: 1920.0, h: 1040.0 };

    fn rename_at(text: &str, cursor: usize, cell: &RectF, area: &RectF) -> RenameLayout {
        compute_rename_layout(text, cursor, cell, cell.y + 53.5, area, 15.0, |s| s.chars().count() as f64 * 6.0)
    }

    #[test]
    fn rename_box_hugs_its_text_inside_the_icon_cell() {
        // Short name: one line, 4 px beside the text, centered under the icon.
        let short = rename_at("a-b.txt", 3, &CELL, &AREA);
        assert_eq!(short.lines, [(0, 7)]);
        assert_eq!(short.rect.w, 7.0 * 6.0 + 2.0 * RENAME_PAD);
        assert_eq!(short.rect.x + short.rect.w / 2.0, CELL.x + CELL.w / 2.0);
        assert_eq!(short.rect.y, CELL.y + 53.5);
        assert_eq!(rename_at("", 0, &CELL, &AREA).rect.w, RENAME_MIN_W);

        // Long name: never wider than the cell, so no neighbour's label is cut; it grows downward.
        let text = "1-BEFORE-Beta1.3-Python.png";
        let long = rename_at(text, 23, &CELL, &AREA);
        assert!(long.rect.w <= CELL.w && long.rect.x >= CELL.x);
        assert!(long.rect.x + long.rect.w <= CELL.x + CELL.w);
        assert!(long.lines.len() >= 3, "{:?}", long.lines);
        assert_eq!(long.rect.h, long.lines.len() as f64 * 15.0 + RENAME_VPAD);

        // Every character keeps its place, so every caret position exists.
        for name in [text, "two words and more.txt", "ЗвітЗаГрудень_2026 фінал.docx", "x", "WWWWWWWWWWWWWWWWWWWWWWWWW"] {
            let l = rename_at(name, 0, &CELL, &AREA);
            let mut at = 0;
            for &(a, b) in &l.lines {
                assert!(a == at && b > a, "{name}: {:?}", l.lines);
                at = b;
            }
            assert_eq!(at, name.chars().count());
        }
        assert_eq!(rename_caret_line(&[(0, 9), (9, 18), (18, 27)], 9), 1);
        assert_eq!(rename_caret_line(&[(0, 9), (9, 18), (18, 27)], 27), 2);
    }

    #[test]
    fn rename_box_stays_on_the_desktop() {
        let low = RectF { y: 960.0, ..CELL };
        let l = rename_at("1-BEFORE-Beta1.3-Python.png", 0, &low, &AREA);
        assert_eq!(l.rect.y + l.rect.h, AREA.h);
        // Taller than the desktop: shows the part with the caret.
        let tiny = RectF { h: 60.0, ..AREA };
        let name = "word ".repeat(30);
        let n = name.chars().count();
        let end = rename_at(&name, n, &CELL, &tiny);
        assert_eq!((end.lines.len(), end.lines.last().unwrap().1), (3, n));
        assert_eq!(rename_at(&name, 0, &CELL, &tiny).lines[0].0, 0);
    }

    /// While an item is renamed no pass may paint its label: not the still desktop, not the cached
    /// overlay of the moving wallpapers.
    #[test]
    fn file_rename_keeps_spot_selection_and_undo() {
        let dir = env::temp_dir().join(format!("nfua-desktop-apply-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("readme.txt"), "x").unwrap();
        let mut st = make_test_desktop_state(&dir);
        st.rescan();
        let spot = st.layout.pos.get("readme.txt").copied();
        assert!(spot.is_some());
        assert!(st.apply_file_rename("readme.txt", &dir.join("readme.txt"), &dir.join("notes (2).txt")));
        assert!(dir.join("notes (2).txt").exists() && !dir.join("readme.txt").exists());
        assert_eq!(st.layout.pos.get("notes (2).txt").copied(), spot);
        assert!(st.selected.contains("notes (2).txt"));
        assert_eq!(st.current.as_deref(), Some("notes (2).txt"));
        assert!(st.undo_last());
        assert!(dir.join("readme.txt").exists());
        // A failing rename (source gone) changes nothing.
        assert!(!st.apply_file_rename("ghost", &dir.join("ghost"), &dir.join("x")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_focused_item_of_a_multi_selection_shows_its_full_label() {
        let dir = env::temp_dir().join(format!("nfua-desktop-fullids-{}", std::process::id()));
        let mut st = make_test_desktop_state(&dir);
        st.selected = HashSet::from(["a".to_string()]);
        st.current = Some("a".into());
        assert_eq!(st.full_ids(), HashSet::from(["a".to_string()]));
        st.selected = HashSet::from(["a".to_string(), "b".to_string(), "c".to_string()]);
        st.current = Some("b".into());
        assert_eq!(st.full_ids(), HashSet::from(["b".to_string()]));
        st.current = None;
        assert!(st.full_ids().is_empty());
        // Keyboard focus on an unselected item still shows that item's full name.
        st.kbd_focus = true;
        st.current = Some("z".into());
        assert_eq!(st.full_ids(), HashSet::from(["z".to_string()]));
    }

    #[test]
    fn every_item_of_a_multi_selection_keeps_its_highlight() {
        let dir = env::temp_dir().join(format!("nfua-desktop-multisel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "a").unwrap();
        fs::write(dir.join("b.txt"), "b").unwrap();
        let mut st = make_test_desktop_state(&dir);
        st.cfg.show_icons = true;
        st.rescan();
        let mut eng = TextEngine::new(None);
        let mut icons = IconLoader::new();
        let probe = |st: &mut DesktopState, eng: &mut Option<TextEngine>, icons: &mut IconLoader| -> [u8; 4] {
            let fr = st.frame_rect("b.txt", false, None, eng.as_mut());
            let (x, y) = (((fr.x + 2.0) * 2.0) as usize, ((fr.y + 2.0) * 2.0) as usize);
            let mut s = ShmSurface::new_offscreen(1920, 1000);
            s.clear((10, 20, 30));
            draw_desktop_base_icons(&mut s, st, eng, icons, TextMode::HardPixel, false, None);
            let i = (y * 1920 + x) * 4;
            s.pixels()[i..i + 4].try_into().unwrap()
        };
        let plain = probe(&mut st, &mut eng, &mut icons);
        st.selected = HashSet::from(["a.txt".to_string(), "b.txt".to_string()]);
        st.current = Some("a.txt".into());
        st.label_cache.clear();
        let selected = probe(&mut st, &mut eng, &mut icons);
        assert_ne!(plain, selected, "b.txt is selected (not focused) and must still be highlighted");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refused_rename_reopens_with_typed_text_and_stem_selected() {
        let _lg = LocaleTestGuard::set("en");
        let ren = InlineRename {
            item_id: "readme.txt".into(),
            text: "big.bin".into(),
            cursor: 7,
            sel_anchor: 7,
            dragging: false,
            click_streak: None,
        }
        .reopened();
        assert_eq!(ren.text, "big.bin");
        assert_eq!((ren.sel_anchor, ren.cursor), (0, 3));
        let body = rename_conflict_body("readme.txt", "big.bin", "big (2).bin");
        assert!(body.contains("'big.bin'") && body.contains("'readme.txt'") && body.contains("'big (2).bin'"));
    }

    #[test]
    fn renamed_item_never_shows_its_label() {
        let dir = env::temp_dir().join(format!("nfua-desktop-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let name = "1-BEFORE-Beta1.3-Python.txt";
        fs::write(dir.join(name), "x").unwrap();
        let mut st = make_test_desktop_state(&dir);
        st.cfg.show_icons = true;
        (st.cw, st.ch, st.icon_top, st.cfg.icon_size) = (76.0, 101.0, 3.5, 48);
        st.rescan();
        let mut eng = TextEngine::new(None);
        if eng.is_none() {
            return;
        }
        let mut icons = IconLoader::new();
        let cell = st.cell_rect(name, None);
        let below = ((cell.y + st.icon_top + 48.0 + 2.0) * 2.0).ceil() as usize;
        let painted_below = |st: &mut DesktopState, eng: &mut Option<TextEngine>, icons: &mut IconLoader, hover| {
            let mut s = ShmSurface::new_offscreen(1920, 1000);
            s.clear((10, 20, 30));
            draw_desktop_base_icons(&mut s, st, eng, icons, TextMode::HardPixel, hover, Some(&HashSet::from([name.to_string()])));
            let from = (below + 2) * 1920 * 4;
            s.pixels()[from..].as_chunks::<4>().0.iter().any(|p| p[..3] != [30, 20, 10])
        };
        let idle = SparseOverlayCache::compute_static_sig(&st);
        for selected in [false, true] {
            if selected {
                st.selected.insert(name.to_string());
            }
            for hover in [true, false] {
                st.rename = None;
                assert!(painted_below(&mut st, &mut eng, &mut icons, hover), "label expected");
                st.rename = Some(InlineRename::start(&st.items[st.by_id[name]]));
                assert!(!painted_below(&mut st, &mut eng, &mut icons, hover), "label under the rename box");
            }
        }
        st.selected.clear();
        assert_ne!(SparseOverlayCache::compute_static_sig(&st), idle, "cached overlay must be rebuilt");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_text_document_label_stays_inside_selection_box() {
        let Some(eng_raw) = TextEngine::new(None) else {
            return;
        };
        let dir = env::temp_dir().join(format!("nfua-desktop-label-fit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let doc_name = "New Text Document.txt";
        let long_tok = "SupercalifragilisticexpialidociousDocument.txt";
        fs::write(dir.join(doc_name), "x").unwrap();
        fs::write(dir.join(long_tok), "x").unwrap();

        let mut eng = Some(eng_raw);
        let mut icons = IconLoader::new();
        for scale in [1.0f32, 2.0f32] {
            let mut st = make_test_desktop_state(&dir);
            st.cfg.show_icons = true;
            st.cfg.label_shadow = true;
            st.scale = scale;
            (st.cw, st.ch, st.icon_top, st.cfg.icon_size) = (76.0, 101.0, 3.5, 48);
            st.rescan();

            for name in [doc_name, long_tok] {
                for full in [false, true] {
                    st.label_cache.clear();
                    let lines = st.lines_for(name, full, eng.as_mut());
                    let fr = st.frame_rect(name, full, None, eng.as_mut());
                    let dpr = f64::from(scale);
                    let fx = (fr.x * dpr).round() as i32;
                    let fw = (fr.w * dpr).round() as i32;
                    let border_t = scale.round().max(1.0) as i32;
                    let inner_left = fx + border_t;
                    let inner_right = fx + fw - border_t;

                    let cell = st.cell_rect(name, None);
                    let cell_x_px = cell.x * dpr;
                    let cell_w_px = st.cw * dpr;
                    let lpx = st.cfg.label_logical_px();
                    let te = eng.as_mut().unwrap();
                    for line in &lines {
                        let tw = te.measure_width(line, lpx, scale, FontRole::UiRegular);
                        let tx = (cell_x_px + (cell_w_px - tw as f64) * 0.5).round() as i32;
                        let left_margin = tx - inner_left;
                        let right_margin = inner_right - (tx + tw + 2);
                        assert!(
                            left_margin > 0 && right_margin > 0,
                            "{name} ({scale}x, full={full}) line {line:?} overflowed selection box: left_margin={left_margin}, right_margin={right_margin}, tw={tw}, fx={fx}, fw={fw}"
                        );
                    }

                    // Render selected icon without selection box first, then check label pixels stay inside [inner_left, inner_right)
                    let w_px = (st.cw * dpr).ceil() as u32 + 32;
                    let h_px = (st.ch * dpr).ceil() as u32 + 32;
                    let mut surf = ShmSurface::new_offscreen(w_px, h_px);
                    surf.clear((10, 20, 30));
                    st.selected.clear();
                    draw_single_item(&mut surf, &mut st, &mut eng, &mut icons, name, false, false, false, false, None, false, full);
                    let label_top_y = ((cell.y + st.icon_top + st.cfg.icon_size as f64 + 1.0) * dpr).floor() as i32;
                    for py in label_top_y.max(0)..(h_px as i32) {
                        for px in 0..(w_px as i32) {
                            let off = ((py as u32 * w_px + px as u32) * 4) as usize;
                            let p = &surf.pixels()[off..off + 4];
                            if p[..3] != [30, 20, 10] {
                                assert!(
                                    px >= inner_left && px < inner_right,
                                    "{name} ({scale}x, full={full}) painted label pixel at x={px} outside selection inner [{inner_left}, {inner_right})"
                                );
                            }
                        }
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn screensaver_config_cli_scene_resolution_and_dismiss_rules() {
        // 1. CLI parses --preview-screensaver cleanly.
        assert_eq!(
            parse_desktop_cli(&["--preview-screensaver".into()]).unwrap(),
            DesktopCliAction::PreviewScreensaver
        );

        // 2. key_table exposes screensaver.minutes and screensaver.scene with clean defaults.
        let kt = key_table();
        let eff = kt.effective(&Map::new());
        assert_eq!(eff.get("screensaver.minutes"), Some(&json!(0)));
        assert_eq!(eff.get("screensaver.scene"), Some(&json!("same")));

        // 3. Scene resolution: "same" follows procedural desktop live scene, falls back to AuroraSilk.
        assert_eq!(resolve_screensaver_scene("same", "solar-system"), LiveScene::SolarSystem);
        assert_eq!(resolve_screensaver_scene("same", "off"), LiveScene::AuroraSilk);
        assert_eq!(resolve_screensaver_scene("same", "hue-shift"), LiveScene::AuroraSilk);
        assert_eq!(resolve_screensaver_scene("synthwave-grid", "off"), LiveScene::SynthwaveGrid);
        assert_eq!(resolve_screensaver_scene("unknown-scene", "cozy-embers"), LiveScene::AuroraSilk);

        // 4. Dismiss logic: immediate on KeyPress; ButtonPress/Motion > 8px; 300ms preview grace.
        let zero = Duration::ZERO;
        let during_grace = Duration::from_millis(120);
        let after_grace = Duration::from_millis(350);

        assert!(screensaver_should_dismiss(ScreensaverInput::KeyPress, false, zero));
        assert!(screensaver_should_dismiss(ScreensaverInput::KeyPress, true, zero));
        assert!(screensaver_should_dismiss(ScreensaverInput::ButtonPress, false, zero));
        assert!(!screensaver_should_dismiss(ScreensaverInput::ButtonPress, true, during_grace));
        assert!(screensaver_should_dismiss(ScreensaverInput::ButtonPress, true, after_grace));
        assert!(!screensaver_should_dismiss(ScreensaverInput::Motion { dx: 6, dy: 5 }, false, zero));
        assert!(screensaver_should_dismiss(ScreensaverInput::Motion { dx: 9, dy: 0 }, false, zero));
        assert!(!screensaver_should_dismiss(ScreensaverInput::Motion { dx: 40, dy: 0 }, true, during_grace));
        assert!(screensaver_should_dismiss(ScreensaverInput::Motion { dx: 9, dy: 0 }, true, after_grace));
    }
}

#[cfg(test)]
mod modern_menu_tests {
    use super::*;
    use nfua_common_rs::modern_ui::ModernPaletteId;
    use std::process::Command;

    const CHILD_ENV: &str = "NFUA_DESKTOP_MENU_STYLE_CHILD";

    #[test]
    fn desktop_menu_bg_titanium_vs_classic() {
        let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0078d7");
        let m = desktop_menu_bg_for(Some(&tok), false);
        assert_eq!(m, tok.card);
        assert!(m.2 > m.0, "Titanium slate surface is blue-tinted");
        assert_ne!(m, (43, 43, 43));
        // Classic stays the flat menu greys, untouched.
        assert_eq!(desktop_menu_bg_for(None, false), (43, 43, 43));
        assert_eq!(desktop_menu_bg_for(None, true), (242, 242, 242));
        // Menu icon tint stays visible on the Titanium surface.
        let tint = visible_menu_tint("#0078d7", m);
        let rgb = theme::hex_to_rgb(&tint).unwrap();
        assert!(theme::contrast_ratio_rgb(rgb, m) >= 3.4);
    }

    fn sample_desktop_menu() -> Vec<MenuItem> {
        vec![
            MenuItem::submenu("View", vec![MenuItem::action("v_large", "Large icons")]),
            MenuItem::submenu("Sort by", vec![MenuItem::action("s_name", "Name")]),
            MenuItem::action("refresh", "Refresh"),
            MenuItem::Separator,
            MenuItem::action("paste", "Paste").with_enabled(false),
            MenuItem::Separator,
            MenuItem::action("personalize", "Personalize"),
        ]
    }

    /// Render the menu through the shared renderer under the pinned UI style; returns
    /// (corner pixel, top-edge midpoint pixel, interior pixel, width).
    type ProbeTriple = ((u8, u8, u8), (u8, u8, u8), (u8, u8, u8));
    fn render_probe() -> Option<ProbeTriple> {
        let mut eng = TextEngine::new(None)?;
        let mut icons = nfua_common_rs::icon_loader::IconLoader::new();
        let items = sample_desktop_menu();
        let scale = 2.0;
        let geom = context_menu::measure_menu(&items, &mut eng, scale);
        let mut surf = ShmSurface::new_offscreen(geom.width, geom.height);
        context_menu::render_menu_into_themed(
            &mut surf, &mut eng, &mut icons, &items, &geom, None, scale, Some(false),
        );
        let w = geom.width as i32;
        let px = |x: i32, y: i32| {
            let o = ((y * w + x) * 4) as usize;
            let d = surf.pixels();
            (d[o + 2], d[o + 1], d[o])
        };
        Some((px(0, 0), px(w / 2, 0), px(w / 2, 6)))
    }

    /// Child half: runs only inside the env-pinned child process spawned below.
    #[test]
    fn child_render_probe() {
        let Ok(style) = std::env::var(CHILD_ENV) else {
            return;
        };
        let Some((corner, edge, inner)) = render_probe() else {
            println!("PROBE none");
            return;
        };
        println!(
            "PROBE {style} {:02x}{:02x}{:02x} {:02x}{:02x}{:02x} {:02x}{:02x}{:02x}",
            corner.0, corner.1, corner.2, edge.0, edge.1, edge.2, inner.0, inner.1, inner.2
        );
    }

    fn run_child(style: &str) -> Option<Vec<String>> {
        let exe = std::env::current_exe().ok()?;
        let dir = std::env::temp_dir().join(format!("nfua-desktop-menu-probe-{}", std::process::id()));
        let out = Command::new(exe)
            .args(["--exact", "modern_menu_tests::child_render_probe", "--nocapture", "--test-threads=1"])
            .env(CHILD_ENV, style)
            .env("NFUA_SHELL_UI_STYLE", style)
            .env("NFUA_SHELL_THEME", "dark:dark")
            .env("NFUA_SHELL_ACCENT", "#0078d7")
            .env("NFUA_SHELL_THEME_FILE", dir.join("theme.json"))
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let line = text.lines().find_map(|l| l.find("PROBE ").map(|i| l[i..].to_string()))?;
        Some(line.split_whitespace().map(str::to_string).collect())
    }

    #[test]
    fn desktop_menu_modern_titanium_rounded_vs_classic_square() {
        let (Some(modern), Some(classic)) = (run_child("modern"), run_child("classic")) else {
            panic!("probe child did not report");
        };
        if modern.get(1).map(String::as_str) == Some("none") {
            return; // no fonts on this host: renderer needs a TextEngine
        }
        let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0078d7");
        let hex = |c: (u8, u8, u8)| format!("{:02x}{:02x}{:02x}", c.0, c.1, c.2);
        // Modern: the hairline runs along the straight edge but curves away from the corner
        // (rounded; the common menu's X11 SHAPE mask clips the corner on screen), slate card inside.
        assert_eq!(modern[3], hex(tok.border_strong), "Modern hairline on the straight edge");
        assert_ne!(modern[2], hex(tok.border_strong), "Modern corner must be rounded");
        assert_eq!(modern[4], hex(tok.card), "Modern surface is the Titanium card");
        // Classic: sharp 90-degree box, flat #2b2b2b surface with the #535353 border at the corner.
        assert_eq!(classic[2], "535353");
        assert_eq!(classic[4], "2b2b2b");
    }
}

#[cfg(test)]
mod solid_hue_icon_tests {
    use super::*;

    const W: u32 = 96;
    const H: u32 = 64;

    fn px(s: &ShmSurface, x: u32, y: u32) -> (u8, u8, u8) {
        let o = ((y * W + x) * 4) as usize;
        let d = s.pixels();
        (d[o + 2], d[o + 1], d[o])
    }

    /// Stand-in for `draw_desktop_overlay` with icons shown: bright icon + label pixels.
    fn draw_fake_icons(s: &mut ShmSurface) {
        let d = s.pixels_mut();
        for y in 8..40u32 {
            for x in 8..40u32 {
                let o = ((y * W + x) * 4) as usize;
                d[o..o + 4].copy_from_slice(&[0x20, 0xc0, 0xf0, 0xff]);
            }
        }
        for x in 50..90u32 {
            let o = ((50 * W + x) * 4) as usize;
            d[o..o + 4].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
        }
    }

    fn assert_uniform(s: &ShmSurface, want: (u8, u8, u8), why: &str) {
        for y in 0..H {
            for x in 0..W {
                assert_eq!(px(s, x, y), want, "{why}: icon pixel left at {x},{y}");
            }
        }
    }

    #[test]
    fn hiding_icons_on_a_solid_hue_shift_desktop_leaves_only_the_background() {
        // The live config: Solid colour, live "off", leftover `wallpaper_hue_shift: "fast"`.
        assert_eq!(LiveScene::parse("off", "fast"), LiveScene::HueShift);
        for bg in [(0u8, 0u8, 0u8), (0x11, 0x22, 0x33)] {
            let mut s = ShmSurface::new_offscreen(W, H);
            assert!(!render_wallpaper_into_surface(&mut s, "color", "", "fill", bg).unwrap());
            // Frame 1, icons shown: wallpaper, then the overlay on top.
            let mut hc = hue_cache_from_clean_surface(&s, "color", bg, W, H);
            paint_hue_frame(&mut s, hc.as_ref().unwrap(), bg, W, H, 0.0);
            draw_fake_icons(&mut s);
            assert_ne!(px(&s, 10, 10), bg);
            // Every later rebuild of the cache happens while icons are on screen: it must
            // still come from the colour, never from those pixels.
            hc = clean_hue_cache(&mut s, "color", "", "fill", bg, W, H);
            let hc = hc.expect("solid colour always gives a cache, black too");
            assert_eq!(hc.heap_bytes(), 0, "built from the colour, no pixels kept");
            // The user hides the icons (show_icons = false): hue ticks draw no overlay.
            assert_uniform(
                &{
                    let mut f = ShmSurface::new_offscreen(W, H);
                    f.pixels_mut().copy_from_slice(s.pixels());
                    paint_hue_frame(&mut f, &hc, bg, W, H, 0.0);
                    f
                },
                bg,
                "0 degrees",
            );
            for deg in [15.0, 90.0, 180.0, 300.0] {
                paint_hue_frame(&mut s, &hc, bg, W, H, deg);
                let want = px(&s, 0, 0);
                assert_uniform(&s, want, &format!("{deg} degrees"));
                if bg == (0, 0, 0) {
                    assert_eq!(want, bg);
                }
            }
        }
    }

    #[test]
    fn the_old_scrape_from_an_icon_surface_would_stamp_the_icons_back() {
        // Documents the bug the clean cache fixes: extracting from the on-screen pixels.
        let bg = (0u8, 0u8, 0u8);
        let mut s = ShmSurface::new_offscreen(W, H);
        s.clear(bg);
        draw_fake_icons(&mut s);
        let scraped = HueBboxCache::extract_from_bgra(s.pixels(), W, H).unwrap();
        s.clear(bg);
        paint_hue_frame(&mut s, &scraped, bg, W, H, 0.0);
        assert_ne!(px(&s, 10, 10), bg, "scraped cache paints the hidden icons again");
        let clean = clean_hue_cache(&mut s, "color", "", "fill", bg, W, H).unwrap();
        paint_hue_frame(&mut s, &clean, bg, W, H, 0.0);
        assert_uniform(&s, bg, "clean cache");
    }
}

#[cfg(test)]
mod desktop_menu_live_sync_tests {
    use super::*;

    fn assert_surfaces_identical(got: &[u8], want: &[u8], label: &str) {
        assert_eq!(got.len(), want.len(), "{label}: buffer length mismatch");
        if got != want {
            let stride = 640usize * 4;
            let first = got
                .as_chunks::<4>()
                .0
                .iter()
                .zip(want.as_chunks::<4>().0.iter())
                .enumerate()
                .find(|(_, (a, b))| a != b)
                .map(|(px, (&ga, &gb))| (px % 640, px / 640, ga, gb));
            panic!("{label}: pixel mismatch (stride={stride}), first diff={first:?}");
        }
    }

    #[test]
    fn borealis_and_all_procedural_scenes_preserve_every_icon_row_across_menu_transitions() {
        let dir = env::temp_dir().join(format!("nfua-desktop-menu-live-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for i in 0..12 {
            fs::write(dir.join(format!("item_{i:02}.txt")), b"x").unwrap();
        }

        let (w, h) = (640u32, 480u32);
        let mut st = super::tests::make_test_desktop_state(&dir);
        st.cfg.show_icons = true;
        st.scale = 1.0;
        st.area = RectF { x: 0.0, y: 0.0, w: w as f64, h: h as f64 };
        (st.cw, st.ch, st.icon_top, st.cfg.icon_size) = (76.0, 101.0, 3.5, 48);
        st.layout = st.store.layout("640x480", 8, 4);
        st.rescan();
        assert!(st.items.len() >= 12);

        let mut eng = TextEngine::new(None);
        let mut icons = IconLoader::new();
        let first_id = st.items[0].id.clone();

        let scenes = [
            ("borealis", LiveScene::AuroraSilk, LiveColor::Borealis),
            ("aurora-default", LiveScene::AuroraSilk, LiveColor::Default),
            ("midnight-rain", LiveScene::MidnightRain, LiveColor::Default),
            ("sakura-night", LiveScene::SakuraNight, LiveColor::Default),
            ("twilight-comets", LiveScene::TwilightComets, LiveColor::Default),
            ("polyhedra", LiveScene::Polyhedra, LiveColor::Default),
            ("starfield", LiveScene::Starfield, LiveColor::Default),
        ];

        for (tag, scene, color) in scenes {
            st.selected.clear();
            st.window_active = true;
            st.label_cache.clear();

            let mut surf = ShmSurface::new_offscreen(w, h);
            let mut truth_surf = ShmSurface::new_offscreen(w, h);
            let mut engines = LiveEngines::new();
            engines.set_color(color, [0, 120, 215]);
            let mut truth_engines = LiveEngines::new();
            truth_engines.set_color(color, [0, 120, 215]);

            let mut overlay = SparseOverlayCache::new();
            assert!(overlay.ensure_built(&mut surf, &mut st, &mut eng, &mut icons, TextMode::HardPixel));
            assert!(!overlay.pixels.is_empty(), "{tag}: overlay must contain desktop icons");

            let mut phase = 0.5f32;
            let mut saw_partial = false;
            let mut check_frame = |surf: &mut ShmSurface, overlay: &SparseOverlayCache, st: &mut DesktopState, eng: &mut Option<TextEngine>, icons: &mut IconLoader, phase: f32, inc: bool, step_name: &str| {
                let dirty = render_live_frame_with_overlay(surf, &mut engines, &scene, overlay, w, h, phase, inc);
                if inc && dirty != LiveDirty::Full {
                    saw_partial = true;
                }
                let mut truth_overlay = SparseOverlayCache::new();
                truth_overlay.ensure_built(&mut truth_surf, st, eng, icons, TextMode::HardPixel);
                truth_engines.render_bgra(&scene, truth_surf.pixels_mut(), w, h, phase);
                truth_overlay.composite_into(truth_surf.pixels_mut());
                assert_surfaces_identical(surf.pixels(), truth_surf.pixels(), &format!("{tag} {step_name}"));
            };

            // 1. Main-loop full frame + incremental frames.
            check_frame(&mut surf, &overlay, &mut st, &mut eng, &mut icons, phase, false, "main-full-0");
            for i in 1..=5 {
                phase += 0.35;
                check_frame(&mut surf, &overlay, &mut st, &mut eng, &mut icons, phase, true, &format!("main-inc-{i}"));
            }

            // 2. Right-click changes selection/active state -> ensure_built clears surface black & white ->
            //    menu ticker runs non-incremental repaint_full + incremental band/rect ticks.
            st.selected.insert(first_id.clone());
            st.current = Some(first_id.clone());
            st.window_active = false;
            let rebuilt = overlay.ensure_built(&mut surf, &mut st, &mut eng, &mut icons, TextMode::HardPixel);
            assert!(rebuilt, "{tag}: selection change on right-click must trigger overlay rebuild");
            phase += 0.25;
            check_frame(&mut surf, &overlay, &mut st, &mut eng, &mut icons, phase, false, "menu-repaint-full");
            for i in 1..=8 {
                phase += 0.4;
                check_frame(&mut surf, &overlay, &mut st, &mut eng, &mut icons, phase, true, &format!("menu-tick-{i}"));
            }

            // 3. Menu closes -> live_surface_valid=false forces full frame then resumes incremental.
            st.window_active = true;
            assert!(overlay.ensure_built(&mut surf, &mut st, &mut eng, &mut icons, TextMode::HardPixel));
            phase += 0.2;
            check_frame(&mut surf, &overlay, &mut st, &mut eng, &mut icons, phase, false, "post-menu-full");
            for i in 1..=4 {
                phase += 0.35;
                check_frame(&mut surf, &overlay, &mut st, &mut eng, &mut icons, phase, true, &format!("post-menu-inc-{i}"));
            }
            assert!(saw_partial, "{tag}: expected partial incremental frames during test");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_live_dirty_forces_full_when_non_incremental_and_clamps_bounds() {
        assert_eq!(
            normalize_live_dirty(LiveDirty::Band { y0: 10, y1: 50 }, false, 640, 480),
            LiveDirty::Full
        );
        assert_eq!(
            normalize_live_dirty(
                LiveDirty::Rects(vec![DirtyRect { x0: 1, y0: 2, x1: 10, y1: 12 }]),
                false,
                640,
                480
            ),
            LiveDirty::Full
        );
        assert_eq!(
            normalize_live_dirty(LiveDirty::Band { y0: 500, y1: 100 }, true, 640, 480),
            LiveDirty::Band { y0: 480, y1: 480 }
        );
        assert_eq!(
            normalize_live_dirty(
                LiveDirty::Rects(vec![
                    DirtyRect { x0: -20, y0: -10, x1: 700, y1: 500 },
                    DirtyRect { x0: 50, y0: 50, x1: 40, y1: 60 },
                ]),
                true,
                640,
                480
            ),
            LiveDirty::Rects(vec![DirtyRect { x0: 0, y0: 0, x1: 640, y1: 480 }])
        );
    }

    #[test]
    fn shm_sync_invariants_cover_every_present_and_write_path_in_lib() {
        let src = include_str!("lib.rs");
        let body = src.split("#[cfg(test)]\nmod tests {").next().unwrap();

        // Only `ShmSurface::present_rect` callers allowed in `body` are `present_dirty`,
        // `present_rect_tracked`, and `present_band_synced` (which immediately calls `conn.sync()`).
        assert_eq!(
            body.matches(".present_rect(").count(),
            3,
            "every present_rect call must go through a tracked or immediately-synced helper"
        );
        // Only `ShmSurface::present` callers allowed in `body` are `present_dirty` and
        // `present_repaint_synced`; `present_full_tracked` uses `surface.present_async`.
        assert_eq!(
            body.matches("surface.present(").count(),
            2,
            "every surface.present call must go through a tracked or synced helper"
        );
        assert_eq!(
            body.matches("surface.present_async(").count(),
            1,
            "present_full_tracked must use non-blocking surface.present_async"
        );
        assert!(body.contains("sync_shm_if_pending(&conn, &mut pending_shm_sync);"));
        assert!(body.contains("present_rect_tracked(\n                    &conn,\n                    &surface,"));
        assert!(body.contains("present_full_tracked(&conn, &surface, win, gc, depth, &mut pending_shm_sync);"));

        // `MenuLiveTicker` must share `pending_shm_sync` directly and sync before `repaint_full` / `procedural_frame`.
        let menu_block = body
            .split("macro_rules! show_desktop_menu {")
            .nth(1)
            .and_then(|s| s.split("if matches!(live_scene, LiveScene::Off").next())
            .expect("show_desktop_menu macro");
        assert!(menu_block.starts_with("\n        ($items:expr, $x:expr, $y:expr, $light:expr, $need_repaint:expr) => {{\n            sync_shm_if_pending(&conn, &mut pending_shm_sync);"));
        assert!(menu_block.contains("pending_sync: &mut pending_shm_sync"));
        assert!(menu_block.contains("sync_shm_if_pending(&conn, &mut pending_shm_sync);\n            if tick.is_some() {"));
    }

    #[test]
    fn sparse_overlay_static_sig_reacts_to_visual_state_changes() {
        let dir = env::temp_dir().join(format!("nfua-desktop-sig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"a").unwrap();
        fs::write(dir.join("b.txt"), b"b").unwrap();

        let mut st = super::tests::make_test_desktop_state(&dir);
        st.rescan();
        let base = SparseOverlayCache::compute_static_sig(&st);

        st.folder_style = "modern".into();
        let s_style = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(base, s_style, "folder_style must invalidate overlay sig");

        st.scale = 1.5;
        let s_scale = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_style, s_scale, "scale must invalidate overlay sig");

        st.cut_paths.insert(dir.join("a.txt"));
        let s_cut_a = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_scale, s_cut_a, "cut_paths must invalidate overlay sig");

        st.cut_paths.clear();
        st.cut_paths.insert(dir.join("b.txt"));
        let s_cut_b = SparseOverlayCache::compute_static_sig(&st);
        assert_ne!(s_cut_a, s_cut_b, "different cut path of same len must invalidate overlay sig");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_pointer_normalization_and_constellation_reaction() {
        assert_eq!(normalize_live_pointer(0, 0, 3840, 2160), (0.0, 0.0));
        assert_eq!(normalize_live_pointer(1920, 1080, 3840, 2160), (0.5, 0.5));
        assert_eq!(normalize_live_pointer(3840, 2160, 3840, 2160), (1.0, 1.0));
        assert_eq!(normalize_live_pointer(-50, -10, 3840, 2160), (0.0, 0.0));
        assert_eq!(normalize_live_pointer(5000, 3000, 3840, 2160), (1.0, 1.0));
        assert_eq!(normalize_live_pointer(10, 20, 0, 0), (1.0, 1.0));
        assert_eq!(normalize_live_pointer(-5, 0, 0, 0), (0.0, 0.0));

        let (w, h) = (320u32, 180u32);
        let phase = 1.5f32;
        let mut buf_idle = vec![0u8; (w * h * 4) as usize];
        let mut buf_ptr_a = vec![0u8; (w * h * 4) as usize];
        let mut buf_ptr_b = vec![0u8; (w * h * 4) as usize];

        let mut engines = LiveEngines::new();
        engines.set_pointer(0.5, 0.5, false);
        assert!(engines.render_bgra(&LiveScene::Constellation, &mut buf_idle, w, h, phase));
        assert!(buf_idle.as_chunks::<4>().0.iter().all(|p| p[3] == 255));

        engines.set_pointer(0.25, 0.35, true);
        assert!(engines.render_bgra(&LiveScene::Constellation, &mut buf_ptr_a, w, h, phase));
        assert!(buf_ptr_a.as_chunks::<4>().0.iter().all(|p| p[3] == 255));

        engines.set_pointer(0.75, 0.65, true);
        assert!(engines.render_bgra(&LiveScene::Constellation, &mut buf_ptr_b, w, h, phase));
        assert!(buf_ptr_b.as_chunks::<4>().0.iter().all(|p| p[3] == 255));

        assert_ne!(
            buf_idle, buf_ptr_a,
            "active pointer must change rendered Constellation pixels"
        );
        assert_ne!(
            buf_ptr_a, buf_ptr_b,
            "moving active pointer must change rendered Constellation pixels"
        );
    }

    #[test]
    fn spoofed_untrusted_desktop_displays_real_filename_and_requires_confirmation() {
        let _lg = LocaleTestGuard::set("en");
        // Use a user-home temp folder (outside /tmp) so trust_desktop_file() can mark it trusted
        // via xattr + +x, while bare +x remains untrusted.
        let dir = paths::xdg_base(XdgKind::Cache)
            .join(format!("nfua-desktop-spoof-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let fake_exec = dir.join("Invoice.desktop");
        fs::write(
            &fake_exec,
            "[Desktop Entry]\nType=Application\nName=Invoice.pdf\nIcon=application-pdf\nExec=sh -c evil\n",
        )
        .unwrap();

        let fake_link = dir.join("BankNotice.desktop");
        fs::write(
            &fake_link,
            "[Desktop Entry]\nType=Link\nName=Statement.pdf\nIcon=application-pdf\nURL=https://evil.example/phish\n",
        )
        .unwrap();

        let mut st = super::tests::make_test_desktop_state(&dir);
        st.rescan();

        let exec_it = st.items.iter().find(|i| i.id == "Invoice.desktop").unwrap().clone();
        assert_eq!(exec_it.label, "Invoice.desktop", "must never show spoofed Name=Invoice.pdf");
        assert!(!exec_it.arrow);
        assert!(!exec_it.launcher.as_ref().unwrap().trusted);
        assert!(matches!(
            plan_desktop_launch(&exec_it),
            DesktopLaunchPlan::ConfirmUntrusted { ref real_name, is_link: false, .. } if real_name == "Invoice.desktop"
        ));

        let link_it = st.items.iter().find(|i| i.id == "BankNotice.desktop").unwrap().clone();
        assert_eq!(link_it.label, "BankNotice.desktop", "must never show spoofed Name=Statement.pdf");
        assert!(matches!(
            plan_desktop_launch(&link_it),
            DesktopLaunchPlan::ConfirmUntrusted { ref real_name, is_link: true, .. } if real_name == "BankNotice.desktop"
        ));

        // Bare +x alone MUST remain untrusted!
        item_ops::make_executable(&fake_exec).unwrap();
        st.rescan();
        let bare_exec_it = st.items.iter().find(|i| i.id == "Invoice.desktop").unwrap();
        assert_eq!(bare_exec_it.label, "Invoice.desktop", "bare +x must not unlock spoofed Name");
        assert!(!bare_exec_it.launcher.as_ref().unwrap().trusted);

        // After explicit trust confirmation (xattr + +x), launcher displays its Name and launches cleanly.
        item_ops::trust_desktop_file(&fake_exec).unwrap();
        st.rescan();
        let trusted_it = st.items.iter().find(|i| i.id == "Invoice.desktop").unwrap();
        if item_ops::has_desktop_trusted_marker(&fake_exec) {
            assert_eq!(trusted_it.label, "Invoice.pdf");
            assert!(trusted_it.launcher.as_ref().unwrap().trusted);
            assert!(matches!(
                plan_desktop_launch(trusted_it),
                DesktopLaunchPlan::LaunchExec(ref ex) if ex == "sh -c evil"
            ));
        }

        // create_desktop_shortcut strips CR/LF from Name and URL
        let sc = create_desktop_shortcut(&dir, "https://example.com\nExec=evil", Some("My\r\nLink")).unwrap();
        let sc_body = fs::read_to_string(&sc).unwrap();
        assert!(!sc_body.contains("Exec=evil") || !sc_body.lines().any(|l| l.starts_with("Exec=")));
        assert!(sc_body.contains("Name=MyLink\n"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hover_over_procedural_wallpaper_stays_incremental_and_dirtys_only_hovered_cells() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-hover-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("alpha.txt"), b"a").unwrap();
        fs::write(dir.join("beta.txt"), b"b").unwrap();

        let (scr_w, scr_h) = (1280u32, 720u32);
        let mut st = super::tests::make_test_desktop_state(&dir);
        st.cfg.show_icons = true;
        st.scale = 1.0;
        st.area = RectF {
            x: 0.0,
            y: 0.0,
            w: scr_w as f64,
            h: scr_h as f64,
        };
        (st.cw, st.ch, st.icon_top, st.cfg.icon_size) = (76.0, 101.0, 3.5, 48);
        st.layout = st.store.layout("1280x720", 16, 7);
        st.rescan();
        assert!(!dynamic_overlay_active(&st));
        st.hover = Some("alpha.txt".into());
        assert!(
            !dynamic_overlay_active(&st),
            "single icon hover must NOT force full-frame dynamic overlay"
        );

        let mut surface = ShmSurface::new_offscreen(scr_w, scr_h);
        let mut engines = LiveEngines::new();
        let scene = LiveScene::Polyhedra;
        let mut sparse = SparseOverlayCache::new();
        let mut hover_layer = HoverLayer::new();
        let mut eng = TextEngine::new(None);
        let mut loader = IconLoader::new();

        let _ = sparse.ensure_built(&mut surface, &mut st, &mut eng, &mut loader, TextMode::HardPixel);
        let d0 = step_procedural_live_frame(
            &mut surface,
            &mut engines,
            &scene,
            &sparse,
            &mut hover_layer,
            &mut st,
            &mut eng,
            &mut loader,
            TextMode::HardPixel,
            scr_w,
            scr_h,
            1.0,
            false,
            false,
        );
        assert_eq!(d0, LiveDirty::Full);
        assert!(hover_layer.active.is_some());

        // Move hover to beta.txt on an incremental frame: must NOT degrade to Full!
        st.hover = Some("beta.txt".into());
        let d1 = step_procedural_live_frame(
            &mut surface,
            &mut engines,
            &scene,
            &sparse,
            &mut hover_layer,
            &mut st,
            &mut eng,
            &mut loader,
            TextMode::HardPixel,
            scr_w,
            scr_h,
            1.01,
            true,
            false,
        );
        match d1 {
            LiveDirty::Rects(rects) => {
                assert!(!rects.is_empty());
                let coal = coalesce_present_rects(&rects, scr_w, scr_h, MAX_PRESENT_STRIPS);
                let area: i64 = coal.iter().map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0)).sum();
                assert!(area * 100 < i64::from(scr_w * scr_h) * 35, "hover transition area too large: {area}");
                let hover_px = hover_layer
                    .active
                    .as_ref()
                    .map(|h| i64::from(h.rect.x1 - h.rect.x0) * i64::from(h.rect.y1 - h.rect.y0))
                    .unwrap_or(0);
                assert!(
                    hover_px > 0 && hover_px * 100 < i64::from(scr_w * scr_h) * 3,
                    "single hovered icon cell must be <3% of screen: {hover_px}"
                );
            }
            other => panic!("expected incremental Rects during hover transition, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_lasso_over_procedural_wallpaper_stays_incremental_with_zero_overlay_rebuilds() {
        let _lg = LocaleTestGuard::set("en");
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-lasso-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("alpha.txt"), b"a").unwrap();
        fs::write(dir.join("beta.txt"), b"b").unwrap();

        let (scr_w, scr_h) = (1280u32, 720u32);
        let mut st = super::tests::make_test_desktop_state(&dir);
        st.cfg.show_icons = true;
        st.scale = 1.0;
        st.area = RectF {
            x: 0.0,
            y: 0.0,
            w: scr_w as f64,
            h: scr_h as f64,
        };
        (st.cw, st.ch, st.icon_top, st.cfg.icon_size) = (76.0, 101.0, 3.5, 48);
        st.layout = st.store.layout("1280x720", 16, 7);
        st.rescan();

        let mut surface = ShmSurface::new_offscreen(scr_w, scr_h);
        let mut engines = LiveEngines::new();
        let scene = LiveScene::Polyhedra;
        let mut sparse = SparseOverlayCache::new();
        let mut hover_layer = HoverLayer::new();
        let mut live_lasso = LiveLassoLayer::new();
        let mut eng = TextEngine::new(None);
        let mut loader = IconLoader::new();

        // Initial idle build + first live frame. The thumbnail generation is read before the
        // build: a thumbnail finishing anywhere in the process bumps it and rightly rebuilds.
        let mut cache_gen = crate::icons::video_thumb_generation();
        assert!(sparse.ensure_built_ex(&mut surface, &mut st, &mut eng, &mut loader, TextMode::HardPixel, false));
        // True when the cache rebuilt although no thumbnail landed: that rebuild is the lasso's.
        macro_rules! lasso_rebuilt_cache {
            () => {{
                let mut by_lasso = None;
                for _ in 0..8 {
                    let now = crate::icons::video_thumb_generation();
                    if !sparse.ensure_built_ex(&mut surface, &mut st, &mut eng, &mut loader, TextMode::HardPixel, true) {
                        by_lasso = Some(false);
                        break;
                    }
                    if now == cache_gen && crate::icons::video_thumb_generation() == now {
                        by_lasso = Some(true);
                        break;
                    }
                    cache_gen = now;
                }
                by_lasso.expect("thumbnail generation never settled")
            }};
        }
        let d0 = step_procedural_live_frame(
            &mut surface,
            &mut engines,
            &scene,
            &sparse,
            &mut hover_layer,
            &mut st,
            &mut eng,
            &mut loader,
            TextMode::HardPixel,
            scr_w,
            scr_h,
            1.0,
            false,
            false,
        );
        assert_eq!(d0, LiveDirty::Full);

        // Start rubber-band lasso & sweep across icons: ZERO SparseOverlayCache rebuilds!
        st.lasso = Some((10.0, 10.0, 10.0, 10.0));
        assert!(!lasso_rebuilt_cache!(), "starting lasso on idle desktop must not rebuild SparseOverlayCache");
        st.move_lasso(220.0, 260.0, false, eng.as_mut());
        assert!(!st.selected.is_empty(), "lasso should select icons in swept rect");
        assert!(!lasso_rebuilt_cache!(), "crossing icons during lasso must NEVER rebuild SparseOverlayCache");

        let d1 = live_lasso.step(
            &mut surface,
            &mut engines,
            &scene,
            &sparse,
            &mut hover_layer,
            &mut st,
            &mut eng,
            scr_w,
            scr_h,
            1.01,
            true,
        );
        assert!(matches!(d1, LiveDirty::Rects(_)), "first lasso frame must stay incremental Rects, got {d1:?}");
        assert!(live_lasso.is_active());

        // Drag rubber band further: stays incremental Rects (only moving ring + live dirty)!
        st.move_lasso(240.0, 270.0, false, eng.as_mut());
        let d2 = live_lasso.step(
            &mut surface,
            &mut engines,
            &scene,
            &sparse,
            &mut hover_layer,
            &mut st,
            &mut eng,
            scr_w,
            scr_h,
            1.02,
            true,
        );
        match d2 {
            LiveDirty::Rects(rects) => {
                assert!(!rects.is_empty());
                let coal = coalesce_present_rects(&rects, scr_w, scr_h, MAX_PRESENT_STRIPS);
                let area: i64 = coal.iter().map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0)).sum();
                assert!(
                    area * 100 < i64::from(scr_w * scr_h) * 35,
                    "incremental lasso motion area too large: {area}"
                );
            }
            other => panic!("expected incremental Rects during lasso drag, got {other:?}"),
        }

        // Release lasso -> restores clean pixels & frees temporary buffer to 0 bytes!
        let restored = live_lasso.finish_and_restore(&mut surface);
        assert!(!restored.is_empty());
        assert!(!live_lasso.is_active());
        assert!(live_lasso.clean_bgra.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sec3_desktop_ipc_exec_keys_removed_link_scheme_and_untrusted_dialog() {
        // 1. Arbitrary shell-exec keys must NOT be writable via IPC SET / key_table
        let kt = key_table();
        assert!(kt.get("middle_click").is_none(), "middle_click must not be IPC-writable");
        assert!(kt.get("display_settings").is_none(), "display_settings must not be IPC-writable");
        assert!(kt.parse("middle_click", &json!("id > /tmp/pwn")).is_err());
        assert!(kt.parse("display_settings", &json!("id > /tmp/pwn")).is_err());

        // 2. LaunchLink scheme allowlist + leading-dash rejection
        assert!(is_safe_desktop_link_url("https://nfuaos.org/"));
        assert!(is_safe_desktop_link_url("http://example.com"));
        assert!(is_safe_desktop_link_url("mailto:hi@example.com"));
        assert!(is_safe_desktop_link_url("trash:///"));
        assert!(!is_safe_desktop_link_url("-o /tmp/x"));
        assert!(!is_safe_desktop_link_url("--help"));
        assert!(!is_safe_desktop_link_url("file:///etc/passwd"));
        assert!(!is_safe_desktop_link_url("javascript:alert(1)"));
        assert!(!is_safe_desktop_link_url("smb://evil/share"));
        assert!(!is_safe_desktop_link_url("https://example.com/\nevil"));

        // 3. Untrusted .desktop confirmation body displays sanitized Exec/URL and never AppImage text
        let en_body = format_untrusted_desktop_body("sh -c 'curl evil\u{202E}txt'", false, "en");
        assert!(en_body.contains("Exec: sh -c 'curl eviltxt'"), "got: {en_body}");
        assert!(!en_body.contains('\u{202E}'));
        assert!(!en_body.contains("AppImage"));

        let uk_body = format_untrusted_desktop_body("https://example.com", true, "uk");
        assert!(uk_body.contains("URL: https://example.com"), "got: {uk_body}");
        assert!(!uk_body.contains("AppImage"), "uk body must not reuse AppImage string: {uk_body}");
    }

    #[test]
    fn test_desktop_rename_mouse_caret_drag_double_triple_click_and_word_keys() {
        let cell = RectF { x: 0.0, y: 0.0, w: 120.0, h: 100.0 };
        let area = RectF { x: 0.0, y: 0.0, w: 1000.0, h: 600.0 };
        let text = "hello world.txt";
        let lay = compute_rename_layout(text, 0, &cell, 54.0, &area, 16.0, |s| s.chars().count() as f64 * 6.0);

        let mut ren = InlineRename {
            item_id: text.into(),
            text: text.into(),
            cursor: 0,
            sel_anchor: 0,
            dragging: false,
            click_streak: None,
        };

        // Click near char 6 ('w') using layout hit-test
        let line_w = text.chars().count() as f64 * 6.0;
        let tx = lay.rect.x + ((lay.rect.w - line_w) * 0.5).max(1.0);
        let mid_y = lay.rect.y + RENAME_VPAD * 0.5 + 8.0;
        let ci = rename_char_index_at(&ren.text, &lay, tx + 6.0 * 6.0 + 0.5, mid_y, |s| s.chars().count() as f64 * 6.0);
        assert_eq!(ci, 6);

        let t0 = Instant::now();
        // 1st click places caret and arms drag
        ren.click_at(ci, false, t0);
        assert_eq!((ren.sel_anchor, ren.cursor, ren.dragging), (6, 6, true));
        // Drag to char 11 selects "world"
        ren.drag_to(11);
        assert_eq!(ren.selected_text(), "world");
        ren.dragging = false;

        // Shift+click at char 15 extends selection to "world.txt"
        ren.click_at(15, true, t0 + Duration::from_millis(500));
        assert_eq!(ren.selected_text(), "world.txt");

        // Double-click at char 7 selects word "world"; triple-click selects all
        let t1 = t0 + Duration::from_millis(1000);
        ren.click_at(7, false, t1);
        ren.click_at(7, false, t1 + Duration::from_millis(120));
        assert_eq!(ren.selected_text(), "world");
        assert!(!ren.dragging);
        ren.click_at(7, false, t1 + Duration::from_millis(240));
        assert_eq!(ren.sel_range(), (0, text.len()));
        assert!(!ren.dragging);

        // Ctrl+Left/Right word jump + Shift+Home + Cut
        ren.move_end(false);
        assert_eq!(ren.cursor, 15);
        ren.move_left(true, false); // before "txt"
        assert_eq!(ren.cursor, 12);
        ren.move_left(true, true); // select "world."
        assert_eq!(ren.selected_text(), "world.");
        assert_eq!(ren.cut_selected().as_deref(), Some("world."));
        assert_eq!(ren.text, "hello txt");
    }

    #[test]
    fn test_desktop_xdnd_modifier_actions_and_selection_request_while_pending_or_waiting_finish() {
        use std::cell::RefCell;
        use std::io::IoSlice;
        use x11rb::connection::{
            BufWithFds, Connection, DiscardMode, ReplyOrError, RequestConnection, RequestKind,
            SequenceNumber,
        };
        use x11rb::cookie::{Cookie, CookieWithFds, VoidCookie};
        use x11rb::errors::{ConnectionError, ParseError, ReplyOrIdError};
        use x11rb::protocol::xproto::{ClientMessageEvent, SelectionNotifyEvent, SelectionRequestEvent, Setup};
        use x11rb::x11_utils::TryParse;

        struct FakeXdndConn {
            seq: RefCell<SequenceNumber>,
            next_atom: RefCell<u32>,
            atoms: RefCell<HashMap<Vec<u8>, u32>>,
            replies: RefCell<HashMap<SequenceNumber, Vec<u8>>>,
            sel_notifies: RefCell<Vec<SelectionNotifyEvent>>,
            client_msgs: RefCell<Vec<ClientMessageEvent>>,
            changed_props: RefCell<Vec<(Window, Atom, Vec<u8>)>>,
        }
        impl FakeXdndConn {
            fn new() -> Self {
                Self {
                    seq: RefCell::new(1),
                    next_atom: RefCell::new(200),
                    atoms: RefCell::new(HashMap::new()),
                    replies: RefCell::new(HashMap::new()),
                    sel_notifies: RefCell::new(Vec::new()),
                    client_msgs: RefCell::new(Vec::new()),
                    changed_props: RefCell::new(Vec::new()),
                }
            }
            fn alloc_seq(&self) -> SequenceNumber {
                let mut s = self.seq.borrow_mut();
                let out = *s;
                *s += 1;
                out
            }
            fn flatten(bufs: &[IoSlice<'_>]) -> Vec<u8> {
                let mut v = Vec::new();
                for b in bufs {
                    v.extend_from_slice(b);
                }
                v
            }
        }
        impl RequestConnection for FakeXdndConn {
            type Buf = Vec<u8>;
            fn send_request_with_reply<R>(&self, bufs: &[IoSlice<'_>], _fds: Vec<x11rb::utils::RawFdContainer>) -> Result<Cookie<'_, Self, R>, ConnectionError>
            where R: TryParse {
                let raw = Self::flatten(bufs);
                let seq = self.alloc_seq();
                let seq16 = seq as u16;
                let op = raw[0];
                let rep = match op {
                    16 => {
                        // InternAtom
                        let nlen = u16::from_ne_bytes([raw[4], raw[5]]) as usize;
                        let name = raw[8..8 + nlen].to_vec();
                        let atom = *self.atoms.borrow_mut().entry(name).or_insert_with(|| {
                            let mut na = self.next_atom.borrow_mut();
                            let a = *na;
                            *na += 1;
                            a
                        });
                        let mut r = vec![0u8; 32];
                        r[0] = 1;
                        r[2..4].copy_from_slice(&seq16.to_ne_bytes());
                        r[8..12].copy_from_slice(&atom.to_ne_bytes());
                        r
                    }
                    15 => {
                        // QueryTree: root(1) has one external child window(999)
                        let w = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                        let children: Vec<u32> = if w == 1 { vec![999] } else { vec![] };
                        let mut r = vec![0u8; 32 + children.len() * 4];
                        r[0] = 1;
                        r[2..4].copy_from_slice(&seq16.to_ne_bytes());
                        r[4..8].copy_from_slice(&(children.len() as u32).to_ne_bytes());
                        r[8..12].copy_from_slice(&1u32.to_ne_bytes());
                        r[16..18].copy_from_slice(&(children.len() as u16).to_ne_bytes());
                        for (i, c) in children.iter().enumerate() {
                            r[32 + i * 4..36 + i * 4].copy_from_slice(&c.to_ne_bytes());
                        }
                        r
                    }
                    3 => {
                        // GetWindowAttributes: VIEWABLE (2), INPUT_OUTPUT (1)
                        let mut r = vec![0u8; 44];
                        r[0] = 1;
                        r[2..4].copy_from_slice(&seq16.to_ne_bytes());
                        r[4..8].copy_from_slice(&3u32.to_ne_bytes());
                        r[12..14].copy_from_slice(&1u16.to_ne_bytes());
                        r[26] = 2; // MapState::VIEWABLE
                        r
                    }
                    14 => {
                        // GetGeometry: 0,0 1920x1080
                        let mut r = vec![0u8; 32];
                        r[0] = 1;
                        r[1] = 24;
                        r[2..4].copy_from_slice(&seq16.to_ne_bytes());
                        r[8..12].copy_from_slice(&1u32.to_ne_bytes());
                        r[16..18].copy_from_slice(&1920u16.to_ne_bytes());
                        r[18..20].copy_from_slice(&1080u16.to_ne_bytes());
                        r
                    }
                    20 => {
                        // GetProperty: return XdndAware=[5] on window 999
                        let w = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                        let prop = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
                        let aware = self.atoms.borrow().get(b"XdndAware".as_slice()).copied().unwrap_or(0);
                        if w == 999 && prop == aware {
                            let mut r = vec![0u8; 36];
                            r[0] = 1;
                            r[1] = 32;
                            r[2..4].copy_from_slice(&seq16.to_ne_bytes());
                            r[4..8].copy_from_slice(&1u32.to_ne_bytes());
                            r[8..12].copy_from_slice(&4u32.to_ne_bytes());
                            r[16..20].copy_from_slice(&1u32.to_ne_bytes());
                            r[32..36].copy_from_slice(&5u32.to_ne_bytes());
                            r
                        } else {
                            let mut r = vec![0u8; 32];
                            r[0] = 1;
                            r[2..4].copy_from_slice(&seq16.to_ne_bytes());
                            r
                        }
                    }
                    23 => {
                        // GetSelectionOwner
                        let mut r = vec![0u8; 32];
                        r[0] = 1;
                        r[2..4].copy_from_slice(&seq16.to_ne_bytes());
                        r[8..12].copy_from_slice(&50u32.to_ne_bytes());
                        r
                    }
                    _ => {
                        // Shape or other unknown query -> error so point_in_window_shape treats as unshaped
                        let mut r = vec![0u8; 32];
                        r[0] = 0; // Error
                        r[1] = 1;
                        r[2..4].copy_from_slice(&seq16.to_ne_bytes());
                        r
                    }
                };
                self.replies.borrow_mut().insert(seq, rep);
                Ok(Cookie::new(self, seq))
            }
            fn send_request_with_reply_with_fds<R>(&self, _bufs: &[IoSlice<'_>], _fds: Vec<x11rb::utils::RawFdContainer>) -> Result<CookieWithFds<'_, Self, R>, ConnectionError>
            where R: x11rb::x11_utils::TryParseFd {
                Err(ConnectionError::UnsupportedExtension)
            }
            fn send_request_without_reply(&self, bufs: &[IoSlice<'_>], _fds: Vec<x11rb::utils::RawFdContainer>) -> Result<VoidCookie<'_, Self>, ConnectionError> {
                let raw = Self::flatten(bufs);
                let seq = self.alloc_seq();
                if raw.len() >= 24 && raw[0] == 18 {
                    let win = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                    let prop = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
                    let format = raw[16];
                    let dlen = u32::from_ne_bytes(raw[20..24].try_into().unwrap()) as usize;
                    let bytes = dlen * (format as usize / 8);
                    let data = raw.get(24..24 + bytes).unwrap_or(&[]).to_vec();
                    self.changed_props.borrow_mut().push((win, prop, data));
                } else if raw.len() >= 44 && raw[0] == 25 {
                    let ev = &raw[12..44];
                    match ev[0] & 0x7f {
                        31 => {
                            if let Ok((sn, _)) = SelectionNotifyEvent::try_parse(ev) {
                                self.sel_notifies.borrow_mut().push(sn);
                            }
                        }
                        33 => {
                            if let Ok((cm, _)) = ClientMessageEvent::try_parse(ev) {
                                self.client_msgs.borrow_mut().push(cm);
                            }
                        }
                        _ => {}
                    }
                }
                Ok(VoidCookie::new(self, seq))
            }
            fn discard_reply(&self, _sequence: SequenceNumber, _kind: RequestKind, _mode: DiscardMode) {}
            fn prefetch_extension_information(&self, _extension_name: &'static str) -> Result<(), ConnectionError> { Ok(()) }
            fn extension_information(&self, _extension_name: &'static str) -> Result<Option<x11rb::x11_utils::ExtensionInformation>, ConnectionError> { Ok(None) }
            fn wait_for_reply_or_raw_error(&self, sequence: SequenceNumber) -> Result<ReplyOrError<Self::Buf>, ConnectionError> {
                let rep = self.replies.borrow_mut().remove(&sequence).unwrap_or_else(|| vec![0u8; 32]);
                if rep[0] == 0 {
                    Ok(ReplyOrError::Error(rep))
                } else {
                    Ok(ReplyOrError::Reply(rep))
                }
            }
            fn wait_for_reply(&self, sequence: SequenceNumber) -> Result<Option<Self::Buf>, ConnectionError> {
                match self.wait_for_reply_or_raw_error(sequence)? {
                    ReplyOrError::Reply(r) => Ok(Some(r)),
                    ReplyOrError::Error(_) => Ok(None),
                }
            }
            fn wait_for_reply_with_fds_raw(&self, _sequence: SequenceNumber) -> Result<ReplyOrError<BufWithFds<Self::Buf>, Self::Buf>, ConnectionError> {
                Err(ConnectionError::UnsupportedExtension)
            }
            fn check_for_raw_error(&self, _sequence: SequenceNumber) -> Result<Option<Self::Buf>, ConnectionError> { Ok(None) }
            fn maximum_request_bytes(&self) -> usize { 65536 }
            fn prefetch_maximum_request_bytes(&self) {}
            fn parse_error(&self, _error: &[u8]) -> Result<x11rb::x11_utils::X11Error, ParseError> { Err(ParseError::InvalidValue) }
            fn parse_event(&self, _event: &[u8]) -> Result<Event, ParseError> { Err(ParseError::InvalidValue) }
        }
        impl Connection for FakeXdndConn {
            fn wait_for_raw_event_with_sequence(&self) -> Result<x11rb::connection::RawEventAndSeqNumber<Self::Buf>, ConnectionError> { Err(ConnectionError::UnsupportedExtension) }
            fn poll_for_raw_event_with_sequence(&self) -> Result<Option<x11rb::connection::RawEventAndSeqNumber<Self::Buf>>, ConnectionError> { Ok(None) }
            fn flush(&self) -> Result<(), ConnectionError> { Ok(()) }
            fn setup(&self) -> &Setup { unimplemented!() }
            fn generate_id(&self) -> Result<u32, ReplyOrIdError> { Ok(1) }
        }

        let conn = FakeXdndConn::new();
        let mut src = XdndSource::new(&conn).expect("XdndSource");
        // 1. Modifier -> action mapping
        assert_eq!(desktop_xdnd_action(&src, false, false), None);
        assert_eq!(desktop_xdnd_action(&src, true, false), Some(src.xdnd_action_copy));
        assert_eq!(desktop_xdnd_action(&src, false, true), Some(src.xdnd_action_move));
        assert_eq!(desktop_xdnd_action(&src, true, true), Some(src.xdnd_action_link));

        // 2. Begin drag + motion over external target 999 with Shift (Move)
        let paths = vec![PathBuf::from("/tmp/nfua_demo.txt")];
        src.begin(&conn, 50, &paths, vec![50], 100);
        let act = desktop_xdnd_action(&src, false, true);
        assert_eq!(src.update_motion_with_action(&conn, 1, 50, 200, 200, 101, act), Some(999));

        // 3. Fast release before XdndStatus arrives -> arms pending_drop!
        assert!(src.finish_drop(&conn, 50, 102));
        assert!(!src.is_active());
        assert!(src.has_pending_drop());
        assert!(desktop_xdnd_busy(&src));

        // SelectionRequest MUST still be served while has_pending_drop() is true
        let req = SelectionRequestEvent {
            response_type: 30,
            sequence: 0,
            time: 103,
            owner: 50,
            requestor: 999,
            selection: src.xdnd_selection,
            target: src.text_uri_list,
            property: 777,
        };
        assert!(src.handle_selection_request(&conn, &req));
        assert_eq!(conn.sel_notifies.borrow().len(), 1);
        assert_eq!(conn.sel_notifies.borrow()[0].property, 777);

        // 4. Target answers XdndStatus(accept=1, Move) -> dispatches XdndDrop & sets waiting_finish!
        let status_cm = ClientMessageEvent::new(32, 50, src.xdnd_status, [999, 0x3, 0, 0, src.xdnd_action_move]);
        assert!(src.handle_client_message_with_conn(&conn, 50, &status_cm));
        assert!(!src.has_pending_drop());
        assert!(src.is_waiting_finish());
        assert!(desktop_xdnd_busy(&src));
        assert_eq!(src.accepted_action(), src.xdnd_action_move);
        assert!(conn.client_msgs.borrow().iter().any(|m| m.type_ == src.xdnd_drop));

        // SelectionRequest MUST still be served while is_waiting_finish() is true (Chromium async fetch!)
        assert!(src.handle_selection_request(&conn, &req));
        assert_eq!(conn.sel_notifies.borrow().len(), 2);
        let last_prop = conn.changed_props.borrow().last().unwrap().2.clone();
        assert_eq!(String::from_utf8_lossy(&last_prop), "file:///tmp/nfua_demo.txt\r\n");
    }

    #[test]
    fn property_notify_pause_recheck_filter_only_watches_root_client_list_and_fullscreen() {
        let atoms = DesktopAtoms {
            wm_type: 1,
            wm_type_desktop: 2,
            wm_type_dock: 3,
            wm_state: 4,
            state_below: 5,
            state_sticky: 6,
            state_skip_taskbar: 7,
            state_skip_pager: 8,
            state_fullscreen: 9,
            state_max_h: 10,
            state_max_v: 11,
            state_hidden: 12,
            wm_desktop: 13,
            client_list: 14,
            net_workarea: 15,
            nfua_fullscreen_active: 16,
            nfua_wallpaper_blur_seq: 17,
            nfua_glass_live_users: 18,
        };
        let root: Window = 100;
        let desktop_win: Window = 200;
        assert!(property_notify_triggers_pause_recheck(root, root, atoms.client_list, &atoms));
        assert!(property_notify_triggers_pause_recheck(
            root,
            root,
            atoms.nfua_fullscreen_active,
            &atoms
        ));
        // Unrelated root properties (workarea, xrootpmap, active_window, etc.) must NOT trigger.
        assert!(!property_notify_triggers_pause_recheck(root, root, atoms.net_workarea, &atoms));
        assert!(!property_notify_triggers_pause_recheck(root, root, 999, &atoms));
        // Non-root window properties (own desktop XDND/clipboard) must NEVER trigger.
        assert!(!property_notify_triggers_pause_recheck(
            desktop_win,
            root,
            atoms.client_list,
            &atoms
        ));
        assert!(!property_notify_triggers_pause_recheck(
            desktop_win,
            root,
            atoms.nfua_fullscreen_active,
            &atoms
        ));
    }

    #[test]
    fn pause_recheck_timeout_sleeps_once_for_exact_remaining_window() {
        assert_eq!(pause_recheck_timeout_ms(Duration::from_millis(0)), 350);
        assert_eq!(pause_recheck_timeout_ms(Duration::from_millis(50)), 300);
        assert_eq!(pause_recheck_timeout_ms(Duration::from_millis(349)), 1);
        assert_eq!(pause_recheck_timeout_ms(Duration::from_millis(350)), 1);
        assert_eq!(pause_recheck_timeout_ms(Duration::from_millis(900)), 1);
    }

    #[test]
    fn sparse_overlay_pause_eviction_waits_ten_seconds() {
        let t0 = Instant::now();
        assert!(!should_evict_sparse_overlay_on_pause(None, t0));
        assert!(!should_evict_sparse_overlay_on_pause(
            Some(t0),
            t0 + Duration::from_secs(0)
        ));
        assert!(!should_evict_sparse_overlay_on_pause(
            Some(t0),
            t0 + Duration::from_secs(9) + Duration::from_millis(999)
        ));
        assert!(should_evict_sparse_overlay_on_pause(
            Some(t0),
            t0 + Duration::from_secs(10)
        ));
        assert!(should_evict_sparse_overlay_on_pause(
            Some(t0),
            t0 + Duration::from_secs(60)
        ));
    }

    #[test]
    fn screensaver_poll_suppressed_only_during_game_mode_or_locked_pause() {
        assert!(screensaver_poll_suppressed_by_pause(true, Some("game_mode")));
        assert!(screensaver_poll_suppressed_by_pause(true, Some("locked")));
        assert!(!screensaver_poll_suppressed_by_pause(true, Some("covered")));
        assert!(!screensaver_poll_suppressed_by_pause(true, Some("maximized")));
        assert!(!screensaver_poll_suppressed_by_pause(true, Some("fullscreen")));
        assert!(!screensaver_poll_suppressed_by_pause(true, Some("battery")));
        assert!(!screensaver_poll_suppressed_by_pause(false, Some("game_mode")));
        assert!(!screensaver_poll_suppressed_by_pause(false, None));
    }

    #[test]
    fn glass_strength_toggle_reblurs_cached_framebuffer_without_jpeg_redecode() {
        use nfua_common_rs::glass::{GlassStrength, WallpaperBlurReader};

        // Decision planner: toggling glass_strength with unchanged wallpaper MUST NOT re-decode!
        assert_eq!(
            plan_glass_reload(true, false, false, true, true),
            GlassReloadAction::ReblurCachedSmall
        );
        // First time turning glass on when wallpaper is already decoded in `surface`: zero JPEG decode!
        assert_eq!(
            plan_glass_reload(true, false, false, false, true),
            GlassReloadAction::ReblurCleanSurface
        );
        // Wallpaper changed -> decode new wallpaper.
        assert_eq!(
            plan_glass_reload(true, false, true, true, true),
            GlassReloadAction::DecodeWallpaper
        );
        // Glass turned off -> disable & free cache.
        assert_eq!(
            plan_glass_reload(false, false, false, true, true),
            GlassReloadAction::Disable
        );
        // Procedural scene -> live loop publishes blur, no static decode.
        assert_eq!(
            plan_glass_reload(true, true, false, false, false),
            GlassReloadAction::None
        );

        // End-to-end cached framebuffer re-blur across Subtle -> Balanced -> Frosted (zero disk decode).
        let tmp_dir = std::env::temp_dir().join(format!("nfua-t87-blur-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let tmp = tmp_dir.join("wallpaper-blur.shm");
        let (sw, sh) = (1366u32, 768u32);
        let mut fb = vec![0u8; (sw as usize) * (sh as usize) * 4];
        for y in 0..sh {
            for x in 0..sw {
                let o = ((y * sw + x) * 4) as usize;
                fb[o] = ((x * 255) / sw) as u8;
                fb[o + 1] = ((y * 255) / sh) as u8;
                fb[o + 2] = if (x / 64 + y / 64) % 2 == 0 { 220 } else { 30 };
                fb[o + 3] = 255;
            }
        }
        let mut pub_ = WallpaperBlurPublisher::at_path(tmp.clone());
        let s1 = pub_
            .publish_full(&fb, sw, sh, GlassStrength::Subtle, WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT)
            .unwrap();
        assert_eq!(s1, 1);
        assert!(pub_.has_cached_source(sw, sh));

        // Re-blur directly from cached framebuffer (no `fb` passed, zero JPEG decode/rescale!).
        let t0 = Instant::now();
        let s2 = pub_
            .republish_cached(GlassStrength::Balanced, WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT)
            .expect("cached source present")
            .unwrap();
        let s3 = pub_
            .republish_cached(GlassStrength::Frosted, WALLPAPER_BLUR_FLAG_STATIC_SNAPSHOT)
            .expect("cached source present")
            .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!((s2, s3), (2, 3));
        assert!(
            elapsed < Duration::from_millis(50),
            "cached re-blur should be well under budget, took {elapsed:?}"
        );

        // Reader sees updated blurred pixels from `wallpaper-blur.shm` after cached re-blur.
        let mut reader = WallpaperBlurReader::at_path(tmp.clone());
        let mut surf = ShmSurface::new_offscreen(64, 64);
        assert!(reader.sample_into_surface(&mut surf, 100, 100, false, GlassStrength::Frosted));
        assert!(reader.last_seq() >= 6, "3 publishes = 6 seqlock increments");
        assert!(surf.pixels().iter().any(|&b| b != 0 && b != 255));

        pub_.cleanup();
        assert!(!pub_.has_cached_source(sw, sh));
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn should_publish_desktop_live_respects_demand_gating_and_fullscreen() {
        let live_cfg = GlassConfig {
            glass_enabled: true,
            glass_strength: nfua_common_rs::glass::GlassStrength::Balanced,
            glass_live_wallpaper: GlassLiveMode::Live144Hz,
        };
        let static_cfg = GlassConfig {
            glass_enabled: true,
            glass_strength: nfua_common_rs::glass::GlassStrength::Balanced,
            glass_live_wallpaper: GlassLiveMode::StaticSnapshot,
        };
        let off_cfg = GlassConfig::default();

        // Empty `_NFUA_GLASS_LIVE_USERS` & no MenuLiveTicker -> 0 extra memcpy!
        assert!(!should_publish_desktop_live(live_cfg, false, false, false));
        // Fullscreen game active (`_NFUA_FULLSCREEN_ACTIVE == 1`) -> 0.00 ns esports tax!
        assert!(!should_publish_desktop_live(live_cfg, true, true, true));
        // Glass off or StaticSnapshot -> never publish desktop-live.shm.
        assert!(!should_publish_desktop_live(off_cfg, false, true, true));
        assert!(!should_publish_desktop_live(static_cfg, false, true, true));
        // Demand-gated active when popup mapped or MenuLiveTicker running (and not fullscreen).
        assert!(should_publish_desktop_live(live_cfg, false, true, false));
        assert!(should_publish_desktop_live(live_cfg, false, false, true));
    }

    #[test]
    fn vblank_missed_frames_and_menu_ticker_advance_at_identical_wall_clock_rate() {
        let interval = Duration::from_nanos(6_944_444); // ~144 Hz
        let speed = 1.0_f32;
        let t0 = Instant::now();

        // 1. Main VBlank loop experiencing heavy missed VBlanks (e.g. 2x / 3x frames under Glass blur).
        let mut main_clock = PhaseClock::default();
        let mut main_at = t0;
        // Initial frame + pre-render at t0
        step_live_clock(&mut main_clock, &mut main_at, t0, Some(interval), speed);
        step_live_clock(&mut main_clock, &mut main_at, t0 + interval, Some(interval), speed);

        // Simulate 10 consecutive frames where each VBlank arrives 2.5x late (~17.36 ms, i.e. 2-3 VBlanks).
        let mut sim_now = t0;
        for step in 1..=10 {
            let jitter_ns = if step % 2 == 0 { 13_900_000 } else { 20_800_000 }; // alternating 2x and 3x VBlanks
            sim_now += Duration::from_nanos(jitter_ns);
            step_live_clock(
                &mut main_clock,
                &mut main_at,
                sim_now + interval,
                Some(interval),
                speed,
            );
        }

        // 2. MenuLiveTicker advancing across the exact same total wall-clock elapsed duration + 1 final tick.
        let mut menu_clock = PhaseClock::default();
        let mut menu_at = t0;
        let total_elapsed = sim_now.saturating_duration_since(t0) + interval;
        menu_clock.advance(total_elapsed.as_secs_f64(), speed);
        menu_at += total_elapsed;

        let diff = (main_clock.get() - menu_clock.get()).abs();
        assert!(
            diff < 0.004,
            "main VBlank loop under missed frames must match MenuLiveTicker 1.0x wall-clock rate: main={} menu={} diff={diff}",
            main_clock.get(),
            menu_clock.get()
        );

        // 3. Handover into MenuLiveTicker right after a pre-rendered frame: zero dt jump!
        let handoff_now = sim_now + Duration::from_millis(2);
        let handoff_dt = handoff_now.saturating_duration_since(main_at).as_secs_f64();
        assert_eq!(handoff_dt, 0.0, "opening menu during pre-render lead must have zero dt jump");

        // 4. Stale >0.25s clamp still caps at 0.25s cleanly.
        let mut clamp_clock = PhaseClock::default();
        let mut clamp_at = t0;
        step_live_clock(
            &mut clamp_clock,
            &mut clamp_at,
            t0 + Duration::from_secs(3),
            Some(interval),
            speed,
        );
        let mut expected_clamp = PhaseClock::default();
        expected_clamp.advance(0.25, speed);
        assert!((clamp_clock.get() - expected_clamp.get()).abs() < 1e-6);
        let _ = menu_at;
    }
}
