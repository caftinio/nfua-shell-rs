//! `nfua-photoviewer-rs`: 1:1 pixel-faithful & behavior-faithful native Rust Photo Viewer
//! on uncomposited 160 Hz X11.
//!
//! - Exact Dark/Light theme & 200% HiDPI hand-hinted Arial UI matching `nfua-photoviewer`.
//! - Zero-flicker MIT-SHM rendering (`BackPixmap::NONE`, `NorthWestGravity`, `graphics_exposures(0)`,
//!   atomic `ShmSurface::present()`, coalesced drag-pan).
//! - 3x wheel-burst coalescing (`WHEEL_BURST_MS = 45 ms`), cursor-anchored zoom,
//!   exact 1:1 pixel blit, crisp nearest-neighbor > 100%, mipmapped bilinear < 100%.
//! - Full features: PNG/JPEG/WebP/BMP/GIF (+ animated GIF playback)/SVG/ICO/TIFF/TGA/QOI/PNM,
//!   EXIF metadata & GPS, lossless JPEG rotation + atomic lossless save, Flip H/V, X11 CLIPBOARD,
//!   Info panel + RGB/Luminance histogram, Filmstrip, Fullscreen (`F11`) + Slideshow (`F5`),
//!   Delete to Recycle Bin with confirmation + `Ctrl+Z` Undo, Properties (`Alt+Enter`),
//!   Help/About (`F1`), `--standalone`, CLI hooks (`--status/--get/--set/--keys/--quit`),
//!   exact window geometry save & restore, and HiDPI themed Xcursors only.

mod annotate;
mod icons;
mod loader;
mod media;
mod theme;
mod ui;
mod video;
mod x11_util;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli;
use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuOutcome,
};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE,
    XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self as shell_theme, FontSmoothing, ThemeMode, ThemeTarget};
use nfua_common_rs::x11 as common_x11;
use nfua_common_rs::xdnd::XdndSource;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux,
    EventMask, Gravity, KeyButMask, Mapping, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::annotate::{
    composite_annotations_rgba, slide_key, AnnotSettings, AnnotTool, SlideAnnotations, Stroke,
};
use crate::icons::GlyphCache;
use crate::loader::{LoaderEvent, MediaLoader};
use crate::media::{
    can_overwrite_annotated_image, collect_target_folders, copy_file_to_dir, decode_image_file,
    discover_open_with_apps, expand_desktop_exec, is_video_path, list_folder_images,
    move_file_to_dir, move_to_trash, read_camera_info, restore_from_trash, rgba_to_png_bytes,
    save_annotated_image, save_rotated_image, CameraInfo, DecodedImage, OpenWithApp, ThumbCache,
    TrashedEntry, VideoInfo,
};
use crate::theme::{
    config_path, format_pct, key_table, socket_path, Palette, ViewerConfig, APP_NAME,
    WINDOW_TITLE_BASE,
};
use crate::ui::{
    build_canvas_context_menu, build_file_menu, build_open_menu, build_slideshow_menu,
    build_view_menu, build_zoom_menu, compute_canvas_rect, compute_video_viewport, dp,
    image_origin, render_frame, HitAction, LayoutInfo, ModalState, Rect, ViewSnapshot,
};
use crate::video::MpvPlayer;
use crate::x11_util::{
    advertise_xdnd_aware, query_wm_state, send_net_wm_state, set_net_wm_icon, set_window_title,
    set_wm_class, set_wm_normal_hints, window_client_origin, window_outer_origin,
    ClipboardPayload, CursorKind, ThemedCursors, X11Atoms, XdndReceiver,
};

// X11 KeySyms (group 0, physical keycode safe across US + Ukrainian layouts)
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_F11: u32 = 0xffc8;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_PLUS: u32 = 0x002b;
const XK_EQUAL: u32 = 0x003d;
const XK_MINUS: u32 = 0x002d;
const XK_KP_ADD: u32 = 0xffab;
const XK_KP_SUBTRACT: u32 = 0xffad;
const XK_COMMA: u32 = 0x002c;
const XK_PERIOD: u32 = 0x002e;
const XK_0: u32 = 0x0030;
const XK_1: u32 = 0x0031;
const XK_9: u32 = 0x0039;
const XK_C: u32 = 0x0063;
const XK_E: u32 = 0x0065;
const XK_F: u32 = 0x0066;
const XK_H: u32 = 0x0068;
const XK_I: u32 = 0x0069;
const XK_L: u32 = 0x006c;
const XK_M: u32 = 0x006d;
const XK_O: u32 = 0x006f;
const XK_Q: u32 = 0x0071;
const XK_R: u32 = 0x0072;
const XK_S: u32 = 0x0073;
const XK_V: u32 = 0x0076;
const XK_W: u32 = 0x0077;
const XK_Y: u32 = 0x0079;
const XK_Z: u32 = 0x007a;

/// Coalesce rapid 3x Button4/Button5 wheel bursts into 1 clean zoom step per physical notch.
const WHEEL_BURST_MS: u128 = 45;
const DOUBLE_CLICK_MS: u128 = 350;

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
        libc::signal(
            libc::SIGHUP,
            on_signal as *const () as usize as libc::sighandler_t,
        );
    }
}

type GeometryOverride = (i32, i32, Option<(i32, i32)>);

struct LaunchOpts {
    open_path: Option<PathBuf>,
    standalone: bool,
    background: bool,
    bench_json: bool,
    hold_ms: Option<u64>,
    theme_override: Option<ThemeMode>,
    geometry_override: Option<GeometryOverride>,
    force_info: Option<bool>,
    force_filmstrip: Option<bool>,
}

fn parse_file_arg(raw: &str) -> Option<PathBuf> {
    if let Some(rest) = raw.strip_prefix("file://") {
        let path_part = if rest.starts_with('/') {
            rest
        } else {
            let idx = rest.find('/')?;
            let auth = &rest[..idx];
            if !auth.eq_ignore_ascii_case("localhost") {
                return None;
            }
            &rest[idx..]
        };
        let decoded = percent_decode_bytes(path_part)?;
        let s = String::from_utf8_lossy(&decoded).into_owned();
        return Some(PathBuf::from(s));
    }
    if raw.contains('\0') {
        return None;
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(env::current_dir().map(|d| d.join(&p)).unwrap_or(p))
    }
}

fn percent_decode_bytes(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    if v == 0 {
                        return None;
                    }
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        if bytes[i] == 0 {
            return None;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(out)
}

fn parse_geometry(s: &str) -> Option<GeometryOverride> {
    let (wh, pos) = match s.split_once('+') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let (ws, hs) = wh.split_once('x').or_else(|| wh.split_once('X'))?;
    let w: i32 = ws.parse().ok()?;
    let h: i32 = hs.parse().ok()?;
    if w < 320 || h < 240 {
        return None;
    }
    let xy = pos.and_then(|p| {
        let (xs, ys) = p.split_once('+')?;
        Some((xs.parse().ok()?, ys.parse().ok()?))
    });
    Some((w, h, xy))
}

fn parse_launch_opts(args: &[String]) -> LaunchOpts {
    let mut opts = LaunchOpts {
        open_path: None,
        standalone: false,
        background: false,
        bench_json: false,
        hold_ms: None,
        theme_override: None,
        geometry_override: None,
        force_info: None,
        force_filmstrip: None,
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--standalone" => opts.standalone = true,
            "--background" => opts.background = true,
            "--restart" => {}
            "--bench-json" => opts.bench_json = true,
            "--info" => opts.force_info = Some(true),
            "--no-info" => opts.force_info = Some(false),
            "--filmstrip" => opts.force_filmstrip = Some(true),
            "--no-filmstrip" => opts.force_filmstrip = Some(false),
            "--hold-ms" if i + 1 < args.len() => {
                opts.hold_ms = args[i + 1].parse().ok();
                i += 1;
            }
            "--theme" if i + 1 < args.len() => {
                opts.theme_override = ThemeMode::from_str_opt(&args[i + 1]);
                i += 1;
            }
            "--geometry" if i + 1 < args.len() => {
                opts.geometry_override = parse_geometry(&args[i + 1]);
                i += 1;
            }
            _ if !a.starts_with('-') && opts.open_path.is_none() => {
                opts.open_path = parse_file_arg(a);
            }
            _ => {}
        }
        i += 1;
    }
    opts
}

/// English or Ukrainian (for text the shared phrase table does not have).
fn tl(en: &'static str, uk: &'static str) -> &'static str {
    if i18n::current_locale() == "uk" {
        uk
    } else {
        en
    }
}

/// Headline for a path that cannot be opened at all.
fn unopenable_headline(u: &media::Unopenable) -> &'static str {
    match u {
        media::Unopenable::NotFound => i18n::tr(
            "Photo Viewer can't find this picture. It may have been moved, renamed, or deleted.",
        ),
        media::Unopenable::NoPermission => i18n::tr(
            "Photo Viewer can't open this picture because you don't have permission to read it.",
        ),
        media::Unopenable::BrokenLink => tl(
            "Photo Viewer can't open this picture because it is a link to a file that no longer exists.",
            "Переглядач фотографій не може відкрити це зображення: це посилання на файл, якого вже немає.",
        ),
        media::Unopenable::NotRegular => tl(
            "Photo Viewer can't open this because it is not a file (it is a pipe, device, socket, or folder).",
            "Переглядач фотографій не може це відкрити: це не файл, а канал, пристрій, сокет або тека.",
        ),
        media::Unopenable::Other(_) => damaged_headline(),
    }
}

fn damaged_headline() -> &'static str {
    i18n::tr("Photo Viewer can't open this picture because the file appears to be damaged, corrupted, or unsupported.")
}

/// Headline shown when a picture can't be opened: a file that is gone (moved or deleted by
/// another program while the folder was open), a broken link, a pipe or device, or an
/// unreadable file must not be called "damaged".
fn open_error_headline(path: &Path) -> &'static str {
    match media::check_openable(path) {
        Err(u) => unopenable_headline(&u),
        Ok(()) => damaged_headline(),
    }
}

/// Where `abs` is in `files`: the same path first, else the same file reached another way.
fn requested_index(files: &[PathBuf], abs: &Path) -> Option<usize> {
    files.iter().position(|p| p == abs).or_else(|| {
        let canon = fs::canonicalize(abs).ok()?;
        files.iter().position(|p| fs::canonicalize(p).ok().as_ref() == Some(&canon))
    })
}

/// Zoom factor for a zoom key: `+` / `=` and the numeric keypad `+` zoom in, `-` and the
/// keypad `-` zoom out (the keypad keys have their own keysyms and were ignored before).
fn zoom_key_factor(is: impl Fn(u32) -> bool) -> Option<f32> {
    if is(XK_PLUS) || is(XK_EQUAL) || is(XK_KP_ADD) {
        Some(1.25)
    } else if is(XK_MINUS) || is(XK_KP_SUBTRACT) {
        Some(0.8)
    } else {
        None
    }
}

/// Whether the current window size may be remembered as the normal (restore) geometry.
/// A window manager can put the window into fullscreen on its own (its keyboard shortcut or
/// window menu): the full-screen ConfigureNotify then arrives before our `fullscreen` flag
/// follows the `_NET_WM_STATE` change, so the live WM state must be checked too, or the
/// full-screen size is saved and the next start opens a screen-sized window.
fn snapshot_is_normal_geometry(app_full: bool, wm_full: bool, wm_max: bool, w: i32, h: i32) -> bool {
    !app_full && !wm_full && !wm_max && w >= 200 && h >= 150
}

fn find_paint_command() -> Option<Vec<String>> {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["nfua-paint", "nfua-paint-rs"] {
                let sibling = dir.join(name);
                if sibling.is_file() {
                    return Some(vec![sibling.to_string_lossy().to_string()]);
                }
            }
        }
    }
    for cand in ["nfua-paint", "nfua-paint-rs"] {
        if let Ok(st) = Command::new("which")
            .arg(cand)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            if st.success() {
                return Some(vec![cand.to_string()]);
            }
        }
    }
    None
}

/// Fallback theme-file polling period when inotify isn't available.
const THEME_POLL_MS: u64 = 500;

/// `poll(2)` timeout for the earliest of `deadlines`: `-1` (block) when there is none, `0`
/// when one is already due, otherwise the remaining time rounded up so we never wake early.
fn earliest_deadline_ms(now: Instant, deadlines: &[Option<Instant>]) -> i32 {
    deadlines
        .iter()
        .flatten()
        .map(|t| {
            let rem = t.saturating_duration_since(now);
            let ms = rem.as_millis() + u128::from(rem.subsec_nanos() % 1_000_000 != 0);
            ms.min(i32::MAX as u128) as i32
        })
        .min()
        .unwrap_or(-1)
}

/// Pick a random slideshow index in `0..n` that differs from `current` (when `n > 1`).
/// `seed` is mixed with SplitMix64 so nearby clock values still give unrelated picks.
fn shuffle_pick(n: usize, current: usize, seed: u64) -> usize {
    if n <= 1 {
        return 0;
    }
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15).wrapping_add(current as u64);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    // Pick among the n-1 other pictures, then skip over `current`.
    let mut next = (z % (n as u64 - 1)) as usize;
    if next >= current.min(n - 1) {
        next += 1;
    }
    next.min(n - 1)
}

fn spawn_detached(cmd: &[String]) {
    if cmd.is_empty() {
        return;
    }
    let _ = paths::spawn_reaped(
        Command::new(&cmd[0])
            .args(&cmd[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

// ---------------------------------------------------------------------------
// Core Viewer Application
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum UndoAction {
    Trash(TrashedEntry),
    Move { orig_path: PathBuf, moved_path: PathBuf },
}

struct ViewerApp {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    depth: u8,
    scale: f32,
    win_scale: WindowScale,
    win: Window,
    gc: u32,
    atoms: X11Atoms,
    cursors: ThemedCursors,
    clipboard: ClipboardPayload,
    xdnd: XdndReceiver,
    xdnd_source: Option<XdndSource>,
    drag_out_pending: Option<(i32, i32)>,
    dragging_out: bool,
    surface: ShmSurface,
    text: TextEngine,
    glyphs: GlyphCache,
    menu_icons: IconLoader,
    thumbs: ThumbCache,
    loader: MediaLoader,
    decode_gen: u64,
    loading_path: Option<(PathBuf, Instant)>,
    pkeys: PhysicalKeys,
    server: Option<LineServer>,
    keys_table: nfua_common_rs::cli::KeyTable,

    cfg_path: PathBuf,
    cfg: ViewerConfig,
    pal: Palette,
    dark_pal: Palette,
    modern_ui: bool,
    theme_override: Option<ThemeMode>,
    theme_sig: Option<FileSig>,
    fonts_sig: Option<FileSig>,
    locale_sig: String,

    win_w: i32,
    win_h: i32,
    last_normal_geo: [i32; 4], // logical [x, y, w, h]
    maximized: bool,
    fullscreen: bool,
    was_maximized_before_full: bool,
    slideshow: bool,
    slide_paused: bool,
    next_slide_at: Option<Instant>,
    show_overlay: bool,
    last_activity: Instant,

    dir: Option<PathBuf>,
    files: Vec<PathBuf>,
    index: usize,
    current_path: Option<PathBuf>,
    image_path: Option<PathBuf>,
    image: Option<DecodedImage>,
    camera: CameraInfo,
    video_player: Option<MpvPlayer>,
    video_info: Option<VideoInfo>,
    video_volume: i32,
    video_muted: bool,
    error_msg: Option<(String, String)>,
    undo_stack: Vec<UndoAction>,
    recent_folders: Vec<PathBuf>,
    folder_targets_cache: Vec<(String, PathBuf)>,
    open_with_cache: Vec<OpenWithApp>,

    zoom: Option<f32>, // None = fit to window
    cx: f32,
    cy: f32,
    kept_view: Option<(f32, f32, f32)>,

    hover_action: Option<HitAction>,
    press_action: Option<HitAction>,
    mouse_pos: (i32, i32),
    dragging_pan: bool,
    pan_button: u8,
    drag_last: (i32, i32),
    dragging_nav: bool,
    dragging_zoom_slider: bool,
    dragging_video_seek: bool,
    dragging_video_vol: bool,
    dragging_info_scroll: Option<i32>,
    dragging_props_scroll: Option<i32>,
    zoom_popup_open: bool,
    strip_offset_dp: f32,
    info_scroll_px: i32,
    modal: ModalState,
    layout: LayoutInfo,

    annotate_mode: bool,
    annot_settings: AnnotSettings,
    annotations: HashMap<PathBuf, SlideAnnotations>,
    dirty_files: HashSet<PathBuf>,
    active_stroke: Option<Stroke>,
    active_eraser: bool,
    active_erase_batch: Vec<(usize, Stroke)>,
    space_held: bool,

    toast: Option<(String, Instant)>,
    nav_until: Option<Instant>,
    anim_paused: bool,
    next_anim_at: Option<Instant>,
    last_wheel_at: Instant,
    last_wheel_dir: i32,
    last_click_at: Instant,
    last_click_pos: (i32, i32),
    last_theme_poll: Instant,
    /// inotify on the shell theme / fonts files: idle sleeps without a timer when present.
    theme_watch: Option<FileWatcher>,

    can_paint: bool,
    decode_ms: f64,
    first_paint_ms: f64,
    running: bool,
}

impl ViewerApp {
    fn open(opts: &LaunchOpts) -> Result<Self, String> {
        let t_start = Instant::now();
        shm_surface::configure_glibc_allocator();
        let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let cfg_path = config_path();
        let mut cfg = ViewerConfig::load(&cfg_path);
        if let Some(info) = opts.force_info {
            cfg.info_panel = info;
        }
        if let Some(strip) = opts.force_filmstrip {
            cfg.filmstrip = strip;
        }

        let pos_scale = detect_scale_strict(Some(&conn), screen_num);
        let saved_centre = cfg.geometry.map(|g| {
            (
                ((g[0] + g[2] / 2) as f32 * pos_scale).round() as i32,
                ((g[1] + g[3] / 2) as f32 * pos_scale).round() as i32,
            )
        });
        let scale = WindowScale::guess(&conn, screen_num, saved_centre);
        let atoms = X11Atoms::intern(&conn)?;
        let cursors = ThemedCursors::new(&conn, root, scale);
        let pkeys = PhysicalKeys::from_connection(&conn);

        let pal = Palette::from_shell(opts.theme_override);
        let dark_pal = Palette::dark(Some(pal.accent));
        let modern_ui = shell_theme::effective_ui_style(APP_NAME).is_modern();
        let theme_sig = config::signature(&shell_theme::theme_file());
        let fonts_sig = config::signature(&shell_theme::fonts_file());
        let locale_sig = i18n::reload_active_locale();

        let mut text = TextEngine::new(None).ok_or("FreeType TextEngine init failed")?;
        text.set_mode(match shell_theme::font_smoothing() {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        });

        // Compute initial logical geometry (matching `viewer.py` `place()` + exact saved geometry!)
        let sw = screen.width_in_pixels as i32;
        let sh = screen.height_in_pixels as i32;
        let wa = common_x11::workarea(
            &conn,
            root,
            common_x11::Rect {
                x: 0,
                y: 0,
                width: sw,
                height: sh,
            },
        );
        let wa_lx = (wa.x as f32 / scale).round() as i32;
        let wa_ly = (wa.y as f32 / scale).round() as i32;
        let wa_lw = (wa.width as f32 / scale).round() as i32;
        let wa_lh = (wa.height as f32 / scale).round() as i32;

        let (lx, ly, lw, lh, explicit_pos) = if let Some((gw, gh, gxy)) = opts.geometry_override {
            let (gx, gy, ep) = match gxy {
                Some((x, y)) => (x, y, true),
                None => (wa_lx + (wa_lw - gw).max(0) / 2, wa_ly + (wa_lh - gh).max(0) / 2, true),
            };
            (gx, gy, gw, gh, ep)
        } else if let Some(g) = cfg.geometry {
            let gw = g[2].clamp(420, wa_lw.max(420));
            let gh = g[3].clamp(300, wa_lh.max(300));
            let gx = g[0].clamp(wa_lx, (wa_lx + wa_lw - gw).max(wa_lx));
            let gy = g[1].clamp(wa_ly, (wa_ly + wa_lh - gh).max(wa_ly));
            (gx, gy, gw, gh, true)
        } else {
            let dw = ((wa_lw as f32 * 0.62).round() as i32).clamp(420, wa_lw.max(420));
            let dh = ((wa_lh as f32 * 0.72).round() as i32).clamp(300, wa_lh.max(300));
            let dx = wa_lx + (wa_lw - dw).max(0) / 2;
            let dy = wa_ly + (wa_lh - dh).max(0) / 2;
            (dx, dy, dw, dh, true)
        };

        let wx = (lx as f32 * scale).round() as i32;
        let wy = (ly as f32 * scale).round() as i32;
        // `clamp_len` caps the minimum to the screen: at 200% a sub-840 px screen would make
        // `clamp(840, 800)` panic.
        let win_w = clamp_len((lw as f32 * scale).round() as i32, dp(420, scale), sw.max(420));
        let win_h = clamp_len((lh as f32 * scale).round() as i32, dp(300, scale), sh.max(300));

        // Create window with ZERO-FLICKER uncomposited X11 hygiene:
        // BackPixmap::NONE, NorthWestGravity, graphics_exposures(0)!
        let win = conn.generate_id().map_err(|e| e.to_string())?;
        let aux = CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::PROPERTY_CHANGE
                    | EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW
                    | EventMask::FOCUS_CHANGE,
            );
        conn.create_window(
            depth,
            win,
            root,
            wx as i16,
            wy as i16,
            win_w as u16,
            win_h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &aux,
        )
        .map_err(|e| e.to_string())?;

        let gc = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0))
            .map_err(|e| e.to_string())?;
        let win_scale = WindowScale::attach(&conn, root, win, scale);

        set_wm_class(&conn, win, APP_NAME, APP_NAME);
        set_window_title(&conn, win, &atoms, i18n::tr(WINDOW_TITLE_BASE));
        set_net_wm_icon(&conn, win, &atoms);
        // Advertise XDND v5 drop target BEFORE mapping the window!
        advertise_xdnd_aware(&conn, win, &atoms);
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.wm_protocols,
            AtomEnum::ATOM,
            &[atoms.wm_delete_window],
        );

        // Configure (x, y, w, h) + WM_NORMAL_HINTS BEFORE map_window (zero ghost flash / drift!)
        set_wm_normal_hints(
            &conn,
            win,
            (wx, wy, win_w as u32, win_h as u32),
            (dp(420, scale) as u32, dp(300, scale) as u32),
            explicit_pos,
        );
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(wx)
                .y(wy)
                .width(win_w as u32)
                .height(win_h as u32),
        );

        let mut surface = ShmSurface::new(&conn);
        surface.ensure_size(&conn, win_w as u32, win_h as u32);

        let server = if !opts.standalone {
            LineServer::bind(&socket_path()).ok().flatten()
        } else {
            None
        };

        let now = Instant::now();
        let can_paint = find_paint_command().is_some();
        let xdnd_source = XdndSource::new(&conn).ok();
        let mut app = Self {
            conn,
            screen_num,
            root,
            depth,
            scale,
            win_scale,
            win,
            gc,
            atoms,
            cursors,
            clipboard: ClipboardPayload::default(),
            xdnd: XdndReceiver::default(),
            xdnd_source,
            drag_out_pending: None,
            dragging_out: false,
            surface,
            text,
            glyphs: GlyphCache::new(),
            menu_icons: IconLoader::new(),
            thumbs: ThumbCache::new(400),
            loader: MediaLoader::new(),
            decode_gen: 0,
            loading_path: None,
            pkeys,
            server,
            keys_table: key_table(),
            cfg_path,
            cfg,
            pal,
            dark_pal,
            modern_ui,
            theme_override: opts.theme_override,
            theme_sig,
            fonts_sig,
            locale_sig,
            win_w,
            win_h,
            last_normal_geo: [lx, ly, lw, lh],
            maximized: false,
            fullscreen: false,
            was_maximized_before_full: false,
            slideshow: false,
            slide_paused: false,
            next_slide_at: None,
            show_overlay: false,
            last_activity: now,
            dir: None,
            files: Vec::new(),
            index: 0,
            current_path: None,
            image_path: None,
            image: None,
            camera: CameraInfo::default(),
            video_player: None,
            video_info: None,
            video_volume: 100,
            video_muted: false,
            error_msg: None,
            undo_stack: Vec::new(),
            recent_folders: Vec::new(),
            folder_targets_cache: Vec::new(),
            open_with_cache: Vec::new(),
            zoom: None,
            cx: 0.0,
            cy: 0.0,
            kept_view: None,
            hover_action: None,
            press_action: None,
            mouse_pos: (0, 0),
            dragging_pan: false,
            pan_button: 1,
            drag_last: (0, 0),
            dragging_nav: false,
            dragging_zoom_slider: false,
            dragging_video_seek: false,
            dragging_video_vol: false,
            dragging_info_scroll: None,
            dragging_props_scroll: None,
            zoom_popup_open: false,
            strip_offset_dp: 0.0,
            info_scroll_px: 0,
            modal: ModalState::None,
            layout: LayoutInfo {
                canvas_rect: Rect { x: 0, y: 0, w: win_w, h: win_h },
                info_rect: None,
                info_vscroll: None,
                props_vscroll: None,
                strip_rect: None,
                zoom_popup_rect: None,
                zoom_track_rect: None,
                nav_rect: None,
                video_seek_rect: None,
                video_vol_rect: None,
                missing_thumbs: Vec::new(),
                hits: Vec::new(),
            },
            annotate_mode: false,
            annot_settings: AnnotSettings::default(),
            annotations: HashMap::new(),
            dirty_files: HashSet::new(),
            active_stroke: None,
            active_eraser: false,
            active_erase_batch: Vec::new(),
            space_held: false,
            toast: None,
            nav_until: None,
            anim_paused: false,
            next_anim_at: None,
            last_wheel_at: now - Duration::from_secs(1),
            last_wheel_dir: 0,
            last_click_at: now - Duration::from_secs(1),
            last_click_pos: (0, 0),
            last_theme_poll: now,
            theme_watch: FileWatcher::new(&[
                shell_theme::theme_file(),
                shell_theme::fonts_file(),
                i18n::locale_file(),
            ])
            .ok(),
            can_paint,
            decode_ms: 0.0,
            first_paint_ms: 0.0,
            running: true,
        };

        if let Some(ref p) = opts.open_path {
            app.open_path_impl(p, true);
        } else {
            app.error_msg = Some((
                i18n::tr("Open a picture with File > Open (Ctrl+O), or drop one here.").into(),
                String::new(),
            ));
        }

        // Paint initial frame BEFORE map_window -> ZERO ghost flash on uncomposited X11!
        app.paint_buffer_only();
        if !opts.background {
            let _ = app.conn.map_window(app.win);
            if app.cfg.maximized && opts.geometry_override.is_none() {
                send_net_wm_state(
                    &app.conn,
                    app.root,
                    app.win,
                    &app.atoms,
                    true,
                    app.atoms.net_wm_state_max_h,
                    app.atoms.net_wm_state_max_v,
                );
            }
            let _ = app.conn.configure_window(
                app.win,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
            let _ = app.surface.present(&app.conn, app.win, app.gc, app.depth);
            app.sync_video_window();
            app.enqueue_missing_thumbs();
        }
        app.first_paint_ms = t_start.elapsed().as_secs_f64() * 1000.0;

        if let Ok(rf) = env::var("NFUA_PHOTOVIEWER_READY_FILE") {
            if !rf.is_empty() {
                let _ = fs::write(&rf, format!("{}\n", app.first_paint_ms));
            }
        }
        Ok(app)
    }

    // -----------------------------------------------------------------------
    // Geometry & Zoom Mathematics (matching `canvas.py`)
    // -----------------------------------------------------------------------

    fn canvas_rect(&self) -> Rect {
        compute_canvas_rect(
            self.win_w,
            self.win_h,
            self.scale,
            self.fullscreen,
            self.cfg.info_panel,
            self.cfg.filmstrip,
            self.annotate_mode && self.video_player.is_none(),
        )
    }

    fn fit_scale(&self) -> f32 {
        let Some(ref img) = self.image else {
            return 1.0;
        };
        let cr = self.canvas_rect();
        (cr.w as f32 / img.w.max(1) as f32)
            .min(cr.h as f32 / img.h.max(1) as f32)
            .clamp(0.01, 1.0)
    }

    fn eff_zoom(&self) -> f32 {
        self.zoom.unwrap_or_else(|| self.fit_scale())
    }

    fn min_zoom(&self) -> f32 {
        self.fit_scale().min(1.0)
    }

    fn max_zoom(&self) -> f32 {
        let Some(ref img) = self.image else {
            return 32.0;
        };
        let cr = self.canvas_rect();
        let fill = (cr.w as f32 / img.w.max(1) as f32).min(cr.h as f32 / img.h.max(1) as f32);
        32.0f32.max(fill * 2.0)
    }

    fn pannable(&self) -> bool {
        let (Some(ref img), Some(z)) = (&self.image, self.zoom) else {
            return false;
        };
        let cr = self.canvas_rect();
        img.w as f32 * z > cr.w as f32 + 0.5 || img.h as f32 * z > cr.h as f32 + 0.5
    }

    fn clamp_pan(&mut self) {
        let (Some(ref img), Some(z)) = (&self.image, self.zoom) else {
            return;
        };
        let cr = self.canvas_rect();
        let vw = cr.w as f32;
        let vh = cr.h as f32;
        let w = img.w as f32;
        let h = img.h as f32;
        if w * z <= vw {
            self.cx = w * 0.5;
        } else {
            let half = vw / (2.0 * z);
            self.cx = self.cx.clamp(half, w - half);
        }
        if h * z <= vh {
            self.cy = h * 0.5;
        } else {
            let half = vh / (2.0 * z);
            self.cy = self.cy.clamp(half, h - half);
        }
    }

    fn set_zoom(&mut self, target_z: f32, anchor: Option<(f32, f32)>, show_toast: bool) {
        let Some(ref img) = self.image else {
            return;
        };
        let (iw, ih) = (img.w, img.h);
        let z = target_z.clamp(self.min_zoom(), self.max_zoom());
        let cr = self.canvas_rect();
        let (ox, oy) = image_origin(cr, iw, ih, self.zoom.is_none(), self.eff_zoom(), self.cx, self.cy);
        let z_old = self.eff_zoom();
        let (ax, ay) = anchor.unwrap_or((cr.w as f32 * 0.5, cr.h as f32 * 0.5));
        let px = (ax - ox) / z_old;
        let py = (ay - oy) / z_old;
        let fit = self.fit_scale();
        if (z - fit).abs() / fit.max(0.01) < 0.012 {
            self.zoom = None;
            self.cx = iw as f32 * 0.5;
            self.cy = ih as f32 * 0.5;
        } else {
            self.zoom = Some(z);
            let nx0 = ax - px * z;
            let ny0 = ay - py * z;
            self.cx = (cr.w as f32 * 0.5 - nx0) / z;
            self.cy = (cr.h as f32 * 0.5 - ny0) / z;
            self.clamp_pan();
        }
        self.nav_until = Some(Instant::now() + Duration::from_millis(1600));
        if show_toast {
            self.flash(format_pct(self.eff_zoom()), 900);
        }
    }

    fn zoom_by(&mut self, factor: f32, anchor: Option<(f32, f32)>) {
        if self.image.is_none() {
            return;
        }
        let base = self.eff_zoom();
        let mut target = (base * factor).clamp(self.min_zoom(), self.max_zoom());
        // Rest cleanly at 100% or fit when crossing across them
        for stop in [1.0f32, self.fit_scale()] {
            if (base - stop).abs() / stop.max(0.01) > 0.01
                && base.min(target) < stop
                && stop < base.max(target)
            {
                target = stop;
                break;
            }
        }
        self.set_zoom(target, anchor, true);
    }

    fn pan_by(&mut self, dx_dev: f32, dy_dev: f32) -> bool {
        if !self.pannable() {
            return false;
        }
        let Some(z) = self.zoom else {
            return false;
        };
        let (ox, oy) = (self.cx, self.cy);
        self.cx += dx_dev / z;
        self.cy += dy_dev / z;
        self.clamp_pan();
        if (self.cx - ox).abs() > 1e-3 || (self.cy - oy).abs() > 1e-3 {
            self.nav_until = Some(Instant::now() + Duration::from_millis(1600));
            true
        } else {
            false
        }
    }

    fn flash(&mut self, text: impl Into<String>, ms: u64) {
        self.toast = Some((text.into(), Instant::now() + Duration::from_millis(ms)));
    }

    fn sync_window_title(&self) {
        let base = i18n::tr(WINDOW_TITLE_BASE);
        let dirty_prefix = if self.current_is_dirty() { "*" } else { "" };
        let title = if let Some(ref p) = self.current_path {
            let fname = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if fname.is_empty() {
                base.to_string()
            } else {
                format!("{dirty_prefix}{fname} - {base}")
            }
        } else {
            base.to_string()
        };
        set_window_title(&self.conn, self.win, &self.atoms, &title);
    }

    // -----------------------------------------------------------------------
    // Annotations & Highlight Engine Integration
    // -----------------------------------------------------------------------

    fn current_slide_key(&self) -> Option<PathBuf> {
        self.current_path.as_deref().map(slide_key)
    }

    fn current_annotations(&self) -> Option<&SlideAnnotations> {
        let key = self.current_slide_key()?;
        self.annotations.get(&key)
    }

    fn current_is_dirty(&self) -> bool {
        self.current_annotations().is_some_and(SlideAnnotations::is_dirty)
    }

    fn current_can_undo(&self) -> bool {
        self.current_annotations().is_some_and(SlideAnnotations::can_undo)
    }

    fn current_can_redo(&self) -> bool {
        self.current_annotations().is_some_and(SlideAnnotations::can_redo)
    }

    fn dirty_slide_count(&self) -> usize {
        self.annotations.values().filter(|a| a.is_dirty()).count()
    }

    fn rebuild_dirty_files(&mut self) {
        self.dirty_files.clear();
        let dirty_keys: HashSet<PathBuf> = self
            .annotations
            .iter()
            .filter(|(_, sa)| sa.is_dirty())
            .map(|(k, _)| k.clone())
            .collect();
        if dirty_keys.is_empty() {
            return;
        }
        for k in &dirty_keys {
            self.dirty_files.insert(k.clone());
        }
        for f in &self.files {
            if dirty_keys.contains(f) || dirty_keys.contains(&slide_key(f)) {
                self.dirty_files.insert(f.clone());
            }
        }
    }

    fn toggle_annotate_mode(&mut self) {
        if self.video_player.is_some() {
            return;
        }
        if !self.annotate_mode && self.image.is_none() {
            return;
        }
        self.finish_active_annotation();
        self.annotate_mode = !self.annotate_mode;
        self.zoom_popup_open = false;
        self.space_held = false;
        self.clamp_pan();
        if !self.annotate_mode {
            self.cursors.set(&self.conn, self.win, CursorKind::Default);
        }
    }

    fn finish_active_annotation(&mut self) {
        if let Some(stroke) = self.active_stroke.take() {
            if stroke.is_valid() {
                if let Some(key) = self.current_slide_key() {
                    self.annotations.entry(key).or_default().push_stroke(stroke);
                    self.rebuild_dirty_files();
                    self.sync_window_title();
                }
            }
        }
        if self.active_eraser {
            self.active_eraser = false;
            let batch = std::mem::take(&mut self.active_erase_batch);
            if !batch.is_empty() {
                if let Some(key) = self.current_slide_key() {
                    self.annotations.entry(key).or_default().push_erase_batch(batch);
                    self.rebuild_dirty_files();
                    self.sync_window_title();
                }
            }
        }
    }

    fn canvas_to_image_coords(&self, mx: i32, my: i32, clamp: bool) -> Option<(f32, f32)> {
        let img = self.image.as_ref()?;
        let cr = self.layout.canvas_rect;
        let z = self.eff_zoom().max(1e-4);
        let (ox_rel, oy_rel) = image_origin(cr, img.w, img.h, self.zoom.is_none(), z, self.cx, self.cy);
        let ox = (cr.x as f32 + ox_rel).round();
        let oy = (cr.y as f32 + oy_rel).round();
        let ix = (mx as f32 - ox) / z;
        let iy = (my as f32 - oy) / z;
        let wf = img.w as f32;
        let hf = img.h as f32;
        if clamp || (ix >= -8.0 && ix <= wf + 8.0 && iy >= -8.0 && iy <= hf + 8.0) {
            Some((ix.clamp(0.0, wf), iy.clamp(0.0, hf)))
        } else {
            None
        }
    }

    fn start_annotation_at(&mut self, mx: i32, my: i32) -> bool {
        let Some(pt) = self.canvas_to_image_coords(mx, my, false) else {
            return false;
        };
        let Some(ref img) = self.image else {
            return false;
        };
        let (iw, ih) = (img.w, img.h);
        if self.annot_settings.tool == AnnotTool::Eraser {
            self.active_eraser = true;
            self.active_erase_batch.clear();
            let _ = self.erase_at_canvas(mx, my);
            return true;
        }
        let width = self.annot_settings.stroke_width_for_image(iw, ih);
        let color = self.annot_settings.active_color();
        self.active_stroke = Stroke::new_for_tool(self.annot_settings.tool, pt, color, width);
        self.active_stroke.is_some()
    }

    fn erase_at_canvas(&mut self, mx: i32, my: i32) -> bool {
        let Some(pt) = self.canvas_to_image_coords(mx, my, true) else {
            return false;
        };
        let Some(key) = self.current_slide_key() else {
            return false;
        };
        let pad = (14.0 / self.eff_zoom().max(0.05)).max(8.0);
        let mut erased_any = false;
        if let Some(sa) = self.annotations.get_mut(&key) {
            while let Some(removed) = sa.erase_at(pt, pad) {
                self.active_erase_batch.push(removed);
                erased_any = true;
            }
        }
        if erased_any {
            self.rebuild_dirty_files();
            self.sync_window_title();
        }
        erased_any
    }

    fn update_active_annotation(&mut self, mx: i32, my: i32) -> bool {
        if self.active_eraser {
            return self.erase_at_canvas(mx, my);
        }
        if self.active_stroke.is_some() {
            if let Some(pt) = self.canvas_to_image_coords(mx, my, true) {
                if let Some(ref mut s) = self.active_stroke {
                    return s.update_drag(pt);
                }
            }
        }
        false
    }

    fn annot_undo(&mut self) -> bool {
        self.finish_active_annotation();
        let Some(key) = self.current_slide_key() else {
            return false;
        };
        let changed = self
            .annotations
            .get_mut(&key)
            .is_some_and(SlideAnnotations::undo);
        if changed {
            self.rebuild_dirty_files();
            self.sync_window_title();
        }
        changed
    }

    fn annot_redo(&mut self) -> bool {
        self.finish_active_annotation();
        let Some(key) = self.current_slide_key() else {
            return false;
        };
        let changed = self
            .annotations
            .get_mut(&key)
            .is_some_and(SlideAnnotations::redo);
        if changed {
            self.rebuild_dirty_files();
            self.sync_window_title();
        }
        changed
    }

    fn annot_clear(&mut self) -> bool {
        self.finish_active_annotation();
        let Some(key) = self.current_slide_key() else {
            return false;
        };
        let changed = self
            .annotations
            .get_mut(&key)
            .is_some_and(SlideAnnotations::clear_with_undo);
        if changed {
            self.rebuild_dirty_files();
            self.sync_window_title();
        }
        changed
    }

    fn save_current_annotations(&mut self) -> bool {
        self.finish_active_annotation();
        self.poll_loader();
        let Some(path) = self.current_path.clone() else {
            return false;
        };
        if self.image_path.as_deref() != Some(path.as_path()) {
            self.flash(i18n::tr("Loading..."), 900);
            return false;
        }
        let key = slide_key(&path);
        let strokes = match self.annotations.get(&key) {
            Some(sa) if !sa.strokes.is_empty() => sa.strokes.clone(),
            _ => {
                self.flash(tl("No annotations to save", "Немає позначок для збереження"), 1100);
                return false;
            }
        };
        let Some(ref mut img) = self.image else {
            return false;
        };
        if !can_overwrite_annotated_image(img, &path) {
            let reason = if img.is_svg || img.frames.len() > 1 {
                tl("Cannot overwrite this file format", "Неможливо перезаписати цей формат файлу")
            } else if fs::metadata(&path).is_ok_and(|m| m.permissions().readonly()) {
                tl("File is read-only", "Файл лише для читання")
            } else {
                tl("Cannot overwrite this file format", "Неможливо перезаписати цей формат файлу")
            };
            self.flash(reason, 1800);
            return false;
        }
        let composited = match composite_annotations_rgba(img.w, img.h, &img.rgba, &strokes) {
            Ok(buf) => buf,
            Err(e) => {
                self.flash(format!("{}: {e}", i18n::tr("Failed")), 2000);
                return false;
            }
        };
        if let Err(e) = save_annotated_image(&path, img, &composited) {
            let msg = match e.as_str() {
                "unsupported_format" => {
                    tl("Cannot overwrite this file format", "Неможливо перезаписати цей формат файлу").to_string()
                }
                "readonly" => tl("File is read-only", "Файл лише для читання").to_string(),
                _ => format!("{}: {e}", i18n::tr("Failed")),
            };
            self.flash(msg, 2200);
            return false;
        }
        img.rgba = composited;
        img.rebuild_derived();
        self.thumbs.forget(&path);
        self.loader.cache_put(path.clone(), img.clone(), self.camera.clone());
        // Clear ONLY this slide's unsaved annotations; preserve all other slides!
        self.annotations.remove(&key);
        self.rebuild_dirty_files();
        self.sync_window_title();
        self.flash(i18n::tr("Saved"), 1200);
        true
    }

    fn save_all_annotations(&mut self) -> Result<usize, String> {
        self.finish_active_annotation();
        let dirty_keys: Vec<PathBuf> = self
            .annotations
            .iter()
            .filter(|(_, sa)| sa.is_dirty())
            .map(|(k, _)| k.clone())
            .collect();
        let mut saved_count = 0usize;
        let cur_key = self.current_slide_key();
        for key in dirty_keys {
            if cur_key.as_ref() == Some(&key) {
                if self.save_current_annotations() {
                    saved_count += 1;
                } else {
                    return Err(tl(
                        "Could not save annotations on current picture",
                        "Не вдалося зберегти позначки на поточному зображенні",
                    )
                    .to_string());
                }
                continue;
            }
            let strokes = match self.annotations.get(&key) {
                Some(sa) if !sa.strokes.is_empty() => sa.strokes.clone(),
                _ => continue,
            };
            let target_path = self
                .files
                .iter()
                .find(|p| slide_key(p) == key)
                .cloned()
                .unwrap_or_else(|| key.clone());
            let (mut img, cam) = match self.loader.cache_get(&target_path) {
                Some(pair) => pair,
                None => (decode_image_file(&target_path)?, read_camera_info(&target_path)),
            };
            if !can_overwrite_annotated_image(&img, &target_path) {
                return Err(format!(
                    "{}: {}",
                    target_path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    tl("Cannot overwrite this file format", "Неможливо перезаписати цей формат файлу")
                ));
            }
            let composited = composite_annotations_rgba(img.w, img.h, &img.rgba, &strokes)?;
            save_annotated_image(&target_path, &img, &composited)?;
            img.rgba = composited;
            img.rebuild_derived();
            self.thumbs.forget(&target_path);
            self.loader.cache_put(target_path, img, cam);
            self.annotations.remove(&key);
            saved_count += 1;
        }
        self.rebuild_dirty_files();
        self.sync_window_title();
        Ok(saved_count)
    }

    fn request_close(&mut self) {
        self.finish_active_annotation();
        let count = self.dirty_slide_count();
        if count > 0 {
            self.modal = ModalState::UnsavedAnnotations { count };
        } else {
            self.running = false;
        }
    }

    // -----------------------------------------------------------------------
    // Opening, Async Decode + Prefetch, Embedded Video, & Folder Navigation
    // -----------------------------------------------------------------------

    fn stop_video(&mut self) {
        if let Some(vp) = self.video_player.take() {
            self.video_volume = vp.volume;
            self.video_muted = vp.muted;
            vp.stop_and_destroy(&self.conn);
        }
        self.video_info = None;
        self.dragging_video_seek = false;
        self.dragging_video_vol = false;
    }

    fn sync_video_window(&mut self) {
        let show_bar = !self.fullscreen || self.show_overlay;
        let visible = self.modal == ModalState::None;
        let rect = compute_video_viewport(self.canvas_rect(), self.scale, show_bar);
        if let Some(ref mut vp) = self.video_player {
            vp.set_visible(&self.conn, visible);
            if visible {
                vp.set_viewport(&self.conn, rect);
            }
        }
    }

    fn open_path(&mut self, path: &Path) {
        self.open_path_impl(path, false);
    }

    fn open_path_impl(&mut self, path: &Path, sync_initial: bool) {
        self.stop_video();
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir().map(|d| d.join(path)).unwrap_or_else(|_| path.to_path_buf())
        };
        if abs.is_dir() {
            let items = list_folder_images(&abs, None, self.cfg.show_videos);
            self.dir = Some(abs.clone());
            if items.is_empty() {
                self.files.clear();
                self.index = 0;
                self.current_path = None;
                self.image_path = None;
                self.image = None;
                self.loading_path = None;
                self.camera = CameraInfo::default();
                self.error_msg = Some((
                    i18n::tr("There are no pictures in this folder.").into(),
                    abs.to_string_lossy().to_string(),
                ));
                self.sync_window_title();
                return;
            }
            self.files = items;
            self.index = 0;
            self.load_current_impl(false, sync_initial);
            return;
        }

        let parent = abs.parent().map(Path::to_path_buf);
        if let Some(ref d) = parent {
            self.dir = Some(d.clone());
            // The asked-for path is always in the list (see `list_folder_images`), so the
            // viewer opens that very path, or shows why it can't, and never a neighbour.
            self.files = list_folder_images(d, Some(&abs), self.cfg.show_videos);
            self.index = match requested_index(&self.files, &abs) {
                Some(i) => i,
                None => {
                    self.files.insert(0, abs);
                    0
                }
            };
        } else {
            self.files = vec![abs];
            self.index = 0;
        }
        self.load_current_impl(false, sync_initial);
    }

    fn relist_folder(&mut self) {
        let Some(ref d) = self.dir.clone() else {
            return;
        };
        let prev = self.current_path.clone();
        let items = list_folder_images(d, None, self.cfg.show_videos);
        if items.is_empty() {
            self.stop_video();
            self.files.clear();
            self.index = 0;
            self.current_path = None;
            self.image_path = None;
            self.image = None;
            self.loading_path = None;
            self.camera = CameraInfo::default();
            self.error_msg = Some((
                i18n::tr("There are no pictures in this folder.").into(),
                d.to_string_lossy().to_string(),
            ));
            self.sync_window_title();
            return;
        }
        self.files = items;
        if let Some(ref cur) = prev {
            if let Some(pos) = self.files.iter().position(|p| p == cur) {
                self.index = pos;
                self.strip_offset_dp = -(self.index as f32 * 92.0 + 46.0);
                self.schedule_prefetch();
                return;
            }
        }
        self.index = 0;
        self.load_current(false);
    }

    fn apply_decoded_image(
        &mut self,
        path: PathBuf,
        img: DecodedImage,
        camera: CameraInfo,
        decode_ms: f64,
        keep_same_view: bool,
    ) {
        self.decode_ms = decode_ms;
        self.camera = camera;
        let anim_delay = if img.frames.len() > 1 {
            Some(img.frames[0].delay_ms)
        } else {
            None
        };
        let (iw, ih) = (img.w, img.h);
        self.image_path = Some(path);
        self.image = Some(img);
        self.error_msg = None;
        self.loading_path = None;
        self.anim_paused = false;
        self.next_anim_at = anim_delay.map(|ms| Instant::now() + Duration::from_millis(ms as u64));

        if !keep_same_view {
            if self.cfg.keep_zoom {
                if let Some((kz, rx, ry)) = self.kept_view {
                    self.zoom = Some(kz.clamp(self.min_zoom(), self.max_zoom()));
                    self.cx = rx * iw as f32;
                    self.cy = ry * ih as f32;
                    self.clamp_pan();
                } else {
                    self.zoom = None;
                    self.cx = iw as f32 * 0.5;
                    self.cy = ih as f32 * 0.5;
                }
            } else {
                self.zoom = None;
                self.cx = iw as f32 * 0.5;
                self.cy = ih as f32 * 0.5;
            }
        } else {
            self.cx = iw as f32 * 0.5;
            self.cy = ih as f32 * 0.5;
            self.clamp_pan();
        }
    }

    fn schedule_prefetch(&self) {
        let n = self.files.len();
        if n <= 1 {
            return;
        }
        let mut paths = Vec::with_capacity(4);
        for offset in [1isize, -1, 2, -2] {
            let idx = (self.index as isize + offset).rem_euclid(n as isize) as usize;
            if idx != self.index {
                let p = &self.files[idx];
                if !paths.contains(p) {
                    paths.push(p.clone());
                }
            }
        }
        if !paths.is_empty() {
            self.loader.request_prefetch(self.decode_gen, paths);
        }
    }

    fn enqueue_missing_thumbs(&self) {
        if !self.cfg.filmstrip || self.layout.missing_thumbs.is_empty() {
            return;
        }
        let bw = dp(84, self.scale).max(16) as u32;
        let bh = dp(64, self.scale).max(16) as u32;
        for p in &self.layout.missing_thumbs {
            self.loader.request_thumb(p.clone(), bw, bh);
        }
    }

    fn poll_loader(&mut self) -> bool {
        let events = self.loader.poll_results();
        if events.is_empty() {
            return false;
        }
        let mut dirty = false;
        for ev in events {
            match ev {
                LoaderEvent::Current { gen, path, result } => {
                    if gen == self.decode_gen && self.current_path.as_deref() == Some(path.as_path()) {
                        self.loading_path = None;
                        match *result {
                            Ok((img, cam, ms)) => {
                                self.apply_decoded_image(path, img, cam, ms, false);
                            }
                            Err(e) => {
                                self.image_path = None;
                                self.image = None;
                                self.camera = CameraInfo::default();
                                self.next_anim_at = None;
                                self.error_msg = Some((
                                    open_error_headline(&path).into(),
                                    e,
                                ));
                            }
                        }
                        dirty = true;
                    }
                }
                LoaderEvent::VideoInfo { gen, path, info } => {
                    if gen == self.decode_gen && self.current_path.as_deref() == Some(path.as_path()) {
                        if let Some(ref vi) = info {
                            if let Some(ref mut vp) = self.video_player {
                                if vp.duration_secs <= 0.0 && vi.duration_secs > 0.0 {
                                    vp.duration_secs = vi.duration_secs;
                                }
                            }
                        }
                        self.video_info = info;
                        dirty = true;
                    }
                }
                LoaderEvent::Thumb { path, thumb } => {
                    self.thumbs.insert(path, thumb);
                    if self.cfg.filmstrip {
                        dirty = true;
                    }
                }
            }
        }
        dirty
    }

    fn load_current(&mut self, keep_same_view: bool) {
        self.load_current_impl(keep_same_view, false);
    }

    fn load_current_impl(&mut self, keep_same_view: bool, sync_initial: bool) {
        self.finish_active_annotation();
        self.stop_video();
        if !keep_same_view {
            if let (Some(ref img), Some(z)) = (&self.image, self.zoom) {
                self.kept_view = Some((z, self.cx / img.w.max(1) as f32, self.cy / img.h.max(1) as f32));
            } else {
                self.kept_view = None;
            }
        }
        self.decode_gen = self.decode_gen.wrapping_add(1);
        let gen = self.decode_gen;
        self.loader.set_latest_gen(gen);

        let Some(path) = self.files.get(self.index).cloned() else {
            self.current_path = None;
            self.image_path = None;
            self.image = None;
            self.loading_path = None;
            self.camera = CameraInfo::default();
            self.error_msg = Some((
                i18n::tr("There are no more pictures in this folder.").into(),
                String::new(),
            ));
            self.sync_window_title();
            return;
        };

        self.current_path = Some(path.clone());
        self.sync_window_title();

        // Center filmstrip on selected item immediately (even before async decode finishes!)
        self.strip_offset_dp = -(self.index as f32 * 92.0 + 46.0);
        self.info_scroll_px = 0;

        // Missing, a broken link, a pipe or a device: say so for this very path (never wait on
        // it, never hand it to a decoder or to mpv).
        if let Err(u) = media::check_openable(&path) {
            self.image_path = None;
            self.image = None;
            self.camera = CameraInfo::default();
            self.loading_path = None;
            self.next_anim_at = None;
            self.zoom_popup_open = false;
            self.error_msg = Some((unopenable_headline(&u).into(), path.to_string_lossy().into_owned()));
            self.schedule_prefetch();
            return;
        }

        // Video file: launch embedded `mpv --wid` cleanly in child viewport window!
        if is_video_path(&path) {
            self.image_path = None;
            self.image = None;
            self.camera = CameraInfo::default();
            self.loading_path = None;
            self.error_msg = None;
            self.next_anim_at = None;
            self.zoom = None;
            self.zoom_popup_open = false;
            let show_bar = !self.fullscreen || self.show_overlay;
            let vp_rect = compute_video_viewport(self.canvas_rect(), self.scale, show_bar);
            match MpvPlayer::spawn(
                &self.conn,
                self.screen_num,
                self.win,
                vp_rect,
                &path,
                self.video_volume,
                self.video_muted,
            ) {
                Ok(vp) => {
                    self.video_player = Some(vp);
                }
                Err(e) => {
                    self.error_msg = Some((
                        i18n::tr("Could not start embedded video player (mpv).").into(),
                        e,
                    ));
                }
            }
            self.loader.request_video_info(gen, path);
            self.schedule_prefetch();
            return;
        }

        // Image file: check LRU cache first for instant < 0.05 ms flip!
        if let Some((img, cam)) = self.loader.cache_get(&path) {
            self.apply_decoded_image(path, img, cam, 0.0, keep_same_view);
            self.schedule_prefetch();
            return;
        }

        if sync_initial {
            let t0 = Instant::now();
            match decode_image_file(&path) {
                Ok(img) => {
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let cam = read_camera_info(&path);
                    self.loader.cache_put(path.clone(), img.clone(), cam.clone());
                    self.apply_decoded_image(path, img, cam, ms, keep_same_view);
                }
                Err(e) => {
                    self.image_path = None;
                    self.image = None;
                    self.camera = CameraInfo::default();
                    self.loading_path = None;
                    self.next_anim_at = None;
                    self.error_msg = Some((
                        open_error_headline(&path).into(),
                        e,
                    ));
                }
            }
            self.schedule_prefetch();
            return;
        }

        // Non-blocking background decode on Lane A!
        if !keep_same_view && !self.cfg.keep_zoom {
            self.zoom = None;
        }
        self.loading_path = Some((path.clone(), Instant::now()));
        self.error_msg = None;
        self.next_anim_at = None;
        self.loader.request_current(gen, path);
        self.schedule_prefetch();
    }

    fn navigate(&mut self, delta: isize) {
        if self.files.is_empty() || delta == 0 {
            return;
        }
        let n = self.files.len() as isize;
        if self.slideshow && self.cfg.shuffle && n > 2 {
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            self.index = shuffle_pick(n as usize, self.index, seed);
        } else {
            let next = self.index as isize + delta;
            if next < 0 || next >= n {
                if self.slideshow && !self.cfg.loop_show {
                    self.leave_fullscreen();
                    return;
                }
                self.index = next.rem_euclid(n) as usize;
            } else {
                self.index = next as usize;
            }
        }
        self.load_current(false);
        if self.slideshow && !self.slide_paused {
            self.next_slide_at = Some(Instant::now() + Duration::from_millis(self.cfg.slideshow_speed as u64));
        }
    }

    fn go_to(&mut self, idx: usize) {
        if self.files.is_empty() {
            return;
        }
        self.index = idx.min(self.files.len() - 1);
        self.load_current(false);
    }

    // -----------------------------------------------------------------------
    // Transform, Clipboard, Delete/Undo, External Actions
    // -----------------------------------------------------------------------

    fn rotate(&mut self, quarter_turns: i32) {
        // Ensure any just-completed async decode is applied before rotating!
        self.poll_loader();
        if !can_rotate_loaded_image(
            self.loading_path.is_some(),
            self.image.is_some(),
            self.current_path.as_deref(),
            self.image_path.as_deref(),
        ) {
            if self.loading_path.is_some() || self.image_path != self.current_path {
                self.flash(i18n::tr("Loading..."), 900);
            }
            return;
        }
        self.finish_active_annotation();
        let Some(ref mut img) = self.image else {
            return;
        };
        let (old_w, old_h) = (img.w, img.h);
        let cw = quarter_turns.rem_euclid(4) == 1;
        if cw {
            img.rotate_cw();
        } else {
            img.rotate_ccw();
        }
        let (iw, ih) = (img.w, img.h);
        if let Some(ref p) = self.current_path {
            let key = slide_key(p);
            if let Some(sa) = self.annotations.get_mut(&key) {
                if cw {
                    sa.rotate_cw(old_w, old_h);
                } else {
                    sa.rotate_ccw(old_w, old_h);
                }
            }
        }
        let save_res = if let Some(ref path) = self.current_path {
            save_rotated_image(path, img, quarter_turns)
        } else {
            Ok(false)
        };
        if let Some(ref p) = self.current_path {
            self.thumbs.forget(p);
            self.loader.cache_put(p.clone(), img.clone(), self.camera.clone());
        }
        self.cx = iw as f32 * 0.5;
        self.cy = ih as f32 * 0.5;
        self.clamp_pan();
        match save_res {
            Ok(true) => {}
            Ok(false) => self.flash(i18n::tr("Turned on screen only"), 1800),
            Err(e) => self.flash(format!("{}: {e}", i18n::tr("Turned on screen only")), 2200),
        }
    }

    fn flip(&mut self, horizontal: bool) {
        self.finish_active_annotation();
        let Some(ref mut img) = self.image else {
            return;
        };
        let (iw, ih) = (img.w, img.h);
        if horizontal {
            img.flip_h();
            if let Some(ref p) = self.current_path {
                if let Some(sa) = self.annotations.get_mut(&slide_key(p)) {
                    sa.flip_h(iw);
                }
            }
            self.flash(i18n::tr("Flipped on screen only"), 1200);
        } else {
            img.flip_v();
            if let Some(ref p) = self.current_path {
                if let Some(sa) = self.annotations.get_mut(&slide_key(p)) {
                    sa.flip_v(ih);
                }
            }
            self.flash(i18n::tr("Flipped on screen only"), 1200);
        }
    }

    fn copy_image(&mut self) {
        self.finish_active_annotation();
        let (Some(ref path), Some(ref img)) = (&self.current_path, &self.image) else {
            return;
        };
        let key = slide_key(path);
        let png_res = if let Some(sa) = self.annotations.get(&key).filter(|a| !a.strokes.is_empty()) {
            composite_annotations_rgba(img.w, img.h, &img.rgba, &sa.strokes)
                .and_then(|rgba| rgba_to_png_bytes(img.w, img.h, rgba))
        } else {
            img.to_png_bytes()
        };
        if let Ok(png) = png_res {
            self.clipboard
                .set_image(&self.conn, self.win, &self.atoms, path, png);
            self.flash(i18n::tr("Copied"), 900);
        }
    }

    fn copy_path(&mut self) {
        if let Some(ref p) = self.current_path {
            self.clipboard.set_text(
                &self.conn,
                self.win,
                &self.atoms,
                p.to_string_lossy().to_string(),
            );
            self.flash(i18n::tr("Path copied"), 900);
        }
    }

    fn request_delete(&mut self) {
        let Some(ref p) = self.current_path else {
            return;
        };
        let fname = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| i18n::tr("this picture").into());
        self.modal = ModalState::DeleteConfirm { filename: fname };
    }

    fn execute_delete(&mut self) {
        self.modal = ModalState::None;
        let Some(path) = self.current_path.clone() else {
            return;
        };
        self.stop_video();
        // Already gone (deleted or moved by another program): nothing to put in the Recycle
        // Bin, so just drop it from the list instead of failing with "Could not delete".
        if fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            self.drop_from_list(&path, i18n::tr("There are no more pictures in this folder."), "");
            self.flash(i18n::tr("This picture was already moved or deleted"), 1800);
            return;
        }
        match move_to_trash(&path) {
            Ok(entry) => {
                self.annotations.remove(&slide_key(&path));
                self.rebuild_dirty_files();
                self.undo_stack.push(UndoAction::Trash(entry));
                if self.undo_stack.len() > 20 {
                    self.undo_stack.remove(0);
                }
                self.drop_from_list(
                    &path,
                    i18n::tr("There are no more pictures in this folder."),
                    i18n::tr("Ctrl+Z puts the deleted picture back."),
                );
                self.flash(i18n::tr("Moved to the Recycle Bin — Ctrl+Z to undo"), 1800);
            }
            Err(e) => {
                self.flash(format!("{}: {e}", i18n::tr("Failed")), 2200);
            }
        }
    }

    /// Remove `path` from the folder list and show the next picture (or the empty state).
    fn drop_from_list(&mut self, path: &Path, empty_title: &str, empty_hint: &str) {
        self.thumbs.forget(path);
        self.loader.cache_invalidate(path);
        let Some(pos) = self.files.iter().position(|p| p == path) else {
            return;
        };
        self.files.remove(pos);
        if self.files.is_empty() {
            self.index = 0;
            self.current_path = None;
            self.image_path = None;
            self.image = None;
            self.loading_path = None;
            self.error_msg = Some((empty_title.into(), empty_hint.into()));
            self.sync_window_title();
        } else {
            self.index = pos.min(self.files.len() - 1);
            self.load_current(false);
        }
    }

    fn undo_delete(&mut self) {
        let Some(action) = self.undo_stack.pop() else {
            return;
        };
        match action {
            UndoAction::Trash(entry) => match restore_from_trash(&entry) {
                Ok(()) => {
                    self.open_path(&entry.orig_path);
                    self.flash(i18n::tr("Restored from Recycle Bin"), 1100);
                }
                Err(e) => {
                    self.flash(format!("{}: {e}", i18n::tr("Failed")), 2000);
                }
            },
            UndoAction::Move { orig_path, moved_path } => {
                match crate::media::rename_noreplace(&moved_path, &orig_path) {
                    Ok(()) => {
                        self.open_path(&orig_path);
                        self.flash(i18n::tr("Move undone"), 1200);
                    }
                    Err(e) => {
                        self.flash(format!("{}: {e}", i18n::tr("Failed")), 2000);
                    }
                }
            }
        }
    }

    fn remember_target_folder(&mut self, dir: &Path) {
        self.recent_folders.retain(|d| d != dir);
        self.recent_folders.insert(0, dir.to_path_buf());
        self.recent_folders.truncate(8);
    }

    fn execute_move_to_dir(&mut self, dst_dir: &Path) {
        let Some(path) = self.current_path.clone() else {
            return;
        };
        self.stop_video();
        match move_file_to_dir(&path, dst_dir) {
            Ok(dest) => {
                self.annotations.remove(&slide_key(&path));
                self.rebuild_dirty_files();
                self.remember_target_folder(dst_dir);
                self.undo_stack.push(UndoAction::Move {
                    orig_path: path.clone(),
                    moved_path: dest,
                });
                if self.undo_stack.len() > 20 {
                    self.undo_stack.remove(0);
                }
                self.thumbs.forget(&path);
                self.loader.cache_invalidate(&path);
                if let Some(pos) = self.files.iter().position(|p| p == &path) {
                    self.files.remove(pos);
                    if self.files.is_empty() {
                        self.index = 0;
                        self.current_path = None;
                        self.image_path = None;
                        self.image = None;
                        self.loading_path = None;
                        self.error_msg = Some((
                            i18n::tr("There are no more pictures in this folder.").into(),
                            i18n::tr("Ctrl+Z moves the picture back.").into(),
                        ));
                        self.sync_window_title();
                    } else {
                        self.index = pos.min(self.files.len() - 1);
                        self.load_current(false);
                    }
                }
                let folder_name = dst_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("folder");
                let msg = if i18n::current_locale() == "en" {
                    format!("Moved to {folder_name} — Ctrl+Z to undo")
                } else {
                    format!("{}: {folder_name} — {}", i18n::tr("Move"), i18n::tr("Undo (Ctrl+Z)"))
                };
                self.flash(msg, 1800);
            }
            Err(e) => self.flash(format!("{}: {e}", i18n::tr("Failed")), 2200),
        }
    }

    fn execute_copy_to_dir(&mut self, dst_dir: &Path) {
        let Some(path) = self.current_path.clone() else {
            return;
        };
        match copy_file_to_dir(&path, dst_dir) {
            Ok(_) => {
                self.remember_target_folder(dst_dir);
                let folder_name = dst_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("folder");
                let msg = if i18n::current_locale() == "en" {
                    format!("Copied to {folder_name}")
                } else {
                    format!("{}: {folder_name}", i18n::tr("Copied"))
                };
                self.flash(msg, 1400);
            }
            Err(e) => self.flash(format!("{}: {e}", i18n::tr("Failed")), 2200),
        }
    }

    fn pick_folder_dialog(&self) -> Option<PathBuf> {
        let start = self
            .dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| env::var("HOME").unwrap_or_else(|_| "/".into()));
        let out = Command::new("zenity")
            .args(["--file-selection", "--directory", "--filename", &format!("{start}/")])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .or_else(|| {
                Command::new("kdialog")
                    .args(["--getexistingdirectory", &start])
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
            })?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() { None } else { Some(PathBuf::from(s)) }
    }

    /// Edit needs a decoded picture: a damaged / missing file or a playing video can't be edited.
    fn can_edit_current(&self) -> bool {
        self.can_paint && self.current_path.is_some() && self.video_player.is_none() && self.error_msg.is_none()
    }

    fn edit_in_paint(&mut self) {
        if !self.can_edit_current() {
            return;
        }
        let Some(ref path) = self.current_path else {
            return;
        };
        if let Some(mut cmd) = find_paint_command() {
            cmd.push(path.to_string_lossy().to_string());
            spawn_detached(&cmd);
            self.flash(i18n::tr("Opening in Paint"), 1200);
        }
    }

    fn show_in_folder(&mut self) {
        let Some(ref path) = self.current_path else {
            return;
        };
        let pstr = path.to_string_lossy().to_string();
        if Command::new("which")
            .arg("nfua-explorer")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            spawn_detached(&["nfua-explorer".into(), "--select".into(), pstr]);
        } else if let Some(parent) = path.parent() {
            spawn_detached(&["xdg-open".into(), parent.to_string_lossy().to_string()]);
        }
    }

    fn open_file_dialog(&mut self) {
        let start = self
            .dir
            .as_ref()
            .map(|d| d.to_string_lossy().to_string())
            .unwrap_or_else(|| env::var("HOME").unwrap_or_else(|_| "/".into()));
        if let Ok(out) = Command::new("zenity")
            .args([
                "--file-selection",
                &format!("--title={}", i18n::tr("Open")),
                &format!("--filename={start}/"),
            ])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    self.open_path(Path::new(&s));
                }
            }
        }
    }

    fn make_copy_dialog(&mut self) {
        let Some(ref path) = self.current_path else {
            return;
        };
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("png");
        let suggested = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{stem} - Copy.{ext}"));
        if let Ok(out) = Command::new("zenity")
            .args([
                "--file-selection",
                "--save",
                "--confirm-overwrite",
                &format!(
                    "--title={}",
                    i18n::tr("Make a copy...")
                        .trim_end_matches("...")
                        .trim_end_matches('…')
                ),
                &format!("--filename={}", suggested.display()),
            ])
            .output()
        {
            if out.status.success() {
                let dst = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
                if !dst.as_os_str().is_empty() && dst != *path {
                    match fs::copy(path, &dst) {
                        Ok(_) => self.flash(i18n::tr("Copy saved"), 1200),
                        Err(e) => self.flash(format!("{}: {e}", i18n::tr("Failed")), 2000),
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Fullscreen & Slideshow
    // -----------------------------------------------------------------------

    fn enter_fullscreen(&mut self) {
        if self.fullscreen {
            return;
        }
        self.save_geometry_snapshot();
        self.was_maximized_before_full = self.maximized;
        self.fullscreen = true;
        self.zoom_popup_open = false;
        self.show_overlay = true;
        self.last_activity = Instant::now();
        send_net_wm_state(
            &self.conn,
            self.root,
            self.win,
            &self.atoms,
            true,
            self.atoms.net_wm_state_fullscreen,
            0,
        );
    }

    fn leave_fullscreen(&mut self) {
        self.slideshow = false;
        self.slide_paused = false;
        self.next_slide_at = None;
        if !self.fullscreen {
            return;
        }
        self.fullscreen = false;
        self.show_overlay = false;
        self.cursors.set(&self.conn, self.win, CursorKind::Default);
        send_net_wm_state(
            &self.conn,
            self.root,
            self.win,
            &self.atoms,
            false,
            self.atoms.net_wm_state_fullscreen,
            0,
        );
    }

    fn toggle_fullscreen(&mut self) {
        if self.fullscreen || self.slideshow {
            self.leave_fullscreen();
        } else {
            self.enter_fullscreen();
        }
    }

    fn start_slideshow(&mut self) {
        if self.files.is_empty() {
            return;
        }
        self.enter_fullscreen();
        self.slideshow = true;
        self.slide_paused = false;
        self.zoom = None;
        self.next_slide_at = Some(Instant::now() + Duration::from_millis(self.cfg.slideshow_speed as u64));
        self.flash(i18n::tr("Slide show — Esc to stop, Space to pause"), 1600);
    }

    fn toggle_slideshow_pause(&mut self) {
        if !self.slideshow {
            self.start_slideshow();
            return;
        }
        self.slide_paused = !self.slide_paused;
        if self.slide_paused {
            self.next_slide_at = None;
            self.flash(i18n::tr("Paused"), 900);
        } else {
            self.next_slide_at = Some(Instant::now() + Duration::from_millis(self.cfg.slideshow_speed as u64));
            self.flash(i18n::tr("Playing"), 900);
        }
    }

    // -----------------------------------------------------------------------
    // Window Geometry Save (Exact Outer Origin minus `_NET_FRAME_EXTENTS`)
    // -----------------------------------------------------------------------

    fn save_geometry_snapshot(&mut self) {
        if self.fullscreen {
            return;
        }
        let (wm_full, is_max) = query_wm_state(&self.conn, self.win, &self.atoms);
        self.maximized = is_max;
        if snapshot_is_normal_geometry(self.fullscreen, wm_full, is_max, self.win_w, self.win_h) {
            let (ox, oy) = window_outer_origin(&self.conn, self.win, self.root, &self.atoms);
            let lx = (ox as f32 / self.scale).round() as i32;
            let ly = (oy as f32 / self.scale).round() as i32;
            let lw = (self.win_w as f32 / self.scale).round() as i32;
            let lh = (self.win_h as f32 / self.scale).round() as i32;
            self.last_normal_geo = [lx, ly, lw, lh];
        }
    }

    fn persist_geometry(&mut self) {
        self.save_geometry_snapshot();
        self.cfg.geometry = Some(self.last_normal_geo);
        self.cfg.maximized = self.maximized;
        self.cfg.save_keys(&self.cfg_path, &["geometry", "maximized"]);
    }

    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    fn paint_buffer_only(&mut self) {
        self.surface
            .ensure_size(&self.conn, self.win_w.max(1) as u32, self.win_h.max(1) as u32);
        let now = Instant::now();
        let toast = self
            .toast
            .as_ref()
            .and_then(|(s, until)| if now < *until { Some(s.as_str()) } else { None });
        let show_nav = self.nav_until.is_some_and(|u| now < u) || self.dragging_nav;
        let err = self
            .error_msg
            .as_ref()
            .map(|(t, d)| (t.as_str(), d.as_str()));
        let show_loading = self
            .loading_path
            .as_ref()
            .is_some_and(|(_, started)| now.duration_since(*started) >= Duration::from_millis(120));
        let video_hud = self.video_player.as_ref().map(|vp| vp.hud_state());
        let cur_key = self.current_slide_key();
        let cur_annot = cur_key.as_ref().and_then(|k| self.annotations.get(k));
        let current_strokes: &[Stroke] = cur_annot.map(|a| a.strokes.as_slice()).unwrap_or(&[]);
        let current_dirty = cur_annot.is_some_and(SlideAnnotations::is_dirty);
        let current_can_undo = cur_annot.is_some_and(SlideAnnotations::can_undo);
        let current_can_redo = cur_annot.is_some_and(SlideAnnotations::can_redo);
        let current_can_save = self
            .image
            .as_ref()
            .zip(self.current_path.as_deref())
            .is_some_and(|(img, p)| can_overwrite_annotated_image(img, p));
        let snap = ViewSnapshot {
            win_w: self.win_w,
            win_h: self.win_h,
            scale: self.scale,
            pal: &self.pal,
            dark_pal: &self.dark_pal,
            cfg: &self.cfg,
            files: &self.files,
            index: self.index,
            current_path: self.current_path.as_deref(),
            image: self.image.as_ref(),
            camera: &self.camera,
            video_hud,
            video_info: self.video_info.as_ref(),
            loading: show_loading,
            error_msg: err,
            is_fit: self.zoom.is_none(),
            eff_zoom: self.eff_zoom(),
            fit_scale: self.fit_scale(),
            min_zoom: self.min_zoom(),
            max_zoom: self.max_zoom(),
            cx: self.cx,
            cy: self.cy,
            fullscreen: self.fullscreen,
            slideshow: self.slideshow,
            slide_paused: self.slide_paused,
            show_overlay: self.show_overlay,
            show_nav,
            zoom_popup_open: self.zoom_popup_open,
            toast,
            hover_action: self.hover_action,
            press_action: self.press_action,
            strip_offset_dp: self.strip_offset_dp,
            info_scroll_px: self.info_scroll_px,
            modal: &self.modal,
            can_paint: self.can_edit_current(),
            modern_ui: self.modern_ui,
            annotate_mode: self.annotate_mode,
            annot_settings: &self.annot_settings,
            current_strokes,
            active_stroke: self.active_stroke.as_ref(),
            current_dirty,
            current_can_undo,
            current_can_redo,
            current_can_save,
            dirty_files: &self.dirty_files,
        };
        self.layout = render_frame(
            &mut self.surface,
            &mut self.text,
            &mut self.glyphs,
            &self.thumbs,
            &snap,
        );
        self.info_scroll_px = self
            .info_scroll_px
            .clamp(0, self.layout.info_vscroll.map_or(0, |s| s.max_scroll));
        if let ModalState::Properties { ref mut scroll_px } = self.modal {
            *scroll_px = (*scroll_px)
                .clamp(0, self.layout.props_vscroll.map_or(0, |s| s.max_scroll));
        }
    }

    fn paint(&mut self) {
        self.paint_buffer_only();
        let _ = self.surface.present(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
        self.sync_video_window();
        self.enqueue_missing_thumbs();
    }

    // -----------------------------------------------------------------------
    // Menus & Actions (Seamless Menubar Flyover + Zero-Ghost Submenus)
    // -----------------------------------------------------------------------

    fn refresh_dynamic_menus(&mut self) {
        self.folder_targets_cache =
            collect_target_folders(&self.recent_folders, self.dir.as_deref());
        self.open_with_cache = self
            .current_path
            .as_ref()
            .map(|p| discover_open_with_apps(p))
            .unwrap_or_default();
    }

    fn build_menubar_items(&mut self, midx: usize) -> Vec<MenuItem> {
        let have = self.current_path.is_some();
        let can_paint = self.can_edit_current();
        match midx {
            0 => {
                self.folder_targets_cache =
                    collect_target_folders(&self.recent_folders, self.dir.as_deref());
                let undo_lbl = self.undo_stack.last().map(|u| match u {
                    UndoAction::Trash(t) => {
                        let n = t
                            .orig_path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if i18n::current_locale() == "en" {
                            format!("Undo delete of {n}")
                        } else {
                            format!("{}: {} — {n}", i18n::tr("Undo"), i18n::tr("Delete"))
                        }
                    }
                    UndoAction::Move { orig_path, .. } => {
                        let n = orig_path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if i18n::current_locale() == "en" {
                            format!("Undo move of {n}")
                        } else {
                            format!("{}: {} — {n}", i18n::tr("Undo"), i18n::tr("Move"))
                        }
                    }
                });
                let can_annotate = self.image.is_some() && self.video_player.is_none();
                build_file_menu(
                    have,
                    can_paint,
                    can_annotate,
                    self.annotate_mode,
                    self.current_is_dirty(),
                    undo_lbl.as_deref(),
                    &self.folder_targets_cache,
                )
            }
            1 => {
                self.open_with_cache = self
                    .current_path
                    .as_ref()
                    .map(|p| discover_open_with_apps(p))
                    .unwrap_or_default();
                build_open_menu(have, can_paint, &self.open_with_cache)
            }
            _ => build_view_menu(&self.cfg, self.fullscreen, !self.files.is_empty()),
        }
    }

    fn open_menubar_loop(&mut self, initial_idx: usize) {
        let (wx, wy) = window_client_origin(&self.conn, self.win, self.root);
        let actions = [HitAction::MenuFile, HitAction::MenuOpen, HitAction::MenuView];
        let mut menubar_rects: Vec<(i32, i32, i32, i32)> = Vec::with_capacity(3);
        for act in actions {
            if let Some(h) = self.layout.hits.iter().find(|h| h.action == act) {
                menubar_rects.push((wx + h.rect.x, wy + h.rect.y, h.rect.w, h.rect.h));
            } else {
                menubar_rects.push((wx, wy, 0, 0));
            }
        }

        let mut midx = initial_idx.min(2);
        let light_override = Some(!self.pal.dark);
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;

        loop {
            self.press_action = Some(actions[midx]);
            self.paint();

            let items = self.build_menubar_items(midx);
            let (ax, ay, _, ah) = menubar_rects[midx];
            let surf_ptr = &self.surface as *const ShmSurface;
            let conn_ref = &self.conn;
            let mut on_expose = || {
                // Re-present host buffer immediately on uncomposited X11 when submenus close/switch
                let surf = unsafe { &*surf_ptr };
                let _ = surf.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            match show_menubar_menu_with_expose(
                &self.conn,
                self.screen_num,
                &mut self.text,
                &mut self.menu_icons,
                &items,
                ax,
                ay + ah,
                self.scale,
                None,
                light_override,
                Some(&mut on_expose),
                &menubar_rects,
                midx,
            ) {
                MenuOutcome::SwitchMenu(next) if next < 3 => {
                    midx = next;
                }
                MenuOutcome::Picked(id) => {
                    self.press_action = None;
                    self.dispatch_menu_id(&id);
                    break;
                }
                _ => {
                    self.press_action = None;
                    break;
                }
            }
        }
        self.paint();
    }

    fn open_popup_menu(&mut self, items: Vec<MenuItem>, root_x: i32, root_y: i32) {
        let light_override = Some(!self.pal.dark);
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let surf_ptr = &self.surface as *const ShmSurface;
        let conn_ref = &self.conn;
        let mut on_expose = || {
            // Re-present host buffer immediately on uncomposited X11 when submenus close
            let surf = unsafe { &*surf_ptr };
            let _ = surf.present(conn_ref, win, gc, depth);
            let _ = conn_ref.flush();
        };
        let chosen = show_context_menu_with_expose(
            &self.conn,
            self.screen_num,
            &mut self.text,
            &mut self.menu_icons,
            &items,
            root_x,
            root_y,
            self.scale,
            None,
            light_override,
            Some(&mut on_expose),
        );
        self.press_action = None;
        if let Some(id) = chosen {
            self.dispatch_menu_id(&id);
        }
        self.paint();
    }

    fn dispatch_menu_id(&mut self, id: &str) {
        match id {
            "open_dialog" => self.open_file_dialog(),
            "toggle_annotate" => self.toggle_annotate_mode(),
            "save_annotations" => {
                self.save_current_annotations();
            }
            "make_copy" => self.make_copy_dialog(),
            "copy" => self.copy_image(),
            "copy_path" => self.copy_path(),
            "show_folder" => self.show_in_folder(),
            "edit_paint" => self.edit_in_paint(),
            "open_default_ext" => {
                if let Some(ref p) = self.current_path {
                    spawn_detached(&["xdg-open".into(), p.to_string_lossy().to_string()]);
                }
            }
            "delete" => self.request_delete(),
            "undo" => self.undo_delete(),
            "properties" => {
                if self.current_path.is_some() {
                    self.modal = ModalState::Properties { scroll_px: 0 };
                }
            }
            "exit" => self.request_close(),
            "toggle_info" => {
                self.cfg.info_panel = !self.cfg.info_panel;
                self.cfg.save_keys(&self.cfg_path, &["info_panel"]);
                self.clamp_pan();
            }
            "toggle_filmstrip" => {
                self.cfg.filmstrip = !self.cfg.filmstrip;
                self.cfg.save_keys(&self.cfg_path, &["filmstrip"]);
                self.clamp_pan();
            }
            "toggle_videos" => {
                self.cfg.show_videos = !self.cfg.show_videos;
                self.cfg.save_keys(&self.cfg_path, &["show_videos"]);
                self.relist_folder();
            }
            "toggle_full" => self.toggle_fullscreen(),
            "exit_full" => self.leave_fullscreen(),
            "start_slideshow" => self.start_slideshow(),
            "slide_toggle" => self.toggle_slideshow_pause(),
            "nav_next" => self.navigate(1),
            "nav_prev" => self.navigate(-1),
            "toggle_shuffle" => {
                self.cfg.shuffle = !self.cfg.shuffle;
                self.cfg.save_keys(&self.cfg_path, &["shuffle"]);
            }
            "toggle_loop" => {
                self.cfg.loop_show = !self.cfg.loop_show;
                self.cfg.save_keys(&self.cfg_path, &["loop"]);
            }
            "speed_7000" => self.set_slideshow_speed(7000),
            "speed_4000" => self.set_slideshow_speed(4000),
            "speed_2000" => self.set_slideshow_speed(2000),
            "trans_checker" => self.set_transparency("checker"),
            "trans_dark" => self.set_transparency("dark"),
            "trans_light" => self.set_transparency("light"),
            "rot_cw" => self.rotate(1),
            "rot_ccw" => self.rotate(-1),
            "flip_h" => self.flip(true),
            "flip_v" => self.flip(false),
            "zoom_fit" => {
                self.zoom = None;
                self.flash(format_pct(self.eff_zoom()), 900);
            }
            "zoom_actual" => self.set_zoom(1.0, None, true),
            "zoom_fill" => {
                if let Some(ref img) = self.image {
                    let cr = self.canvas_rect();
                    let z = (cr.w as f32 / img.w.max(1) as f32).max(cr.h as f32 / img.h.max(1) as f32);
                    self.set_zoom(z, None, true);
                }
            }
            "zoom_toggle" => self.toggle_fit_actual(None),
            "toggle_keep_zoom" => {
                self.cfg.keep_zoom = !self.cfg.keep_zoom;
                self.cfg.save_keys(&self.cfg_path, &["keep_zoom"]);
            }
            "toggle_smooth_zoom" => {
                self.cfg.smooth_zoom = !self.cfg.smooth_zoom;
                self.cfg.save_keys(&self.cfg_path, &["smooth_zoom"]);
            }
            "toggle_anim_pause" => {
                self.anim_paused = !self.anim_paused;
                self.flash(i18n::tr(if self.anim_paused { "Paused" } else { "Playing" }), 900);
            }
            "help_about" => {
                self.modal = ModalState::HelpAbout;
            }
            "move_to_browse" => {
                if let Some(d) = self.pick_folder_dialog() {
                    self.execute_move_to_dir(&d);
                }
            }
            "copy_to_browse" => {
                if let Some(d) = self.pick_folder_dialog() {
                    self.execute_copy_to_dir(&d);
                }
            }
            other if other.starts_with("move_to_dir_") => {
                if let Ok(idx) = other["move_to_dir_".len()..].parse::<usize>() {
                    if let Some((_, dir)) = self.folder_targets_cache.get(idx).cloned() {
                        self.execute_move_to_dir(&dir);
                    }
                }
            }
            other if other.starts_with("copy_to_dir_") => {
                if let Ok(idx) = other["copy_to_dir_".len()..].parse::<usize>() {
                    if let Some((_, dir)) = self.folder_targets_cache.get(idx).cloned() {
                        self.execute_copy_to_dir(&dir);
                    }
                }
            }
            other if other.starts_with("open_app_") => {
                if let Ok(idx) = other["open_app_".len()..].parse::<usize>() {
                    if let (Some(app), Some(path)) =
                        (self.open_with_cache.get(idx).cloned(), self.current_path.clone())
                    {
                        if let Some(argv) = expand_desktop_exec(&app.exec, &path) {
                            spawn_detached(&argv);
                            let msg = if i18n::current_locale() == "en" {
                                format!("Opening in {}", app.name)
                            } else {
                                format!("{}: {}", i18n::tr("Open"), app.name)
                            };
                            self.flash(msg, 1200);
                        }
                    }
                }
            }
            other if other.starts_with("zoom_pct_") => {
                if let Ok(p) = other["zoom_pct_".len()..].parse::<u32>() {
                    self.set_zoom(p as f32 / 100.0, None, true);
                }
            }
            _ => {}
        }
    }

    fn set_slideshow_speed(&mut self, ms: i64) {
        self.cfg.slideshow_speed = ms;
        self.cfg.save_keys(&self.cfg_path, &["slideshow_speed"]);
        if self.slideshow && !self.slide_paused {
            self.next_slide_at = Some(Instant::now() + Duration::from_millis(ms as u64));
        }
    }

    fn set_transparency(&mut self, key: &str) {
        self.cfg.transparency = key.to_string();
        self.cfg.save_keys(&self.cfg_path, &["transparency"]);
    }

    fn toggle_fit_actual(&mut self, anchor: Option<(f32, f32)>) {
        if self.image.is_none() {
            return;
        }
        if self.zoom.is_none() && (self.fit_scale() - 1.0).abs() > 1e-4 {
            self.set_zoom(1.0, anchor, true);
        } else {
            self.zoom = None;
            self.flash(format_pct(self.eff_zoom()), 900);
        }
    }

    fn trigger_hit(&mut self, act: HitAction, rect: Rect) {
        let (wx, wy) = window_client_origin(&self.conn, self.win, self.root);
        match act {
            HitAction::MenuFile => self.open_menubar_loop(0),
            HitAction::MenuOpen => self.open_menubar_loop(1),
            HitAction::MenuView => self.open_menubar_loop(2),
            HitAction::PercentMenu => {
                let items = build_zoom_menu(
                    self.zoom.is_none(),
                    self.eff_zoom(),
                    self.min_zoom(),
                    self.max_zoom(),
                    &self.cfg,
                );
                let mh = dp(26 * 10 + 30, self.scale);
                self.open_popup_menu(items, wx + rect.x, (wy + rect.y - mh).max(4));
            }
            HitAction::ZoomSliderToggle => {
                self.zoom_popup_open = !self.zoom_popup_open;
            }
            HitAction::ToggleActualFit => self.toggle_fit_actual(None),
            HitAction::Prev | HitAction::OverlayPrev => self.navigate(-1),
            HitAction::Next | HitAction::OverlayNext => self.navigate(1),
            HitAction::PlaySlideshow => {
                if let Some(ref mut vp) = self.video_player {
                    vp.toggle_pause();
                    let paused = vp.paused;
                    self.flash(i18n::tr(if paused { "Paused" } else { "Playing" }), 800);
                } else {
                    self.start_slideshow();
                }
            }
            HitAction::VideoPlayPause => {
                if let Some(ref mut vp) = self.video_player {
                    vp.toggle_pause();
                    let paused = vp.paused;
                    self.flash(i18n::tr(if paused { "Paused" } else { "Playing" }), 800);
                }
            }
            HitAction::VideoMute => {
                if let Some(ref mut vp) = self.video_player {
                    vp.toggle_mute();
                    self.video_muted = vp.muted;
                    self.flash(i18n::tr(if self.video_muted { "Muted" } else { "Unmuted" }), 800);
                }
            }
            HitAction::OverlayPlay => self.toggle_slideshow_pause(),
            HitAction::OverlayExitFull => self.leave_fullscreen(),
            HitAction::RotateLeft => self.rotate(-1),
            HitAction::RotateRight => self.rotate(1),
            HitAction::ToggleAnnotate => self.toggle_annotate_mode(),
            HitAction::AnnotTool(tool) => {
                self.finish_active_annotation();
                self.annot_settings.tool = tool;
            }
            HitAction::AnnotColor(ci) => {
                self.annot_settings.set_active_color_idx(ci);
            }
            HitAction::AnnotSize(sz) => {
                self.annot_settings.size = sz;
            }
            HitAction::AnnotUndo => {
                self.annot_undo();
            }
            HitAction::AnnotRedo => {
                self.annot_redo();
            }
            HitAction::AnnotClear => {
                self.annot_clear();
            }
            HitAction::AnnotSave => {
                self.save_current_annotations();
            }
            HitAction::EditInPaint => self.edit_in_paint(),
            HitAction::Delete => self.request_delete(),
            HitAction::PagePrev => self.step_anim_frame(-1),
            HitAction::PageNext => self.step_anim_frame(1),
            HitAction::FilmstripItem(i) => self.go_to(i),
            HitAction::InfoMapLink => {
                if let Some((lat, lon, _)) = self.camera.gps {
                    let url = format!(
                        "https://www.openstreetmap.org/?mlat={lat:.6}&mlon={lon:.6}#map=16/{lat:.6}/{lon:.6}"
                    );
                    spawn_detached(&["xdg-open".into(), url]);
                }
            }
            HitAction::ModalOk | HitAction::ModalCancel => {
                self.modal = ModalState::None;
            }
            HitAction::ModalDeleteConfirm => {
                self.execute_delete();
            }
            HitAction::ModalSaveAll => {
                self.modal = ModalState::None;
                match self.save_all_annotations() {
                    Ok(_) => {
                        self.running = false;
                    }
                    Err(e) => {
                        self.flash(e, 2400);
                    }
                }
            }
            HitAction::ModalDiscard => {
                self.modal = ModalState::None;
                self.running = false;
            }
        }
    }

    fn update_video_seek_from_x(&mut self, px: i32) {
        let Some(sr) = self.layout.video_seek_rect else {
            return;
        };
        let frac = ((px - sr.x) as f64 / sr.w.max(1) as f64).clamp(0.0, 1.0);
        if let Some(ref mut vp) = self.video_player {
            if vp.duration_secs > 0.05 {
                vp.seek_absolute(frac * vp.duration_secs);
            }
        }
    }

    fn update_video_vol_from_x(&mut self, px: i32) {
        let Some(vr) = self.layout.video_vol_rect else {
            return;
        };
        let frac = ((px - vr.x) as f32 / vr.w.max(1) as f32).clamp(0.0, 1.0);
        let vol = (frac * 100.0).round() as i32;
        if let Some(ref mut vp) = self.video_player {
            vp.set_volume(vol);
            self.video_volume = vp.volume;
            self.video_muted = vp.muted;
        }
    }

    fn step_anim_frame(&mut self, delta: isize) {
        if let Some(ref mut img) = self.image {
            if img.frames.len() > 1 {
                self.anim_paused = true;
                let n = img.frames.len() as isize;
                img.cur_frame = (img.cur_frame as isize + delta).rem_euclid(n) as usize;
                img.rgba = img.frames[img.cur_frame].rgba.clone();
            }
        }
    }

    fn update_zoom_from_slider_y(&mut self, py: i32) {
        let Some(tr) = self.layout.zoom_track_rect else {
            return;
        };
        let pos01 = (1.0 - (py - tr.y) as f32 / tr.h.max(1) as f32).clamp(0.0, 1.0);
        let lo = self.min_zoom().max(0.01);
        let hi = self.max_zoom().max(lo + 0.01);
        let z = lo * (hi / lo).powf(pos01);
        self.set_zoom(z, None, false);
    }

    fn update_pan_from_nav(&mut self, px: i32, py: i32) {
        let (Some(nr), Some(ref img)) = (self.layout.nav_rect, &self.image) else {
            return;
        };
        let k = img.w as f32 / nr.w.max(1) as f32;
        self.cx = (px - nr.x) as f32 * k;
        self.cy = (py - nr.y) as f32 * k;
        self.clamp_pan();
        self.nav_until = Some(Instant::now() + Duration::from_millis(1600));
    }

    // -----------------------------------------------------------------------
    // IPC Status / Hook State
    // -----------------------------------------------------------------------

    fn ipc_state_map(&mut self) -> Map<String, Value> {
        let mut st = shell_theme::status_fields(ThemeTarget::Apps);
        st.insert("windows".into(), json!(1));
        st.insert("visible".into(), json!(true));
        st.insert("index".into(), json!(self.index));
        st.insert("total".into(), json!(self.files.len()));
        st.insert(
            "file".into(),
            json!(self.current_path.as_ref().map(|p| p.to_string_lossy().to_string())),
        );
        st.insert("zoom".into(), json!((self.eff_zoom() * 1000.0).round() / 1000.0));
        st.insert("is_fit".into(), json!(self.zoom.is_none()));
        st.insert("cx".into(), json!(self.cx.round()));
        st.insert("cy".into(), json!(self.cy.round()));
        st.insert(
            "image_size".into(),
            json!(self.image.as_ref().map(|i| [i.w, i.h])),
        );
        st.insert("loading".into(), json!(self.loading_path.is_some()));
        st.insert("error".into(), json!(self.error_msg.as_ref().map(|e| e.0.clone())));
        let is_video = self
            .current_path
            .as_deref()
            .is_some_and(is_video_path);
        st.insert("is_video".into(), json!(is_video));
        let (mpv_pid, mpv_wid, mpv_alive, vp_paused, vp_muted, vp_vol, vp_pos, vp_dur) =
            if let Some(ref mut vp) = self.video_player {
                (
                    Some(vp.pid()),
                    Some(vp.wid()),
                    vp.is_alive(),
                    vp.paused,
                    vp.muted,
                    vp.volume,
                    (vp.pos_secs * 100.0).round() / 100.0,
                    (vp.duration_secs * 100.0).round() / 100.0,
                )
            } else {
                (None, None, false, false, self.video_muted, self.video_volume, 0.0, 0.0)
            };
        st.insert("mpv_pid".into(), json!(mpv_pid));
        st.insert("mpv_wid".into(), json!(mpv_wid));
        st.insert("mpv_alive".into(), json!(mpv_alive));
        st.insert("video_paused".into(), json!(vp_paused));
        st.insert("video_muted".into(), json!(vp_muted));
        st.insert("video_volume".into(), json!(vp_vol));
        st.insert("video_pos".into(), json!(vp_pos));
        st.insert("video_duration".into(), json!(vp_dur));
        st.insert("info_panel".into(), json!(self.cfg.info_panel));
        st.insert("filmstrip".into(), json!(self.cfg.filmstrip));
        st.insert("fullscreen".into(), json!(self.fullscreen));
        st.insert("slideshow".into(), json!(self.slideshow));
        st.insert("annotate_mode".into(), json!(self.annotate_mode));
        st.insert("annot_tool".into(), json!(self.annot_settings.tool.as_str()));
        st.insert("annot_dirty".into(), json!(self.current_is_dirty()));
        st.insert("annot_dirty_slides".into(), json!(self.dirty_slide_count()));
        st.insert(
            "annot_strokes".into(),
            json!(self.current_annotations().map(|a| a.strokes.len()).unwrap_or(0)),
        );
        st.insert("annot_can_undo".into(), json!(self.current_can_undo()));
        st.insert("annot_can_redo".into(), json!(self.current_can_redo()));
        st.insert("geometry".into(), json!(self.last_normal_geo));
        st.insert(
            "modal".into(),
            json!(match &self.modal {
                ModalState::None => "none",
                ModalState::Properties { .. } => "properties",
                ModalState::DeleteConfirm { .. } => "delete_confirm",
                ModalState::UnsavedAnnotations { .. } => "unsaved_annotations",
                ModalState::HelpAbout => "help_about",
            }),
        );
        st
    }

    fn poll_ipc(&mut self) -> bool {
        let mut server = match self.server.take() {
            Some(s) => s,
            None => return false,
        };
        let mut open_req: Option<PathBuf> = None;
        let mut quit_req = false;
        let mut need_repaint = false;

        let st_map = self.ipc_state_map();
        let settings_map = self.cfg.to_settings_map();
        let keys_table = &self.keys_table;
        let mut applied_list: Vec<(String, Value)> = Vec::new();

        server.poll_once(|line, _pid| {
            let trimmed = line.trim();
            if trimmed == "PING" {
                return Some("OK".into());
            }
            if trimmed == "QUIT" {
                quit_req = true;
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("OPEN\t") {
                let p = rest.split('\t').next().unwrap_or("");
                if !p.is_empty() {
                    open_req = parse_file_arg(p);
                }
                return Some("OK".into());
            }
            cli::serve_hook(
                trimmed,
                keys_table,
                || settings_map.clone(),
                |k, v| {
                    applied_list.push((k.to_string(), v));
                    Ok(())
                },
                || st_map.clone(),
            )
        });
        self.server = Some(server);

        for (k, v) in applied_list {
            if self.cfg.set_key(&k, &v).is_ok() {
                self.cfg.save_keys(&self.cfg_path, &[k.as_str()]);
                if k == "show_videos" {
                    self.relist_folder();
                }
                need_repaint = true;
            }
        }

        if let Some(p) = open_req {
            self.open_path(&p);
            let _ = self.conn.map_window(self.win);
            nfua_common_rs::window_geom::raise_and_activate(&self.conn, self.root, self.win);
            let _ = self.conn.flush();
            need_repaint = true;
        }
        if quit_req {
            self.running = false;
        }
        need_repaint
    }

    /// Milliseconds until the next timer-driven repaint, or `-1` (block) when nothing is pending.
    fn next_wakeup_ms(&self, now: Instant) -> i32 {
        let animating = !self.anim_paused && self.image.as_ref().is_some_and(|i| i.frames.len() > 1);
        let loading_label = self
            .loading_path
            .as_ref()
            .filter(|_| self.image.is_none())
            .map(|(_, started)| *started + Duration::from_millis(120))
            .filter(|t| *t > now);
        let deadlines = [
            self.next_anim_at.filter(|_| animating),
            self.next_slide_at.filter(|_| self.slideshow && !self.slide_paused),
            self.toast.as_ref().map(|(_, until)| *until),
            self.nav_until.filter(|_| !self.dragging_nav),
            loading_label,
            (self.fullscreen && self.show_overlay).then(|| self.last_activity + Duration::from_millis(2500)),
            // mpv's position / pause state is polled over its IPC socket while a video is open.
            self.video_player.as_ref().map(|_| now + Duration::from_millis(250)),
            // No inotify (e.g. fd limit): fall back to polling the theme files.
            self.theme_watch
                .is_none()
                .then(|| self.last_theme_poll + Duration::from_millis(THEME_POLL_MS)),
            // Deferred XDND drop waiting for XdndStatus: wake up to enforce 250 ms timeout.
            self.xdnd_source
                .as_ref()
                .is_some_and(|s| s.has_pending_drop())
                .then(|| now + Duration::from_millis(50)),
        ];
        earliest_deadline_ms(now, &deadlines)
    }

    fn poll_theme_reload(&mut self) -> bool {
        let now = Instant::now();
        if let Some(ref mut w) = self.theme_watch {
            // Event-driven: only re-read the signatures after inotify reported a change.
            if w.drain_changes().is_empty() {
                return false;
            }
        } else if now.duration_since(self.last_theme_poll) < Duration::from_millis(THEME_POLL_MS) {
            return false;
        }
        self.last_theme_poll = now;
        let mut changed = false;
        let ts = config::signature(&shell_theme::theme_file());
        if ts != self.theme_sig {
            self.theme_sig = ts;
            self.pal = Palette::from_shell(self.theme_override);
            self.dark_pal = Palette::dark(Some(self.pal.accent));
            self.modern_ui = shell_theme::effective_ui_style(APP_NAME).is_modern();
            changed = true;
        }
        let fs = config::signature(&shell_theme::fonts_file());
        if fs != self.fonts_sig {
            self.fonts_sig = fs;
            self.text.set_mode(match shell_theme::font_smoothing() {
                FontSmoothing::Off => TextMode::HardPixel,
                FontSmoothing::On => TextMode::Smooth,
            });
            changed = true;
        }
        let next_locale = i18n::reload_active_locale();
        if next_locale != self.locale_sig {
            self.locale_sig = next_locale;
            self.sync_window_title();
            changed = true;
        }
        changed
    }

    // -----------------------------------------------------------------------
    // Event Loop (Zero-Flicker Coalesced Motion + 45 ms Wheel Coalescing)
    // -----------------------------------------------------------------------

    fn apply_scale_change(&mut self, new_scale: f32) {
        let old_scale = self.scale.max(0.5);
        self.scale = new_scale;
        self.info_scroll_px =
            ((self.info_scroll_px as f32) * (new_scale / old_scale)).round().max(0.0) as i32;
        self.cursors.release(&self.conn);
        self.cursors = ThemedCursors::new(&self.conn, self.root, new_scale);
        self.thumbs.clear();
        self.hover_action = None;
        self.press_action = None;
        self.finish_active_annotation();
        self.dragging_pan = false;
        self.space_held = false;
        self.dragging_nav = false;
        self.dragging_zoom_slider = false;
        self.dragging_info_scroll = None;
        self.dragging_props_scroll = None;
        self.dragging_video_seek = false;
        self.dragging_video_vol = false;
        self.zoom_popup_open = false;
        self.drag_out_pending = None;
        set_wm_normal_hints(
            &self.conn,
            self.win,
            (0, 0, self.win_w.max(1) as u32, self.win_h.max(1) as u32),
            (dp(420, new_scale) as u32, dp(300, new_scale) as u32),
            false,
        );
        self.clamp_pan();
        self.sync_video_window();
    }

    fn run_event_loop(&mut self, max_ms: Option<u64>) {
        let start = Instant::now();
        while self.running && !STOP_REQUESTED.load(Ordering::SeqCst) {
            if let Some(lim) = max_ms {
                if start.elapsed().as_millis() as u64 >= lim {
                    break;
                }
            }

            // Sleep until the next real deadline (animation, slideshow, toast, navigator, overlay
            // hide, video position poll); with nothing pending the loop blocks with no timeout.
            let mut timeout_ms = self.next_wakeup_ms(Instant::now());
            if let Some(lim) = max_ms {
                let left = lim.saturating_sub(start.elapsed().as_millis() as u64).min(i32::MAX as u64) as i32;
                timeout_ms = if timeout_ms < 0 { left } else { timeout_ms.min(left) };
            }
            // Events already read into x11rb's queue (e.g. during a paint round-trip) don't make
            // the socket readable again: handle them right away instead of blocking in poll().
            let mut early_event = self.conn.poll_for_event().ok().flatten();
            if early_event.is_some() {
                timeout_ms = 0;
            }

            let mut pfds = Vec::with_capacity(7);
            if let Some(ref w) = self.theme_watch {
                pfds.push(libc::pollfd {
                    fd: w.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            pfds.push(libc::pollfd {
                fd: self.conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            let wake_fd = self.loader.wakeup_fd();
            if wake_fd >= 0 {
                pfds.push(libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            if let Some(ref srv) = self.server {
                pfds.push(libc::pollfd {
                    fd: srv.listener_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                for cfd in srv.client_fds() {
                    pfds.push(libc::pollfd {
                        fd: cfd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }
            unsafe {
                libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
            }

            let mut dirty = self.poll_loader();
            if self.poll_ipc() {
                dirty = true;
            }
            if self.poll_theme_reload() {
                dirty = true;
            }

            // Collect and coalesce X11 events (including fast held Left/Right auto-repeat!)
            let mut latest_motion: Option<(i32, i32)> = None;
            let mut pending_nav_delta: isize = 0;
            loop {
                let ev = match early_event.take() {
                    Some(ev) => ev,
                    None => match self.conn.poll_for_event() {
                        Ok(Some(ev)) => ev,
                        _ => break,
                    },
                };
                if let Some(ch) = self.win_scale.on_event(&self.conn, &ev) {
                    self.apply_scale_change(ch.new);
                    dirty = true;
                }
                match ev {
                    Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                        // setxkbmap / xmodmap at runtime: rebuild the keycode table.
                        self.pkeys = PhysicalKeys::from_connection(&self.conn);
                    }
                    Event::Expose(ex) => {
                        if ex.count == 0 {
                            dirty = true;
                        }
                    }
                    Event::ConfigureNotify(cn) => {
                        if cn.window == self.win {
                            let nw = cn.width as i32;
                            let nh = cn.height as i32;
                            if nw != self.win_w || nh != self.win_h {
                                self.win_w = nw;
                                self.win_h = nh;
                                self.clamp_pan();
                                self.sync_video_window();
                                dirty = true;
                            }
                            if !self.fullscreen {
                                self.save_geometry_snapshot();
                            }
                        }
                    }
                    Event::PropertyNotify(pn) => {
                        if pn.window == self.win && pn.atom == self.atoms.net_wm_state {
                            let (fs, max) = query_wm_state(&self.conn, self.win, &self.atoms);
                            self.maximized = max;
                            if fs != self.fullscreen {
                                self.fullscreen = fs;
                                if !fs {
                                    self.slideshow = false;
                                    self.next_slide_at = None;
                                    self.show_overlay = false;
                                }
                                self.sync_video_window();
                                dirty = true;
                            }
                        }
                    }
                    Event::ClientMessage(cm) => {
                        if let Some(ref mut src) = self.xdnd_source {
                            if src.handle_client_message_with_conn(&self.conn, self.win, &cm) {
                                continue;
                            }
                        }
                        if self.xdnd.handle_client_message(&self.conn, self.win, &self.atoms, &cm) {
                            continue;
                        }
                        if cm.type_ == self.atoms.wm_protocols
                            && cm.data.as_data32()[0] == self.atoms.wm_delete_window
                        {
                            self.request_close();
                            dirty = true;
                        }
                    }
                    Event::SelectionRequest(req) => {
                        let handled = self
                            .xdnd_source
                            .as_ref()
                            .is_some_and(|src| src.handle_selection_request(&self.conn, &req));
                        if !handled {
                            self.clipboard.handle_request(&self.conn, &self.atoms, &req);
                        }
                    }
                    Event::SelectionNotify(sn) => {
                        if let Some(dropped_path) =
                            self.xdnd.handle_selection_notify(&self.conn, self.win, &self.atoms, &sn)
                        {
                            pending_nav_delta = 0;
                            self.open_path(&dropped_path);
                            dirty = true;
                        }
                    }
                    Event::FocusOut(_) => {
                        if self.space_held {
                            self.space_held = false;
                            dirty = true;
                        }
                    }
                    Event::LeaveNotify(_) => {
                        if self.hover_action.is_some() {
                            self.hover_action = None;
                            dirty = true;
                        }
                    }
                    Event::MotionNotify(mn) => {
                        let (mx, my) = (mn.event_x as i32, mn.event_y as i32);
                        if self.active_eraser || self.active_stroke.as_ref().is_some_and(|_| self.annot_settings.tool.is_freehand()) {
                            self.mouse_pos = (mx, my);
                            if self.update_active_annotation(mx, my) {
                                dirty = true;
                            }
                        } else {
                            latest_motion = Some((mx, my));
                        }
                    }
                    Event::ButtonPress(bp) => {
                        if pending_nav_delta != 0 {
                            self.navigate(pending_nav_delta);
                            pending_nav_delta = 0;
                            dirty = true;
                        }
                        if let Some(mp) = latest_motion.take() {
                            if self.handle_motion(mp.0, mp.1) {
                                dirty = true;
                            }
                        }
                        if self.handle_button_press(bp.detail, bp.event_x as i32, bp.event_y as i32, bp.state) {
                            dirty = true;
                        }
                    }
                    Event::ButtonRelease(br) => {
                        if pending_nav_delta != 0 {
                            self.navigate(pending_nav_delta);
                            pending_nav_delta = 0;
                            dirty = true;
                        }
                        if let Some(mp) = latest_motion.take() {
                            if self.handle_motion(mp.0, mp.1) {
                                dirty = true;
                            }
                        }
                        if self.handle_button_release(br.detail, br.event_x as i32, br.event_y as i32) {
                            dirty = true;
                        }
                    }
                    Event::KeyRelease(kr) => {
                        if self.handle_key_release(kr.detail) {
                            dirty = true;
                        }
                    }
                    Event::KeyPress(kp) => {
                        // Coalesce rapid held Left/Right/PgUp/PgDn auto-repeat presses into a
                        // single jump per frame so holding an arrow key NEVER freezes or lags!
                        let no_mods = !kp.state.contains(KeyButMask::CONTROL)
                            && !kp.state.contains(KeyButMask::MOD1);
                        let nav_step = if no_mods
                            && self.modal == ModalState::None
                            && (self.slideshow || !self.pannable())
                        {
                            if self.pkeys.is_keycode(kp.detail, XK_LEFT)
                                || self.pkeys.is_keycode(kp.detail, XK_PAGE_UP)
                            {
                                Some(-1isize)
                            } else if self.pkeys.is_keycode(kp.detail, XK_RIGHT)
                                || self.pkeys.is_keycode(kp.detail, XK_PAGE_DOWN)
                            {
                                Some(1isize)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(d) = nav_step {
                            pending_nav_delta += d;
                        } else {
                            if pending_nav_delta != 0 {
                                self.navigate(pending_nav_delta);
                                pending_nav_delta = 0;
                                dirty = true;
                            }
                            if self.handle_key_press(kp.detail, kp.state) {
                                dirty = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if pending_nav_delta != 0 {
                self.navigate(pending_nav_delta);
                dirty = true;
            }
            if let Some((mx, my)) = latest_motion {
                if self.handle_motion(mx, my) {
                    dirty = true;
                }
            }
            if self.poll_loader() {
                dirty = true;
            }
            if let Some(ref mut src) = self.xdnd_source {
                src.poll_pending_drop(&self.conn);
            }
            if let Some(ref mut vp) = self.video_player {
                if vp.poll_ipc_state() {
                    dirty = true;
                }
            }

            // Timers: animated GIF, slideshow, toast expiry, minimap hide, fullscreen idle
            let now = Instant::now();
            if let Some((_, started)) = self.loading_path {
                if now.duration_since(started) >= Duration::from_millis(120) && self.image.is_none() {
                    dirty = true;
                }
            }
            if !self.anim_paused {
                if let Some(t) = self.next_anim_at {
                    if now >= t {
                        if let Some(ref mut img) = self.image {
                            if img.frames.len() > 1 {
                                img.cur_frame = (img.cur_frame + 1) % img.frames.len();
                                img.rgba = img.frames[img.cur_frame].rgba.clone();
                                let delay = img.frames[img.cur_frame].delay_ms as u64;
                                self.next_anim_at = Some(now + Duration::from_millis(delay.max(20)));
                                dirty = true;
                            }
                        }
                    }
                }
            }
            if self.slideshow && !self.slide_paused {
                if let Some(t) = self.next_slide_at {
                    if now >= t {
                        // `navigate` re-arms the timer; clear it first so a no-op navigate can't
                        // leave a past deadline behind (that would make poll() spin at 0 ms).
                        self.next_slide_at = None;
                        self.navigate(1);
                        dirty = true;
                    }
                }
            }
            if let Some((_, until)) = &self.toast {
                if now >= *until {
                    self.toast = None;
                    dirty = true;
                }
            }
            if let Some(until) = self.nav_until {
                if now >= until && !self.dragging_nav {
                    self.nav_until = None;
                    dirty = true;
                }
            }
            if self.fullscreen && self.show_overlay && now.duration_since(self.last_activity) >= Duration::from_millis(2500) {
                self.show_overlay = false;
                self.cursors.set(&self.conn, self.win, CursorKind::Blank);
                dirty = true;
            }

            if dirty && self.running {
                self.paint();
            }
        }

        // Stop & reap any active embedded mpv process cleanly BEFORE exiting!
        self.stop_video();
        // Persist exact outer window geometry before exiting!
        self.persist_geometry();
        self.cursors.release(&self.conn);
        self.surface.release(&self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }

    fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        self.mouse_pos = (mx, my);
        let mut dirty = false;

        if self.fullscreen {
            self.last_activity = Instant::now();
            if !self.show_overlay {
                self.show_overlay = true;
                dirty = true;
            }
        }

        if self.dragging_video_seek {
            self.update_video_seek_from_x(mx);
            return true;
        }
        if self.dragging_video_vol {
            self.update_video_vol_from_x(mx);
            return true;
        }
        if let Some(grab) = self.dragging_props_scroll {
            if let (Some(sb), ModalState::Properties { ref mut scroll_px }) =
                (self.layout.props_vscroll, &mut self.modal)
            {
                *scroll_px = sb.drag_scroll(my, grab);
                return true;
            }
        }
        if let Some(grab) = self.dragging_info_scroll {
            if let Some(sb) = self.layout.info_vscroll {
                self.info_scroll_px = sb.drag_scroll(my, grab);
                return true;
            }
        }
        if self.dragging_zoom_slider {
            self.update_zoom_from_slider_y(my);
            return true;
        }
        if self.dragging_nav {
            self.update_pan_from_nav(mx, my);
            return true;
        }
        if self.dragging_out {
            if let Some(ref mut src) = self.xdnd_source {
                let (wx, wy) = window_client_origin(&self.conn, self.win, self.root);
                let _ = src.update_motion(&self.conn, self.root, self.win, wx + mx, wy + my, x11rb::CURRENT_TIME);
            }
            return false;
        }
        if let Some((sx, sy)) = self.drag_out_pending {
            let dist = (mx - sx).abs() + (my - sy).abs();
            if dist >= dp(8, self.scale) {
                self.drag_out_pending = None;
                if let (Some(ref mut src), Some(ref path)) = (&mut self.xdnd_source, &self.current_path) {
                    src.begin(&self.conn, self.win, std::slice::from_ref(path), vec![self.win], x11rb::CURRENT_TIME);
                    let (wx, wy) = window_client_origin(&self.conn, self.win, self.root);
                    let _ = src.update_motion(&self.conn, self.root, self.win, wx + mx, wy + my, x11rb::CURRENT_TIME);
                    self.dragging_out = true;
                    self.cursors.set(&self.conn, self.win, CursorKind::ClosedHand);
                }
                return false;
            }
        }
        if self.active_stroke.is_some() || self.active_eraser {
            if self.update_active_annotation(mx, my) {
                dirty = true;
            }
            return dirty;
        }
        if self.dragging_pan {
            let dx = (mx - self.drag_last.0) as f32;
            let dy = (my - self.drag_last.1) as f32;
            self.drag_last = (mx, my);
            if self.pan_by(-dx, -dy) {
                dirty = true;
            }
            return dirty;
        }

        let new_hover = self
            .layout
            .hits
            .iter()
            .rev()
            .find(|h| h.enabled && h.rect.contains(mx, my))
            .map(|h| h.action);
        if new_hover != self.hover_action {
            self.hover_action = new_hover;
            dirty = true;
        }

        // Update HiDPI themed cursor cleanly (ZERO legacy 16x16 cursors!)
        let cur = if self.modal != ModalState::None {
            CursorKind::Default
        } else if matches!(new_hover, Some(HitAction::InfoMapLink)) {
            CursorKind::Pointer
        } else if new_hover.is_some() {
            CursorKind::Default
        } else if self.layout.canvas_rect.contains(mx, my)
            && self.annotate_mode
            && self.video_player.is_none()
            && self.image.is_some()
            && !self.slideshow
        {
            if self.space_held {
                if self.pannable() {
                    CursorKind::OpenHand
                } else {
                    CursorKind::Default
                }
            } else {
                CursorKind::Crosshair
            }
        } else if self.layout.canvas_rect.contains(mx, my) && self.pannable() && !self.slideshow {
            CursorKind::OpenHand
        } else {
            CursorKind::Default
        };
        self.cursors.set(&self.conn, self.win, cur);
        dirty
    }

    fn handle_button_press(&mut self, detail: u8, mx: i32, my: i32, state: KeyButMask) -> bool {
        self.mouse_pos = (mx, my);
        if self.fullscreen {
            self.last_activity = Instant::now();
            self.show_overlay = true;
        }

        // Wheel events (Button4 = up, Button5 = down, Button6/7 = tilt sideways)
        if matches!(detail, 4..=7) {
            return self.handle_wheel(detail, mx, my, state);
        }

        // Mouse Back (8) / Forward (9)
        if detail == 8 {
            self.navigate(-1);
            return true;
        }
        if detail == 9 {
            self.navigate(1);
            return true;
        }

        // Middle click: pan while annotating, or toggle Fit <-> 100% around cursor otherwise
        if detail == 2 && self.modal == ModalState::None && self.layout.canvas_rect.contains(mx, my) && !self.slideshow {
            if self.annotate_mode && self.video_player.is_none() && self.image.is_some() {
                if self.pannable() {
                    self.dragging_pan = true;
                    self.pan_button = 2;
                    self.drag_last = (mx, my);
                    self.cursors.set(&self.conn, self.win, CursorKind::ClosedHand);
                }
                return true;
            }
            let anchor = (
                (mx - self.layout.canvas_rect.x) as f32,
                (my - self.layout.canvas_rect.y) as f32,
            );
            self.toggle_fit_actual(Some(anchor));
            return true;
        }

        // Right click: Canvas / Slideshow context menu
        if detail == 3 && self.modal == ModalState::None {
            self.zoom_popup_open = false;
            if self.layout.canvas_rect.contains(mx, my) {
                let (wx, wy) = window_client_origin(&self.conn, self.win, self.root);
                let items = if self.slideshow {
                    build_slideshow_menu(self.slide_paused, &self.cfg)
                } else {
                    self.refresh_dynamic_menus();
                    let animated = self.image.as_ref().is_some_and(|i| i.frames.len() > 1);
                    build_canvas_context_menu(
                        self.current_path.is_some(),
                        self.image.is_some(),
                        self.can_edit_current(),
                        self.annotate_mode,
                        self.current_is_dirty(),
                        self.fullscreen,
                        !self.files.is_empty(),
                        animated,
                        self.anim_paused,
                        &self.cfg,
                        &self.folder_targets_cache,
                        &self.open_with_cache,
                    )
                };
                self.open_popup_menu(items, wx + mx, wy + my);
                return true;
            }
            return false;
        }

        if detail != 1 {
            return false;
        }

        // If zoom slider popup is open, check clicks inside it first
        if self.zoom_popup_open {
            if let Some(pr) = self.layout.zoom_popup_rect {
                if pr.contains(mx, my) {
                    self.dragging_zoom_slider = true;
                    self.update_zoom_from_slider_y(my);
                    return true;
                }
            }
            self.zoom_popup_open = false;
            // Don't swallow click if clicking another button; fall through
        }

        // Properties modal scrollbar thumb-drag / track-click
        if let (ModalState::Properties { ref mut scroll_px }, Some(sb)) =
            (&mut self.modal, self.layout.props_vscroll)
        {
            if let Some((grab, jump)) = sb.on_press(mx, my) {
                if let Some(ns) = jump {
                    *scroll_px = ns;
                }
                self.dragging_props_scroll = Some(grab);
                return true;
            }
        }
        // Info panel scrollbar thumb-drag / track-click
        if self.modal == ModalState::None {
            if let Some(sb) = self.layout.info_vscroll {
                if let Some((grab, jump)) = sb.on_press(mx, my) {
                    if let Some(ns) = jump {
                        self.info_scroll_px = ns;
                    }
                    self.dragging_info_scroll = Some(grab);
                    return true;
                }
            }
        }

        // Check hit targets (buttons, modals, filmstrip, info link)
        if let Some(hit) = self
            .layout
            .hits
            .iter()
            .rev()
            .find(|h| h.enabled && h.rect.contains(mx, my))
            .copied()
        {
            // Dropdown menu buttons trigger on press (like Qt menu buttons)
            if matches!(
                hit.action,
                HitAction::MenuFile | HitAction::MenuOpen | HitAction::MenuView | HitAction::PercentMenu
            ) {
                self.press_action = Some(hit.action);
                self.paint();
                self.trigger_hit(hit.action, hit.rect);
                return true;
            }
            self.press_action = Some(hit.action);
            return true;
        }

        if self.modal != ModalState::None {
            return true;
        }

        // Check video seek bar & volume bar clicks/drags
        if self.video_player.is_some() {
            if let Some(sr) = self.layout.video_seek_rect {
                if sr.contains(mx, my) {
                    self.dragging_video_seek = true;
                    self.update_video_seek_from_x(mx);
                    return true;
                }
            }
            if let Some(vr) = self.layout.video_vol_rect {
                if vr.contains(mx, my) {
                    self.dragging_video_vol = true;
                    self.update_video_vol_from_x(mx);
                    return true;
                }
            }
        }

        // Check mini-map click/drag
        if let Some(nr) = self.layout.nav_rect {
            if nr.contains(mx, my) {
                self.dragging_nav = true;
                self.update_pan_from_nav(mx, my);
                return true;
            }
        }

        // Canvas click: annotate when markup mode is ON; otherwise double-click fullscreen / pan / drag-out
        if self.layout.canvas_rect.contains(mx, my) {
            if self.annotate_mode && self.video_player.is_none() && self.image.is_some() && !self.slideshow {
                if self.space_held {
                    if self.pannable() {
                        self.dragging_pan = true;
                        self.pan_button = 1;
                        self.drag_last = (mx, my);
                        self.cursors.set(&self.conn, self.win, CursorKind::ClosedHand);
                    }
                    return true;
                }
                return self.start_annotation_at(mx, my);
            }
            let now = Instant::now();
            let dist = (mx - self.last_click_pos.0).abs() + (my - self.last_click_pos.1).abs();
            if now.duration_since(self.last_click_at).as_millis() < DOUBLE_CLICK_MS && dist < dp(12, self.scale) {
                self.last_click_at = now - Duration::from_secs(1);
                self.toggle_fullscreen();
                return true;
            }
            self.last_click_at = now;
            self.last_click_pos = (mx, my);
            if self.pannable() && !self.slideshow && !state.contains(KeyButMask::MOD1) {
                self.dragging_pan = true;
                self.pan_button = 1;
                self.drag_last = (mx, my);
                self.cursors.set(&self.conn, self.win, CursorKind::ClosedHand);
            } else if self.current_path.is_some() && !self.slideshow {
                self.drag_out_pending = Some((mx, my));
            }
            return true;
        }
        false
    }

    fn handle_button_release(&mut self, detail: u8, mx: i32, my: i32) -> bool {
        if detail == 2 && self.dragging_pan && self.pan_button == 2 {
            self.dragging_pan = false;
            let cur = if self.annotate_mode && self.layout.canvas_rect.contains(mx, my) {
                CursorKind::Crosshair
            } else {
                CursorKind::Default
            };
            self.cursors.set(&self.conn, self.win, cur);
            return true;
        }
        if detail != 1 {
            return false;
        }
        let mut dirty = false;
        if self.active_stroke.is_some() || self.active_eraser {
            let _ = self.update_active_annotation(mx, my);
            self.finish_active_annotation();
            dirty = true;
        }
        if self.dragging_video_seek {
            self.dragging_video_seek = false;
            dirty = true;
        }
        if self.dragging_video_vol {
            self.dragging_video_vol = false;
            dirty = true;
        }
        if self.dragging_props_scroll.take().is_some() {
            dirty = true;
        }
        if self.dragging_info_scroll.take().is_some() {
            dirty = true;
        }
        if self.dragging_zoom_slider {
            self.dragging_zoom_slider = false;
            dirty = true;
        }
        if self.dragging_nav {
            self.dragging_nav = false;
            self.nav_until = Some(Instant::now() + Duration::from_millis(1600));
            dirty = true;
        }
        self.drag_out_pending = None;
        if self.dragging_out {
            self.dragging_out = false;
            if let Some(ref mut src) = self.xdnd_source {
                let _ = src.finish_drop(&self.conn, self.win, x11rb::CURRENT_TIME);
            }
            self.cursors.set(&self.conn, self.win, CursorKind::Default);
            dirty = true;
        }
        if self.dragging_pan {
            self.dragging_pan = false;
            let cur = if self.annotate_mode && self.layout.canvas_rect.contains(mx, my) {
                if self.space_held && self.pannable() {
                    CursorKind::OpenHand
                } else {
                    CursorKind::Crosshair
                }
            } else if self.pannable() && self.layout.canvas_rect.contains(mx, my) {
                CursorKind::OpenHand
            } else {
                CursorKind::Default
            };
            self.cursors.set(&self.conn, self.win, cur);
            dirty = true;
        }
        if let Some(pressed) = self.press_action.take() {
            if let Some(hit) = self
                .layout
                .hits
                .iter()
                .rev()
                .find(|h| h.enabled && h.action == pressed && h.rect.contains(mx, my))
                .copied()
            {
                self.trigger_hit(hit.action, hit.rect);
            }
            dirty = true;
        }
        dirty
    }

    /// Wheel handler with strict 1x-per-notch burst coalescing (`WHEEL_BURST_MS = 45 ms`).
    fn handle_wheel(&mut self, detail: u8, mx: i32, my: i32, state: KeyButMask) -> bool {
        let dir = match detail {
            4 | 6 => 1i32,
            5 | 7 => -1i32,
            _ => return false,
        };
        let now = Instant::now();
        let is_burst =
            now.duration_since(self.last_wheel_at).as_millis() < WHEEL_BURST_MS && dir == self.last_wheel_dir;
        if is_burst {
            return false;
        }
        self.last_wheel_at = now;
        self.last_wheel_dir = dir;

        // Properties modal scroll
        if let ModalState::Properties { ref mut scroll_px } = self.modal {
            let max_s = self.layout.props_vscroll.map_or(0, |sb| sb.max_scroll);
            *scroll_px = (*scroll_px - dir * dp(32, self.scale)).clamp(0, max_s);
            return true;
        }
        if self.modal != ModalState::None {
            return false;
        }

        // Info panel scroll
        if let Some(ir) = self.layout.info_rect {
            if ir.contains(mx, my) {
                let max_s = self.layout.info_vscroll.map_or(0, |sb| sb.max_scroll);
                self.info_scroll_px = (self.info_scroll_px - dir * dp(36, self.scale)).clamp(0, max_s);
                return true;
            }
        }

        // Filmstrip scroll
        if let Some(sr) = self.layout.strip_rect {
            if sr.contains(mx, my) {
                let lo = -(self.files.len() as f32 * 92.0);
                self.strip_offset_dp = (self.strip_offset_dp + dir as f32 * 92.0 * 2.0).clamp(lo, 0.0);
                return true;
            }
        }

        // Zoom slider wheel
        if self.zoom_popup_open {
            if let Some(pr) = self.layout.zoom_popup_rect {
                if pr.contains(mx, my) {
                    let factor = if dir > 0 { 1.25 } else { 0.8 };
                    self.zoom_by(factor, None);
                    return true;
                }
            }
        }

        // Slideshow wheel flips pictures
        if self.slideshow {
            self.navigate(if dir > 0 { -1 } else { 1 });
            return true;
        }

        // Shift+wheel or horizontal tilt pans sideways
        let shift = state.contains(KeyButMask::SHIFT);
        if shift || matches!(detail, 6 | 7) {
            let step = 0.15 * self.layout.canvas_rect.w as f32;
            return self.pan_by(-dir as f32 * step, 0.0);
        }

        // Cursor-anchored 1-notch zoom (x1.25 or /1.25)
        let cr = self.layout.canvas_rect;
        let anchor = if cr.contains(mx, my) {
            Some(((mx - cr.x) as f32, (my - cr.y) as f32))
        } else {
            None
        };
        let factor = if dir > 0 { 1.25 } else { 0.8 };
        self.zoom_by(factor, anchor);
        true
    }

    fn handle_key_release(&mut self, kc: u8) -> bool {
        if self.pkeys.is_keycode(kc, XK_SPACE) && self.space_held {
            self.space_held = false;
            if self.annotate_mode && self.layout.canvas_rect.contains(self.mouse_pos.0, self.mouse_pos.1) && !self.dragging_pan {
                self.cursors.set(&self.conn, self.win, CursorKind::Crosshair);
            }
            return true;
        }
        false
    }

    fn handle_key_press(&mut self, kc: u8, state: KeyButMask) -> bool {
        let ctrl = state.contains(KeyButMask::CONTROL);
        let shift = state.contains(KeyButMask::SHIFT);
        let alt = state.contains(KeyButMask::MOD1);
        let is = |sym: u32| self.pkeys.is_keycode(kc, sym);

        // Modal key handling
        if self.modal != ModalState::None {
            if is(XK_ESCAPE) {
                self.modal = ModalState::None;
                return true;
            }
            if is(XK_RETURN) || is(XK_KP_ENTER) {
                match self.modal {
                    ModalState::DeleteConfirm { .. } => self.execute_delete(),
                    ModalState::UnsavedAnnotations { .. } => {
                        self.modal = ModalState::None;
                        match self.save_all_annotations() {
                            Ok(_) => self.running = false,
                            Err(e) => self.flash(e, 2400),
                        }
                    }
                    _ => self.modal = ModalState::None,
                }
                return true;
            }
            return false;
        }

        if is(XK_ESCAPE) {
            if self.active_stroke.is_some() || self.active_eraser {
                self.active_stroke = None;
                self.active_eraser = false;
                self.active_erase_batch.clear();
                return true;
            }
            if self.dragging_out {
                self.dragging_out = false;
                self.drag_out_pending = None;
                if let Some(ref mut src) = self.xdnd_source {
                    src.cancel(&self.conn, self.win);
                }
                self.cursors.set(&self.conn, self.win, CursorKind::Default);
                return true;
            }
            if self.zoom_popup_open {
                self.zoom_popup_open = false;
                return true;
            }
            if self.annotate_mode {
                self.toggle_annotate_mode();
                return true;
            }
            if self.fullscreen || self.slideshow {
                self.leave_fullscreen();
                return true;
            }
            self.request_close();
            return true;
        }

        if is(XK_F1) {
            self.modal = ModalState::HelpAbout;
            return true;
        }
        if is(XK_F11) {
            self.toggle_fullscreen();
            return true;
        }
        if is(XK_F5) {
            self.start_slideshow();
            return true;
        }
        if alt && (is(XK_RETURN) || is(XK_KP_ENTER)) {
            if self.current_path.is_some() {
                self.modal = ModalState::Properties { scroll_px: 0 };
            }
            return true;
        }
        if is(XK_SPACE) {
            if self.annotate_mode
                && self.video_player.is_none()
                && !self.slideshow
                && !self.image.as_ref().is_some_and(|i| i.frames.len() > 1)
            {
                if !self.space_held {
                    self.space_held = true;
                    if self.pannable() && self.layout.canvas_rect.contains(self.mouse_pos.0, self.mouse_pos.1) {
                        self.cursors.set(&self.conn, self.win, CursorKind::OpenHand);
                    }
                }
                return true;
            }
            if let Some(ref mut vp) = self.video_player {
                vp.toggle_pause();
                let paused = vp.paused;
                self.flash(i18n::tr(if paused { "Paused" } else { "Playing" }), 900);
            } else if self.slideshow {
                self.toggle_slideshow_pause();
            } else if self.image.as_ref().is_some_and(|i| i.frames.len() > 1) {
                self.anim_paused = !self.anim_paused;
                self.flash(i18n::tr(if self.anim_paused { "Paused" } else { "Playing" }), 900);
            }
            return true;
        }

        // Ctrl combinations
        if ctrl {
            if is(XK_Q) || is(XK_W) {
                self.request_close();
                return true;
            }
            if is(XK_O) {
                self.open_file_dialog();
                return true;
            }
            if is(XK_S) {
                if shift {
                    self.make_copy_dialog();
                } else if self.current_is_dirty() || self.annotate_mode {
                    self.save_current_annotations();
                } else {
                    self.make_copy_dialog();
                }
                return true;
            }
            if is(XK_C) {
                if shift {
                    self.copy_path();
                } else {
                    self.copy_image();
                }
                return true;
            }
            if is(XK_E) {
                self.show_in_folder();
                return true;
            }
            if is(XK_Z) {
                if shift {
                    self.annot_redo();
                } else if self.current_can_undo() {
                    self.annot_undo();
                } else {
                    self.undo_delete();
                }
                return true;
            }
            if is(XK_Y) {
                self.annot_redo();
                return true;
            }
            if is(XK_0) {
                if alt {
                    self.set_zoom(1.0, None, true);
                } else {
                    self.zoom = None;
                    self.flash(format_pct(self.eff_zoom()), 900);
                }
                return true;
            }
            if is(XK_1) {
                self.set_zoom(1.0, None, true);
                return true;
            }
            if is(XK_9) {
                self.dispatch_menu_id("zoom_fill");
                return true;
            }
            if let Some(f) = zoom_key_factor(is) {
                self.zoom_by(f, None);
                return true;
            }
            if is(XK_PERIOD) || (is(XK_R) && !shift) {
                self.rotate(1);
                return true;
            }
            if is(XK_COMMA) || is(XK_L) || (is(XK_R) && shift) {
                self.rotate(-1);
                return true;
            }
            if is(XK_PAGE_UP) {
                self.step_anim_frame(-1);
                return true;
            }
            if is(XK_PAGE_DOWN) {
                self.step_anim_frame(1);
                return true;
            }
            return false;
        }

        // Unmodified shortcuts
        if is(XK_LEFT) || is(XK_RIGHT) || is(XK_UP) || is(XK_DOWN) {
            if !self.slideshow && self.pannable() {
                let cr = self.canvas_rect();
                let step = 0.12 * cr.w.max(cr.h) as f32;
                let (dx, dy) = if is(XK_LEFT) {
                    (-step, 0.0)
                } else if is(XK_RIGHT) {
                    (step, 0.0)
                } else if is(XK_UP) {
                    (0.0, -step)
                } else {
                    (0.0, step)
                };
                return self.pan_by(dx, dy);
            } else if is(XK_LEFT) {
                self.navigate(-1);
                return true;
            } else if is(XK_RIGHT) {
                self.navigate(1);
                return true;
            } else if is(XK_UP) {
                if let Some(ref mut vp) = self.video_player {
                    vp.adjust_volume(5);
                    self.video_volume = vp.volume;
                    self.video_muted = vp.muted;
                    self.flash(format!("{} {}%", i18n::tr("Volume"), self.video_volume), 800);
                } else {
                    self.step_anim_frame(-1);
                }
                return true;
            } else if is(XK_DOWN) {
                if let Some(ref mut vp) = self.video_player {
                    vp.adjust_volume(-5);
                    self.video_volume = vp.volume;
                    self.video_muted = vp.muted;
                    self.flash(format!("{} {}%", i18n::tr("Volume"), self.video_volume), 800);
                } else {
                    self.step_anim_frame(1);
                }
                return true;
            }
        }
        if is(XK_M) {
            if let Some(ref mut vp) = self.video_player {
                vp.toggle_mute();
                self.video_muted = vp.muted;
                self.flash(i18n::tr(if self.video_muted { "Muted" } else { "Unmuted" }), 800);
                return true;
            }
            self.toggle_annotate_mode();
            return true;
        }
        if is(XK_PAGE_UP) {
            self.navigate(-1);
            return true;
        }
        if is(XK_PAGE_DOWN) {
            self.navigate(1);
            return true;
        }
        if is(XK_HOME) {
            self.go_to(0);
            return true;
        }
        if is(XK_END) && !self.files.is_empty() {
            self.go_to(self.files.len() - 1);
            return true;
        }
        if let Some(f) = zoom_key_factor(is) {
            self.zoom_by(f, None);
            return true;
        }
        if is(XK_0) {
            self.zoom = None;
            self.flash(format_pct(self.eff_zoom()), 900);
            return true;
        }
        if is(XK_1) {
            self.set_zoom(1.0, None, true);
            return true;
        }
        if is(XK_Z) {
            self.toggle_fit_actual(None);
            return true;
        }
        if is(XK_I) {
            self.cfg.info_panel = !self.cfg.info_panel;
            self.cfg.save_keys(&self.cfg_path, &["info_panel"]);
            self.clamp_pan();
            return true;
        }
        if is(XK_F) {
            self.cfg.filmstrip = !self.cfg.filmstrip;
            self.cfg.save_keys(&self.cfg_path, &["filmstrip"]);
            self.clamp_pan();
            return true;
        }
        if is(XK_R) {
            self.rotate(if shift { -1 } else { 1 });
            return true;
        }
        if is(XK_L) {
            self.rotate(-1);
            return true;
        }
        if is(XK_H) {
            if shift {
                self.flip(true);
            } else {
                self.toggle_annotate_mode();
            }
            return true;
        }
        if is(XK_V) {
            self.flip(false);
            return true;
        }
        if is(XK_E) {
            self.edit_in_paint();
            return true;
        }
        if is(XK_DELETE) {
            self.request_delete();
            return true;
        }
        false
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    install_signals();
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "usage: nfua-photoviewer-rs [IMAGE|FOLDER] [--standalone] [--background] [--quit] [--restart]\n\
             \x20      nfua-photoviewer-rs --status | --get KEY | --set KEY VALUE | --keys [--json]\n\
             \x20      [--geometry WxH[+X+Y]] [--theme dark|light] [--info] [--filmstrip] [--bench-json] [--hold-ms N]"
        );
        return;
    }

    let sock = socket_path();
    let cfg = config_path();
    let keys = key_table();

    if args.iter().any(|a| a == "--quit") {
        let _ = ipc::hand_over(
            &sock,
            "QUIT",
            Duration::from_millis(1500),
            Duration::from_millis(500),
        );
        return;
    }

    if args.iter().any(|a| a == "--restart") {
        let _ = ipc::hand_over(
            &sock,
            "QUIT",
            Duration::from_millis(1500),
            Duration::from_millis(500),
        );
        std::thread::sleep(Duration::from_millis(150));
    }

    // CLI hooks (`--status`, `--get`, `--set`, `--keys`, `--version`)
    let mut out = io::stdout();
    let mut err = io::stderr();
    if let Some(rc) = cli::run_hooks(
        &args,
        APP_NAME,
        &keys,
        Some(&sock),
        &cfg,
        true,
        || {
            let mut st = shell_theme::status_fields(ThemeTarget::Apps);
            st.insert("windows".into(), json!(0));
            st.insert("visible".into(), json!(false));
            st
        },
        || None,
        &mut out,
        &mut err,
    ) {
        std::process::exit(rc);
    }

    let opts = parse_launch_opts(&args);

    // If not standalone and an instance is already running, hand over the file path cleanly
    if !opts.standalone && !opts.bench_json {
        if opts.background {
            if matches!(ipc::ask(&sock, "PING", Duration::from_millis(300)), AskResult::Reply(_)) {
                return;
            }
        } else if let Some(ref p) = opts.open_path {
            let msg = format!("OPEN\t{}\t0", p.to_string_lossy());
            if matches!(ipc::ask(&sock, &msg, Duration::from_millis(500)), AskResult::Reply(_)) {
                return;
            }
        }
    }

    match ViewerApp::open(&opts) {
        Ok(mut app) => {
            if opts.bench_json {
                let (w, h, fmt) = app
                    .image
                    .as_ref()
                    .map(|i| (i.w, i.h, i.format_name.as_str()))
                    .unwrap_or((0, 0, ""));
                println!(
                    "{}",
                    json!({
                        "width": w,
                        "height": h,
                        "format": fmt,
                        "decode_ms": (app.decode_ms * 100.0).round() / 100.0,
                        "first_paint_ms": (app.first_paint_ms * 100.0).round() / 100.0,
                        "rect": [0, 0, app.win_w, app.win_h],
                        "pid": std::process::id(),
                    })
                );
            }
            app.run_event_loop(opts.hold_ms);
        }
        Err(e) => {
            eprintln!("{APP_NAME}: {e}");
            std::process::exit(1);
        }
    }
}

/// Only allow rotating (and persisting rotation to disk) when an image is loaded for
/// `current_path` and no background load is in flight — prevents rotating picture A's buffer onto
/// picture B's path while navigating quickly.
pub(crate) fn can_rotate_loaded_image(
    loading: bool,
    has_image: bool,
    current_path: Option<&Path>,
    image_path: Option<&Path>,
) -> bool {
    has_image && !loading && current_path.is_some() && image_path == current_path
}

#[cfg(test)]
pub(crate) fn test_locale_guard(code: &str) -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCALE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let g = TEST_LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = i18n::set_active_locale(code);
    g
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{natural_cmp, read_exif_orientation, turned_orientation};
    use crate::theme::{format_int_sep, format_pct, format_size};

    #[test]
    fn test_decode_svg_and_rotate_flip() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-pv-{}.svg",
            std::process::id()
        ));
        fs::write(
            &tmp,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32"><rect width="64" height="32" fill="#0078d7"/></svg>"##,
        )
        .unwrap();
        let mut img = decode_image_file(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);
        assert!(img.is_svg);
        assert!(img.w > img.h);
        let (ow, oh) = (img.w, img.h);
        img.rotate_cw();
        assert_eq!((img.w, img.h), (oh, ow));
        img.rotate_ccw();
        assert_eq!((img.w, img.h), (ow, oh));
        img.flip_h();
        img.flip_v();
        assert_eq!((img.w, img.h), (ow, oh));
    }

    #[test]
    fn test_exif_orientation_and_turned_math() {
        let mut buf = vec![0xff, 0xd8, 0xff, 0xe1, 0x00, 0x20];
        buf.extend_from_slice(b"Exif\0\0");
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&0x0112u16.to_le_bytes());
        buf.extend_from_slice(&3u16.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&6u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(read_exif_orientation(&buf), 6);
        assert_eq!(turned_orientation(1, 1), 6);
        assert_eq!(turned_orientation(6, 1), 3);
        assert_eq!(turned_orientation(3, 1), 8);
        assert_eq!(turned_orientation(8, 1), 1);
        assert_eq!(turned_orientation(1, -1), 8);
    }

    #[test]
    fn test_natural_sort_and_formatting() {
        let mut names = vec!["img10.png", "img2.png", "img1.png", "IMG20.png"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["img1.png", "img2.png", "img10.png", "IMG20.png"]);
        assert_eq!(format_pct(1.0), "100%");
        assert_eq!(format_pct(0.055), "5.5%");
        assert_eq!(format_int_sep(3840), "3,840");
        assert_eq!(format_size(512), "512 bytes");
        assert_eq!(format_size(4608), "4.50 KB");
    }

    #[test]
    fn test_key_table_contract() {
        let kt = key_table();
        for k in [
            "transparency",
            "keep_zoom",
            "smooth_zoom",
            "info_panel",
            "filmstrip",
            "show_videos",
            "shuffle",
            "loop",
            "ask_lossy",
            "resident",
            "slideshow_speed",
            "targets",
        ] {
            assert!(kt.get(k).is_some(), "missing key {k}");
        }
        // geometry & maximized must NOT be exposed
        assert!(kt.get("geometry").is_none());
        assert!(kt.get("maximized").is_none());
    }

    #[test]
    fn test_media_extension_parity_with_python() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-pv-exts-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let img_files = [
            "01.png", "02.jpg", "03.jpeg", "04.gif", "05.webp", "06.svg", "07.bmp", "08.tif",
            "09.avif", "10.heic", "11.jxl", "12.psd", "13.cr2", "14.dng",
        ];
        let vid_files = [
            "15.mov", "16.mp4", "17.mkv", "18.webm", "19.avi", "20.m4v", "21.wmv", "22.flv",
            "23.ts", "24.ogv",
        ];
        let ignored = ["readme.txt", "notes.md", "main.rs"];
        for f in img_files.iter().chain(vid_files.iter()).chain(ignored.iter()) {
            fs::write(dir.join(f), b"stub").unwrap();
        }

        let all = list_folder_images(&dir, None, true);
        let imgs_only = list_folder_images(&dir, None, false);
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(all.len(), 24, "expected all 24 media files (images + videos)");
        assert_eq!(imgs_only.len(), 14, "expected 14 images when show_videos=false");
        for ext in crate::media::VIDEO_EXTS {
            assert!(is_video_path(Path::new(&format!("clip.{ext}"))));
        }
        assert!(!is_video_path(Path::new("photo.png")));
        assert!(!is_video_path(Path::new("photo.heic")));
    }

    #[test]
    fn test_xdnd_uri_list_parsing_and_percent_decoding() {
        let payload = concat!(
            "# comment line\r\n",
            "file:///tmp/My%20Photos/%D0%A4%D0%BE%D1%82%D0%BE%201.png\r\n",
            "file://localhost/tmp/video%20clip.mov\r\n",
            "/tmp/fallback_plain.jpg\n",
        );
        let paths = crate::x11_util::parse_xdnd_uri_list(payload.as_bytes());
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/tmp/My Photos/Фото 1.png"),
                PathBuf::from("/tmp/video clip.mov"),
                PathBuf::from("/tmp/fallback_plain.jpg"),
            ]
        );
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(crate::media::format_duration(0.0), "0:00");
        assert_eq!(crate::media::format_duration(9.4), "0:09");
        assert_eq!(crate::media::format_duration(65.0), "1:05");
        assert_eq!(crate::media::format_duration(3661.0), "1:01:01");
    }

    #[test]
    fn test_video_probe_and_thumbnail_real_mov() {
        let mov = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-pv-{}.mov",
            std::process::id()
        ));
        let ok = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x180:d=1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&mov)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let _ = fs::remove_file(&mov);
            return;
        }
        let info = crate::media::probe_video_info(&mov).expect("ffprobe must parse real .mov");
        assert_eq!(info.width, 320);
        assert_eq!(info.height, 180);
        assert!(info.duration_secs >= 0.8);
        assert!(info.video_codec.is_some());

        let thumb = crate::media::make_thumbnail(&mov, 168, 128).expect("ffmpeg video thumbnail");
        assert!(thumb.w > 0 && thumb.h > 0 && thumb.w <= 168 && thumb.h <= 128);
        let _ = fs::remove_file(&mov);
    }

    #[test]
    fn test_lossless_tiff_exif_rotation_in_place_and_insert() {
        let dir = env::temp_dir().join(format!("nfua-pv-tiff-ut-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        // 1. Minimal little-endian TIFF with existing Orientation = 1
        let mut tiff_with = Vec::new();
        tiff_with.extend_from_slice(b"II");
        tiff_with.extend_from_slice(&42u16.to_le_bytes());
        tiff_with.extend_from_slice(&8u32.to_le_bytes());
        tiff_with.extend_from_slice(&1u16.to_le_bytes()); // 1 IFD entry
        tiff_with.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation
        tiff_with.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff_with.extend_from_slice(&1u32.to_le_bytes());
        tiff_with.extend_from_slice(&1u16.to_le_bytes());
        tiff_with.extend_from_slice(&0u16.to_le_bytes());
        tiff_with.extend_from_slice(&0u32.to_le_bytes()); // next IFD

        let p1 = dir.join("with_orient.tif");
        fs::write(&p1, &tiff_with).unwrap();
        let o1 = crate::media::rotate_tiff_exif(&p1, 1).unwrap();
        assert_eq!(o1, 6);
        assert_eq!(crate::media::read_exif_orientation(&fs::read(&p1).unwrap()), 6);
        let o2 = crate::media::rotate_tiff_exif(&p1, 1).unwrap();
        assert_eq!(o2, 3);
        assert_eq!(crate::media::read_exif_orientation(&fs::read(&p1).unwrap()), 3);

        // 2. Minimal big-endian TIFF WITHOUT Orientation tag -> appended cleanly
        let mut tiff_no = Vec::new();
        tiff_no.extend_from_slice(b"MM");
        tiff_no.extend_from_slice(&42u16.to_be_bytes());
        tiff_no.extend_from_slice(&8u32.to_be_bytes());
        tiff_no.extend_from_slice(&1u16.to_be_bytes()); // 1 entry: ImageWidth
        tiff_no.extend_from_slice(&0x0100u16.to_be_bytes());
        tiff_no.extend_from_slice(&3u16.to_be_bytes());
        tiff_no.extend_from_slice(&1u32.to_be_bytes());
        tiff_no.extend_from_slice(&64u16.to_be_bytes());
        tiff_no.extend_from_slice(&0u16.to_be_bytes());
        tiff_no.extend_from_slice(&0u32.to_be_bytes());

        let p2 = dir.join("no_orient.tif");
        fs::write(&p2, &tiff_no).unwrap();
        let o3 = crate::media::rotate_tiff_exif(&p2, -1).unwrap();
        assert_eq!(o3, 8);
        assert_eq!(crate::media::read_exif_orientation(&fs::read(&p2).unwrap()), 8);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_move_copy_and_open_with_exec_expansion() {
        let dir = env::temp_dir().join(format!("nfua-pv-mv-ut-{}", std::process::id()));
        let sub = dir.join("dest");
        let _ = fs::create_dir_all(&sub);
        let src = dir.join("photo.png");
        fs::write(&src, b"PNGDATA").unwrap();

        let copied = copy_file_to_dir(&src, &sub).unwrap();
        assert!(copied.is_file());
        assert!(src.is_file());

        // Moving into same dest auto-deduplicates filename to `photo (2).png`
        let moved = move_file_to_dir(&src, &sub).unwrap();
        assert!(moved.is_file());
        assert!(!src.exists());
        assert!(moved.file_name().unwrap().to_str().unwrap().contains("(2)"));

        // Exec expansion strips %u/%f cleanly
        let argv = expand_desktop_exec("gimp-2.10 %U --no-splash", &moved).unwrap();
        assert_eq!(argv[0], "gimp-2.10");
        assert!(argv[1].starts_with("file://"));
        assert_eq!(argv[2], "--no-splash");

        let _ = fs::remove_dir_all(&dir);
    }

    // --- Manual-QA regressions (2026-12-03) ---

    #[test]
    fn test_geometry_snapshot_skips_wm_initiated_fullscreen() {
        // The window manager's own fullscreen shortcut resizes the window before our flag
        // follows: the live WM state must still keep the full-screen size out of the snapshot.
        assert!(!snapshot_is_normal_geometry(false, true, false, 3840, 2160));
        assert!(!snapshot_is_normal_geometry(true, false, false, 3840, 2160));
        assert!(!snapshot_is_normal_geometry(false, false, true, 3840, 2160));
        assert!(!snapshot_is_normal_geometry(false, false, false, 120, 90));
        assert!(snapshot_is_normal_geometry(false, false, false, 2380, 1556));
    }

    #[test]
    fn test_svg_properties_report_intrinsic_size_not_raster_size() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-pv-dims-{}.svg",
            std::process::id()
        ));
        fs::write(
            &tmp,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><rect width="400" height="300" fill="#08f"/></svg>"##,
        )
        .unwrap();
        let mut img = decode_image_file(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);
        // Rasterized larger for crisp zoom, but the user-facing size is the SVG's own size.
        assert!(img.w > 400 && img.h > 300);
        assert_eq!(img.display_size(), (400, 300));
        img.rotate_cw();
        assert_eq!(img.display_size(), (300, 400));
        img.rotate_ccw();
        assert_eq!(img.display_size(), (400, 300));

        // Raster pictures report their pixel size.
        let png = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-pv-dims-{}.png",
            std::process::id()
        ));
        image::RgbaImage::from_pixel(37, 21, image::Rgba([1, 2, 3, 255])).save(&png).unwrap();
        let rimg = decode_image_file(&png).unwrap();
        let _ = fs::remove_file(&png);
        assert_eq!(rimg.display_size(), (37, 21));
    }

    #[test]
    fn test_keypad_plus_minus_zoom() {
        let only = |want: u32| move |sym: u32| sym == want;
        assert_eq!(zoom_key_factor(only(XK_KP_ADD)), Some(1.25));
        assert_eq!(zoom_key_factor(only(XK_KP_SUBTRACT)), Some(0.8));
        assert_eq!(zoom_key_factor(only(XK_PLUS)), Some(1.25));
        assert_eq!(zoom_key_factor(only(XK_EQUAL)), Some(1.25));
        assert_eq!(zoom_key_factor(only(XK_MINUS)), Some(0.8));
        assert_eq!(zoom_key_factor(only(XK_0)), None);
    }

    #[test]
    fn test_open_error_headline_missing_vs_damaged() {
        let _lg = test_locale_guard("en");
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-pv-headline-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("gone.png");
        assert!(open_error_headline(&missing).contains("can't find this picture"));
        let damaged = dir.join("bad.png");
        fs::write(&damaged, b"\x89PNG\r\n\x1a\n truncated").unwrap();
        assert!(open_error_headline(&damaged).contains("damaged"));
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let locked = dir.join("locked.png");
            fs::write(&locked, b"x").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(open_error_headline(&locked).contains("permission"));
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn mkfifo(p: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid C string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    /// `f` on its own thread; a hang (a FIFO opened for reading) fails instead of blocking.
    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("blocked on a FIFO")
    }

    #[test]
    fn test_requested_path_is_never_swapped_for_a_neighbour() {
        use crate::media::{check_openable, Unopenable};
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-test-pv-requested-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // `corrupt.png` sorts first: the old code fell back to index 0 and showed it.
        fs::write(dir.join("corrupt.png"), b"\x89PNG\r\n\x1a\n broken").unwrap();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255])).save(dir.join("good.png")).unwrap();
        let missing = dir.join("missing.png");
        let dangling = dir.join("dangling.png");
        std::os::unix::fs::symlink(dir.join("nowhere.png"), &dangling).unwrap();
        let looped = dir.join("loop.png");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        let fifo = dir.join("fifo.png");
        mkfifo(&fifo);
        let good = dir.join("good.png");

        assert_eq!(check_openable(&good), Ok(()));
        assert_eq!(check_openable(&missing), Err(Unopenable::NotFound));
        assert_eq!(check_openable(&dangling), Err(Unopenable::BrokenLink));
        assert_eq!(check_openable(&looped), Err(Unopenable::BrokenLink));
        let f = fifo.clone();
        assert_eq!(within(move || check_openable(&f)), Err(Unopenable::NotRegular));
        assert_eq!(within(|| check_openable(Path::new("/dev/zero"))), Err(Unopenable::NotRegular));
        assert_eq!(check_openable(&dir), Err(Unopenable::NotRegular));

        // The folder scan lists neither the FIFO nor the broken links (and never opens them).
        let d = dir.clone();
        let mut plain = within(move || list_folder_images(&d, None, true));
        plain.sort();
        assert_eq!(plain, vec![dir.join("corrupt.png"), good.clone()]);
        // The asked-for path always gets its own slot in the list, and is the one chosen.
        for req in [&missing, &dangling, &fifo, &good] {
            let (d, r) = (dir.clone(), req.clone());
            let files = within(move || list_folder_images(&d, Some(&r), true));
            let i = requested_index(&files, req).expect("listed");
            assert_eq!(&files[i], req);
            assert_eq!(files.iter().filter(|p| p == &req).count(), 1);
            assert!(files.contains(&good) && files.contains(&dir.join("corrupt.png")), "neighbours stay: {files:?}");
        }
        // Thumbnails and video probes never touch a FIFO either.
        let f = fifo.clone();
        assert!(within(move || crate::media::make_thumbnail(&f, 64, 64)).is_none());
        let f = dir.join("fifo.mp4");
        mkfifo(&f);
        assert!(within(move || crate::media::probe_video_info(&f)).is_none());

        {
            let _lg = test_locale_guard("en");
            assert!(open_error_headline(&missing).contains("can't find this picture"));
            assert!(open_error_headline(&dangling).contains("link to a file that no longer exists"));
            let f = fifo.clone();
            let h = within(move || open_error_headline(&f));
            assert!(h.contains("not a file"), "{h}");
            assert!(open_error_headline(&dir.join("corrupt.png")).contains("damaged"));
        }
        {
            let _lg = test_locale_guard("uk");
            assert!(open_error_headline(&dangling).contains("посилання на файл, якого вже немає"));
            let f = fifo.clone();
            assert!(within(move || open_error_headline(&f)).contains("це не файл"));
            let _ = i18n::set_active_locale("en");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_properties_size_does_not_repeat_small_byte_counts() {
        use crate::theme::format_size_exact;
        assert_eq!(format_size_exact(162), "162 bytes");
        assert_eq!(format_size_exact(3000), "2.93 KB (3,000 bytes)");
    }

    // ---- Wave 2 Diamond pass ------------------------------------------------------------

    #[test]
    fn test_shuffle_pick_never_repeats_and_reaches_every_picture() {
        assert_eq!(shuffle_pick(0, 0, 7), 0);
        assert_eq!(shuffle_pick(1, 0, 7), 0);
        for n in [2usize, 3, 10, 57] {
            let mut seen = vec![false; n];
            let mut cur = 0usize;
            for i in 0..(n as u64 * 64) {
                // Nearby seeds (clock ticks a few ns apart) must still spread out.
                let next = shuffle_pick(n, cur, 1_700_000_000_000_000_000 + i * 3);
                assert!(next < n);
                assert_ne!(next, cur, "n={n}: shuffle repeated the current picture");
                seen[next] = true;
                cur = next;
            }
            assert!(seen.iter().all(|&s| s), "n={n}: shuffle never reached some pictures");
        }
        // Out-of-range current index (list shrank) stays in range.
        assert!(shuffle_pick(3, 99, 5) < 3);
    }

    #[test]
    fn test_idle_loop_blocks_without_deadlines() {
        let now = Instant::now();
        assert_eq!(earliest_deadline_ms(now, &[]), -1);
        assert_eq!(earliest_deadline_ms(now, &[None, None]), -1);
        // Past deadline -> due now; future ones round up so poll() never wakes early.
        assert_eq!(earliest_deadline_ms(now, &[Some(now)]), 0);
        let t = now + Duration::from_micros(2_500);
        assert_eq!(earliest_deadline_ms(now, &[None, Some(t)]), 3);
        let a = now + Duration::from_millis(900);
        let b = now + Duration::from_millis(40);
        assert_eq!(earliest_deadline_ms(now, &[Some(a), Some(b)]), 40);
        // Far future saturates instead of overflowing.
        let far = now + Duration::from_secs(60 * 60 * 24 * 365);
        assert_eq!(earliest_deadline_ms(now, &[Some(far)]), i32::MAX);
    }

    #[test]
    fn test_zoom_popup_left_never_panics_on_tiny_windows() {
        use crate::ui::popup_left;
        // Normal window: centred under the button, inside the margins.
        assert_eq!(popup_left(500, 2000, 92, 8), 500);
        assert_eq!(popup_left(-50, 2000, 92, 8), 8);
        assert_eq!(popup_left(5000, 2000, 92, 8), 2000 - 92 - 8);
        // Window narrower than the popup used to call clamp(8, 0) and panic.
        for w in [0, 1, 10, 50, 99] {
            assert_eq!(popup_left(40, w, 92, 8), 8);
        }
    }

    #[test]
    fn test_window_size_clamp_on_screens_smaller_than_the_minimum() {
        // At 200% the minimum is 840 x 600 device px; an 800 x 480 screen must not panic.
        let scale = 2.0;
        assert_eq!(clamp_len(1600, dp(420, scale), 800), 800);
        assert_eq!(clamp_len(100, dp(300, scale), 480), 480);
        assert_eq!(clamp_len(1000, dp(420, scale), 3840), 1000);
    }

    #[test]
    fn test_automation_sandbox_gate_refuses_traversal_and_escaping_symlinks() {
        use crate::media::in_test_sandbox;
        assert!(!in_test_sandbox(Path::new("/tmp/nfua-rust-lab-x/../../etc/passwd")));
        assert!(!in_test_sandbox(Path::new("/tmp/nfua-rust-lab-x/a/../../../home/pic.png")));
        assert!(!in_test_sandbox(Path::new("/tmp/other/pic.png")));
        assert!(!in_test_sandbox(Path::new("relative/nfua-rust-lab-x/pic.png")));
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-diamond-gate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let inside = dir.join("pic.png");
        fs::write(&inside, b"x").unwrap();
        assert!(in_test_sandbox(&inside));
        assert!(in_test_sandbox(&dir.join("not-yet-created.png")));
        let link = dir.join("escape.png");
        std::os::unix::fs::symlink("/etc/hostname", &link).unwrap();
        assert!(!in_test_sandbox(&link), "symlink leaving the sandbox must be refused");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_config_values_are_ignored() {
        use crate::theme::ViewerConfig;
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-diamond-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        let def = ViewerConfig::default();
        for raw in [
            &b""[..],
            b"{",
            b"\xff\xfe\x00garbage",
            b"[1,2,3]",
            b"null",
            br#"{"geometry":[0,0,4294967000,4294967000]}"#,
            br#"{"geometry":[9223372036854775807,0,800,600]}"#,
            br#"{"geometry":[0,0,"800",600],"slideshow_speed":"fast","transparency":7}"#,
            br#"{"geometry":[1,2,3],"targets":[1,"",null,"relative"]}"#,
        ] {
            fs::write(&p, raw).unwrap();
            let cfg = ViewerConfig::load(&p);
            assert_eq!(cfg.geometry, None, "input {:?}", String::from_utf8_lossy(raw));
            assert_eq!(cfg.slideshow_speed, def.slideshow_speed);
            assert_eq!(cfg.transparency, def.transparency);
            assert!(cfg.targets.is_empty());
        }
        fs::write(&p, br#"{"geometry":[-40,10,900,700],"slideshow_speed":1}"#).unwrap();
        let cfg = ViewerConfig::load(&p);
        assert_eq!(cfg.geometry, Some([-40, 10, 900, 700]));
        assert_eq!(cfg.slideshow_speed, 500);
        // Missing file / missing folder -> defaults, no panic.
        let gone = ViewerConfig::load(&dir.join("nope/none.json"));
        assert_eq!(gone.geometry, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_geometry_rejects_malformed_input() {
        for bad in ["", "x", "800", "800x", "x600", "10x10", "-800x600", "800x600x1", "axb", "800x99999999999"] {
            assert_eq!(parse_geometry(bad), None, "{bad:?}");
        }
        assert_eq!(parse_geometry("800x600"), Some((800, 600, None)));
        assert_eq!(parse_geometry("800x600+10+20"), Some((800, 600, Some((10, 20)))));
        // Bad position: size is kept, position dropped.
        assert_eq!(parse_geometry("800x600+a+b"), Some((800, 600, None)));
    }

    #[test]
    fn test_word_wrap_cut_prefers_spaces_and_stays_on_char_boundaries() {
        use crate::ui::word_wrap_cut;
        let s = "Move \"long name\" to the bin?";
        // Cut inside "name" -> back to after "long ".
        assert_eq!(&s[..word_wrap_cut(s, 13)], "Move \"long ");
        // Cut exactly at a space keeps it.
        assert_eq!(word_wrap_cut(s, 4), 4);
        // No space: keep the character cut (long paths still wrap).
        assert_eq!(word_wrap_cut("/tmp/abcdefgh", 6), 6);
        // Zero-width fit still advances by one whole character (no endless loop).
        assert_eq!(word_wrap_cut("Фото", 0), "Ф".len());
        assert_eq!(word_wrap_cut("abc", 0), 1);
        assert_eq!(word_wrap_cut("abc", 99), 3);
        // Leading space only: don't return 0.
        assert_eq!(word_wrap_cut(" abc", 2), 2);
    }

    #[test]
    fn test_i18n_uk_photoviewer_labels() {
        use nfua_common_rs::context_menu::MenuItem;
        fn item_label(m: &MenuItem) -> &str {
            match m {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => label.as_str(),
                MenuItem::Separator => "",
            }
        }
        let _lg = test_locale_guard("uk");
        assert_eq!(i18n::tr(WINDOW_TITLE_BASE), "Переглядач фотографій");
        assert_eq!(i18n::tr("Loading..."), "Завантаження...");
        assert_eq!(crate::media::mime_for_ext("png").0, "Зображення PNG");
        let fmenu = build_file_menu(true, true, true, false, false, None, &[]);
        assert_eq!(item_label(&fmenu[0]), "Відкрити...");
        assert_eq!(item_label(&build_view_menu(&ViewerConfig::default(), false, true)[0]), "Панель відомостей");
        assert_eq!(item_label(&build_slideshow_menu(true, &ViewerConfig::default())[0]), "Відтворити");
        let _ = i18n::set_active_locale("en");
    }

    #[test]
    fn test_svg_blocks_external_href_and_svgz_gunzip_is_capped() {
        let dir = env::temp_dir().join(format!("nfua-pv-sec-svg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. SVG with local file href AND /dev/zero must never hang or read local files.
        let svg = dir.join("evil.svg");
        fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><image href="/dev/zero" width="64" height="64"/><image href="/etc/hostname" width="64" height="64"/><rect width="10" height="10" fill="#123456"/></svg>"##,
        )
        .unwrap();
        let img = decode_image_file(&svg).expect("SVG should still rasterize safely without reading href");
        assert!(img.is_svg);

        // 2. Real gzipped SVG (.svgz) decodes cleanly via bounded in-process gunzip_capped.
        let small_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="16"><rect width="32" height="16" fill="#0f0"/></svg>"##;
        if let Ok(out) = Command::new("gzip")
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                if let Some(mut sin) = c.stdin.take() {
                    let _ = sin.write_all(small_svg);
                }
                c.wait_with_output()
            })
        {
            if out.status.success() {
                let svgz = dir.join("ok.svgz");
                fs::write(&svgz, &out.stdout).unwrap();
                let dec = decode_image_file(&svgz).expect("valid .svgz should decode");
                assert!(dec.is_svg);
                assert_eq!(dec.display_size(), (32, 16));

                // Gzip bomb check: compress 128 KiB zeros, verify cap of 64 KiB refuses cleanly.
                let big = vec![b'A'; 128 * 1024];
                if let Ok(bomb_out) = Command::new("gzip")
                    .arg("-9c")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .and_then(|mut c| {
                        use std::io::Write;
                        if let Some(mut sin) = c.stdin.take() {
                            let _ = sin.write_all(&big);
                        }
                        c.wait_with_output()
                    })
                {
                    if bomb_out.status.success() {
                        assert!(crate::media::gunzip_capped(&bomb_out.stdout, 64 * 1024).is_err());
                        assert_eq!(
                            crate::media::gunzip_capped(&bomb_out.stdout, 128 * 1024).unwrap().len(),
                            128 * 1024
                        );
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_regular_capped_refuses_fifo_and_dev_zero_and_caps_gif() {
        assert!(crate::media::read_regular_capped(Path::new("/dev/zero"), 1024).is_err());
        let dir = env::temp_dir().join(format!("nfua-pv-sec-io-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let fifo = dir.join("pipe.png");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        if rc == 0 {
            assert!(
                crate::media::read_regular_capped(&fifo, 1024).is_err(),
                "FIFO must be rejected non-blockingly"
            );
        }

        // Oversized fake-dimension GIF header (width=30000 > MAX_GIF_DIM) must fail fast cleanly.
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&30_000u16.to_le_bytes());
        gif.extend_from_slice(&30_000u16.to_le_bytes());
        gif.push(0x80);
        gif.push(0);
        gif.push(0);
        gif.extend_from_slice(&[0; 6]);
        gif.push(0x3b);
        let gif_p = dir.join("huge.gif");
        fs::write(&gif_p, &gif).unwrap();
        assert!(decode_image_file(&gif_p).is_err());

        // rename_noreplace must refuse overwriting existing destination.
        let src = dir.join("moved.png");
        let dst = dir.join("orig.png");
        fs::write(&src, b"NEW").unwrap();
        fs::write(&dst, b"KEEP").unwrap();
        assert!(crate::media::rename_noreplace(&src, &dst).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"KEEP");
        assert!(src.exists());

        // Rotate path-match & loading gate.
        let a = Path::new("/tmp/a.png");
        let b = Path::new("/tmp/b.png");
        assert!(!can_rotate_loaded_image(true, true, Some(a), Some(a)));
        assert!(!can_rotate_loaded_image(false, true, Some(b), Some(a)));
        assert!(can_rotate_loaded_image(false, true, Some(b), Some(b)));

        // parse_file_arg strict local file:/// / file://localhost/ and NUL rejection.
        assert_eq!(parse_file_arg("file:///tmp/a%20b.png"), Some(PathBuf::from("/tmp/a b.png")));
        assert_eq!(parse_file_arg("file://localhost/tmp/ok.png"), Some(PathBuf::from("/tmp/ok.png")));
        assert_eq!(parse_file_arg("file://remote.host/tmp/evil.png"), None);
        assert_eq!(parse_file_arg("file:///tmp/bad%00.png"), None);

        // open_error_headline never blocks on a FIFO.
        if rc == 0 {
            let _ = open_error_headline(&fifo);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scale_change_invalidates_thumb_cache_and_tracks_window_scale() {
        use crate::media::ThumbPixmap;
        use nfua_common_rs::monitor_scale::WindowScaleValue;
        let mut ws = WindowScale::detached(42, 2.0);
        let mut thumbs = ThumbCache::new(16);
        let p = PathBuf::from("/tmp/sample.png");
        thumbs.insert(
            p.clone(),
            Some(ThumbPixmap { w: 168, h: 128, rgba: vec![255; 168 * 128 * 4] }),
        );
        assert!(thumbs.contains(&p));
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws.apply(WindowScaleValue { pct, gen: 1, monitor: 1 }).expect("change");
            assert!((ch.new - want).abs() < 1e-4);
            thumbs.clear();
            assert!(!thumbs.contains(&p));
            let bw = dp(84, ch.new).max(16) as u32;
            let bh = dp(64, ch.new).max(16) as u32;
            thumbs.insert(
                p.clone(),
                Some(ThumbPixmap { w: bw, h: bh, rgba: vec![0; (bw * bh * 4) as usize] }),
            );
            assert_eq!(thumbs.get_cached(&p).unwrap().w, bw);
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, win, scale)"));
        assert!(code.contains("self.win_scale.on_event(&self.conn, &ev)"));
    }

    #[test]
    fn test_save_annotated_image_formats_and_svg_guard() {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-annot-fmt-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Build a 120x80 solid dark-slate image and encode as PNG, JPEG, WebP, BMP
        let base_img = image::RgbaImage::from_pixel(120, 80, image::Rgba([30, 40, 60, 255]));
        let mut hl = Stroke::new_for_tool(
            AnnotTool::Highlighter,
            (10.0, 40.0),
            crate::annotate::ANNOT_COLORS[1],
            18.0,
        )
        .unwrap();
        hl.update_drag((110.0, 40.0));

        for (ext, fmt) in [
            ("png", image::ImageFormat::Png),
            ("jpg", image::ImageFormat::Jpeg),
            ("webp", image::ImageFormat::WebP),
            ("bmp", image::ImageFormat::Bmp),
        ] {
            let p = dir.join(format!("sample.{ext}"));
            if fmt == image::ImageFormat::Jpeg {
                let rgb = image::DynamicImage::ImageRgba8(base_img.clone()).to_rgb8();
                rgb.save_with_format(&p, fmt).unwrap();
            } else {
                base_img.save_with_format(&p, fmt).unwrap();
            }
            let decoded = decode_image_file(&p).unwrap();
            assert!(can_overwrite_annotated_image(&decoded, &p), "should allow {ext}");
            let comp = composite_annotations_rgba(decoded.w, decoded.h, &decoded.rgba, &[hl.clone()]).unwrap();
            save_annotated_image(&p, &decoded, &comp).unwrap();

            // Re-decode from disk and verify yellow highlight is baked in at (60, 40)
            let reloaded = decode_image_file(&p).unwrap();
            let off = (40 * reloaded.w as usize + 60) * 4;
            assert!(
                reloaded.rgba[off] > 100 && reloaded.rgba[off + 1] > 100,
                "{ext}: highlight pixel must be composited on disk, got {:?}",
                &reloaded.rgba[off..off + 4]
            );
            // Unpainted corner (4, 4) stays dark slate
            let c_off = (4 * reloaded.w as usize + 4) * 4;
            assert!(
                reloaded.rgba[c_off] < 60 && reloaded.rgba[c_off + 1] < 70,
                "{ext}: unpainted corner must remain untouched, got {:?}",
                &reloaded.rgba[c_off..c_off + 4]
            );
        }

        // SVG must NOT be overwritable
        let svg_p = dir.join("vec.svg");
        fs::write(
            &svg_p,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="#224466"/></svg>"##,
        )
        .unwrap();
        let svg_dec = decode_image_file(&svg_p).unwrap();
        assert!(!can_overwrite_annotated_image(&svg_dec, &svg_p));
        assert!(save_annotated_image(&svg_p, &svg_dec, &svg_dec.rgba).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_info_and_properties_scrollbars_wire_thumb_drag_and_track_click() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut glyphs = GlyphCache::new();
        let thumbs = ThumbCache::new(4);
        let pal = Palette::dark(None);
        let dk = Palette::dark(None);
        let cfg = ViewerConfig {
            info_panel: true,
            ..ViewerConfig::default()
        };
        let path = PathBuf::from("/tmp/very/long/sample/directory/for/overflow/photo_test.png");
        let files = vec![path.clone()];
        let cam = CameraInfo {
            make: Some("NFUA Optics".into()),
            model: Some("Pro 5000 Mark II".into()),
            lens: Some("35mm f/1.4 Prime".into()),
            taken: Some("2026-12-15 08:30:00".into()),
            datetime: Some("2026-12-15 08:30:00".into()),
            exposure: Some(0.004),
            fnumber: Some(1.4),
            iso: Some(100),
            focal: Some(35.0),
            focal35: Some(35),
            bias: Some(0.0),
            flash: Some(0),
            software: Some("NFUA OS Camera Studio".into()),
            artist: Some("NFUA Photographer".into()),
            copyright: Some("Copyright 2026 NFUA OS".into()),
            gps: Some((50.4501, 30.5234, Some(179.0))),
        };
        let empty_strokes: Vec<Stroke> = Vec::new();
        let dirty_files: HashSet<PathBuf> = HashSet::new();
        let annot_settings = AnnotSettings::default();
        let mut surf = ShmSurface::new_offscreen(900, 320);

        // Info panel overflowing at short window height exposes interactive VScrollbar
        let modal_none = ModalState::None;
        let snap = ViewSnapshot {
            win_w: 900,
            win_h: 320,
            scale: 1.0,
            pal: &pal,
            dark_pal: &dk,
            cfg: &cfg,
            files: &files,
            index: 0,
            current_path: Some(&path),
            image: None,
            camera: &cam,
            video_hud: None,
            video_info: None,
            loading: false,
            error_msg: None,
            is_fit: true,
            eff_zoom: 1.0,
            fit_scale: 1.0,
            min_zoom: 0.1,
            max_zoom: 10.0,
            cx: 0.0,
            cy: 0.0,
            fullscreen: false,
            slideshow: false,
            slide_paused: false,
            show_overlay: false,
            show_nav: false,
            zoom_popup_open: false,
            toast: None,
            hover_action: None,
            press_action: None,
            strip_offset_dp: 0.0,
            info_scroll_px: 0,
            modal: &modal_none,
            can_paint: false,
            modern_ui: true,
            annotate_mode: false,
            annot_settings: &annot_settings,
            current_strokes: &empty_strokes,
            active_stroke: None,
            current_dirty: false,
            current_can_undo: false,
            current_can_redo: false,
            current_can_save: false,
            dirty_files: &dirty_files,
        };
        let lay = render_frame(&mut surf, &mut text, &mut glyphs, &thumbs, &snap);
        let isb = lay.info_vscroll.expect("overflowing info panel must expose interactive VScrollbar");
        let (grab, jump) = isb
            .on_press(isb.track_x + isb.track_w / 2, isb.thumb_y + 2)
            .expect("info thumb press");
        assert!(jump.is_none());
        assert_eq!(isb.drag_scroll(isb.track_y + isb.track_h + 200, grab), isb.max_scroll);

        // Properties modal overflowing exposes interactive VScrollbar too
        let modal_props = ModalState::Properties { scroll_px: 0 };
        let snap2 = ViewSnapshot { modal: &modal_props, ..snap };
        let lay2 = render_frame(&mut surf, &mut text, &mut glyphs, &thumbs, &snap2);
        let psb = lay2.props_vscroll.expect("overflowing properties modal must expose interactive VScrollbar");
        let (pgrab, pjump) = psb
            .on_press(psb.track_x + psb.track_w / 2, psb.thumb_y + 2)
            .expect("props thumb press");
        assert!(pjump.is_none());
        assert_eq!(psb.drag_scroll(psb.track_y + psb.track_h + 200, pgrab), psb.max_scroll);

        // Growing the window so overflow disappears must clamp stale scroll offsets and render top content
        let mut tall_surf_ref = ShmSurface::new_offscreen(900, 1200);
        let mut tall_surf_stale = ShmSurface::new_offscreen(900, 1200);
        let snap_tall_ref = ViewSnapshot { win_h: 1200, info_scroll_px: 0, ..snap };
        let snap_tall_stale = ViewSnapshot { win_h: 1200, info_scroll_px: isb.max_scroll + 250, ..snap };
        let lay_tall_ref = render_frame(&mut tall_surf_ref, &mut text, &mut glyphs, &thumbs, &snap_tall_ref);
        let lay_tall_stale = render_frame(&mut tall_surf_stale, &mut text, &mut glyphs, &thumbs, &snap_tall_stale);
        assert!(lay_tall_ref.info_vscroll.is_none());
        assert!(lay_tall_stale.info_vscroll.is_none());
        assert_eq!(
            tall_surf_stale.pixels(),
            tall_surf_ref.pixels(),
            "stale info_scroll_px after window grow must render identically to clamped scroll=0"
        );

        let modal_props_zero = ModalState::Properties { scroll_px: 0 };
        let modal_props_stale = ModalState::Properties { scroll_px: psb.max_scroll + 250 };
        let snap_p_ref = ViewSnapshot { win_h: 1200, modal: &modal_props_zero, ..snap };
        let snap_p_stale = ViewSnapshot { win_h: 1200, modal: &modal_props_stale, ..snap };
        let lay_p_ref = render_frame(&mut tall_surf_ref, &mut text, &mut glyphs, &thumbs, &snap_p_ref);
        let lay_p_stale = render_frame(&mut tall_surf_stale, &mut text, &mut glyphs, &thumbs, &snap_p_stale);
        assert!(lay_p_ref.props_vscroll.is_none());
        assert!(lay_p_stale.props_vscroll.is_none());
        assert_eq!(
            tall_surf_stale.pixels(),
            tall_surf_ref.pixels(),
            "stale Properties scroll_px after window grow must render identically to clamped scroll=0"
        );
    }
}
