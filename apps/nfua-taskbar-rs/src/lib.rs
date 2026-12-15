//! `nfua-taskbar-rs`: 1:1 Native Rust X11 Dock Taskbar (`x11rb` + MIT-SHM + FreeType).
//!
//! Complete 1:1 parity with Python `nfua-taskbar`:
//! - Native `_NET_WM_WINDOW_TYPE_DOCK` + `_NET_WM_STATE` (`STICKY`, `ABOVE`, `SKIP_TASKBAR`,
//!   `SKIP_PAGER`) + `_NET_WM_DESKTOP = 0xFFFFFFFF` + `_MOTIF_WM_HINTS` + `WM_HINTS(input=0)` +
//!   `WM_NORMAL_HINTS` + exact 12-element `_NET_WM_STRUT_PARTIAL` + `_NET_WM_STRUT` across all
//!   4 edges (`bottom`, `top`, `left`, `right`) + `HardEdgeGuard` (XFixes pointer barriers).
//! - Exact WCAG `accent.py` contrast-preserving color engine + all 11 `colors.*` overrides +
//!   live `inotify` reload on `shell/theme.json`, `taskbar/config.json`, and `shell/fonts.json`.
//! - Exact Classic & Modern styles, Left & Center alignment, Small/Medium/Large sizes,
//!   Classic & Modern running indicators, multi-window stacked cards, and unlocked drag-to-edge
//!   (all 4 screen edges) + drag-resize (`rows` / `vertical_width`) with RAII X11 grab guards.
//! - Start button with strict 90° sharp-corner 3×3 NFUA emblem (`rx=0` always), exact `glow.py`
//!   smooth radial neon hover/preset glow, zero `"Start"` tooltip clutter, and `Win+X` Power Menu.
//! - Signature **R25 Hidden-Process Wall**: retains withdrawn windows while `/proc/<pid>` is alive
//!   with dimmed icon (55% opacity), crisp amber dot badge, `"Window hidden — process still running"`
//!   tooltip, and right-click `Bring back` / `Force close` (enforcing `nfua_common_rs::protected`).
//! - Zero-flicker MIT-SHM popups (`WindowPreviewPopup` with XComposite frame redirection & zero
//!   recursive self-capture, `TrayOverflowPopup` with drag-to-hide/show/reorder, `ClockFlyoutPopup`
//!   for Solar Clock & Calendar, `VolumeFlyoutPopup`, and `TooltipPopup`).
//! - Full XDND v5 drag-over spring-loading (hover running button -> raise/activate or preview;
//!   hover peek strip -> show desktop; drop `.desktop` -> pin) + `.desktop` `Exec=` app launching.

mod arrange;
mod audio_link;
mod autohide;
mod battery;
// One Bluetooth A2DP stereo-lock WirePlumber helper for both the flyout and the Sound app.
#[path = "../../nfua-sound-rs/src/bt_stereo.rs"]
mod bt_stereo;
mod calendar;
mod config;
mod dbus_hooks;
mod desktop_launch;
// One scanner for the tray icon and for `nfua-devices --eject`, so both agree on every disk.
#[path = "../../nfua-devices-rs/src/removable.rs"]
mod drives;
mod edge;
mod glyphs;
mod hwkeys;
mod jump;
mod lang_overlay;
mod logo_patterns;
mod palette;
mod popup;
// One set of app keys and one file format for the flyout and the Sound app.
// Shared with the Sound app: microphone noise filters.
#[allow(dead_code)]
#[path = "../../nfua-sound-rs/src/micfx.rs"]
mod micfx;
// Shared with the Sound app; the taskbar uses the native half (its pactl half stays unused).
#[allow(dead_code)]
#[path = "../../nfua-sound-rs/src/routing.rs"]
mod routing;
mod shutdown_dialog;
mod sni;
mod solar;
mod super_keys;
mod sysinfo;
mod task_drag;
mod wall;
mod xdnd;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, BufWriter};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::config as common_cfg;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::glass::{
    self, GlassConfig, TaskbarEdge, WallpaperBlurReader, ATOM_FULLSCREEN_ACTIVE,
    ATOM_GLASS_BACKDROP_GEN, ATOM_WALLPAPER_BLUR_SEQ,
};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch::{self, LockCheckOptions};
use nfua_common_rs::monitor_scale::{self, ATOM_MONITOR_SCALES};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::session::{self, Leave};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE,
    XK_SUPER_L, XK_SUPER_R, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode, UiStyle};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, NotifyMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
    ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, GrabMode,
    GrabStatus, Gravity, InputFocus, NotifyMode, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::arrange::{compute_arrange_rects, ArrangeKind, ArrangeSnapshot, SavedWindowGeom};
use crate::autohide::AutoHideState;
use crate::battery::{
    draw_battery_glyph, format_tooltip_with_devices, has_bluetooth_adapter, merge_device_batteries,
    read_backlight_percent, read_bluez_device_batteries, read_power_supply_snapshot, BatteryInfo,
    ChargeState, DeviceBattery,
};
use crate::calendar::{show_calendars_dialog, CalendarStore};
use crate::config::{
    compute_bar_rect_on_monitor, compute_layout_with_drives, config_path, flatten_for_hooks,
    gamemode_state_path, geometry_path, is_dryrun, key_table, nearest_edge, presets_state_path,
    read_nested, remote_active_state_path, socket_path, startmenu_state_path, switched_clock_items,
    taskview_state_path, write_nested_config, BarAlign, BarEdge, BarLayout, BarSize, BarStyle,
    SearchMode, TaskbarConfig, APP,
};
use crate::dbus_hooks::{HooksRequest, TaskbarDbusBridge};
use crate::desktop_launch::{
    apply_tray_move, command_on_path, desktop_icon_in, desktop_search_dirs, parse_desktop_exec,
    resolve_app_command, tray_drop_gap, tray_drop_indicator_rect, tray_landing_index,
};
use crate::drives::{scan as scan_removable_drives, RemovableDrive};
use crate::edge::{compute_struts, query_primary_monitor, HardEdgeGuard};
use crate::glyphs::{
    blit_straight_rgba_alpha, draw_ac_bubble_glyph, draw_chevron_glyph, draw_grip_dots,
    draw_magnifier_glyph, draw_network_glyph, draw_remote_active_start_button, draw_rounded_tile,
    draw_speaker_glyph, draw_start_logo_with_options, draw_taskview_glyph, draw_text_centered_hv,
    draw_text_centered_v, draw_usb_eject_icon, draw_wall_dot, fit_icon_content, glyph_height,
    scale_rgba, tray_icon_px, IconRgba, Rgb,
};
#[cfg(test)]
use crate::glyphs::{
    draw_start_logo_with_rule, REMOTE_ACTIVE_CENTER_RGB, REMOTE_ACTIVE_OUTER_HOVER_RGB,
    REMOTE_ACTIVE_OUTER_RGB,
};
use crate::hwkeys::{classify_hardware_keysym, keysym_for_keycode, replay_keycode_async, HardwareKeyAction};
use crate::jump::{
    load_desktop_jump_info, recent_files_for_app, DesktopAction, RecentFile,
};
use crate::lang_overlay::{LangOverlayAction, LangOverlayPopup};
use crate::logo_patterns::{
    check_pattern, cli_logo_render, listing_json, logo_patterns_path, program_of,
    read_patterns_file, resolve_pattern, winning_rule, GlowColor, LogoAnim, LogoGlow, LogoPattern,
    LogoPatternsFile, SquareSpec,
};
use nfua_common_rs::modern_ui::ModernTokens;
use crate::palette::{
    blend_over, parse_hex_color, resolve_shell_modern_tokens, rgb_to_hex, ResolvedPalette,
    DEFAULT_ACCENT,
};
use crate::popup::{
    today_ymd, BatteryFlyoutHit, BatteryFlyoutPopup, ClockFlyoutHit, ClockFlyoutPopup,
    DrivesFlyoutHit, DrivesFlyoutPopup, PreviewHit, TooltipPopup, TrayDragGhost,
    MixerAction, NoiseFilterState, TrayOverflowPopup, VolumeFlyoutHit, VolumeFlyoutPopup,
    WindowPreviewPopup,
};
use crate::sni::{
    fetch_dbus_menu, try_sni_activate, ActivateResult, DbusMenuItem, SniCommand, SniItem,
    SniWatcher,
};
use crate::solar::{draw_compact_solar_sky, resolve_location, SolarState};
use crate::sysinfo::{
    format_clock_now, layout_label, read_xkb_layouts, AudioState, NetworkState, XkbHandle,
};
use crate::task_drag::{
    apply_order_by_id, canonical_pin_id, compute_drag_slot_and_pos, drag_threshold_exceeded,
    extract_pinned_order, is_pulled_off_bar, reconcile_button_order, reorder_vec, TaskDragState,
};
use crate::wall::{WallActionResult, WallEntry, WALL_TOOLTIP};
use crate::xdnd::{
    parse_desktop_pins_from_uri_list, XdndAction, XdndAtoms, XdndHoverState, XdndTarget,
};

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

fn is_test_display_mode() -> bool {
    paths::in_test()
        || ipc::display_id(None)
            .parse::<u32>()
            .is_ok_and(|n| n >= 100)
}

fn create_exclusive_png_file(path: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    if !path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
    {
        return Err("shot path must end with .png".into());
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("create png: {e}"))
}

// ---------------------------------------------------------------------------
// X11 Atoms
// ---------------------------------------------------------------------------

struct Atoms {
    wm_window_type: Atom,
    wm_window_type_dock: Atom,
    wm_window_type_desktop: Atom,
    wm_window_type_splash: Atom,
    wm_window_type_menu: Atom,
    wm_window_type_popup_menu: Atom,
    wm_window_type_toolbar: Atom,
    wm_state: Atom,
    wm_state_sticky: Atom,
    wm_state_above: Atom,
    wm_state_skip_taskbar: Atom,
    wm_state_skip_pager: Atom,
    wm_state_hidden: Atom,
    wm_state_demands_attention: Atom,
    wm_state_max_horz: Atom,
    wm_state_max_vert: Atom,
    wm_state_fullscreen: Atom,
    wm_desktop: Atom,
    current_desktop: Atom,
    motif_wm_hints: Atom,
    wm_strut: Atom,
    wm_strut_partial: Atom,
    workarea: Atom,
    frame_extents: Atom,
    moveresize_window: Atom,
    client_list: Atom,
    client_list_stacking: Atom,
    active_window: Atom,
    showing_desktop: Atom,
    close_window: Atom,
    wm_change_state: Atom,
    wm_name: Atom,
    utf8_string: Atom,
    wm_pid: Atom,
    wm_icon: Atom,
    kde_desktop_file: Atom,
    gtk_application_id: Atom,
    xkb_rules_names: Atom,
    nfua_wallpaper_blur_seq: Atom,
    nfua_glass_backdrop_gen: Atom,
    nfua_fullscreen_active: Atom,
    nfua_monitor_scales: Atom,
    xdnd: XdndAtoms,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let get = |name: &str| -> Result<Atom, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| format!("intern {name}: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern reply {name}: {e}"))
        };
        Ok(Self {
            wm_window_type: get("_NET_WM_WINDOW_TYPE")?,
            wm_window_type_dock: get("_NET_WM_WINDOW_TYPE_DOCK")?,
            wm_window_type_desktop: get("_NET_WM_WINDOW_TYPE_DESKTOP")?,
            wm_window_type_splash: get("_NET_WM_WINDOW_TYPE_SPLASH")?,
            wm_window_type_menu: get("_NET_WM_WINDOW_TYPE_MENU")?,
            wm_window_type_popup_menu: get("_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
            wm_window_type_toolbar: get("_NET_WM_WINDOW_TYPE_TOOLBAR")?,
            wm_state: get("_NET_WM_STATE")?,
            wm_state_sticky: get("_NET_WM_STATE_STICKY")?,
            wm_state_above: get("_NET_WM_STATE_ABOVE")?,
            wm_state_skip_taskbar: get("_NET_WM_STATE_SKIP_TASKBAR")?,
            wm_state_skip_pager: get("_NET_WM_STATE_SKIP_PAGER")?,
            wm_state_hidden: get("_NET_WM_STATE_HIDDEN")?,
            wm_state_demands_attention: get("_NET_WM_STATE_DEMANDS_ATTENTION")?,
            wm_state_max_horz: get("_NET_WM_STATE_MAXIMIZED_HORZ")?,
            wm_state_max_vert: get("_NET_WM_STATE_MAXIMIZED_VERT")?,
            wm_state_fullscreen: get("_NET_WM_STATE_FULLSCREEN")?,
            wm_desktop: get("_NET_WM_DESKTOP")?,
            current_desktop: get("_NET_CURRENT_DESKTOP")?,
            motif_wm_hints: get("_MOTIF_WM_HINTS")?,
            wm_strut: get("_NET_WM_STRUT")?,
            wm_strut_partial: get("_NET_WM_STRUT_PARTIAL")?,
            workarea: get("_NET_WORKAREA")?,
            frame_extents: get("_NET_FRAME_EXTENTS")?,
            moveresize_window: get("_NET_MOVERESIZE_WINDOW")?,
            client_list: get("_NET_CLIENT_LIST")?,
            client_list_stacking: get("_NET_CLIENT_LIST_STACKING")?,
            active_window: get("_NET_ACTIVE_WINDOW")?,
            showing_desktop: get("_NET_SHOWING_DESKTOP")?,
            close_window: get("_NET_CLOSE_WINDOW")?,
            wm_change_state: get("WM_CHANGE_STATE")?,
            wm_name: get("_NET_WM_NAME")?,
            utf8_string: get("UTF8_STRING")?,
            wm_pid: get("_NET_WM_PID")?,
            wm_icon: get("_NET_WM_ICON")?,
            kde_desktop_file: get("_KDE_NET_WM_DESKTOP_FILE")?,
            gtk_application_id: get("_GTK_APPLICATION_ID")?,
            xkb_rules_names: get("_XKB_RULES_NAMES")?,
            nfua_wallpaper_blur_seq: get(std::str::from_utf8(ATOM_WALLPAPER_BLUR_SEQ).unwrap_or("_NFUA_WALLPAPER_BLUR_SEQ"))?,
            nfua_glass_backdrop_gen: get(std::str::from_utf8(ATOM_GLASS_BACKDROP_GEN).unwrap_or("_NFUA_GLASS_BACKDROP_GEN"))?,
            nfua_fullscreen_active: get(std::str::from_utf8(ATOM_FULLSCREEN_ACTIVE).unwrap_or("_NFUA_FULLSCREEN_ACTIVE"))?,
            nfua_monitor_scales: get(ATOM_MONITOR_SCALES)?,
            xdnd: XdndAtoms::intern(conn)?,
        })
    }
}

// ---------------------------------------------------------------------------
// App Icon Loading
// ---------------------------------------------------------------------------

fn find_no_margins_icon(name: &str, target_px: u32) -> Option<PathBuf> {
    let clean = name.strip_suffix(".desktop").unwrap_or(name).to_lowercase();
    if clean.is_empty() || clean.contains('/') || clean.contains("..") {
        return None;
    }
    let mut dirs = Vec::new();
    if let Ok(d) = env::var("NFUA_TASKBAR_ICONS_DIR") {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d).join("apps"));
        }
    }
    dirs.push(
        paths::xdg_base(XdgKind::Data)
            .join("nfua")
            .join("taskbar")
            .join("icons")
            .join("apps"),
    );
    dirs.push(PathBuf::from("/usr/lib/nfua/nfua-taskbar/icons/apps"));
    dirs.push(PathBuf::from("/usr/share/nfua/taskbar/icons/apps"));
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent() {
            dirs.push(p.join("icons").join("apps"));
        }
    }
    for base in dirs {
        let folder = base.join(&clean);
        if !folder.is_dir() {
            continue;
        }
        let exact = folder.join(format!("{clean}_{target_px}.png"));
        if exact.is_file() {
            return Some(exact);
        }
        let svg = folder.join(format!("{clean}.svg"));
        if svg.is_file() {
            return Some(svg);
        }
        for sz in [48u32, 64, 32, 96, 128] {
            let cand = folder.join(format!("{clean}_{sz}.png"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn load_app_icon_exact(loader: &mut IconLoader, id: &str, target_px: u32) -> Option<IconRgba> {
    let mut candidates = vec![id.to_string()];
    let low = id.to_lowercase();
    if low != id {
        candidates.push(low.clone());
    }
    if let Some(rest) = low.strip_prefix("nfua") {
        if !rest.is_empty() && !rest.starts_with('-') {
            candidates.push(format!("nfua-{rest}"));
        }
    }
    for cand in &candidates {
        if let Some(nm_path) = find_no_margins_icon(cand, target_px) {
            if let Some(pix) = loader.load(&nm_path.to_string_lossy(), target_px) {
                return Some(IconRgba {
                    w: pix.w,
                    h: pix.h,
                    rgba: pix.rgba.clone(),
                });
            }
        }
        if let Some(pix) = loader.load(cand, target_px) {
            return Some(IconRgba {
                w: pix.w,
                h: pix.h,
                rgba: pix.rgba.clone(),
            });
        }
    }
    None
}

fn load_app_icon(loader: &mut IconLoader, id: &str, target_px: u32) -> Option<IconRgba> {
    if let Some(exact) = load_app_icon_exact(loader, id, target_px) {
        return Some(exact);
    }
    for cand in [
        "/usr/share/icons/elementary-xfce/mimetypes/48/application-x-executable.png",
        "/usr/share/icons/elementary-xfce-hidpi/mimetypes/48/application-x-executable.svg",
        "/usr/share/icons/Adwaita/scalable/mimetypes/application-x-executable.svg",
    ] {
        if Path::new(cand).is_file() {
            if let Some(pix) = loader.load(cand, target_px) {
                return Some(IconRgba {
                    w: pix.w,
                    h: pix.h,
                    rgba: pix.rgba.clone(),
                });
            }
        }
    }
    loader
        .load("application-x-executable", target_px)
        .map(|pix| IconRgba {
            w: pix.w,
            h: pix.h,
            rgba: pix.rgba.clone(),
        })
}

/// Desktop ids a window names itself by (`_KDE_NET_WM_DESKTOP_FILE`, `_GTK_APPLICATION_ID`), best
/// first, without empties, duplicates or the `WM_CLASS` id already tried. Toolkits that leave
/// `_NET_WM_ICON` empty still publish these, and they name the `.desktop` file (and its `Icon=`).
fn app_hint_candidates(hints: &[String], app_id: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for h in hints {
        let t = h.trim().trim_end_matches('\0').trim();
        let t = t.strip_suffix(".desktop").unwrap_or(t);
        if t.is_empty() || t.contains('/') || t.eq_ignore_ascii_case(app_id) {
            continue;
        }
        if !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    out
}

/// Names to look up a playing app's icon by, best first. The icon name comes last: apps built on a
/// shared web runtime send that runtime's icon name, not their own.
fn stream_icon_names(binary: &str, name: &str, icon_name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let binary = binary.trim().trim_end_matches(" (deleted)").rsplit('/').next().unwrap_or("");
    let binary = if routing::is_host_binary(binary) { "" } else { binary };
    let slug = name.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase();
    for n in [binary, name.trim(), &slug, icon_name.trim()] {
        if !n.is_empty() && !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    }
    out
}

/// Shell Modern design tokens (`theme.json` palette + dark/warm/pastel overrides)
/// when `UiStyle::Modern` is on.
fn shell_modern_tokens(ui_style: UiStyle) -> Option<ModernTokens> {
    ui_style.is_modern().then(|| {
        let snap = theme::current_theme();
        resolve_shell_modern_tokens(snap.shell_mode == ThemeMode::Light, &snap.accent)
    })
}

fn read_theme_custom_bg() -> Option<Rgb> {
    let map = common_cfg::read(&theme::theme_file());
    for key in ["taskbar_color", "taskbar_bg"] {
        if let Some(rgb) = map.get(key).and_then(Value::as_str).and_then(parse_hex_color) {
            return Some(rgb);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tracked Windows, Task Buttons & Drag States
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TrackedWindow {
    win: Window,
    app_id: String,
    title: String,
    pid: u32,
    active: bool,
    urgent: bool,
    minimized: bool,
    icon: Option<IconRgba>,
}

/// What a plain click on a single-window taskbar button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskClickAction {
    Activate,
    Minimize,
}

/// Minimize only when the window is really the active, non-minimized one at click time.
/// `live_active` / `live_minimized` are the EWMH values read right now (`None` = unreadable:
/// fall back to the cached snapshot).
fn single_window_click_action(
    tw: &TrackedWindow,
    live_active: Option<Window>,
    live_minimized: Option<bool>,
) -> TaskClickAction {
    let active = live_active.map_or(tw.active, |a| a != 0 && a == tw.win);
    let minimized = live_minimized.unwrap_or(tw.minimized);
    if active && !minimized {
        TaskClickAction::Minimize
    } else {
        TaskClickAction::Activate
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MiddleClickAction {
    LaunchNew,
    CloseWindows,
    None,
}

fn resolve_middle_click_action(setting: &str, has_windows: bool) -> MiddleClickAction {
    match setting {
        "none" => MiddleClickAction::None,
        "close" => {
            if has_windows {
                MiddleClickAction::CloseWindows
            } else {
                MiddleClickAction::None
            }
        }
        _ => MiddleClickAction::LaunchNew,
    }
}

#[derive(Clone)]
struct TaskButton {
    id: String,
    title: String,
    pinned: bool,
    windows: Vec<TrackedWindow>,
    wall_entry: Option<WallEntry>,
    active: bool,
    urgent: bool,
    icon: Option<IconRgba>,
    wall_dot_rect: Option<[i32; 4]>,
}

impl TaskButton {
    fn is_withdrawn(&self) -> bool {
        self.windows.is_empty() && self.wall_entry.is_some()
    }

    fn is_running(&self) -> bool {
        !self.windows.is_empty()
    }

    fn hover_tooltip(&self) -> Option<String> {
        if self.is_withdrawn() {
            Some(i18n::tr(WALL_TOOLTIP).to_string())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarDragKind {
    Move,
    Resize,
}

struct BarDragState {
    kind: BarDragKind,
    start_root: (i32, i32),
    from_edge: BarEdge,
    from_rows: i32,
    from_vwidth: i32,
    active: bool,
    live_edge: BarEdge,
    live_rows: i32,
    live_vwidth: i32,
}

/// Icon for a tray item, always exactly `target_px`×`target_px` so the bar and the overflow
/// flyout draw every item at the same full size. Third-party artwork has its baked-in transparent
/// margin cropped first ([`fit_icon_content`]); the shell's own live icons are drawn to the slot
/// by design and are only scaled.
fn resolve_sni_icon_with(
    item: &SniItem,
    target_px: u32,
    min_px: u32,
    load: &mut dyn FnMut(&str, u32) -> Option<IconRgba>,
) -> Option<IconRgba> {
    let target_px = target_px.max(1);
    let ic = pick_sni_icon(item, target_px, min_px, load)?;
    Some(if is_own_live_sni(item) {
        scale_rgba(&ic.rgba, ic.w, ic.h, target_px)
    } else {
        fit_icon_content(&ic, target_px)
    })
}

/// The shell's own tray icons are drawn live (graphs, counters) at every scale.
fn is_own_live_sni(item: &SniItem) -> bool {
    item.icon_name.is_empty() && item.id.starts_with("nfua-")
}

/// Source artwork for a tray item: a pixmap of at least `min_px` is used as sent (live icons), a
/// smaller one only when no sharp themed icon matches its icon name or, with no name, its id.
fn pick_sni_icon(
    item: &SniItem,
    target_px: u32,
    min_px: u32,
    load: &mut dyn FnMut(&str, u32) -> Option<IconRgba>,
) -> Option<IconRgba> {
    if let Some(ref pm) = item.pixmap {
        if is_own_live_sni(item) || (pm.w >= min_px && pm.h >= min_px) {
            return Some(pm.clone());
        }
    }
    if !item.icon_name.is_empty() {
        if !item.icon_theme_path.is_empty() {
            for ext in ["png", "svg"] {
                let cand =
                    Path::new(&item.icon_theme_path).join(format!("{}.{ext}", item.icon_name));
                if cand.is_file() {
                    if let Some(ic) = load(&cand.to_string_lossy(), target_px) {
                        return Some(ic);
                    }
                }
            }
        }
        if let Some(ic) = load(&item.icon_name, target_px) {
            return Some(ic);
        }
    }
    if let Some(ref pm) = item.pixmap {
        let id_low = item.id.trim().to_lowercase();
        if item.icon_name.is_empty() && !id_low.is_empty() {
            let cands = [
                id_low.clone(),
                format!("{id_low}-tray"),
                id_low.replace(' ', "-"),
            ];
            if let Some(ic) = cands.iter().find_map(|c| load(c, target_px)) {
                return Some(ic);
            }
        }
        return Some(pm.clone());
    }
    load("application-x-executable", target_px)
}

struct TrayDragState {
    id: String,
    bus: String,
    path: String,
    #[allow(dead_code)]
    from_bar: bool,
    start_root: (i32, i32),
    active: bool,
    over_overflow: bool,
    /// Visual gap among the visible tray icons (`0..=len`), where the drop bar is painted.
    drop_bar_idx: Option<usize>,
    drop_overflow_idx: Option<usize>,
}

// ---------------------------------------------------------------------------
// Context Menu Builders (1:1 with Python Beta 1.3 & User Screenshot!)
// ---------------------------------------------------------------------------

fn build_winx_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::action("apps_features", i18n::tr("Apps and Features")).with_icon("nfua-programs"),
        MenuItem::action("power_options", i18n::tr("Power Options")).with_icon("nfua-power"),
        MenuItem::action("event_viewer", i18n::tr("Event Viewer")).with_icon("nfua-eventviewer"),
        MenuItem::action("system", i18n::t(MsgKey::System)).with_icon("nfua-msinfo"),
        MenuItem::action("device_mgr", i18n::tr("Device Manager")).with_icon("nfua-devmgr"),
        MenuItem::action("network_conn", i18n::tr("Network Connections")).with_icon("nfua-network"),
        MenuItem::action("disk_mgmt", i18n::tr("Disk Management")).with_icon("nfua-diskmgmt"),
        MenuItem::action("comp_mgmt", i18n::tr("Computer Management")).with_icon("nfua-compmgmt"),
        MenuItem::Separator,
        MenuItem::action("terminal", i18n::tr("Terminal")).with_icon("nfua-terminal"),
        MenuItem::action("terminal_admin", i18n::tr("Terminal (Admin)")).with_icon("nfua-terminal-admin"),
        MenuItem::Separator,
        MenuItem::action("task_mgr", i18n::t(MsgKey::TaskManager))
            .with_icon("nfua-taskmgr")
            .with_shortcut("Ctrl+Shift+Esc"),
        MenuItem::action("settings", i18n::t(MsgKey::Settings))
            .with_icon("nfua-settings-control")
            .with_shortcut("Win+I"),
        MenuItem::action("start_settings", i18n::tr("Start Menu settings"))
            .with_icon("nfua-startmenu-settings"),
        MenuItem::action("explorer", i18n::tr("File Explorer"))
            .with_icon("nfua-explorer")
            .with_shortcut("Win+E"),
        MenuItem::action("search", i18n::t(MsgKey::Search))
            .with_icon("nfua-search")
            .with_shortcut("Win+S"),
        MenuItem::action("run", i18n::tr("Run"))
            .with_icon("nfua-run")
            .with_shortcut("Win+R"),
        MenuItem::Separator,
        MenuItem::submenu(
            i18n::tr("Shut down or sign out"),
            vec![
                MenuItem::action("sign_out", i18n::t(MsgKey::SignOut)),
                MenuItem::action("lock", i18n::t(MsgKey::Lock)).with_shortcut("Win+L"),
                MenuItem::action("restart", i18n::t(MsgKey::Restart)),
                MenuItem::action("shutdown", i18n::t(MsgKey::ShutDown)).with_danger(),
            ],
        ),
        MenuItem::action("desktop", i18n::t(MsgKey::Desktop)),
    ]
}

#[cfg(test)]
fn build_taskbar_empty_menu(
    cfg: &TaskbarConfig,
    showing_desktop: bool,
    has_battery: bool,
) -> Vec<MenuItem> {
    build_taskbar_empty_menu_with_undo(cfg, showing_desktop, has_battery, None)
}

fn build_taskbar_empty_menu_with_undo(
    cfg: &TaskbarConfig,
    showing_desktop: bool,
    has_battery: bool,
    undo_label: Option<&str>,
) -> Vec<MenuItem> {
    let radio = |on: bool| if on { MenuMark::Radio } else { MenuMark::None };
    let check = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
    let can_center = cfg.can_center();
    let eff_align = cfg.effective_alignment();
    let mut items = vec![
        MenuItem::submenu(
            i18n::t(MsgKey::Search),
            vec![
                MenuItem::action("search_hidden", i18n::tr("Hidden"))
                    .with_mark(radio(cfg.search_mode == SearchMode::Hidden)),
                MenuItem::action("search_icon", i18n::tr("Show search icon"))
                    .with_mark(radio(cfg.search_mode == SearchMode::Icon)),
                MenuItem::action("search_box", i18n::tr("Show search box"))
                    .with_mark(radio(cfg.search_mode == SearchMode::Box)),
            ],
        ),
        MenuItem::action("toggle_taskview", i18n::tr("Show Task View button"))
            .with_mark(check(cfg.taskview_shown)),
        MenuItem::Separator,
        MenuItem::action("arrange_cascade", i18n::tr("Cascade windows")),
        MenuItem::action("arrange_stacked", i18n::tr("Show windows stacked")),
        MenuItem::action("arrange_side", i18n::tr("Show windows side by side")),
    ];
    if let Some(ulabel) = undo_label {
        items.push(MenuItem::action("arrange_undo", ulabel));
    }
    items.extend([
        MenuItem::action(
            "desktop",
            if showing_desktop {
                i18n::tr("Show open windows")
            } else {
                i18n::t(MsgKey::ShowDesktop)
            },
        ),
        MenuItem::Separator,
        MenuItem::action("toggle_locked", i18n::t(MsgKey::LockTaskbar)).with_mark(check(cfg.locked)),
        MenuItem::submenu(
            i18n::tr("Taskbar size"),
            vec![
                MenuItem::action("size_small", i18n::tr("Small")).with_mark(radio(cfg.size == BarSize::Small)),
                MenuItem::action("size_normal", i18n::tr("Medium"))
                    .with_mark(radio(cfg.size == BarSize::Normal)),
                MenuItem::action("size_large", i18n::tr("Large")).with_mark(radio(cfg.size == BarSize::Large)),
            ],
        ),
        MenuItem::submenu(
            i18n::tr("Taskbar style"),
            vec![
                MenuItem::action("style_classic", i18n::tr("Classic"))
                    .with_mark(radio(cfg.style == BarStyle::Classic)),
                MenuItem::action("style_modern", i18n::tr("Modern"))
                    .with_mark(radio(cfg.style == BarStyle::Modern)),
            ],
        ),
        MenuItem::submenu(
            i18n::tr("Icon position"),
            vec![
                MenuItem::action("align_left", i18n::tr("Left"))
                    .with_mark(radio(eff_align == BarAlign::Left)),
                MenuItem::action("align_center", i18n::tr("Centered"))
                    .with_mark(radio(eff_align == BarAlign::Center))
                    .with_enabled(can_center),
            ],
        ),
        MenuItem::submenu(
            i18n::tr("Running app indicator"),
            vec![
                MenuItem::action("ind_classic", i18n::tr("Classic"))
                    .with_mark(radio(!cfg.indicator_modern)),
                MenuItem::action("ind_modern", i18n::tr("Modern"))
                    .with_mark(radio(cfg.indicator_modern)),
            ],
        ),
        MenuItem::action("tray_settings", i18n::tr("Customize notification area icons...")),
        MenuItem::submenu(i18n::tr("Turn system icons on or off"), {
            let mut sys_rows = vec![
                MenuItem::action("sys_clock", i18n::tr("Clock")).with_mark(check(cfg.show_clock)),
                MenuItem::action("sys_volume", i18n::tr("Volume")).with_mark(check(cfg.show_volume)),
                MenuItem::action("sys_network", i18n::tr("Network")).with_mark(check(cfg.show_network)),
                MenuItem::action("sys_layout", i18n::tr("Input Indicator")).with_mark(check(cfg.show_layout)),
                MenuItem::action("sys_ac", i18n::tr("Action Center"))
                    .with_mark(check(cfg.show_actioncenter)),
            ];
            if has_battery {
                sys_rows.push(
                    MenuItem::action("sys_battery", i18n::tr("Battery")).with_mark(check(cfg.show_battery)),
                );
            }
            sys_rows
        }),
        MenuItem::action("personalize", i18n::t(MsgKey::Personalize)).with_icon("nfua-personalize"),
        MenuItem::Separator,
        MenuItem::action("task_mgr", i18n::t(MsgKey::TaskManager)).with_icon("nfua-taskmgr"),
        MenuItem::action("taskbar_settings", i18n::t(MsgKey::TaskbarSettings))
            .with_icon("nfua-settings-control"),
    ]);
    items
}

fn dbus_menu_to_items(items: &[DbusMenuItem]) -> Vec<MenuItem> {
    items
        .iter()
        .map(|it| {
            if it.is_separator {
                MenuItem::Separator
            } else if !it.children.is_empty() && it.enabled {
                MenuItem::submenu(&it.label, dbus_menu_to_items(&it.children))
            } else {
                let mark = match it.checked {
                    Some(true) => MenuMark::Check,
                    _ => MenuMark::None,
                };
                MenuItem::action(format!("dbusmenu:{}", it.id), &it.label)
                    .with_enabled(it.enabled)
                    .with_mark(mark)
            }
        })
        .collect()
}

fn build_clock_menu(cfg: &TaskbarConfig) -> Vec<MenuItem> {
    let radio = |on: bool| if on { MenuMark::Radio } else { MenuMark::None };
    let check = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
    vec![
        MenuItem::action("clock_adjust_datetime", i18n::tr("Adjust date/time"))
            .with_icon("nfua-settings-control"),
        MenuItem::action("clock_open_app", i18n::tr("Open Clock")).with_icon("nfua-clock"),
        MenuItem::Separator,
        MenuItem::action("clock_mode_solar", i18n::tr("Solar clock")).with_mark(radio(cfg.use_solar_clock)),
        MenuItem::action("clock_mode_system", i18n::tr("System clock and calendar"))
            .with_mark(radio(!cfg.use_solar_clock)),
        MenuItem::action("clock_toggle_seconds", i18n::tr("Show seconds"))
            .with_mark(check(cfg.clock_seconds)),
        MenuItem::Separator,
        MenuItem::action("clock_calendars", i18n::tr("Calendars...")),
        MenuItem::action("clock_refresh_calendars", i18n::tr("Refresh calendar events")),
    ]
}

fn build_actioncenter_menu(dnd_on: bool) -> Vec<MenuItem> {
    let check = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
    vec![
        MenuItem::action("ac_open", i18n::tr("Open Action Center")),
        MenuItem::Separator,
        MenuItem::action("ac_toggle_dnd", i18n::tr("Focus Assist (Do Not Disturb)")).with_mark(check(dnd_on)),
        MenuItem::Separator,
        MenuItem::action("ac_settings", i18n::tr("Notification & Action Center settings"))
            .with_icon("nfua-settings-control"),
    ]
}

fn read_actioncenter_dnd() -> bool {
    let Ok(dir) = paths::config_dir("actioncenter") else {
        return false;
    };
    nfua_common_rs::config::read(&dir.join("settings.json"))
        .get("dnd")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn build_battery_menu(cfg: &TaskbarConfig) -> Vec<MenuItem> {
    let check = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
    vec![
        MenuItem::action("bat_power_options", i18n::tr("Power Options")).with_icon("nfua-power"),
        MenuItem::action("bat_settings", i18n::tr("Battery settings")).with_icon("nfua-settings-control"),
        MenuItem::Separator,
        MenuItem::action("bat_toggle_percent", i18n::tr("Show percentage"))
            .with_mark(check(cfg.battery_show_percent)),
    ]
}

#[cfg(test)]
fn build_task_button_menu(btn: &TaskButton) -> Vec<MenuItem> {
    build_task_button_menu_with_jump(btn, &[], &[])
}

fn build_task_button_menu_with_jump(
    btn: &TaskButton,
    actions: &[DesktopAction],
    recent: &[RecentFile],
) -> Vec<MenuItem> {
    let mut items = Vec::new();
    if let Some(ref we) = btn.wall_entry {
        if btn.windows.is_empty() {
            items.push(MenuItem::action("bring_back", i18n::tr("Bring back")));
            items.push(MenuItem::action("dismiss_wall", i18n::tr("Dismiss")));
            let prot = wall::is_protected_pid(we.pid);
            let mut fc = MenuItem::action("force_close", i18n::tr("Force close")).with_danger();
            if prot {
                fc = fc.with_enabled(false);
            }
            items.push(fc);
            items.push(MenuItem::Separator);
        }
    }
    if !recent.is_empty() {
        items.push(MenuItem::action("jump_hdr_recent", i18n::t(MsgKey::Recent)).with_enabled(false));
        for (i, rf) in recent.iter().take(6).enumerate() {
            items.push(MenuItem::action(format!("jump_recent:{i}"), &rf.name));
        }
        items.push(MenuItem::Separator);
    }
    if !actions.is_empty() {
        items.push(MenuItem::action("jump_hdr_tasks", i18n::tr("Tasks")).with_enabled(false));
        for (i, act) in actions.iter().enumerate() {
            let mut mi = MenuItem::action(format!("jump_action:{i}"), &act.name);
            if !act.icon.is_empty() {
                mi = mi.with_icon(&act.icon);
            }
            items.push(mi);
        }
        items.push(MenuItem::Separator);
    }
    items.push(MenuItem::action("new_window", btn.title.clone()));
    items.push(MenuItem::action(
        if btn.pinned { "unpin" } else { "pin" },
        if btn.pinned {
            i18n::tr("Unpin from taskbar")
        } else {
            i18n::tr("Pin to taskbar")
        },
    ));
    if !btn.windows.is_empty() {
        items.push(MenuItem::Separator);
        let all_prot = btn
            .windows
            .iter()
            .all(|tw| tw.pid > 1 && wall::is_protected_pid(tw.pid));
        let mut et = MenuItem::action("end_task", i18n::tr("End task")).with_danger();
        if all_prot {
            et = et.with_enabled(false);
        }
        items.push(et);
        let label = if btn.windows.len() == 1 {
            i18n::tr("Close window")
        } else {
            i18n::tr("Close all windows")
        };
        items.push(MenuItem::action("close_win", label).with_shortcut("Alt+F4"));
    }
    items
}

fn build_volume_menu(muted: bool) -> Vec<MenuItem> {
    vec![
        MenuItem::action("vol_mixer", i18n::tr("Open Volume mixer")),
        MenuItem::action("vol_settings", i18n::tr("Open Sound settings")),
        MenuItem::action("vol_sounds", i18n::tr("Sounds")),
        MenuItem::action("vol_playback", i18n::tr("Playback devices")),
        MenuItem::action("vol_recording", i18n::tr("Recording devices")),
        MenuItem::Separator,
        MenuItem::action(
            "vol_mute",
            if muted {
                i18n::tr("Unmute")
            } else {
                i18n::tr("Mute")
            },
        ),
    ]
}

/// A tray icon released neither over a bar slot nor over the overflow (chevron / panel) was
/// pulled off the taskbar: that cancels the drag (nothing moves, nothing is saved) instead of
/// moving the icon to the end of the tray.
fn tray_drop_is_cancel(over_overflow: bool, drop_bar_idx: Option<usize>) -> bool {
    !over_overflow && drop_bar_idx.is_none()
}

/// True when root point `(x, y)` lies inside `r = [x, y, w, h]`.
fn point_in_rect(r: [i32; 4], x: i32, y: i32) -> bool {
    x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}

// ---------------------------------------------------------------------------
// Flyout keyboard focus (Escape closes, focus moving to another app closes)
// ---------------------------------------------------------------------------

/// X11 `PointerRoot` focus value.
const FOCUS_POINTER_ROOT: Window = 1;

/// True when the keyboard focus now sits in another program's window: `chain` is the focus
/// window followed by its ancestors up to the root, `clients` the window manager's
/// `_NET_CLIENT_LIST`. Only a managed app window (or a child of one) counts; the window
/// manager's own fallback window, the root and the taskbar's windows never do, so a flyout
/// switching to another one (focus falls back for a moment) is not closed by mistake.
fn focus_moved_to_other_app(chain: &[Window], ours: &[Window], clients: &[Window]) -> bool {
    match chain.first() {
        None => false,
        Some(&now) if now == x11rb::NONE || now == FOCUS_POINTER_ROOT => false,
        Some(_) => {
            !chain.iter().any(|w| ours.contains(w)) && chain.iter().any(|w| clients.contains(w))
        }
    }
}

/// Where the keyboard focus goes back after a flyout that took it was closed with Escape or by
/// its own taskbar icon: the window that had it before the flyout opened, or `PointerRoot` when
/// that was none, the root or one of our own windows. Any other close by a click restores
/// nothing: the window manager focuses what was clicked (an app, or the window a task button
/// activates), and a later restore with a newer timestamp would override that choice.
fn focus_to_restore(prev: Window, root: Window, ours: &[Window]) -> Window {
    if prev == x11rb::NONE || prev == root || ours.contains(&prev) {
        FOCUS_POINTER_ROOT
    } else {
        prev
    }
}

// ---------------------------------------------------------------------------
// RAII Drag Grab Guard (owned Rc<RustConnection> so leaked grabs are impossible)
// ---------------------------------------------------------------------------

struct DragGrabGuard {
    conn: Rc<RustConnection>,
    has_ptr: bool,
    has_kbd: bool,
}

impl DragGrabGuard {
    fn acquire(conn: Rc<RustConnection>, win: Window) -> Self {
        let mask = EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let has_ptr = conn
            .grab_pointer(
                false,
                win,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        let has_kbd = conn
            .grab_keyboard(
                false,
                win,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        let _ = conn.flush();
        Self {
            conn,
            has_ptr,
            has_kbd,
        }
    }
}

impl Drop for DragGrabGuard {
    fn drop(&mut self) {
        if self.has_ptr {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        }
        if self.has_kbd {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        let _ = self.conn.flush();
    }
}

// ---------------------------------------------------------------------------
// Live Start Logo State Pipeline (Clock ring/sweep, Recording, Mic, Rules)
// ---------------------------------------------------------------------------

const CLOCK_RING: [usize; 8] = [1, 2, 5, 8, 7, 6, 3, 0];
const CLOCK_PAUSED_RGB: Rgb = (0x8a, 0x8a, 0x8a);
const CLOCK_CENTRE_RGB: Rgb = (0xff, 0xd4, 0x00);
const CLOCK_CENTRE_DIM_RGB: Rgb = (0x9e, 0x82, 0x00);
const CLOCK_DONE_A: Rgb = (0xff, 0xd4, 0x00);
const CLOCK_DONE_B: Rgb = (0x1e, 0x6f, 0xff);
const RECORDING_PULSE_PERIOD_MS: u64 = 1200;
const LOGO_ANIM_TICK_MS: u64 = 66;

fn wall_secs_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn expand_runtime_path(raw: &str) -> PathBuf {
    let run = paths::runtime_dir().to_string_lossy().into_owned();
    let expanded = raw
        .replace("$XDG_RUNTIME_DIR", &run)
        .replace("${XDG_RUNTIME_DIR}", &run);
    if let Some(rest) = expanded.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else if expanded == "~" {
        paths::home_dir()
    } else {
        PathBuf::from(expanded)
    }
}

/// Runtime state file published by `nfua-clock` (`$XDG_RUNTIME_DIR/nfua/clock/state.json`).
pub fn clock_state_path(raw_cfg: &Map<String, Value>) -> PathBuf {
    if let Ok(p) = env::var("NFUA_CLOCK_STATE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(s) = read_nested(raw_cfg, "start.clock_file").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            return expand_runtime_path(s.trim());
        }
    }
    paths::runtime_dir()
        .join("nfua")
        .join("clock")
        .join("state.json")
}

/// Runtime state file published by `nfua-overlay` (`$XDG_RUNTIME_DIR/nfua/overlay/state.json`).
pub fn overlay_state_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_OVERLAY_STATE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir()
        .join("nfua")
        .join("overlay")
        .join("state.json")
}

/// Read `$XDG_RUNTIME_DIR/nfua/remote-active.json` published by `nfua-remote`.
///
/// Verifies `pid > 0` AND `/proc/<pid>` exists so a crashed / `kill -9` host can never
/// leave a stuck Remote-Active alert on the Start button.
pub(crate) fn read_remote_active_viewer(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let pid = v.get("pid")?.as_u64()?;
    if pid == 0 || pid > u32::MAX as u64 {
        return None;
    }
    if let Some(count) = v.get("count").and_then(Value::as_u64) {
        if count == 0 {
            return None;
        }
    }
    if !Path::new(&format!("/proc/{pid}")).exists() {
        return None;
    }
    let viewer = v
        .get("viewer")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Remote viewer");
    Some(viewer.to_string())
}

/// Format Start button tooltip when an authenticated remote session is active (EN/UK,
/// without touching `phrases.rs`).
pub(crate) fn format_remote_active_tooltip(viewer: &str, locale: &str) -> String {
    if locale.starts_with("uk") {
        format!("Віддалений доступ: {viewer}")
    } else {
        format!("Remote active: {viewer}")
    }
}

#[derive(Debug, Clone)]
struct LogoFileRule {
    path: PathBuf,
    key: Option<String>,
    state: String,
}

#[derive(Debug, Clone)]
struct StartLogoClockConfig {
    enabled: bool,
    tick_blink: bool,
    centre_bright: Rgb,
    centre_dim: Rgb,
    done_colors: (Rgb, Rgb),
    step_ms: u64,
    logo_privacy: bool,
    mic_ignore: Vec<String>,
    file_rules: Vec<LogoFileRule>,
    custom_states: HashMap<String, (i64, LogoPattern)>,
}

impl StartLogoClockConfig {
    fn from_raw(raw: &Map<String, Value>) -> Self {
        let enabled = read_nested(raw, "start.logo_clock")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let tick_blink = read_nested(raw, "start.logo_clock_tick")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("blink"));
        let (centre_bright, centre_dim) = read_nested(raw, "start.logo_clock_centre")
            .and_then(Value::as_str)
            .and_then(parse_hex_color)
            .map(|rgb| {
                if rgb == CLOCK_CENTRE_RGB {
                    (CLOCK_CENTRE_RGB, CLOCK_CENTRE_DIM_RGB)
                } else {
                    let dim = (
                        (f32::from(rgb.0) * 0.62).round() as u8,
                        (f32::from(rgb.1) * 0.62).round() as u8,
                        (f32::from(rgb.2) * 0.62).round() as u8,
                    );
                    (rgb, dim)
                }
            })
            .unwrap_or((CLOCK_CENTRE_RGB, CLOCK_CENTRE_DIM_RGB));
        let done_colors = read_nested(raw, "start.logo_clock_done")
            .and_then(Value::as_array)
            .and_then(|arr| {
                if arr.len() == 2 {
                    let a = arr[0].as_str().and_then(parse_hex_color)?;
                    let b = arr[1].as_str().and_then(parse_hex_color)?;
                    Some((a, b))
                } else {
                    None
                }
            })
            .unwrap_or((CLOCK_DONE_A, CLOCK_DONE_B));
        let step_ms = read_nested(raw, "start.logo_clock_step")
            .and_then(Value::as_u64)
            .filter(|&n| (40..=2000).contains(&n))
            .unwrap_or(100);
        let logo_privacy = read_nested(raw, "start.logo_privacy")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut mic_ignore = Vec::new();
        let mut file_rules = Vec::new();
        if let Some(arr) = read_nested(raw, "start.logo_rules").and_then(Value::as_array) {
            for r in arr {
                let Some(obj) = r.as_object() else { continue };
                let trig = obj.get("trigger").and_then(Value::as_str).unwrap_or("");
                let st = obj.get("state").and_then(Value::as_str).unwrap_or("").trim();
                if trig == "mic" {
                    if let Some(ign) = obj.get("ignore").and_then(Value::as_array) {
                        for it in ign {
                            if let Some(s) = it.as_str() {
                                mic_ignore.push(s.to_string());
                            }
                        }
                    }
                } else if trig == "file" && !st.is_empty() {
                    if let Some(p) = obj.get("path").and_then(Value::as_str) {
                        if !p.trim().is_empty() {
                            file_rules.push(LogoFileRule {
                                path: expand_runtime_path(p.trim()),
                                key: obj.get("key").and_then(Value::as_str).map(String::from),
                                state: st.to_string(),
                            });
                        }
                    }
                }
            }
        }

        let mut custom_states = HashMap::new();
        if let Some(obj) = read_nested(raw, "start.logo_states").and_then(Value::as_object) {
            for (name, val) in obj {
                if let Ok(pat) = check_pattern(val, &format!("start.logo_states.{name}")) {
                    let prio = val
                        .as_object()
                        .and_then(|m| m.get("priority"))
                        .and_then(Value::as_i64)
                        .unwrap_or(50)
                        .clamp(-1000, 1000);
                    custom_states.insert(name.clone(), (prio, pat));
                }
            }
        }
        for (_, pat) in custom_states.values_mut() {
            sanitize_loaded_logo_pattern(pat);
        }

        Self {
            enabled,
            tick_blink,
            centre_bright,
            centre_dim,
            done_colors,
            step_ms,
            logo_privacy,
            mic_ignore,
            file_rules,
            custom_states,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClockLiveItem {
    pub kind: String,
    pub label: String,
    pub total: f64,
    pub ends_at: Option<f64>,
    pub left: Option<f64>,
    pub paused: bool,
    pub state: String,
}

impl ClockLiveItem {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        Some(Self {
            kind: obj.get("kind").and_then(Value::as_str).unwrap_or("timer").to_string(),
            label: obj
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            total: obj.get("total").and_then(Value::as_f64).unwrap_or(0.0),
            ends_at: obj.get("ends_at").and_then(Value::as_f64),
            left: obj.get("left").and_then(Value::as_f64),
            paused: obj.get("paused").and_then(Value::as_bool).unwrap_or(false),
            state: obj.get("state").and_then(Value::as_str).unwrap_or("").to_string(),
        })
    }

    pub fn left_at(&self, now_wall: f64) -> f64 {
        if !self.paused {
            if let Some(ea) = self.ends_at {
                return (ea - now_wall).max(0.0);
            }
        }
        self.left.unwrap_or(0.0).max(0.0)
    }
}

#[derive(Debug, Clone)]
pub struct ClockRingingItem {
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct ClockStateSnapshot {
    pub show_on_logo: bool,
    pub active: Option<ClockLiveItem>,
    pub items: Vec<ClockLiveItem>,
    pub ringing: Vec<ClockRingingItem>,
}

impl Default for ClockStateSnapshot {
    fn default() -> Self {
        Self {
            show_on_logo: true,
            active: None,
            items: Vec::new(),
            ringing: Vec::new(),
        }
    }
}

impl ClockStateSnapshot {
    /// Parse `nfua-clock`'s `$XDG_RUNTIME_DIR/nfua/clock/state.json`.
    /// Returns `None` if JSON is malformed/half-written so the caller preserves its last state.
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.trim().is_empty() {
            return Some(Self::default());
        }
        let v: Value = serde_json::from_str(raw).ok()?;
        let obj = v.as_object()?;
        if obj.get("version").and_then(Value::as_i64).unwrap_or(1) != 1 {
            return Some(Self::default());
        }
        let show_on_logo = obj
            .get("show_on_logo")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let active = obj.get("active").and_then(ClockLiveItem::from_value);
        let items = obj
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(ClockLiveItem::from_value).collect())
            .unwrap_or_default();
        let ringing = obj
            .get("ringing")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| {
                        let m = r.as_object()?;
                        let lbl = m
                            .get("label")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Timer")
                            .to_string();
                        Some(ClockRingingItem { label: lbl })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            show_on_logo,
            active,
            items,
            ringing,
        })
    }

    pub fn from_file(path: &Path) -> Option<Self> {
        match fs::read_to_string(path) {
            Ok(raw) => Self::parse(&raw),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Self::default()),
            Err(_) => None,
        }
    }

    pub fn fmt_left(sec: f64) -> String {
        let s = (sec.max(0.0) + 0.999) as u64;
        let h = s / 3600;
        let m = (s % 3600) / 60;
        let rem = s % 60;
        if h > 0 {
            format!("{h}:{m:02}:{rem:02}")
        } else {
            format!("{m}:{rem:02}")
        }
    }

    pub fn tooltip_lines(&self, enabled: bool, now_wall: f64) -> Vec<String> {
        if !enabled || !self.show_on_logo {
            return Vec::new();
        }
        let is_en = i18n::active_locale() == "en";
        let time_up_txt = i18n::tr("Clock: time is up")
            .split_once(": ")
            .map_or_else(|| i18n::tr("Clock: time is up"), |(_, rhs)| rhs);
        let mut out = Vec::new();
        for r in &self.ringing {
            out.push(format!("{} \u{00b7} {time_up_txt}", r.label));
        }
        for it in self.items.iter().take(6) {
            let lbl = if !it.label.is_empty() {
                it.label.as_str()
            } else if it.kind == "focus" {
                i18n::tr("Focus")
            } else {
                i18n::tr("Timer")
            };
            let left_str = Self::fmt_left(it.left_at(now_wall));
            let mut text = if is_en {
                format!("{lbl} \u{00b7} {left_str} left")
            } else {
                format!("{lbl} \u{00b7} {left_str}")
            };
            if it.paused {
                let tag = if it.state == "waiting" {
                    if is_en { "waiting" } else { "…" }
                } else if is_en {
                    "paused"
                } else {
                    i18n::tr("Paused")
                };
                text.push_str(&format!(" ({tag})"));
            }
            out.push(text);
        }
        out
    }

    pub fn middle_click_tab(&self, enabled: bool, now_wall: f64) -> Option<&'static str> {
        if self.tooltip_lines(enabled, now_wall).is_empty() {
            return None;
        }
        let is_focus = self
            .active
            .as_ref()
            .is_some_and(|it| it.kind == "focus");
        Some(if is_focus { "focus" } else { "timer" })
    }
}

pub fn clock_lit_squares(left: f64, total: f64) -> usize {
    if !total.is_finite() || total <= 0.0 {
        return 0;
    }
    let ratio = (left.max(0.0) * 8.0) / total;
    (ratio.ceil() as isize).clamp(0, 8) as usize
}

fn clock_ring_squares(
    lit: usize,
    paused: bool,
    dim_centre: bool,
    cfg: &StartLogoClockConfig,
) -> [SquareSpec; 9] {
    let mut sq = [
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
    ];
    let lit = lit.min(8);
    for (i, &cell) in CLOCK_RING.iter().enumerate() {
        sq[cell] = if i < 8 - lit {
            SquareSpec::Off
        } else if paused {
            SquareSpec::Color(CLOCK_PAUSED_RGB)
        } else {
            SquareSpec::Accent
        };
    }
    if !paused {
        sq[4] = SquareSpec::Color(if dim_centre {
            cfg.centre_dim
        } else {
            cfg.centre_bright
        });
    }
    sq
}

fn clock_sweep_squares(frame: usize, done_colors: (Rgb, Rgb)) -> [SquareSpec; 9] {
    let lap = (frame / 8) % 2;
    let pos = frame % 8;
    let (under, over) = if lap == 0 {
        (done_colors.0, done_colors.1)
    } else {
        (done_colors.1, done_colors.0)
    };
    let mut sq = [
        SquareSpec::Color(under),
        SquareSpec::Color(under),
        SquareSpec::Color(under),
        SquareSpec::Color(under),
        SquareSpec::Color(under),
        SquareSpec::Color(under),
        SquareSpec::Color(under),
        SquareSpec::Color(under),
        SquareSpec::Color(under),
    ];
    for &cell in CLOCK_RING.iter().take(pos) {
        sq[cell] = SquareSpec::Color(over);
    }
    sq
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct OverlayStateSnapshot {
    recording: bool,
    replay: bool,
    mic_open: bool,
    mic_muted: bool,
}

impl OverlayStateSnapshot {
    fn from_file(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            return Self::default();
        };
        if let Some(pid) = v.get("pid").and_then(Value::as_u64) {
            if pid > 0 && Path::new("/proc").is_dir() && !Path::new(&format!("/proc/{pid}")).exists() {
                return Self::default();
            }
        }
        let capturing = v.get("capturing").and_then(Value::as_bool).unwrap_or(false);
        Self {
            recording: v.get("recording").and_then(Value::as_bool).unwrap_or(false),
            replay: v.get("replay").and_then(Value::as_bool).unwrap_or(false) && capturing,
            mic_open: v.get("mic_open").and_then(Value::as_bool).unwrap_or(false),
            mic_muted: v.get("mic_muted").and_then(Value::as_bool).unwrap_or(false),
        }
    }
}


/// Non-blocking self-pipe shared between the main X11 `poll(2)` loop and short-lived
/// on-demand battery refresh workers. Keeping both ends inside an `Arc` guarantees neither
/// end closes while a worker thread is still running (zero `SIGPIPE`, zero use-after-close).
struct BatteryWakePipe {
    rd: RawFd,
    wr: RawFd,
}

impl BatteryWakePipe {
    fn new() -> Self {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
            for fd in fds {
                unsafe {
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    if fl >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                    }
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            Self {
                rd: fds[0],
                wr: fds[1],
            }
        } else {
            Self { rd: -1, wr: -1 }
        }
    }

    fn signal(&self) {
        if self.wr >= 0 {
            let b = [1u8];
            unsafe {
                libc::write(self.wr, b.as_ptr().cast(), 1);
            }
        }
    }

    fn drain(&self) {
        if self.rd >= 0 {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe { libc::read(self.rd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
            }
        }
    }
}

impl Drop for BatteryWakePipe {
    fn drop(&mut self) {
        if self.rd >= 0 {
            unsafe {
                libc::close(self.rd);
            }
        }
        if self.wr >= 0 {
            unsafe {
                libc::close(self.wr);
            }
        }
    }
}

struct BatteryRefreshResult {
    battery: Option<BatteryInfo>,
    device_batteries: Vec<DeviceBattery>,
    bluez_batteries: Option<Vec<DeviceBattery>>,
    power_profile: Option<String>,
    backlight_percent: Option<Option<u8>>,
}

fn read_power_profile_sync() -> String {
    if is_dryrun() {
        return "balanced".into();
    }
    Command::new("powerprofilesctl")
        .arg("get")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "balanced".into())
}

/// Lightweight on-demand background refresher for `/sys/class/power_supply/*`,
/// `/sys/class/backlight/*`, BlueZ peripheral batteries, and `powerprofilesctl get`.
///
/// Spawns a short-lived worker only when triggered (30 s timer or battery flyout open)
/// with an `AtomicBool` in-flight guard — zero persistent background threads when idle
/// and zero ACPI EC `D`-state stalls on the main X11 UI thread.
struct BatteryRefresher {
    pipe: Arc<BatteryWakePipe>,
    in_flight: Arc<AtomicBool>,
    want_bluez: Arc<AtomicBool>,
    want_flyout: Arc<AtomicBool>,
    result: Arc<Mutex<Option<BatteryRefreshResult>>>,
}

impl BatteryRefresher {
    fn new() -> Self {
        Self {
            pipe: Arc::new(BatteryWakePipe::new()),
            in_flight: Arc::new(AtomicBool::new(false)),
            want_bluez: Arc::new(AtomicBool::new(false)),
            want_flyout: Arc::new(AtomicBool::new(false)),
            result: Arc::new(Mutex::new(None)),
        }
    }

    fn wake_fd(&self) -> RawFd {
        self.pipe.rd
    }

    fn drain_wake(&self) {
        self.pipe.drain();
    }

    fn take_result(&self) -> Option<BatteryRefreshResult> {
        self.result.lock().ok().and_then(|mut g| g.take())
    }

    fn trigger(&self, include_bluez: bool, include_flyout: bool) {
        if include_bluez {
            self.want_bluez.store(true, Ordering::Release);
        }
        if include_flyout {
            self.want_flyout.store(true, Ordering::Release);
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let pipe = Arc::clone(&self.pipe);
        let in_flight = Arc::clone(&self.in_flight);
        let want_bluez = Arc::clone(&self.want_bluez);
        let want_flyout = Arc::clone(&self.want_flyout);
        let result = Arc::clone(&self.result);
        let spawned = std::thread::Builder::new()
            .name("nfua-bat-ref".into())
            .spawn(move || loop {
                let do_bluez = want_bluez.swap(false, Ordering::AcqRel);
                let do_flyout = want_flyout.swap(false, Ordering::AcqRel);

                let (battery, device_batteries) = read_power_supply_snapshot();
                let bluez_batteries = if do_bluez
                    && !is_dryrun()
                    && !paths::in_test()
                    && !paths::in_automation()
                {
                    if has_bluetooth_adapter() {
                        Some(read_bluez_device_batteries())
                    } else {
                        Some(Vec::new())
                    }
                } else {
                    None
                };
                let (power_profile, backlight_percent) = if do_flyout {
                    (Some(read_power_profile_sync()), Some(read_backlight_percent()))
                } else {
                    (None, None)
                };

                if let Ok(mut g) = result.lock() {
                    let prev = g.take();
                    *g = Some(BatteryRefreshResult {
                        battery,
                        device_batteries,
                        bluez_batteries: bluez_batteries
                            .or_else(|| prev.as_ref().and_then(|p| p.bluez_batteries.clone())),
                        power_profile: power_profile
                            .or_else(|| prev.as_ref().and_then(|p| p.power_profile.clone())),
                        backlight_percent: backlight_percent
                            .or_else(|| prev.as_ref().and_then(|p| p.backlight_percent)),
                    });
                }
                pipe.signal();

                if want_flyout.load(Ordering::Acquire) {
                    continue;
                }
                in_flight.store(false, Ordering::Release);
                if want_flyout.load(Ordering::Acquire)
                    && in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    continue;
                }
                break;
            });
        if spawned.is_err() {
            self.in_flight.store(false, Ordering::Release);
        }
    }
}

/// Compute idle `poll(2)` timeout when `clock_seconds == false` and no short UI timer is active:
/// sleeps cleanly up to 30 s (aligned with the 30 s battery timer) or the exact next minute boundary.
fn clock_minute_timeout_ms(unix_secs: u64) -> i32 {
    let rem = 60 - (unix_secs % 60);
    ((rem as i32) * 1000).clamp(500, 30_000)
}

fn recording_pulse_rgb(elapsed_ms: u64) -> Rgb {
    let phase =
        ((elapsed_ms % RECORDING_PULSE_PERIOD_MS) as f32) / (RECORDING_PULSE_PERIOD_MS as f32);
    let t = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * phase).cos();
    let lerp = |a: u8, b: u8| -> u8 {
        (f32::from(a) + (f32::from(b) - f32::from(a)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (lerp(0x7a, 0xff), lerp(0x08, 0x1a), lerp(0x12, 0x2e))
}

fn logo_anim_factor(anim: LogoAnim, period_ms: u32, elapsed_ms: u64) -> f32 {
    let p = period_ms.max(600) as u64;
    let phase = ((elapsed_ms % p) as f32) / (p as f32);
    match anim {
        LogoAnim::None => 1.0,
        LogoAnim::Breathe => {
            let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * phase).cos();
            0.45 + 0.55 * w
        }
        LogoAnim::Pulse => {
            let s = (std::f32::consts::PI * phase).sin();
            0.35 + 0.65 * s * s
        }
    }
}

fn scale_rgb_brightness(c: Rgb, mult: f32) -> Rgb {
    let m = mult.clamp(0.0, 1.0);
    (
        (f32::from(c.0) * m).round() as u8,
        (f32::from(c.1) * m).round() as u8,
        (f32::from(c.2) * m).round() as u8,
    )
}

struct StartLogoComposeInput<'a> {
    logo_effects: bool,
    logo_privacy: bool,
    logo_camera: bool,
    active_states: &'a HashSet<String>,
    custom_states: &'a HashMap<String, (i64, LogoPattern)>,
    clock_layer: Option<[SquareSpec; 9]>,
    clock_ringing_layer: Option<[SquareSpec; 9]>,
    rule_pat: Option<LogoPattern>,
    elapsed_ms: u64,
}

/// Compose all Start logo priority layers (Clock 40 < Game 50 < Rule 60 < Mic 80 < Camera 81 <
/// Recording pulse 82 < Clock-ringing 90) into `(states_for_draw, composed_rule_pattern,
/// rule_glow_strength_multiplier)`. Preserves strict 90° sharp corners (`rx=0`).
fn compose_start_logo(
    inp: StartLogoComposeInput<'_>,
) -> (HashSet<String>, Option<LogoPattern>, f32) {
    let mut draw_states = HashSet::new();
    let recording = inp.active_states.contains("recording");
    let mic = inp.active_states.contains("mic");
    let camera = inp.logo_camera && inp.active_states.contains("camera");

    if !inp.logo_effects {
        if inp.logo_privacy {
            if camera {
                draw_states.insert("camera".into());
            }
            if recording {
                let mut sq = [
                    SquareSpec::Base,
                    SquareSpec::Base,
                    SquareSpec::Base,
                    SquareSpec::Base,
                    SquareSpec::Color(recording_pulse_rgb(inp.elapsed_ms)),
                    SquareSpec::Base,
                    SquareSpec::Base,
                    SquareSpec::Base,
                    SquareSpec::Base,
                ];
                if camera {
                    sq[3] = SquareSpec::Color((0x00, 0x80, 0x80));
                    sq[5] = SquareSpec::Color((0x00, 0x80, 0x80));
                }
                return (
                    draw_states,
                    Some(LogoPattern {
                        name: "privacy-recording".into(),
                        squares: sq,
                        off_dark: false,
                        glow: None,
                        anim: LogoAnim::None,
                        period_ms: 2400,
                    }),
                    1.0,
                );
            } else if mic {
                draw_states.insert("mic".into());
            }
        }
        return (draw_states, None, 1.0);
    }

    let game_on = inp.active_states.contains("game");
    if game_on {
        draw_states.insert("game".into());
    }
    if camera {
        draw_states.insert("camera".into());
    }
    if mic && !recording {
        draw_states.insert("mic".into());
    }

    let mut composed_sq = [
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
    ];
    let mut composed_off_dark = false;
    let mut composed_glow: Option<LogoGlow> = None;
    let mut has_layer = false;
    let mut glow_mult = 1.0f32;

    // Priority 40: Clock progress ring (below Game Mode 50 and per-program rules 60).
    if !game_on {
        if let Some(cl) = inp.clock_layer {
            for i in 0..9 {
                if cl[i] != SquareSpec::Base {
                    composed_sq[i] = cl[i].clone();
                    has_layer = true;
                }
            }
        }
    }

    // Priority 60: Winning `logo-patterns.json` per-program rule (with optional Pulse/Breathe anim).
    if let Some(rp) = inp.rule_pat {
        let factor = logo_anim_factor(rp.anim, rp.period_ms, inp.elapsed_ms);
        glow_mult = factor;
        for i in 0..9 {
            match &rp.squares[i] {
                SquareSpec::Base => {}
                SquareSpec::Color(c) if rp.anim != LogoAnim::None => {
                    composed_sq[i] = SquareSpec::Color(scale_rgb_brightness(*c, factor));
                    has_layer = true;
                }
                other => {
                    composed_sq[i] = other.clone();
                    has_layer = true;
                }
            }
        }
        if rp.off_dark {
            composed_off_dark = true;
            has_layer = true;
        }
        if let Some(g) = rp.glow {
            composed_glow = Some(g);
            has_layer = true;
        }
    }

    // Custom `start.logo_states` entries currently active (sorted by priority).
    let mut active_custom: Vec<(&String, i64, &LogoPattern)> = inp
        .custom_states
        .iter()
        .filter(|(name, _)| *name != "game" && inp.active_states.contains(*name))
        .map(|(name, (prio, pat))| (name, *prio, pat))
        .collect();
    active_custom.sort_by_key(|(name, prio, _)| (*prio, name.as_str()));
    for (_name, _prio, pat) in active_custom {
        for i in 0..9 {
            if pat.squares[i] != SquareSpec::Base {
                composed_sq[i] = pat.squares[i].clone();
                has_layer = true;
            }
        }
        if pat.off_dark {
            composed_off_dark = true;
            has_layer = true;
        }
    }

    // Priority 82: Active recording — unmistakable pulsing crimson middle square!
    if recording {
        composed_sq[4] = SquareSpec::Color(recording_pulse_rgb(inp.elapsed_ms));
        has_layer = true;
    }

    // Priority 90: Clock ringing sweep (yellow/blue clockwise sweep over everything).
    if let Some(ring_sq) = inp.clock_ringing_layer {
        composed_sq = ring_sq;
        composed_off_dark = false;
        has_layer = true;
    }

    let out_pat = if has_layer {
        Some(LogoPattern {
            name: "composed".into(),
            squares: composed_sq,
            off_dark: composed_off_dark,
            glow: composed_glow,
            anim: LogoAnim::None,
            period_ms: 2400,
        })
    } else {
        None
    };
    (draw_states, out_pat, glow_mult)
}

/// Returns true when the resolved 3×3 Start logo grid has a white/near-white top row (0..3),
/// blue/cyan-blue middle row (3..6), and red/crimson bottom row (6..9).
fn is_prohibited_tricolor_grid(resolved: &[Option<Rgb>; 9]) -> bool {
    let is_white_top = |c: Option<Rgb>| -> bool {
        let Some((r, g, b)) = c else {
            return false;
        };
        let (r, g, b) = (u16::from(r), u16::from(g), u16::from(b));
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        r >= 195 && g >= 195 && b >= 195 && (max_c - min_c) <= 45
    };
    let is_blue_mid = |c: Option<Rgb>| -> bool {
        let Some((r, g, b)) = c else {
            return false;
        };
        let (r, g, b) = (u16::from(r), u16::from(g), u16::from(b));
        (b >= 110 && b >= r + 35 && b >= g + 10) || (b >= 140 && b > r + 45)
    };
    let is_red_bot = |c: Option<Rgb>| -> bool {
        let Some((r, g, b)) = c else {
            return false;
        };
        let (r, g, b) = (u16::from(r), u16::from(g), u16::from(b));
        r >= 140 && r >= g + 45 && r >= b + 45
    };

    resolved[0..3].iter().copied().all(is_white_top)
        && resolved[3..6].iter().copied().all(is_blue_mid)
        && resolved[6..9].iter().copied().all(is_red_bot)
}

fn base_logo_pattern_mask(name: &str) -> [bool; 9] {
    let bits = match name {
        "plus" => "010111010",
        "crosshair" => "010101010",
        "x" => "101010101",
        "corners" => "101000101",
        "ring" => "111101111",
        "centre" => "000010000",
        _ => "111111111",
    };
    let mut out = [true; 9];
    for (i, ch) in bits.chars().take(9).enumerate() {
        out[i] = ch == '1';
    }
    out
}

/// Resolve the exact final 3×3 cell colours that `draw_start_logo_with_rule` would render.
#[allow(clippy::too_many_arguments)]
fn resolve_start_logo_grid(
    ink: Rgb,
    accent: Rgb,
    dark: bool,
    pattern: &str,
    colours: &str,
    active_states: &HashSet<String>,
    rule_pattern: Option<&LogoPattern>,
) -> [Option<Rgb>; 9] {
    let off_col: Rgb = if dark {
        (0x44, 0x44, 0x44)
    } else {
        (0x90, 0x90, 0x90)
    };
    let mut squares: [Option<Rgb>; 9] = [None; 9];
    let mask = base_logo_pattern_mask(pattern);
    for i in 0..9 {
        if !mask[i] {
            continue;
        }
        let c = match colours {
            "nfua" => {
                if i == 4 {
                    nfua_common_rs::dialogs::NFUA_LOGO_YELLOW
                } else {
                    nfua_common_rs::dialogs::NFUA_LOGO_BLUE
                }
            }
            "esports" => {
                if i == 4 {
                    (0x38, 0xbd, 0xf8)
                } else {
                    (0x00, 0x78, 0xd7)
                }
            }
            "ua-dual" => {
                if i < 6 {
                    (0x00, 0x78, 0xff)
                } else {
                    (0xff, 0xd5, 0x00)
                }
            }
            "ua-left-flag" => match i {
                3 => (0x00, 0x78, 0xff),
                6 => (0xff, 0xd5, 0x00),
                _ => ink,
            },
            _ => ink,
        };
        squares[i] = Some(c);
    }

    if active_states.contains("game") {
        let green = (0x2b, 0xd9, 0x4a);
        squares = [
            None,
            Some(green),
            None,
            Some(green),
            None,
            Some(green),
            None,
            Some(green),
            None,
        ];
    }

    let safe_accent = theme::ensure_visible_on_bg(
        accent,
        if dark { (0x10, 0x10, 0x10) } else { (0xee, 0xee, 0xee) },
        3.5,
    );

    if let Some(rp) = rule_pattern {
        for i in 0..9 {
            match rp.squares[i] {
                SquareSpec::Base => {}
                SquareSpec::Ink => squares[i] = Some(ink),
                SquareSpec::Accent => squares[i] = Some(safe_accent),
                SquareSpec::Off => {
                    squares[i] = if rp.off_dark { Some(off_col) } else { None };
                }
                SquareSpec::Color(c) => squares[i] = Some(c),
            }
        }
    }

    if active_states.contains("mic") {
        squares[4] = Some((0xe8, 0x22, 0x2b));
    }
    if active_states.contains("camera") {
        squares[3] = Some((0x00, 0x80, 0x80));
        squares[5] = Some((0x00, 0x80, 0x80));
    }
    if active_states.contains("clock-ringing") {
        squares = [Some(safe_accent); 9];
    }
    squares
}

/// Sanitize a single loaded `LogoPattern` in place if it matches the prohibited tricolor under
/// default dark/light taskbar ink & accent.
fn sanitize_loaded_logo_pattern(pat: &mut LogoPattern) -> bool {
    let empty_states = HashSet::new();
    for (dark, ink) in [(true, (0xff, 0xff, 0xff)), (false, (0x18, 0x18, 0x18))] {
        let resolved = resolve_start_logo_grid(
            ink,
            DEFAULT_ACCENT,
            dark,
            "all",
            "mono",
            &empty_states,
            Some(pat),
        );
        if is_prohibited_tricolor_grid(&resolved) {
            for (sq, col_opt) in pat.squares.iter_mut().zip(resolved.iter()) {
                if let Some((r, g, b)) = *col_opt {
                    *sq = SquareSpec::Color((255 - r, 255 - g, 255 - b));
                }
            }
            pat.off_dark = false;
            return true;
        }
    }
    false
}

fn sanitize_patterns_file(file: &mut LogoPatternsFile) {
    for pat in file.patterns.values_mut() {
        sanitize_loaded_logo_pattern(pat);
    }
}

/// Enforce the 3×3 white/blue/red auto-inversion rule right before painting the Start button.
#[allow(clippy::too_many_arguments)]
fn sanitize_start_logo_for_draw(
    ink: Rgb,
    accent: Rgb,
    dark: bool,
    pattern: &str,
    colours: &str,
    active_states: &HashSet<String>,
    rule_pattern: Option<LogoPattern>,
) -> Option<LogoPattern> {
    let resolved = resolve_start_logo_grid(
        ink,
        accent,
        dark,
        pattern,
        colours,
        active_states,
        rule_pattern.as_ref(),
    );
    if !is_prohibited_tricolor_grid(&resolved) {
        return rule_pattern;
    }
    let inverted: [SquareSpec; 9] = std::array::from_fn(|i| match resolved[i] {
        Some((r, g, b)) => SquareSpec::Color((255 - r, 255 - g, 255 - b)),
        None => SquareSpec::Off,
    });
    let (name, glow, anim, period_ms) = match rule_pattern {
        Some(rp) => (rp.name, rp.glow, rp.anim, rp.period_ms),
        None => ("sanitized".to_string(), None, LogoAnim::None, 2400),
    };
    Some(LogoPattern {
        name,
        squares: inverted,
        off_dark: false,
        glow,
        anim,
        period_ms,
    })
}

#[allow(clippy::too_many_arguments)]
fn draw_safe_start_logo(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    size_px: i32,
    ink: Rgb,
    accent: Rgb,
    dark: bool,
    bar_bg: Rgb,
    low_contrast: &str,
    pattern: &str,
    colours: &str,
    active_states: &HashSet<String>,
    rule_pattern: Option<LogoPattern>,
    glow: Option<(Rgb, u8, [i32; 4])>,
) {
    let safe_rule = sanitize_start_logo_for_draw(
        ink,
        accent,
        dark,
        pattern,
        colours,
        active_states,
        rule_pattern,
    );
    draw_start_logo_with_options(
        surf,
        cx,
        cy,
        size_px,
        ink,
        accent,
        dark,
        bar_bg,
        low_contrast,
        pattern,
        colours,
        active_states,
        safe_rule.as_ref(),
        glow,
    );
}

// ---------------------------------------------------------------------------
// Taskbar Daemon + Event-Driven Removable Drive & Window Cache Helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct CachedWinMeta {
    wanted: Option<bool>,
    states: Option<(bool, bool, bool)>,
    title: Option<String>,
    app_id: Option<String>,
    pid: Option<u32>,
    icon_probed_px: Option<u32>,
    icon: Option<IconRgba>,
    event_mask_set: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct TrayBarVisualItem {
    id: String,
    status: String,
    icon_name: String,
    icon_theme_path: String,
    pixmap: Option<IconRgba>,
}

#[derive(Clone, PartialEq, Eq)]
struct TraySyncSig {
    bar_visuals: Vec<TrayBarVisualItem>,
    overflow_len: usize,
    unread_count: u32,
    own_watcher: bool,
    all_keys: Vec<(String, u32)>,
}

impl TraySyncSig {
    fn capture(d: &TaskbarDaemon) -> Self {
        Self {
            bar_visuals: d
                .bar_tray_items
                .iter()
                .map(|it| TrayBarVisualItem {
                    id: it.id.clone(),
                    status: it.status.clone(),
                    icon_name: it.icon_name.clone(),
                    icon_theme_path: it.icon_theme_path.clone(),
                    pixmap: it.pixmap.clone(),
                })
                .collect(),
            overflow_len: d.overflow_tray_items.len(),
            unread_count: d.unread_count,
            own_watcher: d.sni_own_watcher,
            all_keys: d
                .sni_items
                .iter()
                .map(|it| (it.id.clone(), it.pid))
                .collect(),
        }
    }
}

/// Event-driven removable drive change monitor (`NETLINK_KOBJECT_UEVENT` + `/proc/self/mounts`
/// `POLLERR | POLLPRI` in production, raw `inotify` directory watch under `NFUA_REMOVABLE_ROOT`
/// in integration tests). Avoids 2s idle timer wakeups on laptops!
struct DriveMonitor {
    uevent_fd: i32,
    mounts_fd: i32,
    test_inotify_fd: i32,
    test_watch_fds: Vec<i32>,
}

impl DriveMonitor {
    fn open() -> Self {
        if let Ok(root_s) = env::var(crate::drives::ENV_ROOT) {
            if !root_s.is_empty() {
                return Self::open_test_root(Path::new(&root_s));
            }
        }
        Self::open_live()
    }

    fn open_test_root(root: &Path) -> Self {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        let mut watch_fds = Vec::new();
        if fd >= 0 {
            let mask = libc::IN_CREATE
                | libc::IN_DELETE
                | libc::IN_MOVED_TO
                | libc::IN_CLOSE_WRITE
                | libc::IN_MODIFY
                | libc::IN_ATTRIB;
            for sub in [
                root.to_path_buf(),
                root.join("sys"),
                root.join("sys/block"),
                root.join("proc"),
            ] {
                if sub.is_dir() {
                    if let Ok(c) = std::ffi::CString::new(sub.to_string_lossy().as_bytes()) {
                        let wd = unsafe { libc::inotify_add_watch(fd, c.as_ptr(), mask) };
                        if wd >= 0 {
                            watch_fds.push(wd);
                        }
                    }
                }
            }
        }
        Self {
            uevent_fd: -1,
            mounts_fd: -1,
            test_inotify_fd: fd,
            test_watch_fds: watch_fds,
        }
    }

    fn open_live() -> Self {
        let uevent_fd = unsafe {
            let fd = libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::NETLINK_KOBJECT_UEVENT,
            );
            if fd >= 0 {
                let mut addr: libc::sockaddr_nl = std::mem::zeroed();
                addr.nl_family = libc::AF_NETLINK as u16;
                addr.nl_pid = 0;
                addr.nl_groups = 1;
                if libc::bind(
                    fd,
                    (&addr as *const libc::sockaddr_nl).cast(),
                    std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                ) != 0
                {
                    libc::close(fd);
                    -1
                } else {
                    fd
                }
            } else {
                -1
            }
        };
        let mounts_fd = unsafe {
            let c = c"/proc/self/mounts";
            let fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if fd >= 0 {
                let mut buf = [0u8; 4096];
                while libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) > 0 {}
            }
            fd
        };
        Self {
            uevent_fd,
            mounts_fd,
            test_inotify_fd: -1,
            test_watch_fds: Vec::new(),
        }
    }

    fn has_event_fds(&self) -> bool {
        self.uevent_fd >= 0 || self.mounts_fd >= 0 || (self.test_inotify_fd >= 0 && !self.test_watch_fds.is_empty())
    }

    fn drain_uevent(&self) -> bool {
        if self.uevent_fd < 0 {
            return false;
        }
        let mut interesting = false;
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::recv(self.uevent_fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n <= 0 {
                break;
            }
            let txt = String::from_utf8_lossy(&buf[..n as usize]);
            if txt.contains("SUBSYSTEM=block")
                || txt.contains("SUBSYSTEM=usb")
                || txt.contains("SUBSYSTEM=scsi")
            {
                interesting = true;
            }
        }
        interesting
    }

    fn drain_mounts(&self) {
        if self.mounts_fd >= 0 {
            unsafe {
                libc::lseek(self.mounts_fd, 0, libc::SEEK_SET);
                let mut buf = [0u8; 4096];
                while libc::read(self.mounts_fd, buf.as_mut_ptr().cast(), buf.len()) > 0 {}
            }
        }
    }

    fn drain_test_inotify(&mut self) -> bool {
        if self.test_inotify_fd < 0 {
            return false;
        }
        let mut any = false;
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::read(
                    self.test_inotify_fd,
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
            any = true;
        }
        any
    }
}

impl Drop for DriveMonitor {
    fn drop(&mut self) {
        unsafe {
            if self.uevent_fd >= 0 {
                libc::close(self.uevent_fd);
            }
            if self.mounts_fd >= 0 {
                libc::close(self.mounts_fd);
            }
            if self.test_inotify_fd >= 0 {
                libc::close(self.test_inotify_fd);
            }
        }
    }
}

#[derive(Clone)]
struct SniMiddlePress {
    bus: String,
    path: String,
    from_bar: bool,
}

struct TaskbarDaemon {
    conn: Rc<RustConnection>,
    screen_num: usize,
    root: Window,
    depth: u8,
    base_scale: f32,
    scale: f32,
    fullscreen_active: bool,
    atoms: Atoms,
    pkeys: PhysicalKeys,
    super_digits: super_keys::SuperDigitKeys,
    super_space: super_keys::SuperSpaceKeys,
    win: Window,
    gc: u32,
    surface: ShmSurface,
    cursors: CursorManager,
    wheel: WheelCoalescer,
    table: KeyTable,
    raw_cfg: Map<String, Value>,
    cfg: TaskbarConfig,
    theme_cache: ThemeCache,
    shell_theme_sig: Option<common_cfg::FileSig>,
    locale_sig: Option<common_cfg::FileSig>,
    theme_mode: ThemeMode,
    ui_style: UiStyle,
    glass_cfg: GlassConfig,
    blur_reader: WallpaperBlurReader,
    /// Shell Modern design tokens while `UiStyle::Modern` is active (Titanium Neon bar look).
    modern_tokens: Option<ModernTokens>,
    /// Set when a popup-side `current_ui_style()` consumed a theme change the bar hasn't seen yet.
    theme_dirty: bool,
    accent_rgb: Rgb,
    theme_custom_bg: Option<Rgb>,
    smoothing: FontSmoothing,
    text_engine: Option<TextEngine>,
    mon_rect: [i32; 4],
    screen_size: (i32, i32),
    layout: BarLayout,
    bar_rect: [i32; 4],
    hard_edge: Option<HardEdgeGuard>,
    bar_drag: Option<BarDragState>,
    tray_drag: Option<TrayDragState>,
    task_drag: Option<TaskDragState>,
    bar_press: Option<(u8, String)>,
    sni_middle_press: Option<SniMiddlePress>,
    sni_right_press: Option<SniMiddlePress>,
    task_middle_press: Option<String>,
    overflow_hover_since: Option<Instant>,
    xdnd_state: XdndHoverState,
    tracked_windows: HashMap<Window, TrackedWindow>,
    win_meta_cache: HashMap<Window, CachedWinMeta>,
    window_order: Vec<Window>,
    wall_entries: HashMap<Window, WallEntry>,
    wall_pidfds: wall::WallPidMonitor,
    last_wall_fallback_poll: Instant,
    last_wall_action: Option<WallActionResult>,
    buttons: Vec<TaskButton>,
    task_order: Vec<String>,
    last_pinned_canon: Vec<String>,
    icon_loader: IconLoader,
    app_icon_cache: HashMap<(String, u32), Option<IconRgba>>,
    sni: SniWatcher,
    sni_items: Vec<SniItem>,
    bar_tray_items: Vec<SniItem>,
    overflow_tray_items: Vec<SniItem>,
    sni_own_watcher: bool,
    xkb: Option<XkbHandle>,
    xkb_layouts: Vec<String>,
    xkb_group: usize,
    audio: AudioState,
    network: NetworkState,
    battery: Option<BatteryInfo>,
    device_batteries: Vec<DeviceBattery>,
    bluez_batteries: Vec<DeviceBattery>,
    cached_power_profile: String,
    cached_backlight: Option<u8>,
    battery_refresher: BatteryRefresher,
    last_battery_poll: Instant,
    drives: Vec<RemovableDrive>,
    drive_monitor: DriveMonitor,
    last_drives_poll: Instant,
    drives_popup: DrivesFlyoutPopup,
    solar_loc: (f64, f64, String),
    solar_state: Option<SolarState>,
    last_solar_min: i64,
    active_logo_states: HashMap<String, Option<Instant>>,
    gamemode_on: bool,
    remote_active_viewer: Option<String>,
    logo_clock_cfg: StartLogoClockConfig,
    clock_snapshot: ClockStateSnapshot,
    clock_blink_dimmed: bool,
    clock_next_blink_at: Option<Instant>,
    clock_last_lit: Option<usize>,
    clock_ringing_since: Option<Instant>,
    clock_ringing_frame: usize,
    clock_last_step_at: Option<Instant>,
    overlay_snapshot: OverlayStateSnapshot,
    rule_file_states: HashSet<String>,
    logo_anim_epoch: Instant,
    last_logo_anim_paint: Instant,
    watched_paths: Vec<PathBuf>,
    logo_patterns: LogoPatternsFile,
    logo_patterns_error: Option<String>,
    logo_rule_winner: Option<(usize, String)>,
    active_preset: Option<String>,
    dbus_hooks: TaskbarDbusBridge,
    autohide: AutoHideState,
    autohide_sensor: Option<Window>,
    bar_mapped: bool,
    last_arrange: Option<ArrangeSnapshot>,
    last_jump_actions: Vec<DesktopAction>,
    last_jump_recent: Vec<RecentFile>,
    last_jump_app_id: String,
    startmenu_open: bool,
    taskview_open: bool,
    unread_count: u32,
    manual_unread: Option<u32>,
    hover_part: Option<String>,
    hover_task: Option<usize>,
    hover_tray_idx: Option<usize>,
    hover_since: Option<Instant>,
    preview_hide_at: Option<Instant>,
    pointer_in_preview: bool,
    tooltip_popup: TooltipPopup,
    preview_popup: WindowPreviewPopup,
    overflow_popup: TrayOverflowPopup,
    tray_ghost: TrayDragGhost,
    clock_popup: ClockFlyoutPopup,
    calendar: CalendarStore,
    volume_popup: VolumeFlyoutPopup,
    /// The open flyout waits for a quiet moment (no drag, menu or volume request out) to
    /// show the sound server's latest state.
    mixer_dirty: bool,
    battery_popup: BatteryFlyoutPopup,
    lang_overlay: LangOverlayPopup,
    last_clock_key: String,
    last_sys_poll: Instant,
    redraw_count: u64,
    last_redraw_ms: f64,
    watcher: Option<FileWatcher>,
    last_spawned: Option<String>,
    /// Keyboard focus taken by an open click-opened flyout: `(flyout window, focus before)`.
    flyout_focus: Option<(Window, Window)>,
    /// The open flyout was closed with Escape or its own icon: hand the keyboard focus back to
    /// `flyout_focus.1`.
    flyout_restore_focus: bool,
    glass_backdrop_dirty: bool,
    last_glass_backdrop_at: Option<Instant>,
}

const BLUR_REFRESH_MIN_INTERVAL: Duration = Duration::from_millis(33);

fn drain_blur_refresh_due(
    dirty: bool,
    glass_active: bool,
    last_at: Option<Instant>,
    now: Instant,
    min_interval: Duration,
) -> (bool, Option<i32>) {
    if !dirty || !glass_active {
        return (false, None);
    }
    match last_at {
        None => (true, None),
        Some(prev) => {
            let elapsed = now.saturating_duration_since(prev);
            if elapsed >= min_interval {
                (true, None)
            } else {
                let rem = (min_interval - elapsed).as_millis().clamp(1, i32::MAX as u128) as i32;
                (false, Some(rem))
            }
        }
    }
}

impl TaskbarDaemon {
    fn new(table: KeyTable) -> Result<Self, String> {
        shm_surface::configure_glibc_allocator();
        let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11: {e}"))?;
        let conn = Rc::new(conn);
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let base_scale = detect_scale_strict(Some(&conn), screen_num);
        let atoms = Atoms::intern(&conn)?;
        let pkeys = PhysicalKeys::from_connection(&conn);

        let (mon_rect, screen_size) = query_primary_monitor(&conn, screen_num);
        let scale = monitor_scale::resolve_surface_scale(
            &conn,
            screen_num,
            (mon_rect[0] + mon_rect[2] / 2, mon_rect[1] + mon_rect[3] / 2),
            base_scale,
        );
        let fullscreen_active = glass::is_fullscreen_active(&conn, root);
        let raw_cfg = common_cfg::read(&config_path());
        let cfg = TaskbarConfig::from_raw_for_display(&raw_cfg, mon_rect[3], scale);
        i18n::reload_active_locale();
        let theme_cache = ThemeCache::new();
        let shell_theme_sig = common_cfg::signature(&theme::theme_file());
        let locale_sig = common_cfg::signature(&i18n::locale_file());
        let snap = theme_cache.snapshot().clone();
        let theme_mode = snap.shell_mode;
        let ui_style = theme_cache.ui_style();
        let glass_cfg = theme_cache.glass();
        let blur_reader = WallpaperBlurReader::new();
        let accent_rgb = theme::hex_to_rgb(&snap.accent).unwrap_or(DEFAULT_ACCENT);
        let theme_custom_bg = read_theme_custom_bg();
        let smoothing = theme::font_smoothing();
        let mut text_engine = TextEngine::new(None);
        if let Some(ref mut e) = text_engine {
            e.set_mode(match smoothing {
                FontSmoothing::Off => TextMode::HardPixel,
                FontSmoothing::On => TextMode::Smooth,
            });
        }

        let bar_rect = compute_bar_rect_on_monitor(&cfg, mon_rect, scale);

        let win = conn.generate_id().map_err(|e| format!("gen id: {e}"))?;
        let aux = CreateWindowAux::new()
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | EventMask::KEY_PRESS
                    | EventMask::STRUCTURE_NOTIFY,
            )
            .background_pixmap(x11rb::NONE)
            .bit_gravity(Gravity::NORTH_WEST);
        conn.create_window(
            depth,
            win,
            root,
            bar_rect[0] as i16,
            bar_rect[1] as i16,
            bar_rect[2].max(1) as u16,
            bar_rect[3].max(1) as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &aux,
        )
        .map_err(|e| format!("create dock window: {e}"))?;

        let gc = conn.generate_id().map_err(|e| format!("gen gc: {e}"))?;
        conn.create_gc(gc, win, &CreateGCAux::new())
            .map_err(|e| format!("create gc: {e}"))?;

        let _ = conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
        );
        let _ = randr::select_input(
            &conn,
            root,
            NotifyMask::SCREEN_CHANGE | NotifyMask::OUTPUT_CHANGE,
        );

        let mut surface = ShmSurface::new(&conn);
        surface.enable_double_buffer(&conn);
        surface.ensure_size(&conn, bar_rect[2].max(1) as u32, bar_rect[3].max(1) as u32);
        let cursors = CursorManager::new(&conn, screen_num, scale);
        let preview_popup = WindowPreviewPopup::new(&conn);
        let hard_edge = HardEdgeGuard::new(&conn);

        let logo_clock_cfg = StartLogoClockConfig::from_raw(&raw_cfg);
        let watched_paths = Self::build_watch_paths(&raw_cfg, &logo_clock_cfg);
        let watcher = FileWatcher::new(&watched_paths).ok();

        let (logo_patterns, logo_patterns_error) = match read_patterns_file(&logo_patterns_path()) {
            Ok(mut data) => {
                sanitize_patterns_file(&mut data);
                (data, None)
            }
            Err(e) => (LogoPatternsFile::default(), Some(e)),
        };

        let dbus_hooks = TaskbarDbusBridge::start();
        let autohide = AutoHideState::new(cfg.autohide);
        let drives = if cfg.drives_enabled {
            scan_removable_drives()
        } else {
            Vec::new()
        };

        let tray_ico_px = (16.0 * scale).round().max(16.0) as u32;
        let sni = SniWatcher::start(tray_ico_px);
        let xkb = XkbHandle::open();
        let xkb_layouts = read_xkb_layouts(&conn, root, atoms.xkb_rules_names);
        let xkb_group = xkb.as_ref().map(|x| x.active_group()).unwrap_or(0);

        let audio = AudioState::connect(logo_clock_cfg.mic_ignore.clone());
        let mut network = NetworkState::default();
        network.refresh();
        let (battery, device_batteries) = read_power_supply_snapshot();
        let bluez_batteries = Vec::new();
        let battery_refresher = BatteryRefresher::new();
        let want_bt = !is_dryrun()
            && !paths::in_test()
            && !paths::in_automation()
            && has_bluetooth_adapter();
        let want_flyout_prefetch =
            battery.is_some() && !is_dryrun() && !paths::in_test() && !paths::in_automation();
        if want_bt || want_flyout_prefetch {
            battery_refresher.trigger(want_bt, want_flyout_prefetch);
        }

        let solar_loc = resolve_location(cfg.solar_lat, cfg.solar_lon);
        let solar_state = Some(SolarState::now(solar_loc.0, solar_loc.1));
        let xdnd_state = XdndHoverState::new(cfg.spring_ms);
        let mut calendar = CalendarStore::load();
        if !is_dryrun() && calendar.feed_count() > 0 {
            calendar.maybe_refresh(false);
        }

        let last_pinned_canon: Vec<String> =
            cfg.pinned.iter().map(|s| canonical_pin_id(s)).collect();

        let mut daemon = Self {
            conn,
            screen_num,
            root,
            depth,
            base_scale,
            scale,
            fullscreen_active,
            atoms,
            pkeys,
            super_digits: super_keys::SuperDigitKeys::default(),
            super_space: super_keys::SuperSpaceKeys::default(),
            win,
            gc,
            surface,
            cursors,
            wheel: WheelCoalescer::new(),
            table,
            raw_cfg,
            cfg,
            theme_cache,
            shell_theme_sig,
            locale_sig,
            theme_mode,
            ui_style,
            glass_cfg,
            blur_reader,
            modern_tokens: shell_modern_tokens(ui_style),
            theme_dirty: false,
            accent_rgb,
            theme_custom_bg,
            smoothing,
            text_engine,
            mon_rect,
            screen_size,
            layout: BarLayout::default(),
            bar_rect,
            hard_edge,
            bar_drag: None,
            tray_drag: None,
            task_drag: None,
            bar_press: None,
            sni_middle_press: None,
            sni_right_press: None,
            task_middle_press: None,
            overflow_hover_since: None,
            xdnd_state,
            tracked_windows: HashMap::new(),
            win_meta_cache: HashMap::new(),
            window_order: Vec::new(),
            wall_entries: HashMap::new(),
            wall_pidfds: wall::WallPidMonitor::new(),
            last_wall_fallback_poll: Instant::now(),
            last_wall_action: None,
            buttons: Vec::new(),
            task_order: Vec::new(),
            last_pinned_canon,
            icon_loader: IconLoader::new(),
            app_icon_cache: HashMap::new(),
            sni,
            sni_items: Vec::new(),
            bar_tray_items: Vec::new(),
            overflow_tray_items: Vec::new(),
            sni_own_watcher: false,
            xkb,
            xkb_layouts,
            xkb_group,
            audio,
            network,
            battery,
            device_batteries,
            bluez_batteries,
            cached_power_profile: "balanced".into(),
            cached_backlight: None,
            battery_refresher,
            last_battery_poll: Instant::now(),
            drives,
            drive_monitor: DriveMonitor::open(),
            last_drives_poll: Instant::now(),
            drives_popup: DrivesFlyoutPopup::new(),
            solar_loc,
            solar_state,
            last_solar_min: 0,
            active_logo_states: HashMap::new(),
            gamemode_on: false,
            remote_active_viewer: None,
            logo_clock_cfg,
            clock_snapshot: ClockStateSnapshot::default(),
            clock_blink_dimmed: false,
            clock_next_blink_at: None,
            clock_last_lit: None,
            clock_ringing_since: None,
            clock_ringing_frame: 0,
            clock_last_step_at: None,
            overlay_snapshot: OverlayStateSnapshot::default(),
            rule_file_states: HashSet::new(),
            logo_anim_epoch: Instant::now(),
            last_logo_anim_paint: Instant::now(),
            watched_paths,
            logo_patterns,
            logo_patterns_error,
            logo_rule_winner: None,
            active_preset: None,
            dbus_hooks,
            autohide,
            autohide_sensor: None,
            bar_mapped: false,
            last_arrange: None,
            last_jump_actions: Vec::new(),
            last_jump_recent: Vec::new(),
            last_jump_app_id: String::new(),
            startmenu_open: false,
            taskview_open: false,
            unread_count: 0,
            manual_unread: None,
            hover_part: None,
            hover_task: None,
            hover_tray_idx: None,
            hover_since: None,
            preview_hide_at: None,
            pointer_in_preview: false,
            tooltip_popup: TooltipPopup::new(),
            preview_popup,
            overflow_popup: TrayOverflowPopup::new(),
            tray_ghost: TrayDragGhost::new(),
            clock_popup: ClockFlyoutPopup::new(),
            calendar,
            volume_popup: VolumeFlyoutPopup::new(),
            mixer_dirty: false,
            battery_popup: BatteryFlyoutPopup::new(),
            lang_overlay: LangOverlayPopup::new(),
            last_clock_key: String::new(),
            last_sys_poll: Instant::now(),
            redraw_count: 0,
            last_redraw_ms: 0.0,
            watcher,
            last_spawned: None,
            flyout_focus: None,
            flyout_restore_focus: false,
            glass_backdrop_dirty: false,
            last_glass_backdrop_at: None,
        };

        daemon.apply_dock_properties(true);
        daemon.refresh_runtime_states();
        daemon.sync_sni();
        daemon.refresh_windows(false);
        daemon.scan_withdrawn_root_windows();
        // Zero-flicker: paint initial SHM frame BEFORE mapping!
        daemon.relayout_only();
        daemon.render_bar_pixels();
        daemon.sync_autohide_window(true);
        let _ = daemon.conn.flush();
        daemon.write_geometry_atomic();
        shm_surface::trim_heap();

        Ok(daemon)
    }

    fn current_palette(&self) -> ResolvedPalette {
        let titanium = self.modern_tokens.as_ref().filter(|_| self.titanium());
        ResolvedPalette::resolve_styled(
            self.theme_mode,
            self.cfg.style,
            self.cfg.accent,
            self.accent_rgb,
            self.theme_custom_bg,
            &self.cfg.colors,
            titanium,
        )
    }

    /// Modern bar style under the shell-wide Modern (Titanium Neon) UI style.
    fn titanium(&self) -> bool {
        palette::uses_titanium(self.cfg.style, self.ui_style)
    }

    /// Rounded hover / active tile radius in physical px for the Modern bar style.
    fn tile_radius_px(&self) -> f32 {
        (palette::tile_radius_lpx(self.titanium()) as f32 * self.scale).round()
    }

    fn apply_dock_properties(&self, update_struts: bool) {
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            self.atoms.wm_window_type,
            AtomEnum::ATOM,
            &[self.atoms.wm_window_type_dock],
        );
        // Strictly match EWMH DOCK semantics (NO _NET_WM_STATE_ABOVE!):
        // In xfwm4, DOCK sits above normal windows AND automatically goes behind fullscreen games
        // (_NET_WM_STATE_FULLSCREEN). Adding ABOVE would pin the bar on top of fullscreen games!
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            self.atoms.wm_state,
            AtomEnum::ATOM,
            &[
                self.atoms.wm_state_sticky,
                self.atoms.wm_state_skip_taskbar,
                self.atoms.wm_state_skip_pager,
            ],
        );
        // Sticky on ALL workspaces (matches GTK self.stick())
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            self.atoms.wm_desktop,
            AtomEnum::CARDINAL,
            &[0xFFFF_FFFFu32],
        );
        // Undecorated (matches GTK set_decorated(False))
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            self.atoms.motif_wm_hints,
            self.atoms.motif_wm_hints,
            &[2u32, 0, 0, 0, 0],
        );
        // Never steal keyboard focus (WM_HINTS: InputHint=1, input=0)
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &[1u32, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        // Position & gravity hints WITHOUT locking PMinSize/PMaxSize so xfwm4 never refuses
        // live unlocked drag-move (horizontal <-> vertical) or drag-resize (rows / vertical_width)!
        let [bx, by, bw, bh] = self.bar_rect;
        let flags = 1u32 | 2 | 4 | 8 | 512; // USPos|PPos|USSize|PSize|PWinGravity
        let size_hints: [u32; 18] = [
            flags,
            bx.max(0) as u32,
            by.max(0) as u32,
            bw.max(1) as u32,
            bh.max(1) as u32,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            1, // NorthWestGravity
        ];
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            &size_hints,
        );
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            self.win,
            self.atoms.wm_name,
            self.atoms.utf8_string,
            b"nfua-taskbar",
        );
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            self.win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"nfua-taskbar\0nfua-taskbar\0",
        );
        // Advertise XDND v5 for drag-over raise & .desktop drop!
        self.atoms.xdnd.advertise(&self.conn, self.win);

        if update_struts {
            let (partial, legacy) = compute_struts(
                self.cfg.edge,
                self.bar_rect,
                self.mon_rect,
                self.screen_size,
                self.cfg.autohide,
            );
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                self.win,
                self.atoms.wm_strut_partial,
                AtomEnum::CARDINAL,
                &partial,
            );
            if let Some(strut4) = legacy {
                let _ = self.conn.change_property32(
                    PropMode::REPLACE,
                    self.win,
                    self.atoms.wm_strut,
                    AtomEnum::CARDINAL,
                    &strut4,
                );
            } else {
                let _ = self.conn.delete_property(self.win, self.atoms.wm_strut);
            }
        }
        let _ = self.conn.flush();
    }

    fn assert_ewmh_dock_state(&self) {
        // Send _NET_WM_STATE_ADD (1) for STICKY + SKIP_TASKBAR + SKIP_PAGER, and explicitly
        // REMOVE (0) _NET_WM_STATE_ABOVE so fullscreen games always cover the DOCK window.
        self.send_root_client_message(
            self.atoms.wm_state,
            self.win,
            [0, self.atoms.wm_state_above, 0, 2, 0],
        );
        self.send_root_client_message(
            self.atoms.wm_state,
            self.win,
            [1, self.atoms.wm_state_sticky, 0, 2, 0],
        );
        self.send_root_client_message(
            self.atoms.wm_state,
            self.win,
            [
                1,
                self.atoms.wm_state_skip_taskbar,
                self.atoms.wm_state_skip_pager,
                2,
                0,
            ],
        );
    }

    fn enforce_hard_edge(&mut self) {
        if !self.cfg.hard_edge || self.cfg.autohide || self.bar_drag.is_some() {
            if let Some(ref mut he) = self.hard_edge {
                he.clear_barriers(&self.conn);
            }
            return;
        }
        let wins: Vec<Window> = self.tracked_windows.keys().copied().collect();
        if let Some(ref mut he) = self.hard_edge {
            he.enforce(
                &self.conn,
                self.root,
                self.cfg.edge,
                self.bar_rect,
                self.mon_rect,
                self.screen_size,
                &wins,
            );
        }
    }

    fn build_watch_paths(
        raw_cfg: &Map<String, Value>,
        clock_cfg: &StartLogoClockConfig,
    ) -> Vec<PathBuf> {
        let mut out = vec![
            config_path(),
            logo_patterns_path(),
            theme::theme_file(),
            theme::fonts_file(),
            i18n::locale_file(),
            paths::shell_file("region.json"),
            startmenu_state_path(),
            taskview_state_path(),
            gamemode_state_path(),
            presets_state_path(),
            clock_state_path(raw_cfg),
            overlay_state_path(),
            remote_active_state_path(),
        ];
        for r in &clock_cfg.file_rules {
            if !out.contains(&r.path) {
                out.push(r.path.clone());
            }
        }
        out
    }

    fn refresh_runtime_states(&mut self) {
        let was_start_open = self.startmenu_open;
        self.startmenu_open = fs::read_to_string(startmenu_state_path())
            .map(|s| s.trim() == "open")
            .unwrap_or(false);
        if self.startmenu_open && !was_start_open && self.cfg.autohide {
            self.autohide.reveal("startmenu", false, Instant::now());
            self.sync_autohide_window(false);
        }
        self.taskview_open = fs::read_to_string(taskview_state_path())
            .map(|s| s.trim() == "open")
            .unwrap_or(false);
        if let Ok(raw) = fs::read_to_string(gamemode_state_path()) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                self.gamemode_on = v.get("on").and_then(|b| b.as_bool()).unwrap_or(false);
            }
        } else {
            self.gamemode_on = false;
        }
        if let Ok(raw) = fs::read_to_string(presets_state_path()) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                let act = v.get("active").and_then(|s| s.as_str()).unwrap_or("");
                if !act.is_empty() && act != "normal" {
                    self.active_preset = Some(act.to_string());
                } else {
                    self.active_preset = None;
                }
            }
        } else {
            self.active_preset = None;
        }

        if let Some(snap) = ClockStateSnapshot::from_file(&clock_state_path(&self.raw_cfg)) {
            self.clock_snapshot = snap;
        }
        self.overlay_snapshot = OverlayStateSnapshot::from_file(&overlay_state_path());
        let prev_remote_active = self.remote_active_viewer.clone();
        self.remote_active_viewer = read_remote_active_viewer(&remote_active_state_path());
        if self.remote_active_viewer != prev_remote_active
            && self.tooltip_popup.visible()
            && self.hover_part.as_deref() == Some("start")
        {
            self.tooltip_popup.hide(&self.conn);
        }
        let ignore_ov_loop = self.overlay_snapshot.mic_open && self.overlay_snapshot.mic_muted;
        self.audio
            .link
            .update_mic_policy(self.logo_clock_cfg.mic_ignore.clone(), ignore_ov_loop);

        let mut fstates = HashSet::new();
        for rule in &self.logo_clock_cfg.file_rules {
            let hit = match fs::read_to_string(&rule.path) {
                Ok(raw) => {
                    if let Some(ref k) = rule.key {
                        serde_json::from_str::<Value>(&raw)
                            .ok()
                            .and_then(|v| v.get(k).and_then(Value::as_bool))
                            .unwrap_or(false)
                    } else {
                        !raw.trim().is_empty()
                    }
                }
                Err(_) => false,
            };
            if hit {
                fstates.insert(rule.state.clone());
            }
        }
        self.rule_file_states = fstates;
        self.sync_clock_timers(wall_secs_now(), Instant::now());
    }

    fn sync_clock_timers(&mut self, now_wall: f64, now_mono: Instant) {
        let show = self.logo_clock_cfg.enabled && self.clock_snapshot.show_on_logo;
        if show && !self.clock_snapshot.ringing.is_empty() {
            if self.clock_ringing_since.is_none() {
                self.clock_ringing_since = Some(now_mono);
                self.clock_ringing_frame = 0;
                self.clock_last_step_at = Some(now_mono);
            }
        } else {
            self.clock_ringing_since = None;
            self.clock_ringing_frame = 0;
            self.clock_last_step_at = None;
        }

        if show {
            if let Some(ref act) = self.clock_snapshot.active {
                if act.total > 0.0 && !act.paused {
                    let left = act.left_at(now_wall);
                    self.clock_last_lit = Some(clock_lit_squares(left, act.total));
                    if self.logo_clock_cfg.tick_blink {
                        if self.clock_next_blink_at.is_none() {
                            let frac = left - left.floor();
                            let wait = if self.clock_blink_dimmed {
                                0.25
                            } else if frac > 0.02 {
                                frac
                            } else {
                                1.0
                            };
                            self.clock_next_blink_at =
                                Some(now_mono + Duration::from_millis((wait * 1000.0).max(20.0) as u64));
                        }
                    } else {
                        self.clock_blink_dimmed = false;
                        self.clock_next_blink_at = None;
                    }
                    return;
                }
            }
        }
        self.clock_last_lit = None;
        self.clock_blink_dimmed = false;
        self.clock_next_blink_at = None;
    }

    fn current_clock_layers(&self, now_wall: f64) -> (Option<[SquareSpec; 9]>, Option<[SquareSpec; 9]>) {
        if !self.logo_clock_cfg.enabled || !self.clock_snapshot.show_on_logo {
            return (None, None);
        }
        let clock_layer = self.clock_snapshot.active.as_ref().and_then(|act| {
            if act.total <= 0.0 {
                return None;
            }
            let left = act.left_at(now_wall);
            let lit = clock_lit_squares(left, act.total);
            let dim = !act.paused && self.logo_clock_cfg.tick_blink && self.clock_blink_dimmed;
            Some(clock_ring_squares(lit, act.paused, dim, &self.logo_clock_cfg))
        });
        let ringing_layer = (!self.clock_snapshot.ringing.is_empty()).then(|| {
            clock_sweep_squares(self.clock_ringing_frame, self.logo_clock_cfg.done_colors)
        });
        (clock_layer, ringing_layer)
    }

    fn is_recording_active(&self) -> bool {
        let (_, mic_rec) = self.audio.link.mic_state();
        self.overlay_snapshot.recording
            || mic_rec
            || self.active_logo_states.contains_key("recording")
            || self.rule_file_states.contains("recording")
    }

    fn is_mic_active(&self) -> bool {
        let (mic_on, _) = self.audio.link.mic_state();
        let ov_mic = self.overlay_snapshot.mic_open && !self.overlay_snapshot.mic_muted;
        mic_on
            || ov_mic
            || self.active_logo_states.contains_key("mic")
            || self.rule_file_states.contains("mic")
    }

    fn has_continuous_logo_anim(&self) -> bool {
        let priv_on = self.logo_clock_cfg.logo_privacy;
        if self.is_recording_active() && (self.cfg.logo_effects || priv_on) {
            return true;
        }
        if !self.cfg.logo_effects {
            return false;
        }
        if self
            .winning_logo_pattern()
            .is_some_and(|p| p.anim != LogoAnim::None)
        {
            return true;
        }
        let start_hovered = self.hover_part.as_deref() == Some("start")
            || self.active_logo_states.contains_key("hover");
        self.cfg.hover_glow && self.cfg.glow_pulse && start_hovered
    }

    fn next_logo_anim_timeout_ms(&self, now_wall: f64, now_mono: Instant) -> Option<i32> {
        let mut best: Option<i32> = None;
        let mut consider = |ms: i32| {
            let clamped = ms.max(10);
            best = Some(best.map_or(clamped, |prev| prev.min(clamped)));
        };
        if self.has_continuous_logo_anim() {
            consider(LOGO_ANIM_TICK_MS as i32);
        }
        if self.cfg.logo_effects && self.logo_clock_cfg.enabled && self.clock_snapshot.show_on_logo {
            if let Some(last_step) = self.clock_last_step_at {
                if self.clock_ringing_since.is_some() {
                    let step = Duration::from_millis(self.logo_clock_cfg.step_ms);
                    let rem = step
                        .saturating_sub(now_mono.saturating_duration_since(last_step))
                        .as_millis() as i32;
                    consider(rem);
                }
            }
            if let Some(ref act) = self.clock_snapshot.active {
                if act.total > 0.0 && !act.paused {
                    let left = act.left_at(now_wall);
                    let lit = clock_lit_squares(left, act.total);
                    if lit > 0 {
                        let wait_s = left - ((lit - 1) as f64) * act.total / 8.0;
                        let wait_ms = (wait_s * 1000.0).ceil().max(20.0) as i32 + 30;
                        consider(wait_ms);
                    }
                    if let Some(nxt_blink) = self.clock_next_blink_at {
                        let rem = nxt_blink.saturating_duration_since(now_mono).as_millis() as i32;
                        consider(rem);
                    }
                }
            }
        }
        best
    }

    fn tick_logo_animations(&mut self, now_wall: f64, now_mono: Instant) -> bool {
        let mut need_paint = false;
        if self.cfg.logo_effects && self.logo_clock_cfg.enabled && self.clock_snapshot.show_on_logo {
            if self.clock_ringing_since.is_some() {
                let step = Duration::from_millis(self.logo_clock_cfg.step_ms);
                if let Some(last_step) = self.clock_last_step_at {
                    if now_mono.duration_since(last_step) >= step {
                        self.clock_ringing_frame = (self.clock_ringing_frame + 1) % 16;
                        self.clock_last_step_at = Some(now_mono);
                        need_paint = true;
                    }
                }
            }
            if let Some(ref act) = self.clock_snapshot.active {
                if act.total > 0.0 && !act.paused {
                    let left = act.left_at(now_wall);
                    let lit = clock_lit_squares(left, act.total);
                    if self.clock_last_lit != Some(lit) {
                        self.clock_last_lit = Some(lit);
                        need_paint = true;
                    }
                    if self.logo_clock_cfg.tick_blink {
                        if let Some(nxt) = self.clock_next_blink_at {
                            if now_mono >= nxt {
                                self.clock_blink_dimmed = !self.clock_blink_dimmed;
                                let next_wait = if self.clock_blink_dimmed { 250 } else { 750 };
                                self.clock_next_blink_at =
                                    Some(now_mono + Duration::from_millis(next_wait));
                                need_paint = true;
                            }
                        }
                    }
                }
            }
        }
        if self.has_continuous_logo_anim()
            && now_mono.duration_since(self.last_logo_anim_paint)
                >= Duration::from_millis(LOGO_ANIM_TICK_MS)
        {
            self.last_logo_anim_paint = now_mono;
            need_paint = true;
        }
        need_paint
    }

    fn set_logo_state(&mut self, name: &str, on: bool, seconds: u32) {
        if on {
            let exp = if seconds > 0 {
                Some(Instant::now() + Duration::from_secs(seconds as u64))
            } else {
                None
            };
            self.active_logo_states.insert(name.to_string(), exp);
        } else {
            self.active_logo_states.remove(name);
        }
    }

    fn expire_logo_states(&mut self) -> bool {
        let now = Instant::now();
        let before = self.active_logo_states.len();
        self.active_logo_states
            .retain(|_, exp| exp.map(|t| now < t).unwrap_or(true));
        self.active_logo_states.len() != before
    }

    fn next_logo_state_expiry_ms(&self) -> Option<i32> {
        let now = Instant::now();
        self.active_logo_states
            .values()
            .filter_map(|opt| *opt)
            .map(|t| {
                t.saturating_duration_since(now)
                    .as_millis()
                    .min(60_000) as i32
            })
            .min()
    }

    fn active_logo_state_names(&self) -> HashSet<String> {
        let mut out: HashSet<String> = self.active_logo_states.keys().cloned().collect();
        if self.gamemode_on {
            out.insert("game".into());
        }
        if let Some(ref p) = self.active_preset {
            out.insert(format!("preset-{p}"));
        }
        if self.is_mic_active() {
            out.insert("mic".into());
        }
        if self.is_recording_active() {
            out.insert("recording".into());
        }
        if self.overlay_snapshot.replay {
            out.insert("replay".into());
        }
        for s in &self.rule_file_states {
            out.insert(s.clone());
        }
        let (clock_l, ring_l) = self.current_clock_layers(wall_secs_now());
        if clock_l.is_some() {
            out.insert("clock".into());
        }
        if ring_l.is_some() {
            out.insert("clock-ringing".into());
        }
        out
    }

    fn reload_logo_patterns(&mut self) {
        match read_patterns_file(&logo_patterns_path()) {
            Ok(mut data) => {
                sanitize_patterns_file(&mut data);
                self.logo_patterns = data;
                self.logo_patterns_error = None;
            }
            Err(e) => {
                self.logo_patterns_error = Some(e);
            }
        }
        self.evaluate_logo_rules();
    }

    fn evaluate_logo_rules(&mut self) {
        if self.logo_patterns.rules.is_empty() {
            self.logo_rule_winner = None;
            return;
        }
        let progs: Vec<_> = self
            .tracked_windows
            .values()
            .map(|tw| {
                let (inst, cls) = self.read_window_class_pair(tw.win);
                program_of(tw.pid, &cls, &inst, &tw.title, tw.active)
            })
            .collect();
        self.logo_rule_winner = winning_rule(&self.logo_patterns, &progs);
    }

    fn winning_logo_pattern(&self) -> Option<crate::logo_patterns::LogoPattern> {
        let (_, ref pid) = self.logo_rule_winner.as_ref()?;
        resolve_pattern(&self.logo_patterns, pid)
    }

    fn read_window_class_pair(&self, win: Window) -> (String, String) {
        let Ok(c) = self
            .conn
            .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        else {
            return (String::new(), String::new());
        };
        let Ok(rep) = c.reply() else {
            return (String::new(), String::new());
        };
        let parts: Vec<String> = rep
            .value
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let inst = parts.first().cloned().unwrap_or_default();
        let cls = parts.get(1).cloned().unwrap_or_else(|| inst.clone());
        (inst, cls)
    }

    fn ensure_autohide_sensor(&mut self) -> Option<Window> {
        if let Some(w) = self.autohide_sensor {
            return Some(w);
        }
        let sr = AutoHideState::sensor_rect(self.mon_rect, self.cfg.edge);
        let Ok(w) = self.conn.generate_id() else {
            return None;
        };
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::ENTER_WINDOW | EventMask::POINTER_MOTION);
        if self
            .conn
            .create_window(
                0,
                w,
                self.root,
                sr[0] as i16,
                sr[1] as i16,
                sr[2].max(1) as u16,
                sr[3].max(1) as u16,
                0,
                WindowClass::INPUT_ONLY,
                x11rb::COPY_FROM_PARENT,
                &aux,
            )
            .is_ok()
        {
            self.atoms.xdnd.advertise(&self.conn, w);
            self.autohide_sensor = Some(w);
            Some(w)
        } else {
            None
        }
    }

    fn sync_autohide_window(&mut self, initial: bool) {
        if self.autohide.is_fully_hidden() {
            if self.bar_mapped {
                let _ = self.conn.unmap_window(self.win);
                self.bar_mapped = false;
            }
            if let Some(sw) = self.ensure_autohide_sensor() {
                let sr = AutoHideState::sensor_rect(self.mon_rect, self.cfg.edge);
                let _ = self.conn.configure_window(
                    sw,
                    &ConfigureWindowAux::new()
                        .x(sr[0])
                        .y(sr[1])
                        .width(sr[2].max(1) as u32)
                        .height(sr[3].max(1) as u32)
                        .stack_mode(StackMode::ABOVE),
                );
                let _ = self.conn.map_window(sw);
            }
            let _ = self.conn.flush();
            return;
        }

        if let Some(sw) = self.autohide_sensor {
            let _ = self.conn.unmap_window(sw);
        }
        let pos = self
            .autohide
            .bar_position(self.bar_rect, self.mon_rect, self.cfg.edge);
        let _ = self.conn.configure_window(
            self.win,
            &ConfigureWindowAux::new()
                .x(pos[0])
                .y(pos[1])
                .width(pos[2].max(1) as u32)
                .height(pos[3].max(1) as u32)
                .stack_mode(StackMode::ABOVE),
        );
        if !self.bar_mapped || initial {
            let _ = self.conn.map_window(self.win);
            self.bar_mapped = true;
            self.assert_ewmh_dock_state();
            if initial {
                let _ = self
                    .surface
                    .present_and_swap(&self.conn, self.win, self.gc, self.depth);
            } else {
                let _ = self.surface.present_rect(
                    &self.conn,
                    self.win,
                    self.gc,
                    self.depth,
                    0,
                    0,
                    self.surface.width() as i32,
                    self.surface.height() as i32,
                );
            }
        }
        let _ = self.conn.flush();
    }

    fn is_autohide_busy(&self) -> bool {
        self.startmenu_open
            || self.overflow_popup.visible()
            || self.clock_popup.visible()
            || self.volume_popup.visible()
            || self.battery_popup.visible()
            || self.drives_popup.visible()
            || self.preview_popup.visible()
            || self.bar_drag.is_some()
            || self.tray_drag.is_some()
            || self.task_drag.is_some()
            || self.buttons.iter().any(|b| b.urgent)
    }

    fn release_grabs(&mut self, why: &str) -> Vec<String> {
        let mut closed = Vec::new();
        if self.tooltip_popup.visible() {
            self.tooltip_popup.hide(&self.conn);
            closed.push("TooltipPopup".into());
        }
        if self.preview_popup.visible() {
            self.preview_popup.hide(&self.conn);
            closed.push("WindowPreviewPopup".into());
        }
        if self.overflow_popup.visible() {
            self.overflow_popup.hide(&self.conn);
            closed.push("TrayOverflowPopup".into());
        }
        if self.clock_popup.visible() {
            self.clock_popup.hide(&self.conn);
            closed.push("ClockFlyoutPopup".into());
        }
        if self.volume_popup.visible() {
            self.volume_popup.hide(&self.conn);
            closed.push("VolumeFlyoutPopup".into());
        }
        if self.battery_popup.visible() {
            self.battery_popup.hide(&self.conn);
            closed.push("BatteryFlyoutPopup".into());
        }
        if self.drives_popup.visible() {
            self.drives_popup.hide(&self.conn);
            closed.push("DrivesFlyoutPopup".into());
        }
        if self.lang_overlay.visible() {
            self.lang_overlay.hide(&self.conn);
            closed.push("LangOverlayPopup".into());
        }
        self.preview_hide_at = None;
        self.pointer_in_preview = false;

        if self.bar_drag.is_some() {
            let kind = self
                .bar_drag
                .as_ref()
                .map(|d| match d.kind {
                    BarDragKind::Move => "bar-drag",
                    BarDragKind::Resize => "bar-resize",
                })
                .unwrap_or("bar-drag");
            self.finish_bar_drag(false);
            closed.push(kind.into());
        }
        if self.tray_drag.is_some() {
            self.finish_tray_drag(false, 0, 0);
            closed.push("tray-drag".into());
        }
        if self.task_drag.is_some() {
            self.finish_task_drag(false, 0, 0);
            closed.push("task-drag".into());
        }

        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
        let _ = self.conn.sync();

        self.dbus_hooks.record_release(why, &closed);
        closed
    }

    fn apply_setting_pair(&mut self, key: &str, val: Value) -> Result<Value, String> {
        let Some(spec) = self.table.get(key) else {
            return Err(format!("unknown key: {key}"));
        };
        let checked = spec.parse_value(&val)?;
        if key == "size" {
            let is_small = checked.as_str() == Some("small");
            let _ = write_nested_config(&config_path(), "small_buttons", json!(is_small));
            let _ = write_nested_config(&config_path(), "height", json!("auto"));
        } else if key == "small_buttons" {
            let sz = if checked.as_bool().unwrap_or(false) {
                "small"
            } else {
                "normal"
            };
            let _ = write_nested_config(&config_path(), "size", json!(sz));
            let _ = write_nested_config(&config_path(), "height", json!("auto"));
        }
        write_nested_config(&config_path(), key, checked.clone())?;
        Ok(checked)
    }

    fn current_workarea(&self) -> [i32; 4] {
        let cur_desk = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.current_desktop,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0) as usize;
        if let Ok(Ok(rep)) = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.workarea,
                AtomEnum::CARDINAL,
                0,
                64,
            )
            .map(|c| c.reply())
        {
            if let Some(vals) = rep.value32() {
                let v: Vec<i32> = vals.map(|x| x as i32).collect();
                if v.len() >= 4 * (cur_desk + 1) {
                    return [
                        v[4 * cur_desk],
                        v[4 * cur_desk + 1],
                        v[4 * cur_desk + 2],
                        v[4 * cur_desk + 3],
                    ];
                }
            }
        }
        let [mx, my, mw, mh] = self.mon_rect;
        let t = if self.cfg.autohide {
            0
        } else if self.cfg.edge.is_vertical() {
            self.bar_rect[2]
        } else {
            self.bar_rect[3]
        };
        match self.cfg.edge {
            BarEdge::Bottom => [mx, my, mw, mh - t],
            BarEdge::Top => [mx, my + t, mw, mh - t],
            BarEdge::Left => [mx + t, my, mw - t, mh],
            BarEdge::Right => [mx, my, mw - t, mh],
        }
    }

    fn read_frame_extents(&self, win: Window) -> [i32; 4] {
        if let Ok(Ok(rep)) = self
            .conn
            .get_property(
                false,
                win,
                self.atoms.frame_extents,
                AtomEnum::CARDINAL,
                0,
                4,
            )
            .map(|c| c.reply())
        {
            if let Some(vals) = rep.value32() {
                let v: Vec<i32> = vals.map(|x| x as i32).collect();
                if v.len() >= 4 {
                    return [v[0], v[1], v[2], v[3]];
                }
            }
        }
        [0, 0, 0, 0]
    }

    fn read_window_frame_rect(&self, win: Window) -> Option<[i32; 4]> {
        let geom = self.conn.get_geometry(win).ok()?.reply().ok()?;
        let trans = self
            .conn
            .translate_coordinates(win, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let [l, r, t, b] = self.read_frame_extents(win);
        Some([
            trans.dst_x as i32 - l,
            trans.dst_y as i32 - t,
            geom.width as i32 + l + r,
            geom.height as i32 + t + b,
        ])
    }

    fn window_is_maximized_or_fullscreen(&self, win: Window) -> (bool, bool) {
        let mut max = false;
        let mut fs = false;
        if let Ok(Ok(rep)) = self
            .conn
            .get_property(false, win, self.atoms.wm_state, AtomEnum::ATOM, 0, 32)
            .map(|c| c.reply())
        {
            if let Some(atoms) = rep.value32() {
                for a in atoms {
                    if a == self.atoms.wm_state_max_horz || a == self.atoms.wm_state_max_vert {
                        max = true;
                    }
                    if a == self.atoms.wm_state_fullscreen {
                        fs = true;
                    }
                }
            }
        }
        (max, fs)
    }

    fn place_window_frame(&self, win: Window, frame: [i32; 4]) {
        let [l, r, t, b] = self.read_frame_extents(win);
        let cw = (frame[2] - l - r).max(80);
        let ch = (frame[3] - t - b).max(60);
        let flags = 1u32 | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (2 << 12);
        self.send_root_client_message(
            self.atoms.moveresize_window,
            win,
            [
                flags,
                frame[0].max(0) as u32,
                frame[1].max(0) as u32,
                cw as u32,
                ch as u32,
            ],
        );
    }

    fn arrange_windows(&mut self, kind: ArrangeKind) {
        if is_dryrun() {
            return;
        }
        let cur_desk = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.current_desktop,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0);

        let stacked: Vec<Window> = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.client_list_stacking,
                AtomEnum::WINDOW,
                0,
                256,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_else(|| self.window_order.clone());

        let mut wins: Vec<(Window, [i32; 4], bool)> = Vec::new();
        for &w in stacked.iter().rev() {
            let Some(tw) = self.tracked_windows.get(&w) else {
                continue;
            };
            if tw.minimized {
                continue;
            }
            let (is_max, is_fs) = self.window_is_maximized_or_fullscreen(w);
            if is_fs {
                continue;
            }
            if let Ok(Ok(rep)) = self
                .conn
                .get_property(false, w, self.atoms.wm_desktop, AtomEnum::CARDINAL, 0, 1)
                .map(|c| c.reply())
            {
                if let Some(d) = rep.value32().and_then(|mut it| it.next()) {
                    if d != 0xFFFF_FFFF && d != cur_desk {
                        continue;
                    }
                }
            }
            if let Some(fr) = self.read_window_frame_rect(w) {
                wins.push((w, fr, is_max));
            }
        }
        if wins.is_empty() {
            return;
        }

        let saved: Vec<SavedWindowGeom> = wins
            .iter()
            .map(|&(w, fr, was_max)| SavedWindowGeom {
                win: w,
                frame_rect: fr,
                was_maximized: was_max,
            })
            .collect();
        self.last_arrange = Some(ArrangeSnapshot { kind, saved });

        let wa = self.current_workarea();
        let rects = compute_arrange_rects(kind, wins.len(), wa, self.scale);

        // Apply back-to-front for Cascade so front-most ends up on top!
        let order: Vec<usize> = if kind == ArrangeKind::Cascade {
            (0..wins.len()).rev().collect()
        } else {
            (0..wins.len()).collect()
        };
        for i in order {
            let (w, _, is_max) = wins[i];
            if is_max {
                self.send_root_client_message(
                    self.atoms.wm_state,
                    w,
                    [0, self.atoms.wm_state_max_horz, self.atoms.wm_state_max_vert, 2, 0],
                );
            }
            self.place_window_frame(w, rects[i]);
            if kind == ArrangeKind::Cascade {
                let _ = self.conn.configure_window(
                    w,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                );
            }
        }
        let _ = self.conn.flush();
    }

    fn undo_arrange(&mut self) {
        let Some(snap) = self.last_arrange.take() else {
            return;
        };
        if is_dryrun() {
            return;
        }
        for s in snap.saved {
            if !self.tracked_windows.contains_key(&s.win) {
                continue;
            }
            self.place_window_frame(s.win, s.frame_rect);
            if s.was_maximized {
                self.send_root_client_message(
                    self.atoms.wm_state,
                    s.win,
                    [1, self.atoms.wm_state_max_horz, self.atoms.wm_state_max_vert, 2, 0],
                );
            }
        }
        let _ = self.conn.flush();
    }

    fn sync_sni(&mut self) {
        let (mut items, unread, own) = self.sni.snapshot();
        // Sort by persisted tray.order (matching Python tray.py!)
        let order = &self.cfg.tray_order;
        items.sort_by_key(|it| {
            order
                .iter()
                .position(|o| o == &it.id)
                .unwrap_or(usize::MAX)
        });
        self.sni_items = items;
        self.sni_own_watcher = own;
        if self.manual_unread.is_none() {
            self.unread_count = unread;
        }
        self.bar_tray_items.clear();
        self.overflow_tray_items.clear();
        for item in &self.sni_items {
            if item.status.eq_ignore_ascii_case("Passive") {
                continue;
            }
            let on_bar = if self.cfg.tray_show_all {
                true
            } else if let Some(ref shown) = self.cfg.tray_shown {
                shown.iter().any(|s| s == &item.id)
            } else {
                !self.cfg.tray_new_overflow
            };
            if on_bar {
                self.bar_tray_items.push(item.clone());
            } else {
                self.overflow_tray_items.push(item.clone());
            }
        }
    }

    fn resolve_sni_icon(&mut self, item: &SniItem, target_px: u32) -> Option<IconRgba> {
        // Pixmaps are stored at the bar icon size, so one that fills a bar slot is not low-res
        // even for a slightly larger target such as the drag ghost.
        let bar_px = tray_icon_px(self.scale);
        let loader = &mut self.icon_loader;
        resolve_sni_icon_with(item, target_px, target_px.min(bar_px), &mut |key, px| {
            loader.load(key, px).map(|p| IconRgba {
                w: p.w,
                h: p.h,
                rgba: p.rgba.clone(),
            })
        })
    }

    fn tray_owns_pid_or_app(&self, pid: u32, app_id: &str) -> bool {
        let app_low = app_id.to_lowercase();
        for item in &self.sni_items {
            if pid > 1 && item.pid == pid {
                return true;
            }
            let iid = item.id.to_lowercase();
            if !app_low.is_empty()
                && app_low.len() >= 3
                && (iid == app_low || iid.contains(&app_low) || app_low.contains(&iid))
            {
                return true;
            }
        }
        false
    }

    // ---- EWMH Window Tracking + R25 Hidden-Process Wall ----

    fn query_ewmh_window_list(&self) -> (Vec<Window>, Window) {
        let list_cookie = self.conn.get_property(
            false,
            self.root,
            self.atoms.client_list,
            AtomEnum::WINDOW,
            0,
            256,
        );
        let active_cookie = self.conn.get_property(
            false,
            self.root,
            self.atoms.active_window,
            AtomEnum::WINDOW,
            0,
            1,
        );
        let mut wins = Vec::new();
        if let Ok(cookie) = list_cookie {
            if let Ok(reply) = cookie.reply() {
                if let Some(iter) = reply.value32() {
                    for w in iter {
                        if w != self.win && w != 0 {
                            wins.push(w);
                        }
                    }
                }
            }
        }
        let active = active_cookie
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0);
        (wins, active)
    }

    /// Live `_NET_ACTIVE_WINDOW` (`None` when the property cannot be read).
    fn query_active_window(&self) -> Option<Window> {
        let reply = self
            .conn
            .get_property(false, self.root, self.atoms.active_window, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        Some(reply.value32().and_then(|mut it| it.next()).unwrap_or(0))
    }

    fn parse_wanted_window_atoms(&self, vals: &[u32]) -> bool {
        for &a in vals {
            if a == self.atoms.wm_window_type_dock
                || a == self.atoms.wm_window_type_desktop
                || a == self.atoms.wm_window_type_splash
                || a == self.atoms.wm_window_type_menu
                || a == self.atoms.wm_window_type_toolbar
            {
                return false;
            }
        }
        true
    }

    fn parse_wm_class_bytes(w: Window, value: &[u8]) -> String {
        let parts: Vec<&str> = value
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .filter_map(|s| std::str::from_utf8(s).ok())
            .collect();
        if let (Some(inst), Some(cls)) = (parts.first(), parts.last()) {
            let inst_low = inst.to_lowercase();
            let cls_low = cls.to_lowercase();
            if inst_low.starts_with("nfua-")
                || (inst_low != cls_low && inst_low.starts_with(&format!("{cls_low}-")))
            {
                return inst_low;
            }
            return cls_low;
        }
        if let Some(cls) = parts.last() {
            return cls.to_lowercase();
        }
        format!("win-{w}")
    }

    fn parse_window_states_atoms(&self, vals: &[u32]) -> (bool, bool, bool) {
        let mut skip = false;
        let mut urgent = false;
        let mut minimized = false;
        for &a in vals {
            if a == self.atoms.wm_state_skip_taskbar {
                skip = true;
            } else if a == self.atoms.wm_state_demands_attention {
                urgent = true;
            } else if a == self.atoms.wm_state_hidden {
                minimized = true;
            }
        }
        (skip, urgent, minimized)
    }

    fn decode_window_icon_words(data: &[u32], target_px: u32) -> Option<IconRgba> {
        let mut pos = 0usize;
        let mut best_ge: Option<(u32, u32, usize)> = None;
        let mut best_lt: Option<(u32, u32, usize)> = None;
        while pos + 2 < data.len() {
            let iw = data[pos];
            let ih = data[pos + 1];
            let n = (iw as usize).saturating_mul(ih as usize);
            if iw == 0 || ih == 0 || pos + 2 + n > data.len() {
                break;
            }
            if iw >= target_px {
                if best_ge.is_none_or(|(bw, _, _)| iw < bw) {
                    best_ge = Some((iw, ih, pos + 2));
                }
            } else if best_lt.is_none_or(|(bw, _, _)| iw > bw) {
                best_lt = Some((iw, ih, pos + 2));
            }
            pos += 2 + n;
        }
        let (iw, ih, off) = best_ge.or(best_lt)?;
        let mut rgba = Vec::with_capacity((iw as usize) * (ih as usize) * 4);
        for &argb in &data[off..off + (iw as usize) * (ih as usize)] {
            rgba.push(((argb >> 16) & 0xff) as u8);
            rgba.push(((argb >> 8) & 0xff) as u8);
            rgba.push((argb & 0xff) as u8);
            rgba.push(((argb >> 24) & 0xff) as u8);
        }
        Some(scale_rgba(&rgba, iw, ih, target_px))
    }

    fn read_window_title(&self, w: Window) -> String {
        if let Ok(c) = self.conn.get_property(false, w, self.atoms.wm_name, self.atoms.utf8_string, 0, 128) {
            if let Ok(r) = c.reply() {
                if !r.value.is_empty() {
                    if let Ok(s) = String::from_utf8(r.value) {
                        let t = s.trim_end_matches('\0').trim().to_string();
                        if !t.is_empty() {
                            return t;
                        }
                    }
                }
            }
        }
        if let Ok(c) = self.conn.get_property(false, w, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 128) {
            if let Ok(r) = c.reply() {
                let t = String::from_utf8_lossy(&r.value).trim_end_matches('\0').trim().to_string();
                if !t.is_empty() {
                    return t;
                }
            }
        }
        "Window".into()
    }

    fn read_window_class(&self, w: Window) -> String {
        self.conn
            .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| Self::parse_wm_class_bytes(w, &r.value))
            .unwrap_or_else(|| format!("win-{w}"))
    }

    /// Kernel-verified window PID via `XResQueryClientIds` (never trusts client-spoofable `_NET_WM_PID`).
    fn read_window_xres_pid(&self, w: Window) -> Option<u32> {
        use x11rb::protocol::res::{self, ClientIdMask, ClientIdSpec};
        let spec = ClientIdSpec {
            client: w,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        };
        res::query_client_ids(&self.conn, &[spec])
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| {
                r.ids
                    .into_iter()
                    .find_map(|id| id.value.first().copied().filter(|&p| p > 1))
            })
    }

    fn read_window_pid(&self, w: Window) -> u32 {
        if let Some(pid) = self.read_window_xres_pid(w) {
            return pid;
        }
        self.conn
            .get_property(false, w, self.atoms.wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0)
    }

    fn read_window_states(&self, w: Window) -> (bool, bool, bool) {
        self.conn
            .get_property(false, w, self.atoms.wm_state, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| self.parse_window_states_atoms(&it.collect::<Vec<_>>())))
            .unwrap_or((false, false, false))
    }

    fn read_window_icon(&self, w: Window, target_px: u32) -> Option<IconRgba> {
        let reply = self
            .conn
            .get_property(false, w, self.atoms.wm_icon, AtomEnum::CARDINAL, 0, 65536)
            .ok()?
            .reply()
            .ok()?;
        let data: Vec<u32> = reply.value32()?.collect();
        Self::decode_window_icon_words(&data, target_px)
    }

    fn read_app_hints(&self, w: Window) -> Vec<String> {
        [self.atoms.kde_desktop_file, self.atoms.gtk_application_id]
            .into_iter()
            .filter_map(|atom| {
                let r = self
                    .conn
                    .get_property(false, w, atom, AtomEnum::ANY, 0, 128)
                    .ok()?
                    .reply()
                    .ok()?;
                (r.format == 8 && !r.value.is_empty())
                    .then(|| String::from_utf8_lossy(&r.value).into_owned())
            })
            .collect()
    }

    fn window_hint_icon(&mut self, w: Window, app_id: &str, target_px: u32) -> Option<IconRgba> {
        let hints = self.read_app_hints(w);
        app_hint_candidates(&hints, app_id)
            .iter()
            .find_map(|id| self.cached_exact_app_icon(id, target_px))
    }

    fn cached_exact_app_icon(&mut self, id: &str, target_px: u32) -> Option<IconRgba> {
        let key = (format!("exact:{id}"), target_px);
        if !self.app_icon_cache.contains_key(&key) {
            let loaded = load_app_icon_exact(&mut self.icon_loader, id, target_px);
            self.app_icon_cache.insert(key.clone(), loaded);
        }
        self.app_icon_cache.get(&key).and_then(|v| v.clone())
    }

    fn cached_app_icon(&mut self, id: &str, target_px: u32) -> Option<IconRgba> {
        let key = (id.to_string(), target_px);
        if !self.app_icon_cache.contains_key(&key) {
            let loaded = load_app_icon(&mut self.icon_loader, id, target_px);
            self.app_icon_cache.insert(key.clone(), loaded);
        }
        self.app_icon_cache.get(&key).and_then(|v| v.clone())
    }

    /// Startup/recovery R25 Wall scan: finds already-withdrawn normal top-level X11 windows
    /// (e.g. hanging Moonlight / SDL / Qt windows that vanished before the taskbar started)
    /// whose `/proc/<pid>` is still alive, owned by the user, and not represented on the bar or tray!
    fn scan_withdrawn_root_windows(&mut self) {
        if !self.cfg.wall_enabled {
            return;
        }
        let Ok(Ok(tree)) = self.conn.query_tree(self.root).map(|c| c.reply()) else {
            return;
        };
        let my_uid = unsafe { libc::getuid() };
        let my_pid = std::process::id();
        let mut live_pids: HashSet<u32> = self.tracked_windows.values().map(|t| t.pid).collect();
        for we in self.wall_entries.values() {
            live_pids.insert(we.pid);
        }
        let ico_px = (24.0 * self.scale).round().max(16.0) as u32;
        let mut added = false;

        for w in tree.children {
            if w == self.win
                || self.tracked_windows.contains_key(&w)
                || self.wall_entries.contains_key(&w)
            {
                continue;
            }
            let Ok(Ok(attrs)) = self.conn.get_window_attributes(w).map(|c| c.reply()) else {
                continue;
            };
            if attrs.override_redirect || attrs.map_state != x11rb::protocol::xproto::MapState::UNMAPPED {
                continue;
            }
            let Ok(Ok(geom)) = self.conn.get_geometry(w).map(|c| c.reply()) else {
                continue;
            };
            // Skip tiny helper / selection-owner windows (e.g. 1x1 or 3x3 Qt helpers)
            if geom.width < 64 || geom.height < 64 {
                continue;
            }
            // Only normal top-level app windows (skip docks, splashes, menus, tooltips, desktop)
            if let Ok(c) = self.conn.get_property(
                false,
                w,
                self.atoms.wm_window_type,
                AtomEnum::ATOM,
                0,
                8,
            ) {
                if let Ok(r) = c.reply() {
                    if let Some(it) = r.value32() {
                        let types: Vec<Atom> = it.collect();
                        let skip = types.iter().any(|&a| {
                            a == self.atoms.wm_window_type_dock
                                || a == self.atoms.wm_window_type_desktop
                        });
                        if skip {
                            continue;
                        }
                    }
                }
            }
            let pid = self.read_window_pid(w);
            if pid <= 1 || pid == my_pid || live_pids.contains(&pid) {
                continue;
            }
            let owned = fs::metadata(format!("/proc/{pid}"))
                .ok()
                .map(|m| std::os::unix::fs::MetadataExt::uid(&m) == my_uid)
                .unwrap_or(false);
            if !owned {
                continue;
            }
            let app_id = self.read_window_class(w);
            let title = self.read_window_title(w);
            if app_id.is_empty() || title.is_empty() {
                continue;
            }
            if wall::should_exclude_from_wall(pid, &app_id) {
                continue;
            }
            let Some(st) = wall::read_stat(pid) else {
                continue;
            };
            if matches!(st.state, 'Z' | 'X' | 'x') {
                continue;
            }
            let gi = wall::classify_game(pid, &app_id);
            if !gi.is_game && self.tray_owns_pid_or_app(pid, &app_id) {
                continue;
            }
            let icon = self
                .read_window_icon(w, ico_px)
                .or_else(|| self.cached_exact_app_icon(&app_id, ico_px))
                .or_else(|| self.window_hint_icon(w, &app_id, ico_px))
                .or_else(|| self.cached_app_icon(&app_id, ico_px));
            live_pids.insert(pid);
            if !self.window_order.contains(&w) {
                self.window_order.push(w);
            }
            self.wall_entries.insert(
                w,
                WallEntry {
                    xid: w,
                    pid,
                    starttime: st.starttime,
                    comm: st.comm,
                    app_id,
                    title,
                    icon,
                    is_game: gi.is_game,
                    game_reason: gi.reason,
                    steam_app_id: gi.steam_app_id,
                    pending_until: None,
                    kill_escalate_at: None,
                },
            );
            added = true;
        }
        if added {
            self.refresh_windows(false);
        }
    }

    fn refresh_windows(&mut self, flush_grace: bool) {
        let (live_list, active_win) = self.query_ewmh_window_list();
        let live_set: HashSet<Window> = live_list.iter().copied().collect();
        self.win_meta_cache.retain(|w, _| live_set.contains(w));
        let ico_px = ((self.cfg.task_icon_size as f32 * self.scale).round() as u32).max(16);
        let conn = Rc::clone(&self.conn);

        let mut live_pids: HashSet<u32> = HashSet::new();
        for &w in &live_list {
            let mut meta = self.win_meta_cache.remove(&w).unwrap_or_default();
            if !meta.event_mask_set {
                let _ = conn.change_window_attributes(
                    w,
                    &ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
                );
                meta.event_mask_set = true;
            }
            // Pipeline all uncached metadata property requests before awaiting replies.
            let c_type = meta.wanted.is_none().then(|| {
                conn.get_property(false, w, self.atoms.wm_window_type, AtomEnum::ATOM, 0, 16)
                    .ok()
            }).flatten();
            let c_state = meta.states.is_none().then(|| {
                conn.get_property(false, w, self.atoms.wm_state, AtomEnum::ATOM, 0, 32)
                    .ok()
            }).flatten();
            let c_utf8_name = meta.title.is_none().then(|| {
                conn.get_property(false, w, self.atoms.wm_name, self.atoms.utf8_string, 0, 128)
                    .ok()
            }).flatten();
            let c_wm_name = meta.title.is_none().then(|| {
                conn.get_property(false, w, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 128)
                    .ok()
            }).flatten();
            let c_class = meta.app_id.is_none().then(|| {
                conn.get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
                    .ok()
            }).flatten();
            let c_pid = meta.pid.is_none().then(|| {
                conn.get_property(false, w, self.atoms.wm_pid, AtomEnum::CARDINAL, 0, 1)
                    .ok()
            }).flatten();
            let need_icon = meta.icon_probed_px != Some(ico_px);
            let c_icon = need_icon
                .then(|| {
                    conn.get_property(false, w, self.atoms.wm_icon, AtomEnum::CARDINAL, 0, 65536)
                        .ok()
                })
                .flatten();
            let c_kde = need_icon
                .then(|| {
                    conn.get_property(false, w, self.atoms.kde_desktop_file, AtomEnum::ANY, 0, 128)
                        .ok()
                })
                .flatten();
            let c_gtk = need_icon
                .then(|| {
                    conn.get_property(false, w, self.atoms.gtk_application_id, AtomEnum::ANY, 0, 128)
                        .ok()
                })
                .flatten();

            if let Some(c) = c_type {
                let wanted = c
                    .reply()
                    .ok()
                    .and_then(|r| r.value32().map(|it| self.parse_wanted_window_atoms(&it.collect::<Vec<_>>())))
                    .unwrap_or(true);
                meta.wanted = Some(wanted);
            }
            if !meta.wanted.unwrap_or(true) {
                self.win_meta_cache.insert(w, meta);
                continue;
            }
            if let Some(c) = c_state {
                let states = c
                    .reply()
                    .ok()
                    .and_then(|r| r.value32().map(|it| self.parse_window_states_atoms(&it.collect::<Vec<_>>())))
                    .unwrap_or((false, false, false));
                meta.states = Some(states);
            }
            let (skip, urgent, minimized) = meta.states.unwrap_or((false, false, false));
            if skip {
                self.win_meta_cache.insert(w, meta);
                continue;
            }
            if meta.title.is_none() {
                let utf8 = c_utf8_name.and_then(|c| c.reply().ok()).and_then(|r| {
                    if r.value.is_empty() {
                        return None;
                    }
                    String::from_utf8(r.value).ok().and_then(|s| {
                        let t = s.trim_end_matches('\0').trim().to_string();
                        (!t.is_empty()).then_some(t)
                    })
                });
                let title = utf8.or_else(|| {
                    c_wm_name.and_then(|c| c.reply().ok()).and_then(|r| {
                        let t = String::from_utf8_lossy(&r.value)
                            .trim_end_matches('\0')
                            .trim()
                            .to_string();
                        (!t.is_empty()).then_some(t)
                    })
                }).unwrap_or_else(|| "Window".into());
                meta.title = Some(title);
            }
            if meta.app_id.is_none() {
                let app_id = c_class
                    .and_then(|c| c.reply().ok())
                    .map(|r| Self::parse_wm_class_bytes(w, &r.value))
                    .unwrap_or_else(|| format!("win-{w}"));
                meta.app_id = Some(app_id);
            }
            if meta.pid.is_none() {
                let pid = c_pid
                    .and_then(|c| c.reply().ok())
                    .and_then(|r| r.value32().and_then(|mut it| it.next()))
                    .unwrap_or(0);
                meta.pid = Some(pid);
            }
            let title = meta.title.clone().unwrap_or_else(|| "Window".into());
            let app_id = meta.app_id.clone().unwrap_or_else(|| format!("win-{w}"));
            let pid = meta.pid.unwrap_or(0);
            if need_icon {
                let wm_ico = c_icon
                    .and_then(|c| c.reply().ok())
                    .and_then(|r| r.value32().map(|it| it.collect::<Vec<_>>()))
                    .and_then(|words| Self::decode_window_icon_words(&words, ico_px));
                let ico = wm_ico.or_else(|| {
                    let mut hints = Vec::new();
                    for c in [c_kde, c_gtk].into_iter().flatten() {
                        if let Ok(r) = c.reply() {
                            if r.format == 8 && !r.value.is_empty() {
                                hints.push(String::from_utf8_lossy(&r.value).into_owned());
                            }
                        }
                    }
                    app_hint_candidates(&hints, &app_id)
                        .iter()
                        .find_map(|id| self.cached_exact_app_icon(id, ico_px))
                });
                meta.icon_probed_px = Some(ico_px);
                meta.icon = ico;
            }
            let icon = meta.icon.clone();
            self.win_meta_cache.insert(w, meta);

            if pid > 1 {
                live_pids.insert(pid);
            }
            if !self.window_order.contains(&w) {
                self.window_order.push(w);
            }
            self.tracked_windows.insert(
                w,
                TrackedWindow {
                    win: w,
                    app_id,
                    title,
                    pid,
                    active: w == active_win,
                    urgent,
                    minimized,
                    icon,
                },
            );
            self.wall_entries
                .retain(|&wx, we| wx != w && !(pid > 1 && we.pid == pid));
        }

        // Detect withdrawn windows -> R25 Taskbar Wall!
        let mut departed = Vec::new();
        for &w in self.tracked_windows.keys() {
            if !live_set.contains(&w) {
                departed.push(w);
            }
        }
        let now = Instant::now();
        for w in departed {
            self.preview_popup.forget_window(&self.conn, w);
            if let Some(tw) = self.tracked_windows.remove(&w) {
                if self.cfg.wall_enabled
                    && tw.pid > 1
                    && tw.pid != std::process::id()
                    && !live_pids.contains(&tw.pid)
                    && !wall::should_exclude_from_wall(tw.pid, &tw.app_id)
                {
                    if let Some(st) = wall::read_stat(tw.pid) {
                        if !matches!(st.state, 'Z' | 'X' | 'x') {
                            let gi = wall::classify_game(tw.pid, &tw.app_id);
                            let keep =
                                gi.is_game || !self.tray_owns_pid_or_app(tw.pid, &tw.app_id);
                            if keep {
                                let pending_until = if flush_grace || self.cfg.wall_grace_ms == 0 {
                                    None
                                } else {
                                    Some(now + Duration::from_millis(self.cfg.wall_grace_ms))
                                };
                                self.wall_entries.insert(
                                    w,
                                    WallEntry {
                                        xid: w,
                                        pid: tw.pid,
                                        starttime: st.starttime,
                                        comm: st.comm,
                                        app_id: tw.app_id,
                                        title: tw.title,
                                        icon: tw.icon,
                                        is_game: gi.is_game,
                                        game_reason: gi.reason,
                                        steam_app_id: gi.steam_app_id,
                                        pending_until,
                                        kill_escalate_at: None,
                                    },
                                );
                                continue;
                            }
                        }
                    }
                }
                self.window_order.retain(|&x| x != w);
            }
        }

        // Reap exited / tray-claimed wall entries
        let mut dead_wall = Vec::new();
        let tray_claim_check: Vec<(Window, bool)> = self
            .wall_entries
            .iter()
            .map(|(&w, we)| (w, !we.is_game && self.tray_owns_pid_or_app(we.pid, &we.app_id)))
            .collect();
        let tray_claimed: HashSet<Window> = tray_claim_check
            .into_iter()
            .filter_map(|(w, claimed)| if claimed { Some(w) } else { None })
            .collect();
        for (&w, we) in self.wall_entries.iter_mut() {
            wall::check_escalation(we);
            if !we.is_alive()
                || live_pids.contains(&we.pid)
                || tray_claimed.contains(&w)
                || wall::should_exclude_from_wall(we.pid, &we.app_id)
            {
                dead_wall.push(w);
                continue;
            }
            if let Some(until) = we.pending_until {
                if flush_grace || now >= until {
                    we.pending_until = None;
                }
            }
        }
        for w in dead_wall {
            self.wall_entries.remove(&w);
            self.window_order.retain(|&x| x != w);
        }
        self.wall_pidfds.sync(&self.wall_entries);

        // Build combined TaskButton list
        let mut buttons: Vec<TaskButton> = Vec::new();
        let mut assigned_wins: HashSet<Window> = HashSet::new();
        let mut assigned_wall: HashSet<Window> = HashSet::new();
        let pinned_ids = self.cfg.pinned.clone();

        let norm_id = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        let pin_keys: Vec<(String, String)> = pinned_ids
            .iter()
            .map(|pin_id| {
                let pin_l = pin_id
                    .strip_suffix(".desktop")
                    .unwrap_or(pin_id)
                    .to_lowercase();
                let pin_n = norm_id(&pin_l);
                (pin_l, pin_n)
            })
            .collect();
        let mut pin_wins: Vec<Vec<TrackedWindow>> = vec![Vec::new(); pin_keys.len()];
        let mut pin_walls: Vec<Option<WallEntry>> = vec![None; pin_keys.len()];

        // Pass 1: exact (or hyphen-normalized exact) match across ALL pins first so distinct
        // channels like `google-chrome` and `google-chrome-canary` never steal each other's windows,
        // and no window is ever assigned to more than one taskbar button.
        for &w in &self.window_order {
            if let Some(tw) = self.tracked_windows.get(&w) {
                let app_n = norm_id(&tw.app_id);
                if let Some(idx) = pin_keys.iter().position(|(pin_l, pin_n)| {
                    tw.app_id == *pin_l || (!pin_n.is_empty() && app_n == *pin_n)
                }) {
                    pin_wins[idx].push(tw.clone());
                    assigned_wins.insert(w);
                }
            }
        }
        // Pass 2: reverse-DNS segment fallback (e.g. `org.mozilla.firefox` -> `firefox`) ONLY for
        // windows not already claimed by Pass 1, never cross-matching hyphenated variants.
        for &w in &self.window_order {
            if assigned_wins.contains(&w) {
                continue;
            }
            if let Some(tw) = self.tracked_windows.get(&w) {
                if let Some(idx) = pin_keys
                    .iter()
                    .position(|(pin_l, _)| pin_matches_rdns_fallback(pin_l, &tw.app_id))
                {
                    pin_wins[idx].push(tw.clone());
                    assigned_wins.insert(w);
                }
            }
        }
        // Same 2-pass matching for wall entries (only for pins with no live windows).
        for &w in &self.window_order {
            if let Some(we) = self.wall_entries.get(&w) {
                if !we.is_active() {
                    continue;
                }
                let app_n = norm_id(&we.app_id);
                if let Some(idx) = pin_keys.iter().enumerate().find_map(|(i, (pin_l, pin_n))| {
                    (pin_wins[i].is_empty()
                        && pin_walls[i].is_none()
                        && (we.app_id == *pin_l || (!pin_n.is_empty() && app_n == *pin_n)))
                    .then_some(i)
                }) {
                    pin_walls[idx] = Some(we.clone());
                    assigned_wall.insert(w);
                }
            }
        }
        for &w in &self.window_order {
            if assigned_wall.contains(&w) {
                continue;
            }
            if let Some(we) = self.wall_entries.get(&w) {
                if !we.is_active() {
                    continue;
                }
                if let Some(idx) = pin_keys.iter().enumerate().find_map(|(i, (pin_l, _))| {
                    (pin_wins[i].is_empty()
                        && pin_walls[i].is_none()
                        && pin_matches_rdns_fallback(pin_l, &we.app_id))
                    .then_some(i)
                }) {
                    pin_walls[idx] = Some(we.clone());
                    assigned_wall.insert(w);
                }
            }
        }

        let mut pinned_canon: Vec<String> = Vec::with_capacity(pin_keys.len());
        let mut by_id: HashMap<String, TaskButton> = HashMap::new();
        for (idx, (pin_l, _)) in pin_keys.into_iter().enumerate() {
            let matched = std::mem::take(&mut pin_wins[idx]);
            let matched_wall = pin_walls[idx].take();
            let active = matched.iter().any(|m| m.active);
            let urgent = matched.iter().any(|m| m.urgent);
            let title = matched
                .first()
                .map(|m| m.title.clone())
                .or_else(|| matched_wall.as_ref().map(|w| w.title.clone()))
                .unwrap_or_else(|| pretty_app_name(&pin_l));
            // Pinned buttons keep their stable pinned app icon (never morphing when
            // e.g. File Explorer navigates to This PC or a subfolder changes _NET_WM_ICON).
            let icon = self
                .cached_app_icon(&pin_l, ico_px)
                .or_else(|| matched.first().and_then(|m| m.icon.clone()))
                .or_else(|| matched_wall.as_ref().and_then(|w| w.icon.clone()));
            pinned_canon.push(pin_l.clone());
            by_id.entry(pin_l.clone()).or_insert_with(|| TaskButton {
                id: pin_l,
                title,
                pinned: true,
                windows: matched,
                wall_entry: matched_wall,
                active,
                urgent,
                icon,
                wall_dot_rect: None,
            });
        }

        let mut unpinned_order: Vec<String> = Vec::new();
        let mut unpinned_wins: HashMap<String, Vec<TrackedWindow>> = HashMap::new();
        let mut unpinned_wall: HashMap<String, WallEntry> = HashMap::new();

        for &w in &self.window_order {
            if !assigned_wins.contains(&w) {
                if let Some(tw) = self.tracked_windows.get(&w) {
                    if !unpinned_order.contains(&tw.app_id) {
                        unpinned_order.push(tw.app_id.clone());
                    }
                    unpinned_wins
                        .entry(tw.app_id.clone())
                        .or_default()
                        .push(tw.clone());
                }
            }
            if !assigned_wall.contains(&w) {
                if let Some(we) = self.wall_entries.get(&w) {
                    if we.is_active() {
                        if !unpinned_order.contains(&we.app_id) {
                            unpinned_order.push(we.app_id.clone());
                        }
                        unpinned_wall
                            .entry(we.app_id.clone())
                            .or_insert_with(|| we.clone());
                    }
                }
            }
        }

        let mut unpinned_canon: Vec<String> = Vec::with_capacity(unpinned_order.len());
        for app_id in unpinned_order {
            let list = unpinned_wins.remove(&app_id).unwrap_or_default();
            let wall_ent = if list.is_empty() {
                unpinned_wall.remove(&app_id)
            } else {
                None
            };
            if list.is_empty() && wall_ent.is_none() {
                continue;
            }
            let active = list.iter().any(|m| m.active);
            let urgent = list.iter().any(|m| m.urgent);
            let title = list
                .first()
                .map(|m| m.title.clone())
                .or_else(|| wall_ent.as_ref().map(|w| w.title.clone()))
                .unwrap_or_else(|| app_id.clone());
            let icon = self
                .cached_exact_app_icon(&app_id, ico_px)
                .or_else(|| list.first().and_then(|m| m.icon.clone()))
                .or_else(|| wall_ent.as_ref().and_then(|w| w.icon.clone()))
                .or_else(|| self.cached_app_icon(&app_id, ico_px));
            unpinned_canon.push(app_id.clone());
            by_id.entry(app_id.clone()).or_insert_with(|| TaskButton {
                id: app_id,
                title,
                pinned: false,
                windows: list,
                wall_entry: wall_ent,
                active,
                urgent,
                icon,
                wall_dot_rect: None,
            });
        }

        let pinned_config_changed = pinned_canon != self.last_pinned_canon;
        self.last_pinned_canon = pinned_canon.clone();
        let final_order = reconcile_button_order(
            &mut self.task_order,
            &pinned_canon,
            &unpinned_canon,
            pinned_config_changed,
        );
        for id in final_order {
            if let Some(btn) = by_id.remove(&id) {
                buttons.push(btn);
            }
        }

        let had_urgent = self.buttons.iter().any(|b| b.urgent);
        self.buttons = buttons;
        if let Some(ref mut td) = self.task_drag {
            if let Some(new_idx) = self.buttons.iter().position(|b| b.id == td.id) {
                td.current_idx = new_idx;
            } else {
                self.task_drag = None;
            }
        }
        let has_urgent = self.buttons.iter().any(|b| b.urgent);
        if has_urgent && !had_urgent && self.cfg.autohide {
            self.autohide.reveal("urgent", false, Instant::now());
            self.sync_autohide_window(false);
        }
        self.evaluate_logo_rules();
    }

    fn relocate_bar_window(&mut self, update_struts: bool) {
        let (mon_rect, screen_size) = query_primary_monitor(&self.conn, self.screen_num);
        self.mon_rect = mon_rect;
        self.screen_size = screen_size;
        let next_scale = monitor_scale::resolve_surface_scale(
            &self.conn,
            self.screen_num,
            (mon_rect[0] + mon_rect[2] / 2, mon_rect[1] + mon_rect[3] / 2),
            self.base_scale,
        );
        let scale_changed = (next_scale - self.scale).abs() > 0.001;
        if scale_changed {
            self.scale = next_scale;
            self.cursors.release(&self.conn);
            self.cursors = CursorManager::new(&self.conn, self.screen_num, self.scale);
        }
        let new_rect = compute_bar_rect_on_monitor(&self.cfg, self.mon_rect, self.scale);
        let geom_changed = new_rect != self.bar_rect || scale_changed;
        self.bar_rect = new_rect;
        // CRITICAL for xfwm4: update WM_NORMAL_HINTS (min=max=new_rect) BEFORE configure_window,
        // otherwise xfwm4 clamps/rejects the move & resize against the OLD min/max hints!
        self.apply_dock_properties(update_struts);
        if geom_changed {
            // Flyouts are anchored to the old bar: a new edge, size or style would leave them
            // hanging over (or away from) the moved bar, so close them.
            self.hide_click_flyouts();
            let _ = self.conn.sync();
            self.surface.ensure_size(
                &self.conn,
                new_rect[2].max(1) as u32,
                new_rect[3].max(1) as u32,
            );
            // Paint new size BEFORE configuring window for zero flash!
            self.relayout_only();
            self.render_bar_pixels();
            let _ = self.conn.configure_window(
                self.win,
                &ConfigureWindowAux::new()
                    .x(new_rect[0])
                    .y(new_rect[1])
                    .width(new_rect[2].max(1) as u32)
                    .height(new_rect[3].max(1) as u32),
            );
            // Also send _NET_MOVERESIZE_WINDOW so xfwm4 immediately moves/resizes dock windows!
            let ev = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: self.win,
                type_: self.atoms.moveresize_window,
                data: ClientMessageData::from([
                    1u32 | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (2 << 12),
                    new_rect[0] as u32,
                    new_rect[1] as u32,
                    new_rect[2].max(1) as u32,
                    new_rect[3].max(1) as u32,
                ]),
            };
            let _ = self.conn.send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            );
            let _ = self
                .surface
                .present_and_swap(&self.conn, self.win, self.gc, self.depth);
            let _ = self.conn.flush();
        }
        if update_struts {
            self.assert_ewmh_dock_state();
        }
    }

    fn current_ui_style(&mut self) -> UiStyle {
        if self.theme_cache.refresh() {
            self.ui_style = self.theme_cache.ui_style();
            // The bar repaints on the next poll even though this call consumed the change.
            self.theme_dirty = true;
        }
        self.ui_style
    }

    fn repaint_visible_popups(&mut self) {
        let pal = self.current_palette();
        let ui_style = self.ui_style;
        if self.preview_popup.visible() {
            self.preview_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                self.cfg.previews,
                ui_style,
            );
        }
        if self.overflow_popup.visible() {
            self.overflow_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
        if self.clock_popup.visible() {
            self.paint_clock_flyout();
        }
        if self.volume_popup.visible() {
            self.volume_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.audio.level,
                self.audio.muted,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
        if self.battery_popup.visible() {
            if let Some(ref info) = self.battery.clone() {
                self.battery_popup.paint(
                    &self.conn,
                    self.depth,
                    &mut self.text_engine,
                    info,
                    self.scale,
                    self.theme_mode,
                    pal.flyout_bg,
                    pal.effective_accent,
                    ui_style,
                );
            }
        }
        if self.drives_popup.visible() {
            self.drives_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
        if self.lang_overlay.visible() {
            self.lang_overlay.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
    }

    fn sync_popup_glass_config(&mut self) {
        let cfg = self.glass_cfg;
        let fs = self.fullscreen_active;
        self.preview_popup.set_glass(cfg, fs);
        self.overflow_popup.set_glass(cfg, fs);
        self.clock_popup.set_glass(cfg, fs);
        self.volume_popup.set_glass(cfg, fs);
        self.battery_popup.set_glass(cfg, fs);
        self.drives_popup.set_glass(cfg, fs);
    }

    fn refresh_visible_popups_wallpaper_glass(&mut self) {
        let pal = self.current_palette();
        let ui_style = self.current_ui_style();
        if self.preview_popup.visible()
            && self.preview_popup.refresh_wallpaper_glass(&mut self.blur_reader)
        {
            self.preview_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                self.cfg.previews,
                ui_style,
            );
        }
        if self.overflow_popup.visible()
            && self.overflow_popup.refresh_wallpaper_glass(&mut self.blur_reader)
        {
            self.overflow_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
        if self.clock_popup.visible()
            && self.clock_popup.refresh_wallpaper_glass(&mut self.blur_reader)
        {
            self.paint_clock_flyout();
        }
        if self.volume_popup.visible()
            && self.volume_popup.refresh_wallpaper_glass(&mut self.blur_reader)
        {
            self.volume_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.audio.level,
                self.audio.muted,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
        if self.battery_popup.visible()
            && self.battery_popup.refresh_wallpaper_glass(&mut self.blur_reader)
        {
            if let Some(ref info) = self.battery.clone() {
                self.battery_popup.paint(
                    &self.conn,
                    self.depth,
                    &mut self.text_engine,
                    info,
                    self.scale,
                    self.theme_mode,
                    pal.flyout_bg,
                    pal.effective_accent,
                    ui_style,
                );
            }
        }
        if self.drives_popup.visible()
            && self.drives_popup.refresh_wallpaper_glass(&mut self.blur_reader)
        {
            self.drives_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
    }

    fn reload_config_and_theme(&mut self) {
        i18n::reload_active_locale();
        let (mon_rect, _) = query_primary_monitor(&self.conn, self.screen_num);
        self.raw_cfg = common_cfg::read(&config_path());
        self.cfg = TaskbarConfig::from_raw_for_display(&self.raw_cfg, mon_rect[3], self.scale);
        self.logo_clock_cfg = StartLogoClockConfig::from_raw(&self.raw_cfg);
        let new_watch_paths = Self::build_watch_paths(&self.raw_cfg, &self.logo_clock_cfg);
        if new_watch_paths != self.watched_paths {
            self.watched_paths = new_watch_paths;
            self.watcher = FileWatcher::new(&self.watched_paths).ok();
        }
        self.xdnd_state.spring_ms = self.cfg.spring_ms.max(50);
        self.autohide.set_enabled(self.cfg.autohide, Instant::now());
        self.reload_logo_patterns();
        self.refresh_runtime_states();
        self.network.refresh();
        self.drives = if self.cfg.drives_enabled {
            scan_removable_drives()
        } else {
            Vec::new()
        };
        let _ = self.theme_cache.refresh();
        self.shell_theme_sig = common_cfg::signature(&theme::theme_file());
        self.locale_sig = common_cfg::signature(&i18n::locale_file());
        let snap = theme::current_theme();
        self.theme_mode = snap.shell_mode;
        self.ui_style = theme::ui_style();
        self.glass_cfg = glass::current_config();
        if !self.glass_cfg.glass_enabled {
            self.blur_reader.unmap();
        }
        self.sync_popup_glass_config();
        self.modern_tokens = shell_modern_tokens(self.ui_style);
        self.theme_dirty = false;
        self.accent_rgb = theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
        self.theme_custom_bg = read_theme_custom_bg();
        let sm = theme::font_smoothing();
        if sm != self.smoothing {
            self.smoothing = sm;
            if let Some(ref mut e) = self.text_engine {
                e.set_mode(match sm {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
            }
        }
        self.solar_loc = resolve_location(self.cfg.solar_lat, self.cfg.solar_lon);
        self.solar_state = Some(SolarState::now(self.solar_loc.0, self.solar_loc.1));
        self.sync_super_digit_keys();
        self.sync_super_space_keys();
        self.relocate_bar_window(true);
        self.sync_sni();
        self.refresh_windows(false);
        self.relayout_and_paint();
        self.sync_autohide_window(false);
        self.repaint_visible_popups();
        self.write_geometry_atomic();
        self.enforce_hard_edge();
    }

    fn relayout_only(&mut self) {
        let has_chevron = !self.overflow_tray_items.is_empty()
            || self.tray_drag.as_ref().is_some_and(|d| d.active);
        let has_drives = self.cfg.drives_enabled && !self.drives.is_empty();
        self.layout = compute_layout_with_drives(
            &self.cfg,
            self.bar_rect[2],
            self.bar_rect[3],
            self.scale,
            self.buttons.len(),
            self.bar_tray_items.len(),
            has_chevron,
            self.battery.is_some(),
            has_drives,
        );
        let outer = (8.0 * self.scale).round().max(6.0) as i32;
        let m_top = (4.0 * self.scale).round() as i32;
        let m_end = (5.0 * self.scale).round() as i32;
        for (btn, rect) in self.buttons.iter_mut().zip(self.layout.task_rects.iter()) {
            if btn.is_withdrawn() {
                let [bx, by, bw, _bh] = *rect;
                btn.wall_dot_rect = Some([bx + bw - m_end - outer, by + m_top, outer, outer]);
            } else {
                btn.wall_dot_rect = None;
            }
        }
    }

    fn relayout_and_paint(&mut self) {
        let t0 = Instant::now();
        self.relayout_only();
        self.render_bar_pixels();
        let _ = self
            .surface
            .present_and_swap(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
        self.redraw_count += 1;
        self.last_redraw_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn paint(&mut self) {
        let t0 = Instant::now();
        self.render_bar_pixels();
        let _ = self
            .surface
            .present_and_swap(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
        self.redraw_count += 1;
        self.last_redraw_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn paint_part_hover(&mut self, rect: [i32; 4], modern: bool, top_inset: i32, bg: Rgb) {
        let r = if self.titanium() { self.tile_radius_px() } else { 4.0 * self.scale };
        paint_part_hover_into(
            &mut self.surface,
            rect,
            self.cfg.edge,
            self.scale,
            r,
            modern,
            top_inset,
            bg,
        );
    }

    fn paint_part_hover_or_glass(
        &mut self,
        rect: [i32; 4],
        modern: bool,
        top_inset: i32,
        bg: Rgb,
        glass_painted: bool,
        light: bool,
    ) {
        if glass_painted {
            paint_glass_pill_into(&mut self.surface, rect, self.scale, None, light, GlassSlotKind::Hover);
        } else {
            self.paint_part_hover(rect, modern, top_inset, bg);
        }
    }

    fn render_bar_pixels(&mut self) {
        let _ = self.surface.sync_before_draw(&self.conn);
        let pal = self.current_palette();
        let dark = pal.dark;
        let modern = self.cfg.style == BarStyle::Modern;

        let scale = self.scale;
        let p = |l: i32| (l as f32 * scale).round() as i32;
        let w = self.surface.width() as i32;
        let h = self.surface.height() as i32;
        let edge_px = p(1).max(1);
        let show_bar_hairline = modern || self.cfg.running_button_plate || self.cfg.accent;
        let edge_inset = if show_bar_hairline { edge_px } else { 0 };
        let top_inset = if show_bar_hairline && self.cfg.edge == BarEdge::Bottom {
            edge_px
        } else {
            0
        };

        let glass_painted = glass::should_refresh_glass(
            self.glass_cfg.glass_enabled,
            self.fullscreen_active,
        ) && self.blur_reader.sample_into_surface(
            &mut self.surface,
            self.bar_rect[0],
            self.bar_rect[1],
            !dark,
            self.glass_cfg.glass_strength,
        );
        if glass_painted {
            let gedge = match self.cfg.edge {
                BarEdge::Bottom => TaskbarEdge::Bottom,
                BarEdge::Top => TaskbarEdge::Top,
                BarEdge::Left => TaskbarEdge::Left,
                BarEdge::Right => TaskbarEdge::Right,
            };
            glass::draw_taskbar_fresnel_edge(&mut self.surface, gedge, scale, !dark);
        } else {
            self.surface.clear(pal.bar_bg);
            if show_bar_hairline {
                match self.cfg.edge {
                    BarEdge::Bottom => self.surface.fill_rect(0, 0, w, edge_px, pal.bar_edge),
                    BarEdge::Top => self.surface.fill_rect(0, h - edge_px, w, edge_px, pal.bar_edge),
                    BarEdge::Left => self.surface.fill_rect(w - edge_px, 0, edge_px, h, pal.bar_edge),
                    BarEdge::Right => self.surface.fill_rect(0, 0, edge_px, h, pal.bar_edge),
                }
            }
        }

        let lay = self.layout.clone();
        let gh = glyph_height(scale);
        let tile_px = p(self.cfg.modern_tile_logical());
        // Rounded pill radius of the Modern hover / active tiles (Titanium Neon: 7 lpx).
        let tile_r = self.tile_radius_px();
        let titanium = self.titanium();

        // Unlocked grips (before tasks & before tray)
        if let Some(gr) = lay.grip_tasks {
            draw_grip_dots(&mut self.surface, gr, self.cfg.edge.is_vertical(), scale, pal.mid_line);
        }
        if let Some(gr) = lay.grip_tray {
            draw_grip_dots(&mut self.surface, gr, self.cfg.edge.is_vertical(), scale, pal.mid_line);
        }

        // 1. Start Button (Strict 90° Sharp-Corner 3×3 NFUA Logo + Exact `glow.py` Neon Glow!)
        {
            let [sx, sy, sw, sh] = lay.start;
            let now_wall = wall_secs_now();
            let elapsed_ms = self.logo_anim_epoch.elapsed().as_millis() as u64;
            let logo_names = self.active_logo_state_names();
            let start_hovered =
                self.hover_part.as_deref() == Some("start") || logo_names.contains("hover");
            let start_hot = self.startmenu_open || start_hovered;
            let g_bounds = if modern {
                let tsz = tile_px.min(sw).min(sh);
                [sx + (sw - tsz) / 2, sy + (sh - tsz) / 2, tsz, tsz]
            } else {
                [sx, sy + top_inset, sw, (sh - edge_inset).max(4)]
            };

            if self.remote_active_viewer.is_some() {
                if self.startmenu_open && !start_hovered {
                    if glass_painted {
                        let tsz = if modern {
                            tile_px
                        } else {
                            (sw.min(sh) - p(6)).max(p(28))
                        };
                        paint_glass_pill_into(
                            &mut self.surface,
                            lay.start,
                            scale,
                            Some(tsz),
                            !dark,
                            GlassSlotKind::Active,
                        );
                    } else if modern {
                        let tsz = tile_px.min(sw).min(sh);
                        self.surface.fill_rect(
                            sx + (sw - tsz) / 2,
                            sy + (sh - tsz) / 2,
                            tsz,
                            tsz,
                            pal.hover_bg,
                        );
                    } else {
                        self.paint_part_hover(lay.start, false, edge_inset, pal.hover_bg);
                    }
                }
                draw_remote_active_start_button(
                    &mut self.surface,
                    lay.start,
                    p(self.cfg.start_logo_px),
                    scale,
                    start_hovered,
                    pal.dark,
                    pal.bar_bg,
                    pal.start_ink,
                    &self.cfg.logo_low_contrast,
                    g_bounds,
                    self.cfg.edge,
                );
            } else {
                let raw_rule_pat = if self.cfg.logo_effects {
                    self.winning_logo_pattern()
                } else {
                    None
                };
                let (clock_layer, clock_ringing_layer) = self.current_clock_layers(now_wall);
                let (states_ref_owned, rule_pat, rule_glow_mult) =
                    compose_start_logo(StartLogoComposeInput {
                        logo_effects: self.cfg.logo_effects,
                        logo_privacy: self.logo_clock_cfg.logo_privacy,
                        logo_camera: self.cfg.logo_camera,
                        active_states: &logo_names,
                        custom_states: &self.logo_clock_cfg.custom_states,
                        clock_layer,
                        clock_ringing_layer,
                        rule_pat: raw_rule_pat,
                        elapsed_ms,
                    });

                let preset_glow_col = if self.cfg.logo_effects
                    && self.cfg.preset_glow
                    && logo_names.iter().any(|s| s.starts_with("preset-"))
                {
                    if logo_names.contains("preset-max-fps") {
                        Some((0xff, 0x37, 0x4b))
                    } else if logo_names.contains("preset-smooth")
                        || logo_names.contains("preset-max-smoothness")
                    {
                        Some((0xa8, 0x55, 0xf7))
                    } else if logo_names.contains("preset-max-beauty") {
                        Some((0x38, 0xbd, 0xf8))
                    } else {
                        Some(theme::ensure_visible_on_bg(
                            pal.effective_accent,
                            pal.bar_bg,
                            3.5,
                        ))
                    }
                } else {
                    None
                };
                let rule_glow = rule_pat.as_ref().and_then(|rp| {
                    rp.glow.as_ref().map(|g| {
                        let c = match g.colour {
                            GlowColor::Accent => pal.effective_accent,
                            GlowColor::Fixed(rgb) => rgb,
                        };
                        let scaled = (f32::from(g.strength) * rule_glow_mult).round().clamp(0.0, 100.0) as u8;
                        (c, scaled)
                    })
                });
                let hover_glow_on = self.cfg.logo_effects && self.cfg.hover_glow && start_hovered;
                let sanitize_glow = |c: Rgb, st: u8| -> (Rgb, u8) {
                    let vis = theme::ensure_visible_on_bg(c, pal.bar_bg, 3.0);
                    if !pal.dark {
                        (vis, ((u32::from(st) * 45) / 100) as u8)
                    } else {
                        (vis, st)
                    }
                };
                let active_glow: Option<(Rgb, u8, [i32; 4])> = if hover_glow_on {
                    let mult = if self.cfg.glow_pulse {
                        logo_anim_factor(LogoAnim::Breathe, 2400, elapsed_ms)
                    } else {
                        1.0
                    };
                    let eff_strength = (f32::from(self.cfg.glow_strength) * mult)
                        .round()
                        .clamp(0.0, 100.0) as u8;
                    let (gc, gs) = sanitize_glow(
                        self.cfg.glow_colour.unwrap_or(pal.effective_accent),
                        eff_strength,
                    );
                    Some((gc, gs, g_bounds))
                } else if let Some((rc, rs)) = rule_glow {
                    let (gc, gs) = sanitize_glow(rc, rs);
                    Some((gc, gs, g_bounds))
                } else if let Some(pc) = preset_glow_col {
                    let (gc, gs) = sanitize_glow(pc, self.cfg.glow_strength);
                    Some((gc, gs, g_bounds))
                } else {
                    None
                };

                // CRITICAL: When Start glow is active, NEVER paint an opaque hover box behind the logo!
                // When Glass is active, render a sleek translucent rounded glass highlight pill
                // (ZERO opaque dark square cutout!), while the 3x3 NFUA logo itself keeps strict 90° corners.
                if start_hot && !hover_glow_on {
                    if glass_painted {
                        let kind = if self.startmenu_open && start_hovered {
                            GlassSlotKind::ActiveHover
                        } else if self.startmenu_open {
                            GlassSlotKind::Active
                        } else {
                            GlassSlotKind::Hover
                        };
                        let tsz = if modern {
                            tile_px
                        } else {
                            (sw.min(sh) - p(6)).max(p(28))
                        };
                        paint_glass_pill_into(&mut self.surface, lay.start, scale, Some(tsz), !dark, kind);
                    } else if modern {
                        // NFUA 3x3 logo rule #1: strict 90° corners, never a rounded wrapper.
                        let tsz = tile_px.min(sw).min(sh);
                        self.surface.fill_rect(
                            sx + (sw - tsz) / 2,
                            sy + (sh - tsz) / 2,
                            tsz,
                            tsz,
                            pal.hover_bg,
                        );
                    } else {
                        self.paint_part_hover(lay.start, false, edge_inset, pal.hover_bg);
                    }
                }
                draw_safe_start_logo(
                    &mut self.surface,
                    sx + sw / 2,
                    sy + sh / 2,
                    p(self.cfg.start_logo_px),
                    pal.start_ink,
                    theme::ensure_visible_on_bg(pal.effective_accent, pal.bar_bg, 3.5),
                    pal.dark,
                    pal.bar_bg,
                    &self.cfg.logo_low_contrast,
                    &self.cfg.logo_pattern,
                    &self.cfg.logo_colours,
                    &states_ref_owned,
                    rule_pat,
                    active_glow,
                );
            }
        }

        // 2. Search Button / Box (R13: 0 px gap right after Start!)
        if let Some([bx, by, bw, bh]) = lay.search {
            match self.cfg.search_mode {
                SearchMode::Icon => {
                    if self.hover_part.as_deref() == Some("search") {
                        if glass_painted {
                            let tsz = if modern {
                                tile_px
                            } else {
                                (bw.min(bh) - p(6)).max(p(28))
                            };
                            paint_glass_pill_into(
                                &mut self.surface,
                                [bx, by, bw, bh],
                                scale,
                                Some(tsz),
                                !dark,
                                GlassSlotKind::Hover,
                            );
                        } else if modern {
                            let tsz = tile_px.min(bw).min(bh);
                            draw_rounded_tile(
                                &mut self.surface,
                                bx + (bw - tsz) / 2,
                                by + (bh - tsz) / 2,
                                tsz,
                                tsz,
                                tile_r,
                                pal.hover_bg,
                                None,
                            );
                        } else {
                            self.paint_part_hover([bx, by, bw, bh], false, edge_inset, pal.hover_bg);
                        }
                    }
                    draw_magnifier_glyph(
                        &mut self.surface,
                        bx + bw / 2,
                        by + bh / 2,
                        p(16),
                        gh,
                        pal.glyph_ink,
                    );
                }
                SearchMode::Box => {
                    let inset_y = if modern { p(7) } else { top_inset };
                    let box_y = by + inset_y;
                    let box_h = (bh - inset_y * if modern { 2 } else { 1 }).max(p(20));
                    let s_hot = self.hover_part.as_deref() == Some("search");
                    let s_bg = if modern && s_hot {
                        pal.hover_bg
                    } else {
                        pal.search_bg
                    };
                    let s_bdr = if s_hot {
                        pal.active_line
                    } else {
                        pal.search_border
                    };
                    if glass_painted {
                        let gx = bx + p(3);
                        let gw = (bw - p(6)).max(p(24));
                        let gy = by + p(6);
                        let gh_box = (bh - p(12)).max(p(20));
                        let gr = ModernTokens::radius_px(9, gw, gh_box, scale);
                        let gfill = if !dark {
                            if s_hot { (255, 255, 255, 190) } else { (255, 255, 255, 152) }
                        } else if s_hot {
                            (255, 255, 255, 34)
                        } else {
                            (6, 9, 15, 76)
                        };
                        let gbdr = if s_hot {
                            (pal.active_line.0, pal.active_line.1, pal.active_line.2, 180)
                        } else if !dark {
                            (20, 28, 40, 44)
                        } else {
                            (255, 255, 255, 44)
                        };
                        glass::blend_rounded_rect_rgba(&mut self.surface, gx, gy, gw, gh_box, gr, gfill);
                        glass::stroke_rounded_rect_rgba(&mut self.surface, gx, gy, gw, gh_box, gr, 1.0, gbdr);
                    } else if modern {
                        draw_rounded_tile(
                            &mut self.surface,
                            bx + p(2),
                            box_y,
                            bw - p(4),
                            box_h,
                            box_h as f32 * 0.5,
                            s_bg,
                            Some(s_bdr),
                        );
                    } else {
                        self.surface.fill_rect(bx, box_y, bw, box_h, s_bg);
                        self.surface
                            .stroke_rect(bx, box_y, bw, box_h, edge_px, s_bdr);
                    }
                    draw_magnifier_glyph(
                        &mut self.surface,
                        bx + p(18),
                        box_y + box_h / 2,
                        p(16),
                        gh,
                        pal.search_text,
                    );
                    let search_txt: &str = if self.cfg.search_box_text == "Type here to search" {
                        i18n::tr("Type here to search")
                    } else {
                        &self.cfg.search_box_text
                    };
                    draw_text_centered_v(
                        &mut self.surface,
                        &mut self.text_engine,
                        bx + p(34),
                        box_y,
                        box_h,
                        bx + bw - p(8),
                        search_txt,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.search_text,
                    );
                }
                SearchMode::Hidden => {}
            }
        }

        // 3. Task View Button
        if let Some([vx, vy, vw, vh]) = lay.taskview {
            let tv_hot = self.taskview_open || self.hover_part.as_deref() == Some("taskview");
            if tv_hot {
                if glass_painted {
                    let tsz = if modern {
                        tile_px
                    } else {
                        (vw.min(vh) - p(6)).max(p(28))
                    };
                    let kind = if self.taskview_open {
                        GlassSlotKind::Active
                    } else {
                        GlassSlotKind::Hover
                    };
                    paint_glass_pill_into(&mut self.surface, [vx, vy, vw, vh], scale, Some(tsz), !dark, kind);
                } else if modern {
                    let tsz = tile_px.min(vw).min(vh);
                    draw_rounded_tile(
                        &mut self.surface,
                        vx + (vw - tsz) / 2,
                        vy + (vh - tsz) / 2,
                        tsz,
                        tsz,
                        tile_r,
                        pal.hover_bg,
                        None,
                    );
                } else {
                    self.paint_part_hover([vx, vy, vw, vh], false, edge_inset, pal.hover_bg);
                }
            }
            draw_taskview_glyph(
                &mut self.surface,
                vx + vw / 2,
                vy + vh / 2,
                p(self.cfg.start_logo_px.min(20)),
                pal.glyph_ink,
            );
        }

        // 4. Task Strip (Pinned + Running + Active + Multi-Window + Urgent + R25 Hidden-Process Wall!)
        let ico_px = p(self.cfg.task_icon_size);
        let line_h = (((self.cfg.height_logical as f32 / 20.0).round() as i32).max(2) as f32 * scale)
            .round()
            .max(2.0) as i32;
        let vert = self.cfg.edge.is_vertical();

        // During an active task drag, draw neighbors in their shifted slots first, then draw
        // the dragged button LAST on top at its live sliding position (or dimmed if pulled off).
        let visible_n = self.buttons.len().min(lay.task_rects.len());
        let drag_lifted = self
            .task_drag
            .as_ref()
            .filter(|d| d.active && !d.pulled_off)
            .and_then(|d| {
                lay.task_rects.get(d.current_idx).map(|r| {
                    (d.current_idx, [d.visual_pos.0, d.visual_pos.1, r[2], r[3]])
                })
            });
        let drag_cancel_idx = self
            .task_drag
            .as_ref()
            .filter(|d| d.active && d.pulled_off)
            .map(|d| d.current_idx);
        let drag_inactive = self.task_drag.as_ref().is_none_or(|d| !d.active);

        let cfg = &self.cfg;
        let hover_task = self.hover_task;
        let xdnd_target = self.xdnd_state.target;
        let surface = &mut self.surface;
        let buttons = &mut self.buttons;

        let mut draw_task_btn = |idx: usize,
                                 btn: &mut TaskButton,
                                 rect: [i32; 4],
                                 is_drag_lifted: bool,
                                 is_cancel_ghost: bool| {
            let [tx, ty, tw, th] = rect;
            let running = btn.is_running();
            let multi = btn.windows.len() > 1;
            let withdrawn = btn.is_withdrawn();
            let xdnd_hot = xdnd_target == XdndTarget::TaskButton(idx);
            let hot = is_drag_lifted
                || (drag_inactive && (hover_task == Some(idx) || xdnd_hot));

            if glass_painted {
                // Sleek translucent rounded glass highlight pills (ZERO opaque dark cutout over glass!).
                let tsz = if modern {
                    tile_px
                } else {
                    (tw.min(th) - p(6)).max(p(28))
                };
                if btn.urgent {
                    let ps = tsz.min(tw - p(4)).min(th - p(6)).max(8);
                    let px = tx + (tw - ps) / 2;
                    let py = ty + (th - ps) / 2;
                    let pr = ModernTokens::radius_px(7, ps, ps, scale);
                    glass::blend_rounded_rect_rgba(
                        surface,
                        px,
                        py,
                        ps,
                        ps,
                        pr,
                        (pal.alert_line.0, pal.alert_line.1, pal.alert_line.2, 96),
                    );
                } else if is_drag_lifted || (btn.active && hot) {
                    paint_glass_pill_into(surface, rect, scale, Some(tsz), !dark, GlassSlotKind::ActiveHover);
                } else if btn.active {
                    paint_glass_pill_into(surface, rect, scale, Some(tsz), !dark, GlassSlotKind::Active);
                } else if hot {
                    paint_glass_pill_into(surface, rect, scale, Some(tsz), !dark, GlassSlotKind::Hover);
                } else if running && cfg.running_button_plate {
                    paint_glass_pill_into(surface, rect, scale, Some(tsz), !dark, GlassSlotKind::Running);
                }
                if multi {
                    let ps = tsz.min(tw - p(4)).min(th - p(6)).max(8);
                    let px = tx + (tw - ps) / 2;
                    let py = ty + (th - ps) / 2;
                    let stack_len = (ps - p(10)).max(p(12));
                    let stack_thick = p(2).max(2);
                    let stack_rgba = if btn.urgent {
                        (pal.alert_line.0, pal.alert_line.1, pal.alert_line.2, 160)
                    } else if !dark {
                        (20, 28, 40, if btn.active { 88 } else { 58 })
                    } else {
                        (255, 255, 255, if btn.active { 96 } else { 64 })
                    };
                    if vert {
                        glass::blend_rect_rgba(
                            surface,
                            px + (ps - stack_len) / 2,
                            py + ps - stack_thick,
                            stack_len,
                            stack_thick,
                            stack_rgba,
                        );
                    } else {
                        glass::blend_rect_rgba(
                            surface,
                            px + ps - stack_thick,
                            py + (ps - stack_len) / 2,
                            stack_thick,
                            stack_len,
                            stack_rgba,
                        );
                    }
                }
            } else if modern {
                let tsz = tile_px.min(tw).min(th);
                let tile_x = tx + (tw - tsz) / 2;
                let tile_y = ty + (th - tsz) / 2;
                let tile_bg: Option<Rgb> = if is_drag_lifted {
                    Some(pal.active_hover)
                } else if btn.urgent {
                    Some(blend_over(pal.bar_bg, pal.alert_line, 0.25))
                } else if btn.active && hot {
                    Some(pal.active_hover)
                } else if btn.active {
                    Some(pal.active_bg)
                } else if hot {
                    Some(pal.hover_bg)
                } else {
                    None
                };
                let drag_bdr = is_drag_lifted.then(|| blend_over(pal.bar_bg, pal.veil, 0.35));
                if let Some(bg) = tile_bg {
                    draw_rounded_tile(
                        surface,
                        tile_x,
                        tile_y,
                        tsz,
                        tsz,
                        tile_r,
                        bg,
                        drag_bdr,
                    );
                }
                // Modern multi-window stacked edge bar (style.css lines 419-422)
                if multi {
                    let stack_len = (tsz - p(8)).max(p(12));
                    let stack_thick = p(2).max(2);
                    let stack_col = if btn.urgent {
                        blend_over(pal.bar_bg, pal.alert_line, 0.45)
                    } else {
                        blend_over(
                            tile_bg.unwrap_or(pal.bar_bg),
                            pal.veil,
                            if btn.active { 0.34 } else { 0.22 },
                        )
                    };
                    if vert {
                        surface.fill_rect(
                            tile_x + (tsz - stack_len) / 2,
                            tile_y + tsz - stack_thick,
                            stack_len,
                            stack_thick,
                            stack_col,
                        );
                    } else {
                        surface.fill_rect(
                            tile_x + tsz - stack_thick,
                            tile_y + (tsz - stack_len) / 2,
                            stack_thick,
                            stack_len,
                            stack_col,
                        );
                    }
                }
            } else {
                // Classic full-height rectangular highlight (ZERO rounding!)
                let base_bg: Option<Rgb> = if is_drag_lifted {
                    Some(pal.active_hover)
                } else if btn.urgent {
                    Some(pal.alert_bg)
                } else if btn.active && hot {
                    Some(pal.active_hover)
                } else if btn.active {
                    Some(pal.active_bg)
                } else if running && cfg.running_button_plate && hot {
                    Some(pal.run_hover)
                } else if running && cfg.running_button_plate {
                    Some(pal.run_bg)
                } else if hot {
                    Some(pal.hover_bg)
                } else {
                    None
                };
                let (rx, ry, rw, rh) = match cfg.edge {
                    BarEdge::Bottom => (tx, ty + edge_inset, tw, th - edge_inset),
                    BarEdge::Top => (tx, ty, tw, th - edge_inset),
                    BarEdge::Left => (tx, ty, tw - edge_inset, th),
                    BarEdge::Right => (tx + edge_inset, ty, tw - edge_inset, th),
                };
                if let Some(bg) = base_bg {
                    surface.fill_rect(rx, ry, rw.max(1), rh.max(1), bg);
                }
                if is_drag_lifted {
                    let bdr_col = blend_over(pal.bar_bg, pal.veil, 0.35);
                    surface.stroke_rect(rx, ry, rw.max(1), rh.max(1), edge_px, bdr_col);
                }
                // Classic stacked multi-window card edge (style.css lines 250-273!)
                if multi {
                    let cur = base_bg.unwrap_or(pal.bar_bg);
                    let card_tint = blend_over(cur, pal.veil, if btn.active { 0.08 } else { 0.06 });
                    let edge_tint = blend_over(pal.bar_bg, pal.veil, if btn.active { 0.38 } else { 0.28 });
                    let gap_px = p(2).max(2);
                    let tab_px = p(3).max(2);
                    if vert {
                        let front_h = (rh - gap_px - tab_px).max(1);
                        surface.fill_rect(rx, ry, rw, front_h, card_tint);
                        surface.fill_rect(rx, ry + front_h, rw, gap_px, pal.bar_bg);
                        surface.fill_rect(rx, ry + front_h + gap_px, rw, tab_px, edge_tint);
                    } else {
                        let front_w = (rw - gap_px - tab_px).max(1);
                        surface.fill_rect(rx, ry, front_w, rh, card_tint);
                        surface.fill_rect(rx + front_w, ry, gap_px, rh, pal.bar_bg);
                        surface.fill_rect(rx + front_w + gap_px, ry, tab_px, rh, edge_tint);
                    }
                }
            }

            // App icon (55% opacity dimmed when R25 withdrawn or pulled-off drag cancel!)
            let ix = tx + (tw - ico_px) / 2;
            let iy = ty + (th - ico_px) / 2;
            let icon_alpha = if withdrawn || is_cancel_ghost { 0.55 } else { 1.0 };
            if let Some(ref img) = btn.icon {
                if img.w == ico_px as u32 && img.h == ico_px as u32 {
                    blit_straight_rgba_alpha(surface, ix, iy, img, icon_alpha);
                } else {
                    let scaled = scale_rgba(&img.rgba, img.w, img.h, ico_px.max(8) as u32);
                    blit_straight_rgba_alpha(surface, ix, iy, &scaled, icon_alpha);
                }
            }

            // Running app indicator (ALL 4 EDGES + Classic & Modern styles!)
            if running {
                let ind_col = if btn.urgent {
                    pal.alert_line
                } else if btn.active {
                    pal.active_line
                } else {
                    pal.run_mark
                };

                if modern {
                    let tsz = tile_px.min(tw).min(th);
                    let tile_x = tx + (tw - tsz) / 2;
                    let pill_t = p(3).max(3);
                    let pill_len = if !cfg.indicator_modern {
                        // Modern style + Classic indicator: full tile width (tasks.py line 329)
                        tsz
                    } else {
                        let k = (tsz as f32) / (40.0 * scale).max(1.0);
                        let base = if btn.active || btn.urgent { 16.0 } else { 6.0 };
                        ((base * k) * scale).round().max(4.0) as i32
                    };
                    let inset = p(1).max(1);
                    let (px0, py0, pw, ph) = match cfg.edge {
                        BarEdge::Bottom => (
                            tx + (tw - pill_len) / 2,
                            ty + th - pill_t - inset,
                            pill_len,
                            pill_t,
                        ),
                        BarEdge::Top => (tx + (tw - pill_len) / 2, ty + inset, pill_len, pill_t),
                        BarEdge::Left => (
                            tile_x,
                            ty + (th - pill_len) / 2,
                            pill_t,
                            pill_len,
                        ),
                        BarEdge::Right => (
                            tile_x + tsz - pill_t,
                            ty + (th - pill_len) / 2,
                            pill_t,
                            pill_len,
                        ),
                    };
                    // Titanium Neon: always a crisp rounded pill (length still follows the
                    // Classic / Modern indicator choice).
                    if cfg.indicator_modern || titanium {
                        draw_rounded_tile(
                            surface,
                            px0,
                            py0,
                            pw,
                            ph,
                            (pill_t as f32) * 0.5,
                            ind_col,
                            None,
                        );
                    } else {
                        surface.fill_rect(px0, py0, pw, ph, ind_col);
                    }
                } else {
                    // Classic style: Classic line or Modern pill on all 4 edges!
                    let screen_side = cfg.indicator_modern || !cfg.running_button_plate;
                    let ind_len = if cfg.indicator_modern {
                        let h_l = cfg.height_logical as f32;
                        let base = if btn.active || btn.urgent {
                            (h_l * 16.0 / 40.0).round().max(8.0)
                        } else {
                            (h_l * 6.0 / 40.0).round().max(4.0)
                        };
                        (base * scale).round() as i32
                    } else if btn.active {
                        if vert { th } else { tw }
                    } else if cfg.running_button_plate {
                        (((if vert { th } else { tw }) as f32) * 0.82).round() as i32
                    } else {
                        p(cfg.height_logical).min(if vert { th } else { tw })
                    };
                    let (lx, ly, lw, lh) = match (cfg.edge, screen_side) {
                        (BarEdge::Bottom, true) | (BarEdge::Top, false) => {
                            (tx + (tw - ind_len) / 2, ty + th - line_h, ind_len, line_h)
                        }
                        (BarEdge::Top, true) | (BarEdge::Bottom, false) => {
                            (tx + (tw - ind_len) / 2, ty, ind_len, line_h)
                        }
                        (BarEdge::Left, true) | (BarEdge::Right, false) => {
                            (tx, ty + (th - ind_len) / 2, line_h, ind_len)
                        }
                        (BarEdge::Right, true) | (BarEdge::Left, false) => {
                            (tx + tw - line_h, ty + (th - ind_len) / 2, line_h, ind_len)
                        }
                    };
                    if cfg.indicator_modern {
                        draw_rounded_tile(
                            surface,
                            lx,
                            ly,
                            lw,
                            lh,
                            (line_h as f32) * 0.5,
                            ind_col,
                            None,
                        );
                    } else {
                        surface.fill_rect(lx, ly, lw, lh, ind_col);
                    }
                }
            }

            // SIGNATURE R25 HIDDEN-PROCESS WALL: Crisp orange/amber dot badge at top-right!
            btn.wall_dot_rect = if withdrawn {
                Some(draw_wall_dot(surface, rect, scale, pal.wall_amber, pal.bar_bg))
            } else {
                None
            };
        };

        for (idx, &rect) in lay.task_rects.iter().take(visible_n).enumerate() {
            if drag_lifted.is_some_and(|(di, _)| di == idx) {
                continue;
            }
            let cancel_ghost = drag_cancel_idx == Some(idx);
            draw_task_btn(idx, &mut buttons[idx], rect, false, cancel_ghost);
        }
        if let Some((di, dr)) = drag_lifted {
            if di < visible_n {
                draw_task_btn(di, &mut buttons[di], dr, true, false);
            }
        }

        // 5. Right-Hand Cluster (Chevron + SNI Tray + Network + Volume + Layout + Clock/Solar + AC + Peek)
        if let Some([cx, cy, cw, ch]) = lay.chevron {
            let drag_over_chev = self
                .tray_drag
                .as_ref()
                .is_some_and(|d| d.active && d.over_overflow);
            if self.hover_part.as_deref() == Some("chevron")
                || self.overflow_popup.visible()
                || drag_over_chev
            {
                let bg = if drag_over_chev {
                    blend_over(pal.bar_bg, pal.effective_accent, 0.40)
                } else {
                    pal.hover_bg
                };
                if glass_painted {
                    paint_glass_pill_into(&mut self.surface, [cx, cy, cw, ch], scale, None, !dark, GlassSlotKind::Hover);
                } else {
                    self.paint_part_hover([cx, cy, cw, ch], modern, edge_inset, bg);
                }
            }
            draw_chevron_glyph(
                &mut self.surface,
                cx + cw / 2,
                cy + ch / 2,
                scale,
                self.cfg.edge,
                pal.glyph_ink,
            );
        }

        let tray_ico_px = tray_icon_px(scale);
        let active_tray_drag_id = self
            .tray_drag
            .as_ref()
            .filter(|d| d.active)
            .map(|d| d.id.as_str());
        let drop_bar_idx = self
            .tray_drag
            .as_ref()
            .filter(|d| d.active && !d.over_overflow)
            .and_then(|d| d.drop_bar_idx);
        let hover_r = if titanium { tile_r } else { 4.0 * scale };
        let bar_tray_items = &self.bar_tray_items;
        let icon_loader = &mut self.icon_loader;
        let surface = &mut self.surface;
        let hover_tray_idx = self.hover_tray_idx;
        let bar_edge = self.cfg.edge;

        for (idx, (item, rect)) in bar_tray_items
            .iter()
            .zip(lay.tray_icon_rects.iter())
            .enumerate()
        {
            let [tx, ty, tw, th] = *rect;
            let being_dragged = active_tray_drag_id == Some(item.id.as_str());
            if hover_tray_idx == Some(idx) || being_dragged {
                if glass_painted {
                    paint_glass_pill_into(surface, [tx, ty, tw, th], scale, None, !dark, GlassSlotKind::Hover);
                } else {
                    paint_part_hover_into(
                        surface,
                        [tx, ty, tw, th],
                        bar_edge,
                        scale,
                        hover_r,
                        modern,
                        edge_inset,
                        pal.hover_bg,
                    );
                }
            }
            if let Some(ic) = resolve_sni_icon_with(
                item,
                tray_ico_px,
                tray_ico_px,
                &mut |key, px| {
                    icon_loader.load(key, px).map(|p| IconRgba {
                        w: p.w,
                        h: p.h,
                        rgba: p.rgba.clone(),
                    })
                },
            ) {
                blit_straight_rgba_alpha(
                    surface,
                    tx + (tw - ic.w as i32) / 2,
                    ty + (th - ic.h as i32) / 2,
                    &ic,
                    if being_dragged { 0.30 } else { 1.0 },
                );
            }
        }
        if let Some(gap) = drop_bar_idx {
            let [ix, iy, iw, ih] = tray_drop_indicator_rect(
                &lay.tray_icon_rects,
                gap,
                lay.chevron.unwrap_or([lay.tray[0], lay.tray[1], 0, lay.tray[3]]),
                vert,
                p(2).max(2),
            );
            self.surface.fill_rect(ix, iy, iw, ih, pal.effective_accent);
        }

        if let Some([dx, dy, dw, dh]) = lay.drives {
            if self.hover_part.as_deref() == Some("drives") || self.drives_popup.visible() {
                self.paint_part_hover_or_glass([dx, dy, dw, dh], modern, edge_inset, pal.hover_bg, glass_painted, !dark);
            }
            draw_usb_eject_icon(&mut self.surface, dx + dw / 2, dy + dh / 2, gh, pal.glyph_ink);
        }

        if let Some([bx, by, bw, bh]) = lay.battery {
            if let Some(ref info) = self.battery.clone() {
                if self.hover_part.as_deref() == Some("battery") || self.battery_popup.visible() {
                    self.paint_part_hover_or_glass([bx, by, bw, bh], modern, edge_inset, pal.hover_bg, glass_painted, !dark);
                }
                if self.cfg.battery_show_percent && !vert {
                    let icon_cx = bx + p(15);
                    draw_battery_glyph(&mut self.surface, icon_cx, by + bh / 2, scale, info, pal.glyph_ink, dark);
                    let pct_s = format!("{}%", info.percent);
                    draw_text_centered_v(
                        &mut self.surface,
                        &mut self.text_engine,
                        bx + p(28),
                        by,
                        bh,
                        bx + bw - p(2),
                        &pct_s,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                } else {
                    draw_battery_glyph(
                        &mut self.surface,
                        bx + bw / 2,
                        by + bh / 2,
                        scale,
                        info,
                        pal.glyph_ink,
                        dark,
                    );
                }
            }
        }

        if let Some([nx, ny, nw, nh]) = lay.network {
            if self.hover_part.as_deref() == Some("network") {
                self.paint_part_hover_or_glass([nx, ny, nw, nh], modern, edge_inset, pal.hover_bg, glass_painted, !dark);
            }
            draw_network_glyph(
                &mut self.surface,
                nx + nw / 2,
                ny + nh / 2,
                gh,
                self.network.kind,
                pal.glyph_ink,
                dark,
            );
        }

        if let Some([vx, vy, vw, vh]) = lay.volume {
            if self.hover_part.as_deref() == Some("volume") || self.volume_popup.visible() {
                self.paint_part_hover_or_glass([vx, vy, vw, vh], modern, edge_inset, pal.hover_bg, glass_painted, !dark);
            }
            draw_speaker_glyph(
                &mut self.surface,
                vx + vw / 2,
                vy + vh / 2,
                p(20),
                gh,
                self.audio.level,
                self.audio.muted,
                pal.glyph_ink,
            );
        }

        if let Some([lx, ly, lw, lh]) = lay.layout_ind {
            if self.hover_part.as_deref() == Some("layout") {
                self.paint_part_hover_or_glass([lx, ly, lw, lh], modern, edge_inset, pal.hover_bg, glass_painted, !dark);
            }
            let lang = layout_label(&self.xkb_layouts, self.xkb_group, &self.cfg.layout_labels);
            draw_text_centered_hv(
                &mut self.surface,
                &mut self.text_engine,
                lx,
                ly,
                lw,
                lh,
                &lang,
                13.33,
                scale,
                FontRole::UiRegular,
                pal.text_col,
            );
        }

        if let Some([cx, cy, cw, ch]) = lay.clock {
            if self.hover_part.as_deref() == Some("clock") || self.clock_popup.visible() {
                self.paint_part_hover_or_glass([cx, cy, cw, ch], modern, edge_inset, pal.hover_bg, glass_painted, !dark);
            }
            if self.cfg.use_solar_clock {
                let st = self
                    .solar_state
                    .clone()
                    .unwrap_or_else(|| SolarState::now(self.solar_loc.0, self.solar_loc.1));
                let sky_w = p(self.cfg.solar_sky_w);
                let sky_h = p(self.cfg.solar_sky_h);
                let countdown = st.countdown_hm();
                let event_s = st.event_text();
                let ev_col: Rgb = if dark {
                    if st.rise_next {
                        (0x8c, 0xbc, 0xf2)
                    } else {
                        (0xf2, 0xb2, 0x5c)
                    }
                } else if st.rise_next {
                    (0x14, 0x47, 0x85)
                } else {
                    (0x7d, 0x3f, 0x00)
                };
                if vert {
                    let sx = cx + (cw - sky_w) / 2;
                    let sy = cy + p(4);
                    draw_compact_solar_sky(&mut self.surface, sx, sy, sky_w, sky_h, &st, !dark);
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        sy + sky_h + p(2),
                        cw,
                        p(16),
                        &countdown,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        sy + sky_h + p(17),
                        cw,
                        p(14),
                        &event_s,
                        9.5,
                        scale,
                        FontRole::UiRegular,
                        ev_col,
                    );
                } else {
                    let sx = cx + p(6);
                    let sy = cy + (ch - sky_h) / 2;
                    draw_compact_solar_sky(&mut self.surface, sx, sy, sky_w, sky_h, &st, !dark);
                    let tx = sx + sky_w + p(5);
                    let tw = (cx + cw - p(6) - tx).max(p(20));
                    let line_h = p(16).min(ch / 2);
                    let mid_y = cy + ch / 2;
                    draw_text_centered_v(
                        &mut self.surface,
                        &mut self.text_engine,
                        tx,
                        mid_y - line_h,
                        line_h,
                        tx + tw,
                        &countdown,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                    draw_text_centered_v(
                        &mut self.surface,
                        &mut self.text_engine,
                        tx,
                        mid_y,
                        line_h,
                        tx + tw,
                        &event_s,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        ev_col,
                    );
                }
            } else {
                let (time_s, date_s) = format_clock_now(
                    &self.cfg.clock_time_fmt,
                    &self.cfg.clock_date_fmt,
                    self.cfg.clock_seconds,
                );
                self.last_clock_key = time_s.clone();
                if self.cfg.size == BarSize::Small || date_s.is_empty() {
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        cy,
                        cw,
                        ch,
                        &time_s,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                } else {
                    let line_h = p(14).min(ch / 2);
                    let mid_y = cy + ch / 2;
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        mid_y - line_h,
                        cw,
                        line_h,
                        &time_s,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                    draw_text_centered_hv(
                        &mut self.surface,
                        &mut self.text_engine,
                        cx,
                        mid_y,
                        cw,
                        line_h,
                        &date_s,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_col,
                    );
                }
            }
        }

        if let Some([ax, ay, aw, ah]) = lay.actioncenter {
            if self.hover_part.as_deref() == Some("actioncenter") {
                self.paint_part_hover_or_glass([ax, ay, aw, ah], modern, edge_inset, pal.hover_bg, glass_painted, !dark);
            }
            draw_ac_bubble_glyph(
                &mut self.surface,
                ax + aw / 2,
                ay + ah / 2,
                p(17),
                gh,
                pal.glyph_ink,
                self.unread_count,
            );
        }

        {
            let [px, py, pw, ph] = lay.peek;
            let peek_hot = self.hover_part.as_deref() == Some("peek")
                || self.xdnd_state.target == XdndTarget::Peek;
            if peek_hot {
                self.paint_part_hover_or_glass([px, py, pw, ph], false, edge_inset, pal.hover_bg, glass_painted, !dark);
            }
            if vert {
                self.surface.fill_rect(px, py, pw, edge_px, pal.mid_line);
            } else if modern {
                let line_h_peek = p(16);
                self.surface.fill_rect(
                    px + pw / 2,
                    py + (ph - line_h_peek) / 2,
                    edge_px,
                    line_h_peek,
                    pal.mid_line,
                );
            } else {
                self.surface
                    .fill_rect(px, py + top_inset, edge_px, ph - top_inset, pal.mid_line);
            }
        }
    }

    fn write_geometry_atomic(&self) {
        let [mx, my, mw, mh] = self.mon_rect;
        let [bx, by, bw, bh] = self.bar_rect;
        let t = if self.cfg.autohide {
            0
        } else if self.cfg.edge.is_vertical() {
            bw
        } else {
            bh
        };
        let work = match self.cfg.edge {
            BarEdge::Bottom => [mx, my, mw, mh - t],
            BarEdge::Top => [mx, my + t, mw, mh - t],
            BarEdge::Left => [mx + t, my, mw - t, mh],
            BarEdge::Right => [mx, my, mw - t, mh],
        };
        let abs = |r: [i32; 4]| [bx + r[0], by + r[1], r[2], r[3]];
        let mut parts = Map::new();
        parts.insert("start".into(), json!(abs(self.layout.start)));
        if let Some(r) = self.layout.search {
            parts.insert("search".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.taskview {
            parts.insert("taskview".into(), json!(abs(r)));
        }
        parts.insert("tasks".into(), json!(abs(self.layout.tasks_area)));
        parts.insert("tray".into(), json!(abs(self.layout.tray)));
        if let Some(r) = self.layout.chevron {
            parts.insert("chevron".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.drives {
            parts.insert("drives".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.battery {
            parts.insert("battery".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.network {
            parts.insert("network".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.volume {
            parts.insert("volume".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.layout_ind {
            parts.insert("layout".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.clock {
            let key = if self.cfg.use_solar_clock {
                "solarclock"
            } else {
                "clock"
            };
            parts.insert(key.into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.actioncenter {
            parts.insert("actioncenter".into(), json!(abs(r)));
        }
        parts.insert("peek".into(), json!(abs(self.layout.peek)));

        let data = json!({
            "version": 1,
            "pid": std::process::id(),
            "scale": self.scale,
            "monitor": self.mon_rect,
            "edge": self.cfg.edge.as_str(),
            "look": match self.cfg.style {
                BarStyle::Classic => "classic",
                BarStyle::Modern => "modern",
            },
            "alignment": match self.cfg.effective_alignment() {
                BarAlign::Left => "left",
                BarAlign::Center => "center",
            },
            "locked": self.cfg.locked,
            "small_buttons": self.cfg.size == BarSize::Small,
            "size": match self.cfg.size {
                BarSize::Small => "small",
                BarSize::Normal => "normal",
                BarSize::Large => "large",
            },
            "height": self.cfg.height_logical,
            "rows": self.cfg.rows,
            "rect": self.autohide.bar_position(self.bar_rect, self.mon_rect, self.cfg.edge),
            "shown_rect": self.bar_rect,
            "autohide": self.autohide.to_json(),
            "workarea": work,
            "popups_open": self.cfg.edge.popups_open(),
            "parts": parts,
        });

        let gpath = geometry_path();
        if let Some(parent) = gpath.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = gpath.with_extension(format!("json.{}.tmp", std::process::id()));
        if let Ok(text) = serde_json::to_string_pretty(&data) {
            if fs::write(&tmp, format!("{text}\n")).is_ok() {
                let _ = fs::rename(&tmp, &gpath);
            }
        }
    }

    // ---- X11 Window Manager Actions ----

    fn send_root_client_message(&self, msg_type: Atom, win: Window, data: [u32; 5]) {
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: msg_type,
            data: ClientMessageData::from(data),
        };
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        let _ = self.conn.flush();
    }

    fn activate_window(&self, win: Window) {
        let _ = self.conn.map_window(win);
        let _ = self.conn.configure_window(
            win,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        self.send_root_client_message(
            self.atoms.active_window,
            win,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
    }

    fn minimize_window(&self, win: Window) {
        self.send_root_client_message(self.atoms.wm_change_state, win, [3, 0, 0, 0, 0]);
    }

    fn close_window(&self, win: Window) {
        self.send_root_client_message(
            self.atoms.close_window,
            win,
            [x11rb::CURRENT_TIME, 2, 0, 0, 0],
        );
    }

    fn is_showing_desktop(&self) -> bool {
        if let Ok(c) = self.conn.get_property(
            false,
            self.root,
            self.atoms.showing_desktop,
            AtomEnum::CARDINAL,
            0,
            1,
        ) {
            if let Ok(r) = c.reply() {
                if let Some(mut it) = r.value32() {
                    return it.next().unwrap_or(0) != 0;
                }
            }
        }
        false
    }

    fn set_show_desktop(&self, on: bool) {
        self.send_root_client_message(
            self.atoms.showing_desktop,
            self.root,
            [if on { 1 } else { 0 }, 0, 0, 0, 0],
        );
    }

    fn toggle_show_desktop(&self) {
        self.set_show_desktop(!self.is_showing_desktop());
    }

    fn bring_wall_entry_back(&mut self, xid: Window, pid: u32) -> WallActionResult {
        if let Some(sib) = self
            .tracked_windows
            .values()
            .find(|tw| pid > 1 && tw.pid == pid)
        {
            self.activate_window(sib.win);
            return WallActionResult {
                action: "bring_back".into(),
                pid,
                ok: true,
                refused: false,
                reason: "sibling".into(),
                signals: Vec::new(),
            };
        }
        if xid != 0
            && self
                .conn
                .get_geometry(xid)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some()
        {
            self.activate_window(xid);
            return WallActionResult {
                action: "bring_back".into(),
                pid,
                ok: true,
                refused: false,
                reason: "xmap".into(),
                signals: Vec::new(),
            };
        }
        WallActionResult {
            action: "bring_back".into(),
            pid,
            ok: false,
            refused: false,
            reason: "window unavailable".into(),
            signals: Vec::new(),
        }
    }

    fn open_search_pill(&mut self, rect_arg: &str) {
        self.last_spawned = Some(format!("nfua-search --pill-rect {rect_arg}"));
        if is_dryrun() {
            return;
        }
        let sock = search_flyout_socket_path();
        let cmd = format!("PILL_RECT {rect_arg}");
        if matches!(ipc::ask(&sock, &cmd, Duration::from_millis(250)), AskResult::Reply(_)) {
            return;
        }
        self.spawn_cmd("nfua-search", &["--pill-rect", rect_arg]);
    }

    fn search_pill_root_rect(&self, sr: [i32; 4]) -> [i32; 4] {
        compute_search_pill_root_rect(self.bar_rect, sr, &self.cfg, self.scale)
    }

    fn spawn_cmd(&mut self, prog: &str, args: &[&str]) {
        let full = if args.is_empty() {
            prog.to_string()
        } else {
            format!("{prog} {}", args.join(" "))
        };
        self.last_spawned = Some(full);
        if is_dryrun() {
            return;
        }
        if let Ok(mut child) = Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(prog));
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    fn leave_session(&mut self, how: Leave) {
        let argv = session::leave_argv(how);
        self.last_spawned = Some(argv.join(" "));
        if !is_dryrun() {
            let _ = session::leave_session(how);
        }
    }

    /// Launch a pinned/app ID by resolving `<id>.desktop`'s `Exec=` line cleanly!
    fn launch_app_id(&mut self, app_id: &str) {
        let (prog, args) = resolve_app_command(app_id);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.spawn_cmd(&prog, &arg_refs);
    }

    /// Drop the hover highlight / tooltip when the pointer is no longer over the bar. A modal
    /// context menu runs its own event loop, so the bar never sees the LeaveNotify of a pointer
    /// that moved off it while the menu was open: without this the last hovered part (e.g. the
    /// clock) stays highlighted until the pointer crosses the bar again.
    fn clear_stale_hover(&mut self) {
        if self.hover_part.is_none() && self.hover_task.is_none() && self.hover_tray_idx.is_none() {
            return;
        }
        let Some(p) = self.conn.query_pointer(self.root).ok().and_then(|c| c.reply().ok()) else {
            return;
        };
        if point_in_rect(self.bar_rect, p.root_x as i32, p.root_y as i32) {
            return;
        }
        self.hover_part = None;
        self.hover_task = None;
        self.hover_tray_idx = None;
        self.hover_since = None;
        self.tooltip_popup.hide(&self.conn);
        self.paint();
    }

    /// The taskbar's own windows that may hold the keyboard focus (bar and flyouts).
    fn own_focus_windows(&self) -> Vec<Window> {
        let mut v = vec![self.win];
        v.extend(
            [
                self.overflow_popup.window(),
                self.clock_popup.window(),
                self.volume_popup.window(),
                self.battery_popup.window(),
                self.drives_popup.window(),
            ]
            .into_iter()
            .flatten(),
        );
        v
    }

    /// The open click-opened flyout that owns the keyboard focus while it is shown.
    fn open_flyout_window(&self) -> Option<Window> {
        [
            (self.clock_popup.visible(), self.clock_popup.window()),
            (self.volume_popup.visible(), self.volume_popup.window()),
            (self.battery_popup.visible(), self.battery_popup.window()),
            (self.drives_popup.visible(), self.drives_popup.window()),
            (self.overflow_popup.visible(), self.overflow_popup.window()),
        ]
        .into_iter()
        .find_map(|(vis, w)| if vis { w } else { None })
    }

    fn current_input_focus(&self) -> Window {
        self.conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.focus)
            .unwrap_or(x11rb::NONE)
    }

    /// The focus window followed by its ancestors up to (without) the root.
    fn focus_ancestry(&self) -> Vec<Window> {
        let mut chain = Vec::new();
        let mut w = self.current_input_focus();
        if w == x11rb::NONE || w == FOCUS_POINTER_ROOT {
            return vec![w];
        }
        while w != x11rb::NONE && w != self.root && chain.len() < 32 {
            chain.push(w);
            w = match self.conn.query_tree(w).ok().and_then(|c| c.reply().ok()) {
                Some(t) => t.parent,
                None => break,
            };
        }
        chain
    }

    /// Give the open flyout the keyboard focus (so Escape closes it) and, when Escape or its own
    /// icon closed it, hand the focus back to the window that had it.
    fn sync_flyout_focus(&mut self) {
        let want = self.open_flyout_window();
        match (want, self.flyout_focus) {
            (Some(w), Some((cur, _))) if w == cur => {}
            (Some(w), cur) => {
                let prev = match cur {
                    Some((_, p)) => p,
                    None => self.current_input_focus(),
                };
                let _ = self
                    .conn
                    .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME);
                let _ = self.conn.flush();
                self.flyout_focus = Some((w, prev));
            }
            (None, Some((_, prev))) => {
                self.flyout_focus = None;
                if !std::mem::take(&mut self.flyout_restore_focus) {
                    return;
                }
                let ours = self.own_focus_windows();
                let back = focus_to_restore(prev, self.root, &ours);
                let _ = self
                    .conn
                    .set_input_focus(InputFocus::POINTER_ROOT, back, x11rb::CURRENT_TIME);
                let _ = self.conn.flush();
            }
            (None, None) => self.flyout_restore_focus = false,
        }
    }

    /// Close the click-opened flyouts (clock, volume, battery, drives, tray overflow).
    fn hide_click_flyouts(&mut self) {
        self.overflow_hover_since = None;
        self.overflow_popup.hide(&self.conn);
        self.clock_popup.hide(&self.conn);
        self.volume_popup.hide(&self.conn);
        self.battery_popup.hide(&self.conn);
        self.drives_popup.hide(&self.conn);
    }

    fn dismiss_popups(&mut self) {
        self.overflow_hover_since = None;
        self.tooltip_popup.hide(&self.conn);
        self.preview_popup.hide(&self.conn);
        self.overflow_popup.hide(&self.conn);
        self.clock_popup.hide(&self.conn);
        self.volume_popup.hide(&self.conn);
        self.battery_popup.hide(&self.conn);
        self.drives_popup.hide(&self.conn);
        self.lang_overlay.hide(&self.conn);
        self.preview_hide_at = None;
        self.pointer_in_preview = false;
    }

    fn open_drives_flyout(&mut self) {
        if self.cfg.autohide {
            self.autohide.reveal("flyout", true, Instant::now());
            self.sync_autohide_window(false);
        }
        let dr = self
            .layout
            .drives
            .or(self.layout.chevron)
            .unwrap_or(self.layout.tray);
        let anchor = [
            self.bar_rect[0] + dr[0],
            self.bar_rect[1] + dr[1],
            dr[2],
            dr[3],
        ];
        if self.cfg.drives_enabled {
            self.drives = scan_removable_drives();
        }
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.drives_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            self.drives.clone(),
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
            self.glass_cfg,
            self.fullscreen_active,
        );
    }

    fn merged_device_batteries(&self) -> Vec<DeviceBattery> {
        merge_device_batteries(self.device_batteries.clone(), self.bluez_batteries.clone())
    }

    fn apply_battery_refresh(&mut self, res: BatteryRefreshResult) {
        self.device_batteries = res.device_batteries;
        if let Some(bt) = res.bluez_batteries {
            self.bluez_batteries = bt;
        }
        if self.volume_popup.visible() {
            let merged = self.merged_device_batteries();
            if merged != self.volume_popup.device_batteries {
                let rows_changed =
                    merged.len().min(3) != self.volume_popup.device_batteries.len().min(3);
                self.volume_popup.set_device_batteries(merged);
                let ui_style = self.current_ui_style();
                let pal = self.current_palette();
                if rows_changed {
                    let vr = self
                        .layout
                        .volume
                        .or(self.layout.clock)
                        .unwrap_or(self.layout.peek);
                    let anchor = [
                        self.bar_rect[0] + vr[0],
                        self.bar_rect[1] + vr[1],
                        vr[2],
                        vr[3],
                    ];
                    self.volume_popup.show(
                        &self.conn,
                        self.screen_num,
                        self.depth,
                        &mut self.text_engine,
                        self.audio.level,
                        self.audio.muted,
                        anchor,
                        self.cfg.edge,
                        self.scale,
                        self.theme_mode,
                        pal.flyout_bg,
                        pal.effective_accent,
                        ui_style,
                        self.glass_cfg,
                        self.fullscreen_active,
                    );
                } else {
                    self.volume_popup.paint(
                        &self.conn,
                        self.depth,
                        &mut self.text_engine,
                        self.audio.level,
                        self.audio.muted,
                        self.scale,
                        self.theme_mode,
                        pal.flyout_bg,
                        pal.effective_accent,
                        ui_style,
                    );
                }
            }
        }
        let mut flyout_meta_changed = false;
        let mut bright_presence_changed = false;
        if let Some(prof) = res.power_profile {
            if !self.battery_popup.has_press() && prof != self.cached_power_profile {
                self.cached_power_profile = prof;
                flyout_meta_changed = true;
            }
        }
        if let Some(bright) = res.backlight_percent {
            if !self.battery_popup.dragging_bright && bright != self.cached_backlight {
                if bright.is_some() != self.cached_backlight.is_some() {
                    bright_presence_changed = true;
                }
                self.cached_backlight = bright;
                flyout_meta_changed = true;
            }
        }
        let battery_changed = res.battery != self.battery;
        let presence_changed = res.battery.is_some() != self.battery.is_some();
        self.battery = res.battery;
        if presence_changed {
            self.relayout_and_paint();
        } else if battery_changed {
            self.paint();
        }
        if self.battery_popup.visible() {
            if let Some(ref b) = self.battery.clone() {
                let need_popup_update = battery_changed
                    || flyout_meta_changed
                    || self.battery_popup.active_profile != self.cached_power_profile
                    || (!self.battery_popup.dragging_bright
                        && self.battery_popup.brightness != self.cached_backlight);
                if need_popup_update {
                    if !self.battery_popup.dragging_bright
                        && self.battery_popup.brightness.is_some() != self.cached_backlight.is_some()
                    {
                        bright_presence_changed = true;
                    }
                    let ui_style = self.current_ui_style();
                    let pal = self.current_palette();
                    if bright_presence_changed {
                        if let Some(br) = self.layout.battery {
                            let anchor = [
                                self.bar_rect[0] + br[0],
                                self.bar_rect[1] + br[1],
                                br[2],
                                br[3],
                            ];
                            self.battery_popup.show(
                                &self.conn,
                                self.screen_num,
                                self.depth,
                                &mut self.text_engine,
                                b,
                                &self.cached_power_profile,
                                self.cached_backlight,
                                anchor,
                                self.cfg.edge,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                ui_style,
                                self.glass_cfg,
                                self.fullscreen_active,
                            );
                        }
                    } else {
                        if !self.battery_popup.has_press() {
                            self.battery_popup.active_profile = self.cached_power_profile.clone();
                        }
                        if !self.battery_popup.dragging_bright {
                            self.battery_popup.brightness = self.cached_backlight;
                        }
                        self.battery_popup.paint(
                            &self.conn,
                            self.depth,
                            &mut self.text_engine,
                            b,
                            self.scale,
                            self.theme_mode,
                            pal.flyout_bg,
                            pal.effective_accent,
                            ui_style,
                        );
                    }
                }
            } else {
                self.battery_popup.hide(&self.conn);
            }
        }
    }

    fn open_battery_flyout(&mut self) {
        let Some(br) = self.layout.battery else { return };
        let Some(info) = self.battery.clone() else { return };
        let anchor = [
            self.bar_rect[0] + br[0],
            self.bar_rect[1] + br[1],
            br[2],
            br[3],
        ];
        let profile = self.cached_power_profile.clone();
        let bright = self.cached_backlight;
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.battery_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            &info,
            &profile,
            bright,
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
            self.glass_cfg,
            self.fullscreen_active,
        );
        // Refresh battery, power profile, and backlight off the X11 UI thread; the
        // self-pipe wakes `poll(2)` to repaint cleanly the millisecond it finishes.
        self.battery_refresher.trigger(false, true);
    }

    fn open_overflow_popup(&mut self, for_drag: bool) {
        let Some(cr) = self.layout.chevron else {
            return;
        };
        let anchor = [
            self.bar_rect[0] + cr[0],
            self.bar_rect[1] + cr[1],
            cr[2],
            cr[3],
        ];
        let ico_px = tray_icon_px(self.scale);
        let ov_clone = self.overflow_tray_items.clone();
        let mut slots = Vec::with_capacity(ov_clone.len());
        for it in ov_clone {
            let ic = self.resolve_sni_icon(&it, ico_px);
            slots.push((it.id, it.bus, it.path, it.title, ic));
        }
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.overflow_popup.drop_highlight = for_drag;
        self.overflow_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            slots,
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
            self.glass_cfg,
            self.fullscreen_active,
        );
    }

    fn open_clock_flyout(&mut self) {
        let Some(cr) = self.layout.clock else { return };
        let anchor = [
            self.bar_rect[0] + cr[0],
            self.bar_rect[1] + cr[1],
            cr[2],
            cr[3],
        ];
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        if self.cfg.use_solar_clock {
            let st = SolarState::now(self.solar_loc.0, self.solar_loc.1);
            self.solar_state = Some(st.clone());
            self.clock_popup.show(
                &self.conn,
                self.screen_num,
                self.depth,
                &mut self.text_engine,
                Some(&st),
                None,
                self.cfg.clock_week_start,
                anchor,
                self.cfg.edge,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
                self.glass_cfg,
                self.fullscreen_active,
            );
        } else {
            self.calendar.maybe_refresh(false);
            self.clock_popup.show(
                &self.conn,
                self.screen_num,
                self.depth,
                &mut self.text_engine,
                None,
                Some(&mut self.calendar),
                self.cfg.clock_week_start,
                anchor,
                self.cfg.edge,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
                self.glass_cfg,
                self.fullscreen_active,
            );
        }
    }

    fn paint_clock_flyout(&mut self) {
        if !self.clock_popup.visible() {
            return;
        }
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        if self.cfg.use_solar_clock {
            let st = SolarState::now(self.solar_loc.0, self.solar_loc.1);
            self.solar_state = Some(st.clone());
            self.clock_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                Some(&st),
                None,
                self.cfg.clock_week_start,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        } else {
            self.clock_popup.paint(
                &self.conn,
                self.depth,
                &mut self.text_engine,
                None,
                Some(&mut self.calendar),
                self.cfg.clock_week_start,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                ui_style,
            );
        }
    }

    fn open_calendars_dialog(&mut self) {
        self.clock_popup.hide(&self.conn);
        self.tooltip_popup.hide(&self.conn);
        if is_dryrun() {
            return;
        }
        let pal = self.current_palette();
        let conn_ref = &self.conn;
        let surf_ref = &self.surface;
        let bar_win = self.win;
        let bar_gc = self.gc;
        let bar_depth = self.depth;
        let res = show_calendars_dialog(
            conn_ref,
            self.screen_num,
            bar_win,
            &mut self.text_engine,
            self.scale,
            self.theme_mode,
            pal.effective_accent,
            &self.calendar,
            &mut || {
                let _ = surf_ref.present_rect(
                    conn_ref,
                    bar_win,
                    bar_gc,
                    bar_depth,
                    0,
                    0,
                    surf_ref.width() as i32,
                    surf_ref.height() as i32,
                );
                let _ = conn_ref.flush();
            },
        );
        if let Some(feeds) = res.saved_feeds {
            let _ = self.calendar.set_feeds(feeds);
        } else if res.sync_now {
            self.calendar.maybe_refresh(true);
        }
        self.paint();
    }

    /// Give every app row of the volume flyout the app's own icon: its window's, else the one of
    /// its desktop entry or icon name, else that of the program that started it. Without any the
    /// row shows the speaker glyph.
    fn resolve_stream_icons(&mut self) {
        let px = (20.0 * self.scale).round() as u32;
        let mut streams = std::mem::take(&mut self.volume_popup.streams);
        for st in &mut streams {
            let own_binary = !st.binary.is_empty() && !routing::is_host_binary(&st.binary);
            let names = stream_icon_names(&st.binary, &st.name, &st.icon_name);
            let window = self
                .tracked_windows
                .values()
                .find(|w| st.pid > 1 && w.pid == st.pid)
                .or_else(|| {
                    self.tracked_windows
                        .values()
                        .find(|w| own_binary && w.app_id.eq_ignore_ascii_case(&st.binary))
                })
                .map(|w| w.win);
            st.icon = window
                .and_then(|w| self.window_app_icon(w, px))
                .or_else(|| self.cached_stream_icon(&names, px))
                .or_else(|| {
                    let mut pid = st.pid;
                    for _ in 0..4 {
                        pid = wall::read_stat(pid)?.ppid;
                        let w = self.tracked_windows.values().find(|w| pid > 1 && w.pid == pid);
                        if let Some(w) = w.map(|w| w.win) {
                            return self.window_app_icon(w, px);
                        }
                    }
                    None
                });
        }
        self.volume_popup.streams = streams;
    }

    /// Same choice as the window's taskbar button: the app's icon, else the window's own.
    fn window_app_icon(&mut self, win: Window, px: u32) -> Option<IconRgba> {
        let app_id = self.tracked_windows.get(&win)?.app_id.clone();
        self.cached_exact_app_icon(&app_id, px)
            .or_else(|| self.read_window_icon(win, px))
    }

    fn cached_stream_icon(&mut self, names: &[String], px: u32) -> Option<IconRgba> {
        let key = (format!("stream:{}", names.join("\n")), px);
        if !self.app_icon_cache.contains_key(&key) {
            let loader = &mut self.icon_loader;
            let loaded = desktop_icon_in(names, &desktop_search_dirs())
                .and_then(|icon| load_app_icon_exact(loader, &icon, px))
                .or_else(|| names.iter().find_map(|n| load_app_icon_exact(loader, n, px)));
            self.app_icon_cache.insert(key.clone(), loaded);
        }
        self.app_icon_cache.get(&key).cloned().flatten()
    }

    fn repaint_volume_flyout(&mut self) {
        let pal = self.current_palette();
        self.volume_popup.paint(
            &self.conn,
            self.depth,
            &mut self.text_engine,
            self.audio.level,
            self.audio.muted,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            self.ui_style,
        );
    }

    /// Carries out what a press or release in the volume flyout asked for; `true` when the
    /// taskbar itself (its volume icon) needs a repaint.
    fn on_volume_hit(&mut self, hit: VolumeFlyoutHit) -> bool {
        self.apply_mixer_actions();
        match hit {
            VolumeFlyoutHit::ToggleMute => {
                self.audio.toggle_mute();
                self.repaint_volume_flyout();
                true
            }
            VolumeFlyoutHit::SetLevel(lvl) => {
                self.audio.set_level(lvl);
                self.repaint_volume_flyout();
                true
            }
            VolumeFlyoutHit::SwitchSink => {
                self.audio.refresh();
                self.repaint_volume_flyout();
                true
            }
            VolumeFlyoutHit::ToggleBtStereoLock => {
                let enabled = self.volume_popup.bt_stereo_lock;
                if !is_dryrun() && !paths::in_automation() && !paths::in_test() {
                    let cfg_dir = bt_stereo::default_config_dir();
                    if let Err(e) = bt_stereo::set_bt_stereo_lock_and_reload(&cfg_dir, enabled) {
                        eprintln!("nfua-taskbar: BT stereo lock: {e}");
                    }
                }
                self.repaint_volume_flyout();
                false
            }
            VolumeFlyoutHit::StreamChanged => {
                self.repaint_volume_flyout();
                false
            }
            VolumeFlyoutHit::OpenMixer => {
                self.volume_popup.hide(&self.conn);
                self.spawn_cmd("nfua-sound", &["--tab", "playback"]);
                false
            }
            VolumeFlyoutHit::None => false,
        }
    }

    fn open_volume_flyout(&mut self) {
        if self.cfg.autohide {
            self.autohide.reveal("flyout", true, Instant::now());
            self.sync_autohide_window(false);
        }
        let vr = self
            .layout
            .volume
            .or(self.layout.clock)
            .unwrap_or(self.layout.peek);
        let anchor = [
            self.bar_rect[0] + vr[0],
            self.bar_rect[1] + vr[1],
            vr[2],
            vr[3],
        ];
        let t_open = Instant::now();
        self.audio.link.set_flyout_open(true);
        self.audio.sync_from_link();
        self.show_mixer_snapshot();
        self.mixer_dirty = false;
        let t_query = t_open.elapsed();
        self.volume_popup
            .set_device_batteries(self.merged_device_batteries());
        self.battery_refresher.trigger(true, false);
        self.resolve_stream_icons();
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.volume_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            self.audio.level,
            self.audio.muted,
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
            self.glass_cfg,
            self.fullscreen_active,
        );
        if std::env::var_os("NFUA_TASKBAR_TRACE_OPEN").is_some() {
            eprintln!(
                "nfua-taskbar: volume flyout open: query {:?}, total {:?}",
                t_query,
                t_open.elapsed()
            );
        }
    }

    /// Put the link's model into the flyout, with the noise filter row and the boost limit.
    fn show_mixer_snapshot(&mut self) {
        let snap = self.audio.link.snapshot();
        self.volume_popup.set_snapshot(snap, self.audio.link.routes());
        self.volume_popup.server_down = !self.audio.link.connected();
        self.volume_popup.boost_max = self.cfg.volume_boost_max;
        let st = micfx::load(&micfx::config_dir());
        let on = [micfx::Mode::Gate, micfx::Mode::Suppression]
            .iter()
            .any(|m| snap.sources.iter().any(|s| s.name == m.source_node()));
        self.volume_popup.noise = self.volume_popup.mic.map(|_| NoiseFilterState {
            on,
            installed: micfx::installed(st.mode),
            suppression: st.mode == micfx::Mode::Suppression,
        });
    }

    /// Start the configured microphone filter (it becomes the default input once it is up), or
    /// stop the running one and give the user's microphone back. The unit commands run off the
    /// event loop; a filter whose input never shows up is stopped again.
    fn toggle_noise_filter(&mut self) {
        let Some(runner) = micfx::Runner::find(!is_dryrun()) else {
            return;
        };
        let dir = micfx::config_dir();
        let mut st = micfx::load(&dir);
        let snap = self.audio.link.snapshot().clone();
        let running: Vec<micfx::Mode> = [micfx::Mode::Gate, micfx::Mode::Suppression]
            .into_iter()
            .filter(|m| snap.sources.iter().any(|s| s.name == m.source_node()))
            .collect();
        if !running.is_empty() {
            let back = st
                .previous_source
                .clone()
                .filter(|p| snap.sources.iter().any(|s| &s.name == p));
            if let Some(prev) = back {
                self.audio.link.set_default_source(&prev);
            }
            std::thread::spawn(move || {
                if let Err(e) = runner.stop_all(&running) {
                    eprintln!("nfua-taskbar: microphone filter: {e}");
                }
            });
            return;
        }
        if !micfx::installed(st.mode) {
            return;
        }
        let mic = snap.server.default_source.clone();
        if mic.is_empty() || snap.default_source().is_none_or(|s| s.is_monitor_source()) {
            return;
        }
        let Some(sock) = self.audio.link.path().map(Path::to_path_buf) else {
            return;
        };
        st.previous_source = Some(mic.clone());
        if let Err(e) = micfx::save(&dir, &st) {
            eprintln!("nfua-taskbar: microphone filter: {e}");
            return;
        }
        std::thread::spawn(move || {
            let res = nfua_common_rs::pulse::Client::connect(&sock, "nfua-taskbar", "io.github.nfuaos.taskbar")
                .map_err(|e| e.to_string())
                .and_then(|mut c| {
                    runner.start_ready(&dir, &st, &mic, &mut c, micfx::READY_TRIES, micfx::READY_PAUSE)
                });
            if let Err(e) = res {
                eprintln!("nfua-taskbar: microphone filter: {e}");
            }
        });
    }

    /// Carry out what the volume flyout asked of the sound server.
    fn apply_mixer_actions(&mut self) {
        for act in self.volume_popup.take_actions() {
            let link = &mut self.audio.link;
            match act {
                MixerAction::StreamVolume(i, pct, unmute) => link.set_stream(i, pct, unmute),
                MixerAction::StreamMute(i, m) => link.set_stream_mute(i, m),
                MixerAction::Route { key, sink } => link.route_app(&key, sink.as_deref()),
                MixerAction::DefaultSink(n) => link.set_default_sink(&n),
                MixerAction::MoveStream(i, n) => link.move_stream(i, &n),
                MixerAction::DefaultSource(n) => link.set_default_source(&n),
                MixerAction::MicVolume(pct, unmute) => link.set_mic(pct, unmute),
                MixerAction::MicMute(m) => link.set_mic_mute(m),
                MixerAction::RecVolume(i, pct, unmute) => link.set_rec(i, pct, unmute),
                MixerAction::RecMute(i, m) => link.set_rec_mute(i, m),
                MixerAction::MoveRec(i, n) => link.move_rec(i, &n),
                MixerAction::ToggleNoiseFilter => self.toggle_noise_filter(),
            }
        }
    }

    /// React to what the sound server reported: tray icon, start-logo microphone state and the
    /// open flyout (once no drag, menu or volume request is pending, so a thumb never jumps).
    fn on_audio_changes(&mut self, ch: audio_link::Changes) {
        self.apply_mixer_actions();
        let visible = self.volume_popup.visible();
        self.audio.link.set_flyout_open(visible);
        let mut repaint_bar = false;
        if (ch.master || ch.link) && self.audio.sync_from_link() {
            repaint_bar = true;
        }
        if ch.mic || ch.link {
            repaint_bar = true;
        }
        if visible && (ch.mixer || ch.master || ch.link) {
            self.mixer_dirty = true;
        }
        if self.mixer_dirty && visible && !self.volume_popup.busy() && self.audio.link.settled() {
            self.mixer_dirty = false;
            self.show_mixer_snapshot();
            self.resolve_stream_icons();
            self.repaint_volume_flyout();
        } else if visible && (ch.master || ch.link) {
            self.repaint_volume_flyout();
        }
        if repaint_bar {
            self.paint();
        }
    }

    fn open_winx_menu(&mut self, rx: i32, ry: i32) {
        self.dismiss_popups();
        let items = build_winx_menu();
        let light = self.theme_mode == ThemeMode::Light;
        let Some(ref mut eng) = self.text_engine else { return };
        let conn = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let surf = &mut self.surface;
        let mut repaint = || {
            let _ = surf.present_rect(
                conn,
                win,
                gc,
                depth,
                0,
                0,
                surf.width() as i32,
                surf.height() as i32,
            );
            let _ = conn.flush();
        };
        let chosen = context_menu::show_context_menu_with_expose(
            conn,
            self.screen_num,
            eng,
            &mut self.icon_loader,
            &items,
            rx,
            ry,
            self.scale,
            None,
            Some(light),
            Some(&mut repaint),
        );
        // The menu's own event loop swallowed the bar's LeaveNotify.
        self.clear_stale_hover();
        if let Some(act) = chosen {
            self.dispatch_menu_action(&act, None);
        }
    }

    fn dispatch_menu_action(&mut self, act: &str, task_idx: Option<usize>) {
        match act {
            "search_hidden" => {
                let _ = write_nested_config(&config_path(), "search.mode", json!("hidden"));
                self.reload_config_and_theme();
            }
            "search_icon" => {
                let _ = write_nested_config(&config_path(), "search.mode", json!("icon"));
                self.reload_config_and_theme();
            }
            "search_box" => {
                let _ = write_nested_config(&config_path(), "search.mode", json!("box"));
                self.reload_config_and_theme();
            }
            "toggle_taskview" => {
                let _ = write_nested_config(
                    &config_path(),
                    "taskview.shown",
                    json!(!self.cfg.taskview_shown),
                );
                self.reload_config_and_theme();
            }
            "toggle_locked" => {
                let _ = write_nested_config(&config_path(), "locked", json!(!self.cfg.locked));
                self.reload_config_and_theme();
            }
            "size_small" => {
                let _ = write_nested_config(&config_path(), "size", json!("small"));
                let _ = write_nested_config(&config_path(), "small_buttons", json!(true));
                let _ = write_nested_config(&config_path(), "height", json!("auto"));
                self.reload_config_and_theme();
            }
            "size_normal" => {
                let _ = write_nested_config(&config_path(), "size", json!("normal"));
                let _ = write_nested_config(&config_path(), "small_buttons", json!(false));
                let _ = write_nested_config(&config_path(), "height", json!("auto"));
                self.reload_config_and_theme();
            }
            "size_large" => {
                let _ = write_nested_config(&config_path(), "size", json!("large"));
                let _ = write_nested_config(&config_path(), "small_buttons", json!(false));
                let _ = write_nested_config(&config_path(), "height", json!("auto"));
                self.reload_config_and_theme();
            }
            "style_classic" => {
                let _ = write_nested_config(&config_path(), "style", json!("classic"));
                self.reload_config_and_theme();
            }
            "style_modern" => {
                let _ = write_nested_config(&config_path(), "style", json!("modern"));
                self.reload_config_and_theme();
            }
            "align_left" => {
                let _ = write_nested_config(&config_path(), "alignment", json!("left"));
                self.reload_config_and_theme();
            }
            "align_center" => {
                let _ = write_nested_config(&config_path(), "alignment", json!("center"));
                self.reload_config_and_theme();
            }
            "ind_classic" => {
                let _ = write_nested_config(&config_path(), "tasks.indicator", json!("classic"));
                self.reload_config_and_theme();
            }
            "ind_modern" => {
                let _ = write_nested_config(&config_path(), "tasks.indicator", json!("modern"));
                self.reload_config_and_theme();
            }
            "sys_clock" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.clock",
                    json!(!self.cfg.show_clock),
                );
                self.reload_config_and_theme();
            }
            "sys_volume" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.volume",
                    json!(!self.cfg.show_volume),
                );
                self.reload_config_and_theme();
            }
            "sys_network" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.network",
                    json!(!self.cfg.show_network),
                );
                self.reload_config_and_theme();
            }
            "sys_layout" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.layout",
                    json!(!self.cfg.show_layout),
                );
                self.reload_config_and_theme();
            }
            "sys_ac" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.actioncenter",
                    json!(!self.cfg.show_actioncenter),
                );
                self.reload_config_and_theme();
            }
            "sys_battery" => {
                let _ = write_nested_config(
                    &config_path(),
                    "system_icons.battery",
                    json!(!self.cfg.show_battery),
                );
                self.reload_config_and_theme();
            }
            "bat_power_options" => self.spawn_cmd("nfua-power", &[]),
            "bat_settings" => self.spawn_cmd("nfua-settings", &["--page", "batterysaver"]),
            "bat_toggle_percent" => {
                let _ = write_nested_config(
                    &config_path(),
                    "battery.show_percent",
                    json!(!self.cfg.battery_show_percent),
                );
                self.reload_config_and_theme();
            }
            // Clock context menu actions
            "clock_mode_solar" => {
                let next = switched_clock_items(&self.cfg.items, "solarclock");
                let _ = write_nested_config(&config_path(), "items", json!(next));
                self.reload_config_and_theme();
            }
            "clock_mode_system" => {
                let next = switched_clock_items(&self.cfg.items, "clock");
                let _ = write_nested_config(&config_path(), "items", json!(next));
                self.reload_config_and_theme();
            }
            "clock_toggle_seconds" => {
                let _ = write_nested_config(
                    &config_path(),
                    "clock.seconds",
                    json!(!self.cfg.clock_seconds),
                );
                self.reload_config_and_theme();
            }
            "clock_adjust_datetime" => self.spawn_cmd("nfua-settings", &["--page", "dateandtime"]),
            "clock_open_app" => self.spawn_cmd("nfua-clock", &[]),
            "clock_calendars" => self.open_calendars_dialog(),
            "clock_refresh_calendars" => self.calendar.maybe_refresh(true),
            // Action Center context menu actions
            "ac_open" => self.spawn_cmd("nfua-actioncenter", &["--show"]),
            "ac_toggle_dnd" => self.spawn_cmd("nfua-actioncenter", &["--toggle-dnd"]),
            "ac_settings" => self.spawn_cmd("nfua-settings", &["--page", "notifications"]),
            "arrange_cascade" => self.arrange_windows(ArrangeKind::Cascade),
            "arrange_stacked" => self.arrange_windows(ArrangeKind::Stacked),
            "arrange_side" => self.arrange_windows(ArrangeKind::SideBySide),
            "arrange_undo" => self.undo_arrange(),
            "desktop" => self.toggle_show_desktop(),
            "pin" => {
                if let Some(idx) = task_idx {
                    if let Some(id) = self.buttons.get(idx).map(|b| b.id.clone()) {
                        let canon = canonical_pin_id(&id);
                        if !self.cfg.pinned.iter().any(|p| canonical_pin_id(p) == canon) {
                            self.cfg.pinned.push(id);
                            let order: Vec<String> =
                                self.buttons.iter().map(|b| b.id.clone()).collect();
                            self.cfg.pinned = extract_pinned_order(&order, &self.cfg.pinned);
                            self.last_pinned_canon =
                                self.cfg.pinned.iter().map(|s| canonical_pin_id(s)).collect();
                            let _ = write_nested_config(
                                &config_path(),
                                "tasks.pinned",
                                json!(self.cfg.pinned),
                            );
                            self.refresh_windows(false);
                            self.relayout_and_paint();
                        }
                    }
                }
            }
            "unpin" => {
                if let Some(idx) = task_idx {
                    if let Some(id) = self.buttons.get(idx).map(|b| b.id.clone()) {
                        let canon = canonical_pin_id(&id);
                        self.cfg.pinned.retain(|p| canonical_pin_id(p) != canon);
                        self.last_pinned_canon =
                            self.cfg.pinned.iter().map(|s| canonical_pin_id(s)).collect();
                        let _ = write_nested_config(
                            &config_path(),
                            "tasks.pinned",
                            json!(self.cfg.pinned),
                        );
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                    }
                }
            }
            "new_window" => {
                if let Some(idx) = task_idx {
                    if let Some(id) = self.buttons.get(idx).map(|b| b.id.clone()) {
                        self.launch_app_id(&id);
                    }
                }
            }
            "close_win" => {
                if let Some(idx) = task_idx {
                    if let Some(btn) = self.buttons.get(idx) {
                        for tw in &btn.windows {
                            self.close_window(tw.win);
                        }
                    }
                }
            }
            "end_task" => {
                if !is_dryrun() {
                    if let Some(idx) = task_idx {
                        if let Some(btn) = self.buttons.get(idx).cloned() {
                            // Strictly resolve kernel-verified PIDs via XResQueryClientIds before
                            // ever calling libc::kill(); fall back to X11 kill_client(win) only
                            // when no verified XRes PID is available.
                            let mut verified: Vec<(u32, u64)> = Vec::new();
                            for tw in &btn.windows {
                                if let Some(xpid) = self.read_window_xres_pid(tw.win) {
                                    if wall::is_protected_pid(xpid) {
                                        continue;
                                    }
                                    let _ = self.conn.kill_client(tw.win);
                                    if let Some(st) = wall::read_stat(xpid) {
                                        if st.starttime != 0
                                            && !verified.iter().any(|&(p, _)| p == xpid)
                                        {
                                            verified.push((xpid, st.starttime));
                                        }
                                    }
                                } else {
                                    // Unverified (_NET_WM_PID-only): close X11 connection only.
                                    let _ = self.conn.kill_client(tw.win);
                                }
                            }
                            let _ = self.conn.flush();
                            for (pid, starttime) in verified {
                                if wall::is_protected_pid(pid)
                                    || !wall::is_pid_alive(pid, Some(starttime))
                                {
                                    continue;
                                }
                                unsafe {
                                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                                }
                                let _ = std::thread::spawn(move || {
                                    std::thread::sleep(Duration::from_millis(350));
                                    if !wall::is_protected_pid(pid)
                                        && wall::is_pid_alive(pid, Some(starttime))
                                    {
                                        unsafe {
                                            libc::kill(pid as libc::pid_t, libc::SIGKILL);
                                        }
                                    }
                                });
                            }
                            self.refresh_windows(false);
                            self.relayout_and_paint();
                        }
                    }
                }
            }
            "bring_back" => {
                if let Some(idx) = task_idx {
                    if let Some(we) = self.buttons.get(idx).and_then(|b| b.wall_entry.clone()) {
                        let res = self.bring_wall_entry_back(we.xid, we.pid);
                        self.last_wall_action = Some(res);
                    }
                }
            }
            "dismiss_wall" => {
                if let Some(idx) = task_idx {
                    if let Some(xid) = self
                        .buttons
                        .get(idx)
                        .and_then(|b| b.wall_entry.as_ref().map(|w| w.xid))
                    {
                        if let Some(res) = wall::dismiss_wall_entry(
                            &mut self.wall_entries,
                            &mut self.window_order,
                            xid,
                        ) {
                            self.last_wall_action = Some(res);
                        }
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                    }
                }
            }
            "force_close" => {
                if let Some(idx) = task_idx {
                    if let Some(xid) = self
                        .buttons
                        .get(idx)
                        .and_then(|b| b.wall_entry.as_ref().map(|w| w.xid))
                    {
                        if let Some(we) = self.wall_entries.get_mut(&xid) {
                            let res = wall::force_close_entry(we);
                            self.last_wall_action = Some(res);
                        }
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                    }
                }
            }
            // Win+X & System App Launchers
            "apps_features" => self.spawn_cmd("nfua-programs", &[]),
            "power_options" => self.spawn_cmd("nfua-power", &[]),
            "event_viewer" => self.spawn_cmd("nfua-eventviewer", &[]),
            "system" => self.spawn_cmd("nfua-settings", &["--system"]),
            "device_mgr" => self.spawn_cmd("nfua-devmgr", &[]),
            "network_conn" => self.spawn_cmd("nfua-network", &[]),
            "disk_mgmt" => self.spawn_cmd("nfua-diskmgmt", &[]),
            "comp_mgmt" => self.spawn_cmd("nfua-compmgmt", &[]),
            "terminal" => self.spawn_cmd("nfua-terminal", &[]),
            "terminal_admin" => self.spawn_cmd(
                "xfce4-terminal",
                &["--title", "Terminal (Admin)", "-x", "sudo", "-i"],
            ),
            "task_mgr" => self.spawn_cmd("nfua-taskmgr", &["--show"]),
            "personalize" => self.spawn_cmd("nfua-desktop", &["--personalize"]),
            "settings" => self.spawn_cmd("nfua-settings", &[]),
            "start_settings" => self.spawn_cmd("nfua-settings", &["--page", "start"]),
            "taskbar_settings" => self.spawn_cmd("nfua-settings", &["--page", "taskbar"]),
            "tray_settings" => {
                if command_on_path("nfua-tray") {
                    self.spawn_cmd("nfua-tray", &[]);
                } else {
                    self.spawn_cmd("nfua-settings", &["--page", "taskbar"]);
                }
            }
            "explorer" => self.launch_app_id("nfua-explorer"),
            "search" => self.spawn_cmd("nfua-search", &[]),
            "run" => self.spawn_cmd("nfua-run", &[]),
            "sign_out" => self.leave_session(Leave::Logout),
            "lock" => self.spawn_cmd("nfua-lockscreen", &["--lock"]),
            "restart" => self.leave_session(Leave::Reboot),
            "shutdown" => self.leave_session(Leave::Poweroff),
            // Volume menu
            "vol_mixer" => {
                self.dismiss_popups();
                self.open_volume_flyout();
                self.paint();
            }
            "vol_playback" => self.spawn_cmd("nfua-sound", &["--tab", "playback"]),
            "vol_settings" => self.spawn_cmd("nfua-settings", &["--page", "sound"]),
            "vol_sounds" => self.spawn_cmd("nfua-sound", &["--tab", "sounds"]),
            "vol_recording" => self.spawn_cmd("nfua-sound", &["--tab", "recording"]),
            "vol_mute" => {
                self.audio.toggle_mute();
                self.paint();
            }
            other => {
                if let Some(idx_s) = other.strip_prefix("jump_action:") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(act) = self.last_jump_actions.get(idx).cloned() {
                            if let Some((prog, args)) = parse_desktop_exec(&act.exec) {
                                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                                self.spawn_cmd(&prog, &refs);
                            }
                        }
                    }
                } else if let Some(idx_s) = other.strip_prefix("jump_recent:") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(rf) = self.last_jump_recent.get(idx).cloned() {
                            let app_id = self.last_jump_app_id.clone();
                            let (prog, mut args) = resolve_app_command(&app_id);
                            args.push(rf.path);
                            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                            self.spawn_cmd(&prog, &refs);
                        }
                    }
                }
            }
        }
    }

    fn sni_menu_info(&self, bus: &str, path: &str) -> (Option<String>, bool) {
        self.sni_items
            .iter()
            .find(|it| it.bus == bus && it.path == path)
            .map(|it| (it.menu_path.clone(), it.item_is_menu))
            .unwrap_or((None, false))
    }

    fn show_sni_dbus_menu(&mut self, bus: &str, menu_path: &str, rx: i32, ry: i32) -> bool {
        let Ok(raw_items) = fetch_dbus_menu(bus, menu_path) else {
            return false;
        };
        let items = dbus_menu_to_items(&raw_items);
        if items.is_empty() {
            return false;
        }
        let light = self.theme_mode == ThemeMode::Light;
        let Some(ref mut eng) = self.text_engine else {
            return false;
        };
        let conn = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let surf = &mut self.surface;
        let mut repaint = || {
            let _ = surf.present_rect(
                conn,
                win,
                gc,
                depth,
                0,
                0,
                surf.width() as i32,
                surf.height() as i32,
            );
            let _ = conn.flush();
        };
        let chosen = context_menu::show_context_menu_with_expose(
            conn,
            self.screen_num,
            eng,
            &mut self.icon_loader,
            &items,
            rx,
            ry,
            self.scale,
            None,
            Some(light),
            Some(&mut repaint),
        );
        // The menu's own event loop swallowed the bar's LeaveNotify.
        self.clear_stale_hover();
        if let Some(act) = chosen {
            if let Some(id_str) = act.strip_prefix("dbusmenu:") {
                if let Ok(id) = id_str.parse::<i32>() {
                    self.sni.activate_dbus_menu_item(bus, menu_path, id);
                }
            }
        }
        true
    }

    fn open_sni_context_menu(
        &mut self,
        bus: &str,
        path: &str,
        menu_path: Option<&str>,
        rx: i32,
        ry: i32,
    ) {
        self.dismiss_popups();
        let _ = self.conn.flush();
        if let Some(mp) = menu_path {
            if self.show_sni_dbus_menu(bus, mp, rx, ry) {
                return;
            }
        }
        self.sni.send_command(SniCommand::ContextMenu {
            bus: bus.to_string(),
            path: path.to_string(),
            x: rx,
            y: ry,
        });
    }

    fn handle_sni_left_click(
        &mut self,
        bus: &str,
        path: &str,
        menu_path: Option<&str>,
        item_is_menu: bool,
        rx: i32,
        ry: i32,
    ) {
        self.dismiss_popups();
        let _ = self.conn.flush();
        let is_ayatana = path.starts_with("/org/ayatana/");
        if let Some(mp) = menu_path {
            if item_is_menu || is_ayatana {
                if self.show_sni_dbus_menu(bus, mp, rx, ry) {
                    return;
                }
            } else {
                match try_sni_activate(bus, path, rx, ry) {
                    ActivateResult::Ok | ActivateResult::TimedOut => return,
                    ActivateResult::Unsupported(_) => {
                        let _ = self.show_sni_dbus_menu(bus, mp, rx, ry);
                        return;
                    }
                }
            }
        }
        self.sni.send_command(SniCommand::Activate {
            bus: bus.to_string(),
            path: path.to_string(),
            x: rx,
            y: ry,
        });
    }

    fn handle_right_click(&mut self, mx: i32, my: i32, rx: i32, ry: i32) {
        if self.task_drag.as_ref().is_some_and(|d| d.active) {
            return;
        }
        self.dismiss_popups();
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];

        if hit(self.layout.start) {
            let anchor_y = if self.cfg.edge == BarEdge::Bottom {
                (self.bar_rect[1] - 4).max(2)
            } else {
                ry
            };
            self.open_winx_menu(self.bar_rect[0] + self.layout.start[0], anchor_y);
            return;
        }

        // Right-click on SNI tray icon -> native com.canonical.dbusmenu (fallback: ContextMenu)
        let hit_tray = self
            .bar_tray_items
            .iter()
            .zip(self.layout.tray_icon_rects.iter())
            .find(|(_, rect)| hit(**rect))
            .map(|(item, _)| (item.bus.clone(), item.path.clone(), item.menu_path.clone()));
        if let Some((bus, path, menu_path)) = hit_tray {
            self.open_sni_context_menu(&bus, &path, menu_path.as_deref(), rx, ry);
            return;
        }

        if let Some(dr) = self.layout.drives {
            if hit(dr) {
                self.open_drives_flyout();
                self.paint();
                return;
            }
        }

        if let Some(lr) = self.layout.layout_ind {
            if hit(lr) {
                self.dismiss_popups();
                self.spawn_cmd("nfua-settings", &["--page", "keyboard-layouts"]);
                return;
            }
        }

        let undo_lbl = self.last_arrange.as_ref().map(|a| a.kind.undo_label());
        let (items, task_idx) = if let Some(idx) =
            self.layout.task_rects.iter().position(|r| hit(*r))
        {
            if let Some(btn) = self.buttons.get(idx).cloned() {
                let jinfo = load_desktop_jump_info(&btn.id);
                let recent = recent_files_for_app(&btn.id, &jinfo, 6);
                let menu_items = build_task_button_menu_with_jump(&btn, &jinfo.actions, &recent);
                self.last_jump_actions = jinfo.actions;
                self.last_jump_recent = recent;
                self.last_jump_app_id = btn.id;
                (menu_items, Some(idx))
            } else {
                return;
            }
        } else if self.layout.clock.map(hit).unwrap_or(false) {
            (build_clock_menu(&self.cfg), None)
        } else if self.layout.actioncenter.map(hit).unwrap_or(false) {
            (build_actioncenter_menu(read_actioncenter_dnd()), None)
        } else if self.layout.battery.map(hit).unwrap_or(false) {
            (build_battery_menu(&self.cfg), None)
        } else if self.layout.volume.map(hit).unwrap_or(false) {
            (build_volume_menu(self.audio.muted), None)
        } else if self.layout.chevron.map(hit).unwrap_or(false) {
            (
                vec![MenuItem::action(
                    "tray_settings",
                    i18n::tr("Customize notification area icons..."),
                )],
                None,
            )
        } else {
            (
                build_taskbar_empty_menu_with_undo(
                    &self.cfg,
                    self.is_showing_desktop(),
                    self.battery.is_some(),
                    undo_lbl,
                ),
                None,
            )
        };

        let light = self.theme_mode == ThemeMode::Light;
        let Some(ref mut eng) = self.text_engine else { return };
        let conn = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let surf = &mut self.surface;
        let mut repaint = || {
            let _ = surf.present_rect(
                conn,
                win,
                gc,
                depth,
                0,
                0,
                surf.width() as i32,
                surf.height() as i32,
            );
            let _ = conn.flush();
        };
        let chosen = context_menu::show_context_menu_with_expose(
            conn,
            self.screen_num,
            eng,
            &mut self.icon_loader,
            &items,
            rx,
            ry,
            self.scale,
            None,
            Some(light),
            Some(&mut repaint),
        );
        // The menu's own event loop swallowed the bar's LeaveNotify.
        self.clear_stale_hover();
        if let Some(act) = chosen {
            self.dispatch_menu_action(&act, task_idx);
        }
    }

    fn bar_static_part_at(&self, mx: i32, my: i32) -> Option<&'static str> {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        if hit(self.layout.start) {
            return Some("start");
        }
        if self.layout.search.is_some_and(hit) {
            return Some("search");
        }
        if self.layout.taskview.is_some_and(hit) {
            return Some("taskview");
        }
        if self.layout.chevron.is_some_and(hit) {
            return Some("chevron");
        }
        if self.layout.drives.is_some_and(hit) {
            return Some("drives");
        }
        if self.layout.battery.is_some_and(hit) {
            return Some("battery");
        }
        if self.layout.network.is_some_and(hit) {
            return Some("network");
        }
        if self.layout.volume.is_some_and(hit) {
            return Some("volume");
        }
        if self.layout.layout_ind.is_some_and(hit) {
            return Some("layout");
        }
        if self.layout.clock.is_some_and(hit) {
            return Some("clock");
        }
        if self.layout.actioncenter.is_some_and(hit) {
            return Some("actioncenter");
        }
        if hit(self.layout.peek) {
            return Some("peek");
        }
        None
    }

    fn is_on_inner_resize_edge(&self, mx: i32, my: i32) -> bool {
        if self.cfg.locked {
            return false;
        }
        let handle = (6.0 * self.scale).round().max(6.0) as i32;
        match self.cfg.edge {
            BarEdge::Bottom => my >= 0 && my < handle,
            BarEdge::Top => my >= self.bar_rect[3] - handle && my < self.bar_rect[3],
            BarEdge::Left => mx >= self.bar_rect[2] - handle && mx < self.bar_rect[2],
            BarEdge::Right => mx >= 0 && mx < handle,
        }
    }

    fn handle_click(&mut self, mx: i32, my: i32, rx: i32, ry: i32, button: u8) {
        self.tooltip_popup.hide(&self.conn);
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];

        // 1. Unlocked inner-edge drag-resize (highest priority on inner 4px border!)
        if button == 1 && self.is_on_inner_resize_edge(mx, my) {
            self.dismiss_popups();
            self.bar_drag = Some(BarDragState {
                kind: BarDragKind::Resize,
                start_root: (rx, ry),
                from_edge: self.cfg.edge,
                from_rows: self.cfg.rows,
                from_vwidth: self.cfg.vertical_width,
                active: true,
                live_edge: self.cfg.edge,
                live_rows: self.cfg.rows,
                live_vwidth: self.cfg.vertical_width,
            });
            return;
        }

        if hit(self.layout.start) && button == 1 {
            self.dismiss_popups();
            self.spawn_cmd("nfua-startmenu", &[]);
            return;
        }
        if hit(self.layout.start) && button == 2 {
            if let Some(tab) = self.clock_snapshot.middle_click_tab(
                self.cfg.logo_effects && self.logo_clock_cfg.enabled,
                wall_secs_now(),
            ) {
                self.dismiss_popups();
                self.spawn_cmd("nfua-clock", &["--tab", tab]);
                return;
            }
        }
        if let Some(sr) = self.layout.search {
            if hit(sr) && button == 1 {
                self.dismiss_popups();
                if self.cfg.search_mode == SearchMode::Box
                    && !self.cfg.edge.is_vertical()
                    && sr[2] > sr[3]
                {
                    let [px, py, pw, ph] = self.search_pill_root_rect(sr);
                    let arg = format!("{px},{py},{pw},{ph}");
                    self.open_search_pill(&arg);
                } else {
                    self.spawn_cmd("nfua-search", &[]);
                }
                return;
            }
        }
        if let Some(tr) = self.layout.taskview {
            if hit(tr) && button == 1 {
                self.dismiss_popups();
                self.spawn_cmd("nfua-alttab", &["--taskview"]);
                return;
            }
        }
        if let Some(cr) = self.layout.chevron {
            if hit(cr) && button == 1 {
                if self.overflow_popup.visible() {
                    self.flyout_restore_focus = true; // its own icon toggled it shut
                    self.overflow_hover_since = None;
                    self.tooltip_popup.hide(&self.conn);
                    self.overflow_popup.hide(&self.conn);
                } else {
                    self.dismiss_popups();
                    self.open_overflow_popup(false);
                }
                self.paint();
                return;
            }
        }

        // Tray icon press: button 1 initiates potential drag-to-hide/reorder (commits click on release!)
        let hit_tray = self
            .bar_tray_items
            .iter()
            .zip(self.layout.tray_icon_rects.iter())
            .find(|(_, rect)| hit(**rect))
            .map(|(item, _)| (item.id.clone(), item.bus.clone(), item.path.clone()));
        if let Some((id, bus, path)) = hit_tray {
            if button == 1 {
                self.tray_drag = Some(TrayDragState {
                    id,
                    bus,
                    path,
                    from_bar: true,
                    start_root: (rx, ry),
                    active: false,
                    over_overflow: false,
                    drop_bar_idx: None,
                    drop_overflow_idx: None,
                });
                return;
            } else if button == 2 {
                self.sni_middle_press = Some(SniMiddlePress {
                    bus,
                    path,
                    from_bar: true,
                });
                return;
            }
        }

        if let Some(dr) = self.layout.drives {
            if hit(dr) && button == 1 {
                if self.drives_popup.visible() {
                    self.flyout_restore_focus = true; // its own icon toggled it shut
                    self.drives_popup.hide(&self.conn);
                } else {
                    self.dismiss_popups();
                    self.open_drives_flyout();
                }
                self.paint();
                return;
            }
        }

        if let Some(br) = self.layout.battery {
            if hit(br) && button == 1 {
                if self.battery_popup.visible() {
                    self.flyout_restore_focus = true; // its own icon toggled it shut
                    self.battery_popup.hide(&self.conn);
                } else {
                    self.dismiss_popups();
                    self.open_battery_flyout();
                }
                self.paint();
                return;
            }
        }
        if let Some(nr) = self.layout.network {
            if hit(nr) && button == 1 {
                self.dismiss_popups();
                if command_on_path("nfua-network-agent") {
                    self.spawn_cmd("nfua-network-agent", &["--toggle"]);
                } else {
                    self.spawn_cmd("nfua-network", &[]);
                }
                return;
            }
        }
        if let Some(vr) = self.layout.volume {
            if hit(vr) {
                if button == 2 {
                    self.dismiss_popups();
                    self.audio.toggle_mute();
                    self.paint();
                } else if button == 1 {
                    if self.volume_popup.visible() {
                        self.flyout_restore_focus = true; // its own icon toggled it shut
                        self.volume_popup.hide(&self.conn);
                    } else {
                        self.dismiss_popups();
                        self.open_volume_flyout();
                    }
                    self.paint();
                }
                return;
            }
        }
        if let Some(lr) = self.layout.layout_ind {
            if hit(lr) && (button == 1 || button == 2) {
                self.dismiss_popups();
                self.cycle_layout(1);
                return;
            }
        }
        if let Some(cr) = self.layout.clock {
            if hit(cr) && button == 1 {
                if self.clock_popup.visible() {
                    self.flyout_restore_focus = true; // its own icon toggled it shut
                    self.clock_popup.hide(&self.conn);
                } else {
                    self.dismiss_popups();
                    self.open_clock_flyout();
                }
                self.paint();
                return;
            }
        }
        if let Some(ar) = self.layout.actioncenter {
            if hit(ar) && button == 1 {
                self.dismiss_popups();
                if self.sni.has_bus() {
                    self.sni.send_command(SniCommand::ToggleActionCenter);
                } else {
                    self.spawn_cmd("nfua-actioncenter", &[]);
                }
                return;
            }
        }
        if hit(self.layout.peek) && button == 1 {
            self.dismiss_popups();
            self.toggle_show_desktop();
            return;
        }

        let rects = self.layout.task_rects.clone();
        for (idx, rect) in rects.iter().enumerate() {
            if hit(*rect) {
                let Some(btn) = self.buttons.get(idx).cloned() else { return };
                if button == 2 {
                    // Arm middle-click on press; commit close/launch on matching ButtonRelease!
                    self.task_middle_press = Some(btn.id);
                    return;
                }
                if button != 1 {
                    return;
                }
                // Record drag candidate on press; a plain click without crossing the drag
                // threshold activates/minimizes/launches normally on ButtonRelease.
                self.hover_since = None;
                // A task button never shares the screen with an open clock / volume / tray
                // flyout (the preview list would stack on top of it).
                self.hide_click_flyouts();
                if self.preview_popup.visible() && self.preview_popup.group_id != btn.id {
                    self.preview_popup.hide(&self.conn);
                }
                let origin_order: Vec<String> =
                    self.buttons.iter().map(|b| b.id.clone()).collect();
                self.task_drag = Some(TaskDragState {
                    id: btn.id,
                    origin_idx: idx,
                    origin_order,
                    current_idx: idx,
                    start_root: (rx, ry),
                    cur_root: (rx, ry),
                    grab_offset: (mx - rect[0], my - rect[1]),
                    visual_pos: (rect[0], rect[1]),
                    active: false,
                    pulled_off: false,
                });
                return;
            }
        }

        // Empty bar area: if unlocked and button 1 -> begin 4-edge drag-move!
        self.dismiss_popups();
        if button == 1 && !self.cfg.locked {
            self.bar_drag = Some(BarDragState {
                kind: BarDragKind::Move,
                start_root: (rx, ry),
                from_edge: self.cfg.edge,
                from_rows: self.cfg.rows,
                from_vwidth: self.cfg.vertical_width,
                active: false,
                live_edge: self.cfg.edge,
                live_rows: self.cfg.rows,
                live_vwidth: self.cfg.vertical_width,
            });
        }
    }

    fn handle_bar_drag_motion(&mut self, rx: i32, ry: i32) {
        let Some(ref mut d) = self.bar_drag else {
            return;
        };
        let threshold = (8.0 * self.scale).round() as i32;
        if !d.active {
            if (rx - d.start_root.0).abs() + (ry - d.start_root.1).abs() < threshold {
                return;
            }
            d.active = true;
        }
        let mon = self.mon_rect;
        match d.kind {
            BarDragKind::Move => {
                let edge = nearest_edge(rx, ry, mon);
                if edge != d.live_edge {
                    d.live_edge = edge;
                    self.cfg.edge = edge;
                    self.cfg.rows = if edge.is_vertical() { 1 } else { d.from_rows };
                    self.relocate_bar_window(false);
                    self.relayout_and_paint();
                }
            }
            BarDragKind::Resize => {
                let [mx, my, mw, mh] = mon;
                let dist_px = match d.from_edge {
                    BarEdge::Bottom => my + mh - ry,
                    BarEdge::Top => ry - my,
                    BarEdge::Left => rx - mx,
                    BarEdge::Right => mx + mw - rx,
                };
                let dist_lpx = (dist_px as f32 / self.scale).round() as i32;
                if d.from_edge.is_vertical() {
                    let max_w = ((mw as f32 / self.scale / 2.0) as i32).clamp(60, 960);
                    let vw = dist_lpx.clamp(60, max_w);
                    if vw != d.live_vwidth {
                        d.live_vwidth = vw;
                        self.cfg.vertical_width = vw;
                        self.relocate_bar_window(false);
                        self.relayout_and_paint();
                    }
                } else {
                    let row_h = self.cfg.height_logical.max(24);
                    let max_r = ((mh as f32 / self.scale / 2.0) as i32 / row_h).clamp(1, 4);
                    let rows = ((dist_lpx as f32 / row_h as f32).round() as i32).clamp(1, max_r);
                    if rows != d.live_rows {
                        d.live_rows = rows;
                        self.cfg.rows = rows;
                        self.relocate_bar_window(false);
                        self.relayout_and_paint();
                    }
                }
            }
        }
    }

    fn finish_bar_drag(&mut self, keep: bool) {
        let Some(d) = self.bar_drag.take() else {
            return;
        };
        if !d.active {
            return;
        }
        if keep {
            match d.kind {
                BarDragKind::Move if d.live_edge != d.from_edge => {
                    let _ = write_nested_config(
                        &config_path(),
                        "edge",
                        json!(d.live_edge.as_str()),
                    );
                    self.reload_config_and_theme();
                    return;
                }
                BarDragKind::Resize => {
                    if d.from_edge.is_vertical() && d.live_vwidth != d.from_vwidth {
                        let _ = write_nested_config(
                            &config_path(),
                            "vertical_width",
                            json!(d.live_vwidth),
                        );
                        self.reload_config_and_theme();
                        return;
                    } else if !d.from_edge.is_vertical() && d.live_rows != d.from_rows {
                        let _ = write_nested_config(&config_path(), "rows", json!(d.live_rows));
                        self.reload_config_and_theme();
                        return;
                    }
                }
                _ => {}
            }
        }
        // Cancel / unchanged: restore original edge/size
        self.cfg.edge = d.from_edge;
        self.cfg.rows = d.from_rows;
        self.cfg.vertical_width = d.from_vwidth;
        self.relocate_bar_window(true);
        self.relayout_and_paint();
        self.write_geometry_atomic();
    }

    fn compute_tray_bar_insert_idx(&self, rx: i32, ry: i32) -> usize {
        tray_drop_gap(
            &self.layout.tray_icon_rects,
            rx - self.bar_rect[0],
            ry - self.bar_rect[1],
            self.cfg.edge.is_vertical(),
        )
    }

    fn handle_tray_drag_motion(&mut self, rx: i32, ry: i32) {
        let threshold = (6.0 * self.scale).round() as i32;
        let just_activated = if let Some(ref mut td) = self.tray_drag {
            if !td.active {
                if (rx - td.start_root.0).abs() + (ry - td.start_root.1).abs() < threshold {
                    return;
                }
                td.active = true;
                true
            } else {
                false
            }
        } else {
            return;
        };

        if just_activated {
            // Hide tooltip immediately so it never covers the overflow popup during drag!
            self.tooltip_popup.hide(&self.conn);
            self.hover_since = None;
            // Show ^ chevron immediately even when 0 icons are hidden so user can drop onto it!
            self.relayout_only();
            let (drag_id, from_bar) = match self.tray_drag.as_ref() {
                Some(td) => (td.id.clone(), td.from_bar),
                None => return,
            };
            self.overflow_popup.dragging_id = Some(drag_id.clone());
            self.overflow_popup.show_extra_drop_slot = from_bar;
            self.open_overflow_popup(true);
            let ghost_ico = self
                .sni_items
                .iter()
                .find(|it| it.id == drag_id)
                .cloned()
                .and_then(|it| self.resolve_sni_icon(&it, (18.0 * self.scale).round().max(16.0) as u32));
            let pal = self.current_palette();
            self.tray_ghost.show(
                &self.conn,
                self.screen_num,
                self.depth,
                ghost_ico.as_ref(),
                rx,
                ry,
                self.scale,
                self.theme_mode,
                pal.flyout_bg,
                pal.effective_accent,
                self.ui_style,
            );
        } else {
            self.tray_ghost
                .move_to(&self.conn, self.screen_num, rx, ry, self.scale);
        }

        let lx = rx - self.bar_rect[0];
        let ly = ry - self.bar_rect[1];
        let in_bar = lx >= 0 && lx < self.bar_rect[2] && ly >= 0 && ly < self.bar_rect[3];
        let over_chevron = in_bar
            && self
                .layout
                .chevron
                .map(|r| lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3])
                .unwrap_or(false);
        let over_left_of_tray = in_bar
            && !self.cfg.edge.is_vertical()
            && lx < self.layout.tray[0] + (12.0 * self.scale).round() as i32
            && lx > self.layout.tray[0] - (48.0 * self.scale).round() as i32;
        let over_ov_win = self.overflow_popup.contains_root(rx, ry);
        let over_overflow = over_chevron || over_ov_win || over_left_of_tray;
        let drop_ov_idx = self.overflow_popup.hit_slot_index_root(rx, ry);
        let drop_bar_idx = if in_bar && !over_overflow {
            Some(self.compute_tray_bar_insert_idx(rx, ry))
        } else {
            None
        };

        let mut changed = just_activated;
        if let Some(ref mut td) = self.tray_drag {
            if td.over_overflow != over_overflow
                || td.drop_bar_idx != drop_bar_idx
                || td.drop_overflow_idx != drop_ov_idx
            {
                td.over_overflow = over_overflow;
                td.drop_bar_idx = drop_bar_idx;
                td.drop_overflow_idx = drop_ov_idx;
                changed = true;
            }
        }
        if changed {
            if self.overflow_popup.visible() {
                let pal = self.current_palette();
                self.overflow_popup.drop_highlight = over_overflow;
                self.overflow_popup.drop_slot_idx = drop_ov_idx;
                self.overflow_popup.paint(
                    &self.conn,
                    self.depth,
                    &mut self.text_engine,
                    self.scale,
                    self.theme_mode,
                    pal.flyout_bg,
                    pal.effective_accent,
                    self.ui_style,
                );
            }
            self.paint();
        }
    }

    fn finish_tray_drag(&mut self, keep: bool, rx: i32, ry: i32) {
        self.tray_ghost.hide(&self.conn);
        let Some(td) = self.tray_drag.take() else {
            return;
        };
        self.overflow_popup.dragging_id = None;
        self.overflow_popup.drop_highlight = false;
        self.overflow_popup.show_extra_drop_slot = false;
        self.overflow_popup.drop_slot_idx = None;

        if !td.active {
            // Normal click (< 6 px drag): activate ONLY if not cancelled (`keep`) AND released
            // over the same tray icon (so Esc/lock never activates an icon at (0, 0)).
            if keep {
                let still_on_target = if td.from_bar {
                    let lx = rx - self.bar_rect[0];
                    let ly = ry - self.bar_rect[1];
                    self.bar_tray_items
                        .iter()
                        .zip(self.layout.tray_icon_rects.iter())
                        .any(|(item, r)| {
                            lx >= r[0]
                                && lx < r[0] + r[2]
                                && ly >= r[1]
                                && ly < r[1] + r[3]
                                && item.bus == td.bus
                                && item.path == td.path
                        })
                } else {
                    self.overflow_popup
                        .hit_slot_index_root(rx, ry)
                        .and_then(|i| self.overflow_popup.slots.get(i))
                        .is_some_and(|slot| slot.bus == td.bus && slot.path == td.path)
                };
                if still_on_target {
                    let (menu_path, item_is_menu) = self.sni_menu_info(&td.bus, &td.path);
                    self.handle_sni_left_click(
                        &td.bus,
                        &td.path,
                        menu_path.as_deref(),
                        item_is_menu,
                        rx,
                        ry,
                    );
                }
            }
            return;
        }

        if keep && !tray_drop_is_cancel(td.over_overflow, td.drop_bar_idx) {
            let all_ids: Vec<String> = self.sni_items.iter().map(|i| i.id.clone()).collect();
            let bar_ids: Vec<String> = self.bar_tray_items.iter().map(|i| i.id.clone()).collect();
            let ov_ids: Vec<String> = self
                .overflow_tray_items
                .iter()
                .map(|i| i.id.clone())
                .collect();
            let target_shown = !td.over_overflow;
            let target_idx = if target_shown {
                let own = bar_ids.iter().position(|id| *id == td.id);
                td.drop_bar_idx.map(|gap| tray_landing_index(gap, own))
            } else {
                td.drop_overflow_idx
            };
            apply_tray_move(
                &all_ids,
                &bar_ids,
                &ov_ids,
                &mut self.cfg.tray_shown,
                &mut self.cfg.tray_order,
                &td.id,
                target_shown,
                target_idx,
            );
            if let Some(ref shown) = self.cfg.tray_shown {
                let _ = write_nested_config(&config_path(), "tray.shown", json!(shown));
            }
            let _ = write_nested_config(&config_path(), "tray.order", json!(self.cfg.tray_order));
            self.sync_sni();
        }

        // Lay the bar out first: the moved icon shifts the chevron, and the overflow panel must
        // anchor to where the chevron is now, not where it was during the drag.
        self.relayout_and_paint();
        if self.overflow_tray_items.is_empty() || !td.over_overflow {
            self.overflow_popup.hide(&self.conn);
        } else {
            self.open_overflow_popup(false);
        }
        self.write_geometry_atomic();
    }

    /// Grab or release `Super+1..9` & `Super+Shift+1..9` to match `tasks.super_number_keys`.
    fn sync_super_digit_keys(&mut self) {
        let enabled = self.cfg.super_number_keys;
        self.super_digits.sync(&self.conn, self.root, &self.pkeys, enabled);
    }

    /// Always grab `Super+Space` & `Super+Shift+Space` (even when `tasks.super_number_keys` is off).
    fn sync_super_space_keys(&mut self) {
        self.super_space.sync(&self.conn, self.root, &self.pkeys);
    }

    /// `Super+N`: like a click on the Nth button (cycling multi-window groups).
    /// `Super+Shift+N` (`new_instance = true`): always launch a fresh instance of that app.
    fn activate_task_slot(&mut self, idx: usize, new_instance: bool) {
        let Some(btn) = self.buttons.get(idx).cloned() else {
            return;
        };
        if new_instance {
            self.dismiss_popups();
            self.launch_app_id(&btn.id);
            return;
        }
        if btn.windows.len() > 1 {
            let wins: Vec<Window> = btn.windows.iter().map(|w| w.win).collect();
            let next = super_keys::next_in_group(&wins, self.query_active_window());
            self.dismiss_popups();
            self.activate_window(wins[next]);
        } else {
            self.activate_task_button(idx);
        }
    }

    fn paint_lang_overlay(&mut self) {
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.lang_overlay.paint(
            &self.conn,
            self.depth,
            &mut self.text_engine,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
        );
    }

    fn apply_xkb_group(&mut self, group: usize) {
        let n = self.xkb_layouts.len().max(1);
        let next = group % n;
        self.xkb_group = next;
        if let Some(ref xkb) = self.xkb {
            xkb.set_group(next);
        }
        self.paint();
    }

    fn commit_lang_overlay(&mut self, group: usize) {
        self.lang_overlay.hide(&self.conn);
        self.apply_xkb_group(group);
    }

    fn cancel_lang_overlay(&mut self) {
        self.lang_overlay.hide(&self.conn);
    }

    fn open_lang_overlay(&mut self, dir: super_keys::SuperSpaceDir) {
        self.tooltip_popup.hide(&self.conn);
        self.xkb_layouts = read_xkb_layouts(&self.conn, self.root, self.atoms.xkb_rules_names);
        if let Some(ref xkb) = self.xkb {
            self.xkb_group = xkb.active_group();
        }
        self.lang_overlay
            .begin_cycle(self.xkb_layouts.clone(), self.xkb_group, dir.delta());

        let workarea = self.current_workarea();
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.lang_overlay.show(
            &self.conn,
            self.screen_num,
            self.depth,
            self.atoms.wm_window_type,
            self.atoms.wm_window_type_popup_menu,
            &mut self.text_engine,
            workarea,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            ui_style,
        );

        let now = Instant::now();
        let grabbed = self.lang_overlay.acquire_keyboard_grab(&self.conn, now);
        let super_mask = self.super_space.super_mask();
        let super_still_held = grabbed
            && super_mask != 0
            && self
                .conn
                .query_pointer(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|rep| (u16::from(rep.mask) & super_mask) != 0);

        if !super_still_held {
            // Fast Win+Space tap: immediately ungrab, commit next layout, and show brief toast.
            let chosen = self.lang_overlay.selected_idx();
            self.lang_overlay.enter_toast(&self.conn, now);
            self.apply_xkb_group(chosen);
        }
    }

    fn handle_lang_overlay_key_press(&mut self, detail: u8, state: u16) {
        const XK_KP_ENTER: u32 = 0xff8d;
        let is_space = self.pkeys.is_keycode(detail, XK_SPACE);
        let shift = (state & super_keys::MOD_SHIFT) != 0;
        let is_up = self.pkeys.is_keycode(detail, XK_UP);
        let is_down = self.pkeys.is_keycode(detail, XK_DOWN);
        let is_enter =
            self.pkeys.is_keycode(detail, XK_RETURN) || self.pkeys.is_keycode(detail, XK_KP_ENTER);
        let is_escape = self.pkeys.is_keycode(detail, XK_ESCAPE);

        match self
            .lang_overlay
            .handle_key_press_logic(is_space, shift, is_up, is_down, is_enter, is_escape)
        {
            LangOverlayAction::None => {}
            LangOverlayAction::Repaint => self.paint_lang_overlay(),
            LangOverlayAction::Commit(idx) => self.commit_lang_overlay(idx),
            LangOverlayAction::Cancel => self.cancel_lang_overlay(),
        }
    }

    fn handle_lang_overlay_key_release(&mut self, detail: u8) {
        let is_super = self.super_space.is_super_keycode(detail)
            || self.pkeys.is_keycode(detail, XK_SUPER_L)
            || self.pkeys.is_keycode(detail, XK_SUPER_R);
        if !is_super {
            return;
        }
        let super_mask = self.super_space.super_mask();
        let still_held = super_mask != 0
            && self
                .conn
                .query_pointer(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|rep| (u16::from(rep.mask) & super_mask) != 0);
        if !still_held {
            let chosen = self.lang_overlay.selected_idx();
            self.commit_lang_overlay(chosen);
        }
    }

    fn activate_task_button(&mut self, idx: usize) {
        let Some(btn) = self.buttons.get(idx).cloned() else {
            return;
        };
        if let Some(we) = btn.wall_entry {
            if btn.windows.is_empty() {
                let res = self.bring_wall_entry_back(we.xid, we.pid);
                self.last_wall_action = Some(res);
                return;
            }
        }
        if btn.windows.is_empty() {
            self.dismiss_popups();
            self.launch_app_id(&btn.id);
        } else if btn.windows.len() == 1 {
            self.preview_popup.hide(&self.conn);
            let tw = &btn.windows[0];
            // Decide from the LIVE EWMH state: the cached `tw.active` is only refreshed after the
            // whole X event batch, so a quick 2nd click (< ~1 s after activating) that lands in
            // the same batch as the `_NET_ACTIVE_WINDOW` change would read it stale and
            // re-activate instead of minimizing.
            let live_active = self.query_active_window();
            let live_minimized = live_active.map(|_| self.read_window_states(tw.win).2);
            match single_window_click_action(tw, live_active, live_minimized) {
                TaskClickAction::Minimize => self.minimize_window(tw.win),
                TaskClickAction::Activate => self.activate_window(tw.win),
            }
        } else if self.preview_popup.visible() && self.preview_popup.group_id == btn.id {
            self.preview_popup.hide(&self.conn);
        } else {
            self.show_preview_for_task(idx);
        }
    }

    fn handle_task_drag_motion(&mut self, rx: i32, ry: i32) {
        let vert = self.cfg.edge.is_vertical();
        let multi_row = !vert && self.cfg.rows > 1;
        let threshold = (self.cfg.drag_threshold as f32 * self.scale)
            .round()
            .max(1.0) as i32;

        let just_activated = if let Some(ref mut td) = self.task_drag {
            td.cur_root = (rx, ry);
            if !td.active {
                if !drag_threshold_exceeded(td.start_root, (rx, ry), threshold, vert, multi_row) {
                    return;
                }
                td.active = true;
                true
            } else {
                false
            }
        } else {
            return;
        };

        if just_activated {
            self.tooltip_popup.hide(&self.conn);
            self.preview_popup.hide(&self.conn);
            self.hover_since = None;
            self.hover_task = None;
        }

        let lx = rx - self.bar_rect[0];
        let ly = ry - self.bar_rect[1];
        let cancel_dist = (120.0 * self.scale).round().max(60.0) as i32;
        let pulled_off = is_pulled_off_bar(
            (lx, ly),
            (self.bar_rect[2], self.bar_rect[3]),
            vert,
            cancel_dist,
        );

        if pulled_off {
            let need_restore = self
                .task_drag
                .as_ref()
                .is_some_and(|td| !td.pulled_off || just_activated);
            if need_restore {
                let (origin_order, drag_id, origin_idx) = match self.task_drag.as_ref() {
                    Some(td) => (td.origin_order.clone(), td.id.clone(), td.origin_idx),
                    None => return,
                };
                apply_order_by_id(&mut self.buttons, &origin_order, |b| b.id.as_str());
                self.task_order = self.buttons.iter().map(|b| b.id.clone()).collect();
                let restored_idx = self
                    .buttons
                    .iter()
                    .position(|b| b.id == drag_id)
                    .unwrap_or(origin_idx);
                if let Some(ref mut td) = self.task_drag {
                    td.pulled_off = true;
                    td.current_idx = restored_idx;
                }
                self.paint();
            }
            return;
        }

        let visible_n = self.layout.task_rects.len().min(self.buttons.len());
        let (grab_offset, cur_idx, prev_pos, was_pulled_off) = match self.task_drag.as_ref() {
            Some(td) => (td.grab_offset, td.current_idx, td.visual_pos, td.pulled_off),
            None => return,
        };

        let Some((target_idx, vis_pos)) = compute_drag_slot_and_pos(
            &self.layout.task_rects[..visible_n],
            (lx, ly),
            grab_offset,
            vert,
            multi_row,
        ) else {
            return;
        };

        let swapped = if target_idx != cur_idx && cur_idx < visible_n && target_idx < visible_n {
            reorder_vec(&mut self.buttons, cur_idx, target_idx)
        } else {
            false
        };
        if swapped {
            self.task_order = self.buttons.iter().map(|b| b.id.clone()).collect();
        }
        if let Some(ref mut td) = self.task_drag {
            td.pulled_off = false;
            td.visual_pos = vis_pos;
            if swapped {
                td.current_idx = target_idx;
            }
        }
        if swapped || vis_pos != prev_pos || was_pulled_off || just_activated {
            self.paint();
        }
    }

    fn finish_task_drag(&mut self, keep: bool, rx: i32, ry: i32) {
        let Some(td) = self.task_drag.take() else {
            return;
        };

        if !td.active {
            // Plain click (< drag_threshold): activate only if released on the button and not cancelled.
            if keep {
                let lx = rx - self.bar_rect[0];
                let ly = ry - self.bar_rect[1];
                if let Some(cur_idx) = self.buttons.iter().position(|b| b.id == td.id) {
                    if let Some(&r) = self.layout.task_rects.get(cur_idx) {
                        if lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3] {
                            self.activate_task_button(cur_idx);
                        }
                    }
                }
            }
            return;
        }

        if !keep || td.pulled_off {
            // Cancelled (Escape, lockscreen, ReleaseGrabs, or released far off taskbar).
            apply_order_by_id(&mut self.buttons, &td.origin_order, |b| b.id.as_str());
            self.task_order = self.buttons.iter().map(|b| b.id.clone()).collect();
            self.relayout_and_paint();
            self.write_geometry_atomic();
            return;
        }

        // Completed drag: settle order (no accidental click/minimize/launch!) and persist pinned order.
        self.task_order = self.buttons.iter().map(|b| b.id.clone()).collect();
        let new_pinned = extract_pinned_order(&self.task_order, &self.cfg.pinned);
        if new_pinned != self.cfg.pinned {
            self.cfg.pinned = new_pinned;
            self.last_pinned_canon = self
                .cfg
                .pinned
                .iter()
                .map(|s| canonical_pin_id(s))
                .collect();
            let _ = write_nested_config(&config_path(), "tasks.pinned", json!(self.cfg.pinned));
        }
        self.relayout_and_paint();
        self.write_geometry_atomic();
    }

    fn cycle_layout(&mut self, delta: isize) {
        let n = self.xkb_layouts.len().max(1) as isize;
        let next = ((self.xkb_group as isize + delta).rem_euclid(n)) as usize;
        self.apply_xkb_group(next);
    }

    fn handle_wheel(&mut self, mx: i32, my: i32, step_sign: i32, vertical: bool) {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        if self.layout.volume.map(hit).unwrap_or(false) {
            self.audio.step(step_sign * self.cfg.volume_step);
            self.paint();
            if self.volume_popup.visible() {
                let pal = self.current_palette();
                self.volume_popup.paint(
                    &self.conn,
                    self.depth,
                    &mut self.text_engine,
                    self.audio.level,
                    self.audio.muted,
                    self.scale,
                    self.theme_mode,
                    pal.flyout_bg,
                    pal.effective_accent,
                    self.ui_style,
                );
            }
            return;
        }
        if self.layout.layout_ind.map(hit).unwrap_or(false) {
            self.cycle_layout(if step_sign > 0 { -1 } else { 1 });
            return;
        }
        for (item, rect) in self
            .bar_tray_items
            .iter()
            .zip(self.layout.tray_icon_rects.iter())
        {
            if hit(*rect) {
                self.sni.send_command(SniCommand::Scroll {
                    bus: item.bus.clone(),
                    path: item.path.clone(),
                    delta: if step_sign > 0 { 120 } else { -120 },
                    vertical,
                });
                return;
            }
        }
        let live_wins: Vec<Window> = self
            .buttons
            .iter()
            .flat_map(|b| b.windows.iter().map(|w| w.win))
            .collect();
        if !live_wins.is_empty() && hit(self.layout.tasks_area) {
            let cur_pos = self
                .buttons
                .iter()
                .flat_map(|b| b.windows.iter())
                .position(|w| w.active)
                .unwrap_or(0) as isize;
            let n = live_wins.len() as isize;
            let next = ((cur_pos + if step_sign > 0 { -1 } else { 1 }).rem_euclid(n)) as usize;
            self.activate_window(live_wins[next]);
        }
    }

    fn show_preview_for_task(&mut self, idx: usize) {
        let Some(btn) = self.buttons.get(idx).cloned() else { return };
        let Some(&rect) = self.layout.task_rects.get(idx) else { return };
        if btn.windows.is_empty() {
            return;
        }
        self.tooltip_popup.hide(&self.conn);
        self.preview_hide_at = None;
        let anchor = [
            self.bar_rect[0] + rect[0],
            self.bar_rect[1] + rect[1],
            rect[2],
            rect[3],
        ];
        let items: Vec<(Window, String, bool, Option<IconRgba>)> = btn
            .windows
            .iter()
            .map(|tw| {
                (
                    tw.win,
                    tw.title.clone(),
                    tw.active,
                    tw.icon.clone().or_else(|| btn.icon.clone()),
                )
            })
            .collect();
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();
        self.preview_popup.show(
            &self.conn,
            self.screen_num,
            self.depth,
            &mut self.text_engine,
            &btn.id,
            &items,
            anchor,
            self.cfg.edge,
            self.scale,
            self.theme_mode,
            pal.flyout_bg,
            pal.effective_accent,
            self.cfg.previews,
            Some(self.atoms.xdnd.aware),
            ui_style,
            self.glass_cfg,
            self.fullscreen_active,
        );
    }

    fn update_hover_popups(&mut self, force_immediate: bool) {
        // Never show hover tooltips or previews while dragging OR while non-overflow flyouts are visible!
        if self.bar_drag.is_some()
            || self.tray_drag.is_some()
            || self.task_drag.is_some()
            || self.clock_popup.visible()
            || self.volume_popup.visible()
            || self.battery_popup.visible()
            || self.drives_popup.visible()
        {
            self.tooltip_popup.hide(&self.conn);
            return;
        }
        // Hover tooltips inside TrayOverflowPopup (shows hovered hidden tray icon's title).
        if self.overflow_popup.visible() {
            if let Some(since) = self.overflow_hover_since {
                if force_immediate || since.elapsed().as_millis() >= 220 {
                    if let Some(slot) = self.overflow_popup.hover_slot().cloned() {
                        if !slot.title.is_empty() {
                            let anchor = [
                                self.overflow_popup.rect[0] + slot.rect[0],
                                self.overflow_popup.rect[1] + slot.rect[1],
                                slot.rect[2],
                                slot.rect[3],
                            ];
                            let ui_style = self.current_ui_style();
                            let pal = self.current_palette();
                            self.tooltip_popup.show(
                                &self.conn,
                                self.screen_num,
                                self.depth,
                                &mut self.text_engine,
                                &slot.title,
                                anchor,
                                self.cfg.edge,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                ui_style,
                            );
                        }
                    }
                }
            } else {
                self.tooltip_popup.hide(&self.conn);
            }
            return;
        }
        // Bulletproof pointer watchdog: if preview_popup (or tooltip_popup) is visible and the
        // pointer has left BOTH the taskbar and the preview window, clear stale hover state so
        // `same_open` below can NEVER cancel `preview_hide_at`, and dismiss cleanly!
        if self.preview_popup.visible() || self.tooltip_popup.visible() {
            if let Ok(c) = self.conn.query_pointer(self.root) {
                if let Ok(p) = c.reply() {
                    let rx = p.root_x as i32;
                    let ry = p.root_y as i32;
                    let pad = (6.0 * self.scale).round() as i32;
                    let in_rect = |r: [i32; 4], m: i32| {
                        rx >= r[0] - m && rx < r[0] + r[2] + m && ry >= r[1] - m && ry < r[1] + r[3] + m
                    };
                    let in_bar = in_rect(self.bar_rect, 1);
                    if !in_bar {
                        self.hover_task = None;
                        self.hover_tray_idx = None;
                        self.hover_since = None;
                        self.tooltip_popup.hide(&self.conn);
                    }
                    if self.preview_popup.visible() {
                        let in_preview = in_rect(self.preview_popup.rect, pad);
                        let in_bar_task = in_bar
                            && self.hover_task.is_some_and(|idx| {
                                self.layout.task_rects.get(idx).is_some_and(|r| {
                                    in_rect(
                                        [
                                            self.bar_rect[0] + r[0],
                                            self.bar_rect[1] + r[1],
                                            r[2],
                                            r[3],
                                        ],
                                        2,
                                    )
                                })
                            });
                        if in_preview {
                            self.pointer_in_preview = true;
                            self.preview_hide_at = None;
                        } else if !in_bar_task {
                            self.pointer_in_preview = false;
                            let btn_down = (p.mask.bits() & 0x0700) != 0;
                            if btn_down {
                                self.preview_hide_at = None;
                                self.preview_popup.hide(&self.conn);
                            } else if self.preview_hide_at.is_none() {
                                let delay = self.cfg.hover_hide_ms.min(140);
                                self.preview_hide_at =
                                    Some(Instant::now() + Duration::from_millis(delay));
                            }
                        }
                    }
                }
            }
        }
        // Stable hide-debounce timer for WindowPreviewPopup (ZERO hover transition jitter!)
        if let Some(hide_at) = self.preview_hide_at {
            if !self.pointer_in_preview && Instant::now() >= hide_at {
                self.preview_hide_at = None;
                self.preview_popup.hide(&self.conn);
            }
        }

        let Some(since) = self.hover_since else { return };
        let elapsed_ms = since.elapsed().as_millis() as u64;
        let ui_style = self.current_ui_style();
        let pal = self.current_palette();

        // Task button hover
        if let Some(idx) = self.hover_task {
            let Some(btn) = self.buttons.get(idx).cloned() else { return };
            let Some(&rect) = self.layout.task_rects.get(idx) else { return };
            let anchor = [
                self.bar_rect[0] + rect[0],
                self.bar_rect[1] + rect[1],
                rect[2],
                rect[3],
            ];
            if let Some(tip) = btn.hover_tooltip() {
                if force_immediate || btn.is_withdrawn() || elapsed_ms >= 220 {
                    self.preview_popup.hide(&self.conn);
                    self.tooltip_popup.show(
                        &self.conn,
                        self.screen_num,
                        self.depth,
                        &mut self.text_engine,
                        &tip,
                        anchor,
                        self.cfg.edge,
                        self.scale,
                        self.theme_mode,
                        pal.flyout_bg,
                        pal.effective_accent,
                        ui_style,
                    );
                }
            } else if btn.windows.is_empty() {
                // Brushing past an unrunning pinned icon while moving diagonally toward an
                // open preview must NOT kill the preview immediately; use smooth grace hide.
                if self.preview_popup.visible() && self.preview_hide_at.is_none() {
                    self.preview_hide_at =
                        Some(Instant::now() + Duration::from_millis(self.cfg.hover_hide_ms));
                }
            } else if self.cfg.hover_list {
                let same_open =
                    self.preview_popup.visible() && self.preview_popup.group_id == btn.id;
                if same_open {
                    self.preview_hide_at = None;
                } else {
                    // Initial hover-in uses hover_delay_ms (250ms); switching from an open preview
                    // to a different running button uses a 140ms dwell so diagonal transit across
                    // an adjacent button never flickers/switches prematurely!
                    let needed_ms = if self.preview_popup.visible() {
                        140u64.min(self.cfg.hover_delay_ms)
                    } else {
                        self.cfg.hover_delay_ms
                    };
                    if force_immediate || elapsed_ms >= needed_ms {
                        self.show_preview_for_task(idx);
                    }
                }
            }
            return;
        }

        // Tray icon tooltip
        if let Some(tidx) = self.hover_tray_idx {
            if (force_immediate || elapsed_ms >= 220) && tidx < self.bar_tray_items.len() {
                if let Some(&rect) = self.layout.tray_icon_rects.get(tidx) {
                    let tip = self.bar_tray_items[tidx].title.clone();
                    let anchor = [
                        self.bar_rect[0] + rect[0],
                        self.bar_rect[1] + rect[1],
                        rect[2],
                        rect[3],
                    ];
                    self.tooltip_popup.show(
                        &self.conn,
                        self.screen_num,
                        self.depth,
                        &mut self.text_engine,
                        &tip,
                        anchor,
                        self.cfg.edge,
                        self.scale,
                        self.theme_mode,
                        pal.flyout_bg,
                        pal.effective_accent,
                        ui_style,
                    );
                }
            }
            return;
        }

        // Built-in part tooltips (NO "Start" tooltip unless user explicitly configured one!)
        if let Some(ref part) = self.hover_part {
            if !force_immediate && elapsed_ms < 260 {
                return;
            }
            let (tip, rect_opt) = match part.as_str() {
                "start" => {
                    let mut lines: Vec<String> = Vec::new();
                    if let Some(ref viewer) = self.remote_active_viewer {
                        lines.push(format_remote_active_tooltip(viewer, i18n::current_locale()));
                    }
                    let base_t = self.cfg.start_tooltip.trim().to_string();
                    let clines = self.clock_snapshot.tooltip_lines(
                        self.cfg.logo_effects && self.logo_clock_cfg.enabled,
                        wall_secs_now(),
                    );
                    if !clines.is_empty() {
                        if lines.is_empty() {
                            lines.push(if base_t.is_empty() {
                                if i18n::active_locale() == "en" {
                                    "Start".to_string()
                                } else {
                                    i18n::tr("Start Menu").to_string()
                                }
                            } else {
                                base_t
                            });
                        }
                        lines.extend(clines);
                    } else if lines.is_empty() && !base_t.is_empty() {
                        lines.push(base_t);
                    }
                    (lines.join("\n"), Some(self.layout.start))
                }
                "search" if self.cfg.search_mode == SearchMode::Icon => {
                    (i18n::tr("Search (Win+S)").into(), self.layout.search)
                }
                "taskview" => (i18n::tr("Task View").into(), self.layout.taskview),
                "volume" => {
                    let devs = self.merged_device_batteries();
                    (
                        format_tooltip_with_devices(&self.audio.tooltip(), &devs),
                        self.layout.volume,
                    )
                }
                "battery" => {
                    let base = self
                        .battery
                        .as_ref()
                        .map(|b| b.describe())
                        .unwrap_or_default();
                    let devs = self.merged_device_batteries();
                    (
                        format_tooltip_with_devices(&base, &devs),
                        self.layout.battery,
                    )
                }
                "network" => (self.network.label.clone(), self.layout.network),
                "layout" => (
                    i18n::tr("Keyboard layout (click to switch · right-click for settings)").into(),
                    self.layout.layout_ind,
                ),
                "chevron" => (i18n::tr("Show hidden icons").into(), self.layout.chevron),
                "drives" => (
                    i18n::tr("Safely Remove Hardware and Eject Media").into(),
                    self.layout.drives,
                ),
                "actioncenter" => {
                    let tip = if self.unread_count > 0 {
                        format!("{} ({})", i18n::tr("Action Center"), self.unread_count)
                    } else {
                        i18n::tr("Action Center").into()
                    };
                    (tip, self.layout.actioncenter)
                }
                "peek" => (i18n::tr("Show desktop").into(), Some(self.layout.peek)),
                "clock" if !self.cfg.use_solar_clock => {
                    let evs = self.calendar.occurrences_on(today_ymd());
                    if evs.is_empty() {
                        (String::new(), None)
                    } else {
                        let lines: Vec<String> = evs
                            .iter()
                            .take(3)
                            .map(|o| {
                                let w = if o.all_day {
                                    i18n::tr("All day").to_string()
                                } else {
                                    format!("{:02}:{:02}", o.start.hour, o.start.minute)
                                };
                                format!("{w}  {}", o.title.lines().next().unwrap_or(&o.title))
                            })
                            .collect();
                        (lines.join(" · "), self.layout.clock)
                    }
                }
                "clock" => {
                    let st = self
                        .solar_state
                        .clone()
                        .unwrap_or_else(|| SolarState::now(self.solar_loc.0, self.solar_loc.1));
                    let tip = format!(
                        "{} · {} · {}",
                        st.event_text(),
                        st.until_nice(st.next_event_epoch()),
                        st.moon_name()
                    );
                    (tip, self.layout.clock)
                }
                _ => (String::new(), None),
            };
            if let Some(rect) = rect_opt {
                if !tip.is_empty() {
                    let anchor = [
                        self.bar_rect[0] + rect[0],
                        self.bar_rect[1] + rect[1],
                        rect[2],
                        rect[3],
                    ];
                    self.tooltip_popup.show(
                        &self.conn,
                        self.screen_num,
                        self.depth,
                        &mut self.text_engine,
                        &tip,
                        anchor,
                        self.cfg.edge,
                        self.scale,
                        self.theme_mode,
                        pal.flyout_bg,
                        pal.effective_accent,
                        ui_style,
                    );
                }
            }
        }
    }

    // ---- XDND v5 Protocol Handlers ----

    fn handle_xdnd_message(&mut self, cm: &ClientMessageEvent) {
        let data = cm.data.as_data32();
        if cm.type_ == self.atoms.xdnd.enter {
            let source = data[0];
            let has_more = (data[1] & 1) != 0;
            let mut has_uri = data[2..5].contains(&self.atoms.xdnd.uri_list);
            if !has_uri && has_more {
                if let Ok(c) = self.conn.get_property(
                    false,
                    source,
                    self.atoms.xdnd.type_list,
                    AtomEnum::ATOM,
                    0,
                    64,
                ) {
                    if let Ok(r) = c.reply() {
                        if let Some(mut it) = r.value32() {
                            has_uri = it.any(|a| a == self.atoms.xdnd.uri_list);
                        }
                    }
                }
            }
            self.xdnd_state.on_enter(source, has_uri);
        } else if cm.type_ == self.atoms.xdnd.position {
            let source = data[0];
            let rx = ((data[2] >> 16) & 0xffff) as i16 as i32;
            let ry = (data[2] & 0xffff) as i16 as i32;

            let target = if let Some(w) = self.preview_popup.card_window_at_root(rx, ry) {
                XdndTarget::PreviewCard(w)
            } else {
                let lx = rx - self.bar_rect[0];
                let ly = ry - self.bar_rect[1];
                let hit =
                    |r: [i32; 4]| lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3];
                if let Some(idx) = self.layout.task_rects.iter().position(|r| hit(*r)) {
                    XdndTarget::TaskButton(idx)
                } else if hit(self.layout.peek) {
                    XdndTarget::Peek
                } else {
                    XdndTarget::None
                }
            };
            let prev_t = self.xdnd_state.target;
            self.xdnd_state.on_position(source, target, Instant::now());
            let accept = self.xdnd_state.has_uri_list;
            self.atoms.xdnd.send_status(
                &self.conn,
                source,
                cm.window,
                accept,
                self.atoms.xdnd.action_copy,
            );
            if prev_t != target {
                self.paint();
            }
        } else if cm.type_ == self.atoms.xdnd.leave {
            self.xdnd_state.on_leave();
            self.paint();
        } else if cm.type_ == self.atoms.xdnd.drop_msg {
            let source = data[0];
            let ts = data[2];
            if self.xdnd_state.has_uri_list {
                let _ = self.conn.convert_selection(
                    self.win,
                    self.atoms.xdnd.selection,
                    self.atoms.xdnd.uri_list,
                    self.atoms.xdnd.prop_dest,
                    ts,
                );
                let _ = self.conn.flush();
            } else {
                self.atoms
                    .xdnd
                    .send_finished(&self.conn, source, cm.window, false, 0);
                self.xdnd_state.on_leave();
                self.paint();
            }
        }
    }

    fn handle_xdnd_selection_notify(&mut self, property: Atom) {
        let source = self.xdnd_state.source_win;
        let mut accepted = false;
        let prop_bytes: Option<Vec<u8>> = if property != x11rb::NONE {
            self.conn
                .get_property(true, self.win, property, AtomEnum::ANY, 0, 4096)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.value)
        } else {
            None
        };
        if let Some(bytes) = prop_bytes {
            let raw = String::from_utf8_lossy(&bytes);
            let pins = parse_desktop_pins_from_uri_list(&raw);
            if !pins.is_empty() {
                let mut changed = false;
                for id in pins {
                    if !self.cfg.pinned.contains(&id) {
                        self.cfg.pinned.push(id);
                        changed = true;
                    }
                }
                if changed {
                    let _ = write_nested_config(
                        &config_path(),
                        "tasks.pinned",
                        json!(self.cfg.pinned),
                    );
                    self.refresh_windows(false);
                    self.relayout_and_paint();
                }
                accepted = true;
            }
        }
        if source != 0 {
            self.atoms.xdnd.send_finished(
                &self.conn,
                source,
                self.win,
                accepted,
                if accepted {
                    self.atoms.xdnd.action_copy
                } else {
                    0
                },
            );
        }
        self.xdnd_state.on_leave();
        self.paint();
    }

    fn poll_xdnd_spring(&mut self) {
        if let Some(action) = self.xdnd_state.poll_due(Instant::now()) {
            match action {
                XdndAction::SpringTask(idx) => {
                    if let Some(btn) = self.buttons.get(idx).cloned() {
                        if btn.windows.len() == 1 {
                            self.activate_window(btn.windows[0].win);
                        } else if btn.windows.len() > 1 {
                            self.show_preview_for_task(idx);
                        }
                    }
                }
                XdndAction::ActivateWindow(w) => {
                    self.activate_window(w);
                    self.preview_popup.hide(&self.conn);
                }
                XdndAction::ShowDesktop => {
                    if !self.is_showing_desktop() {
                        self.set_show_desktop(true);
                    }
                }
            }
        }
    }

    fn save_surface_png(&mut self, out_path: &Path) -> Result<(), String> {
        let file = create_exclusive_png_file(out_path)?;
        self.render_bar_pixels();
        let w = self.surface.width();
        let h = self.surface.height();
        let bgra = self.surface.pixels();
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for i in 0..(w as usize * h as usize) {
            rgba[i * 4] = bgra[i * 4 + 2];
            rgba[i * 4 + 1] = bgra[i * 4 + 1];
            rgba[i * 4 + 2] = bgra[i * 4];
            rgba[i * 4 + 3] = 255;
        }
        let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().map_err(|e| format!("png hdr: {e}"))?;
        wr.write_image_data(&rgba)
            .map_err(|e| format!("png write: {e}"))?;
        Ok(())
    }

    fn state_map(&self) -> Map<String, Value> {
        let pal = self.current_palette();
        let wall_wins: Vec<Value> = self
            .wall_entries
            .values()
            .filter(|w| w.is_active())
            .map(|w| w.to_json())
            .collect();
        let abs = |r: [i32; 4]| [self.bar_rect[0] + r[0], self.bar_rect[1] + r[1], r[2], r[3]];

        let mut parts_obj = Map::new();
        parts_obj.insert("start".into(), json!(abs(self.layout.start)));
        if let Some(r) = self.layout.search {
            parts_obj.insert("search".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.taskview {
            parts_obj.insert("taskview".into(), json!(abs(r)));
        }
        parts_obj.insert("tasks".into(), json!(abs(self.layout.tasks_area)));
        parts_obj.insert("tray".into(), json!(abs(self.layout.tray)));
        if let Some(r) = self.layout.chevron {
            parts_obj.insert("chevron".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.drives {
            parts_obj.insert("drives".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.battery {
            parts_obj.insert("battery".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.network {
            parts_obj.insert("network".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.volume {
            parts_obj.insert("volume".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.layout_ind {
            parts_obj.insert("layout".into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.clock {
            let key = if self.cfg.use_solar_clock {
                "solarclock"
            } else {
                "clock"
            };
            parts_obj.insert(key.into(), json!(abs(r)));
        }
        if let Some(r) = self.layout.actioncenter {
            parts_obj.insert("actioncenter".into(), json!(abs(r)));
        }
        parts_obj.insert("peek".into(), json!(abs(self.layout.peek)));

        let btn_states: Vec<Value> = self
            .buttons
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let rect = self.layout.task_rects.get(i).map(|r| abs(*r));
                let dot = b.wall_dot_rect.map(abs);
                json!({
                    "id": b.id,
                    "title": b.title,
                    "pinned": b.pinned,
                    "active": b.active,
                    "running": b.is_running(),
                    "withdrawn": b.is_withdrawn(),
                    "tooltip": b.hover_tooltip(),
                    "rect": rect,
                    "wall_dot": dot,
                    "wall": b.wall_entry.as_ref().map(|w| w.to_json()),
                    "windows": b.windows.iter().map(|w| json!({"xid": w.win, "title": w.title, "pid": w.pid})).collect::<Vec<_>>(),
                })
            })
            .collect();

        let mut m = Map::new();
        m.insert("running".into(), json!(true));
        m.insert("pid".into(), json!(std::process::id()));
        m.insert("app".into(), json!(APP));
        m.insert("theme".into(), json!(self.theme_mode.as_str()));
        m.insert("theme_which".into(), json!("shell"));
        m.insert("ui_style".into(), json!(self.ui_style.as_str()));
        m.insert("smoothing".into(), json!(self.smoothing.as_str()));
        m.insert("bar_bg".into(), json!(rgb_to_hex(pal.bar_bg)));
        m.insert("accent_bar".into(), json!(pal.accent_bar_active));
        m.insert("effective_accent".into(), json!(rgb_to_hex(pal.effective_accent)));
        m.insert(
            "style".into(),
            json!(match self.cfg.style {
                BarStyle::Classic => "classic",
                BarStyle::Modern => "modern",
            }),
        );
        m.insert(
            "alignment".into(),
            json!(match self.cfg.effective_alignment() {
                BarAlign::Left => "left",
                BarAlign::Center => "center",
            }),
        );
        m.insert(
            "size".into(),
            json!(match self.cfg.size {
                BarSize::Small => "small",
                BarSize::Normal => "normal",
                BarSize::Large => "large",
            }),
        );
        m.insert("edge".into(), json!(self.cfg.edge.as_str()));
        m.insert("rows".into(), json!(self.cfg.rows));
        m.insert("locked".into(), json!(self.cfg.locked));
        m.insert("solar_clock".into(), json!(self.cfg.use_solar_clock));
        m.insert(
            "calendar".into(),
            json!({
                "feeds": self.calendar.feed_count(),
                "busy": self.calendar.is_busy(),
                "status": self.calendar.status_text(),
            }),
        );
        m.insert(
            "battery".into(),
            self.battery.as_ref().map_or(Value::Null, |b| {
                json!({
                    "present": true,
                    "percent": b.percent,
                    "state": b.state.as_str(),
                    "charging": b.state == ChargeState::Charging,
                    "plugged": b.plugged,
                    "minutes": b.minutes,
                    "tooltip": b.describe(),
                })
            }),
        );
        m.insert("height".into(), json!(self.cfg.height_logical));
        m.insert("rect".into(), json!(self.bar_rect));
        m.insert("parts".into(), Value::Object(parts_obj));
        m.insert(
            "window_count".into(),
            json!(self.tracked_windows.len() + wall_wins.len()),
        );
        m.insert("button_count".into(), json!(self.buttons.len()));
        m.insert("buttons".into(), json!(btn_states));
        m.insert("wall_windows".into(), json!(wall_wins));
        m.insert(
            "wall".into(),
            json!({
                "enabled": self.cfg.wall_enabled,
                "grace_ms": self.cfg.wall_grace_ms,
                "items": wall_wins,
                "last_action": self.last_wall_action.as_ref().map(|a| a.to_json()),
            }),
        );
        m.insert(
            "tooltip".into(),
            json!({
                "visible": self.tooltip_popup.visible(),
                "text": self.tooltip_popup.text,
                "rect": self.tooltip_popup.rect,
            }),
        );
        m.insert(
            "preview".into(),
            json!({
                "visible": self.preview_popup.visible(),
                "group": self.preview_popup.group_id,
                "rect": self.preview_popup.rect,
                "count": self.preview_popup.cards.len(),
            }),
        );
        let (sni_probes, sni_retry_pending) = self.sni.probe_stats();
        m.insert(
            "tray".into(),
            json!({
                "own_watcher": self.sni_own_watcher,
                "sni_probes": sni_probes,
                "sni_retry_pending": sni_retry_pending,
                "cfg_order": self.cfg.tray_order,
                "cfg_shown": self.cfg.tray_shown.clone().unwrap_or_else(|| {
                    self.bar_tray_items.iter().map(|i| i.id.clone()).collect()
                }),
                "new_icons": if self.cfg.tray_new_overflow { "overflow" } else { "bar" },
                "shown": self.bar_tray_items.iter().map(|i| &i.id).collect::<Vec<_>>(),
                "hidden": self.overflow_tray_items.iter().map(|i| &i.id).collect::<Vec<_>>(),
                "items": self.sni_items.iter().map(|i| json!({
                    "id": i.id,
                    "service": i.service,
                    "status": i.status,
                    "title": i.title,
                    "menu_path": i.menu_path,
                    "item_is_menu": i.item_is_menu,
                })).collect::<Vec<_>>(),
                "overflow_open": self.overflow_popup.visible(),
            }),
        );
        m.insert("items".into(), json!(self.cfg.items));
        m.insert("autohide".into(), self.autohide.to_json());
        m.insert("lockwatch".into(), self.dbus_hooks.lockwatch_json());
        m.insert(
            "drives".into(),
            json!({
                "enabled": self.cfg.drives_enabled,
                "count": self.drives.len(),
                "items": self.drives.iter().map(|d| d.to_json()).collect::<Vec<_>>(),
                "popup_open": self.drives_popup.visible(),
            }),
        );
        m.insert(
            "logo_patterns".into(),
            json!({
                "file": logo_patterns_path().to_string_lossy(),
                "error": self.logo_patterns_error,
                "patterns": self.logo_patterns.patterns.keys().collect::<Vec<_>>(),
                "rules": self.logo_patterns.rules.len(),
                "winner": self.logo_rule_winner.as_ref().map(|(i, p)| json!({"rule": i + 1, "pattern": p})),
            }),
        );
        m.insert(
            "volume".into(),
            json!({"level": self.audio.level, "muted": self.audio.muted}),
        );
        m.insert(
            "layout".into(),
            json!({
                "label": layout_label(&self.xkb_layouts, self.xkb_group, &self.cfg.layout_labels),
                "group": self.xkb_group,
                "layouts": self.xkb_layouts,
            }),
        );
        m.insert("unread".into(), json!(self.unread_count));
        let mut logo_states_list: Vec<String> = self.active_logo_state_names().into_iter().collect();
        logo_states_list.sort();
        m.insert("logo_states".into(), json!(logo_states_list));
        m.insert("remote_active_viewer".into(), json!(self.remote_active_viewer));
        let now_wall = wall_secs_now();
        let clock_enabled = self.cfg.logo_effects && self.logo_clock_cfg.enabled;
        let clock_lit = self
            .clock_snapshot
            .active
            .as_ref()
            .filter(|a| clock_enabled && self.clock_snapshot.show_on_logo && a.total > 0.0)
            .map(|a| clock_lit_squares(a.left_at(now_wall), a.total));
        m.insert(
            "logo_clock".into(),
            json!({
                "enabled": clock_enabled,
                "show_on_logo": self.clock_snapshot.show_on_logo,
                "file": clock_state_path(&self.raw_cfg).to_string_lossy(),
                "lit": clock_lit,
                "ringing": clock_enabled && self.clock_snapshot.show_on_logo && !self.clock_snapshot.ringing.is_empty(),
                "lines": self.clock_snapshot.tooltip_lines(clock_enabled, now_wall),
                "tab": self.clock_snapshot.middle_click_tab(clock_enabled, now_wall),
            }),
        );
        m.insert("last_spawned".into(), json!(self.last_spawned));
        m.insert("redraw_count".into(), json!(self.redraw_count));
        m.insert(
            "last_redraw_ms".into(),
            json!((self.last_redraw_ms * 100.0).round() / 100.0),
        );
        m.insert("config".into(), json!(config_path().to_string_lossy()));
        m.insert(
            "geometry_file".into(),
            json!(geometry_path().to_string_lossy()),
        );
        m.insert("socket".into(), json!(socket_path().to_string_lossy()));
        m
    }

    fn run_daemon(&mut self, server: &mut LineServer) {
        let xfd = self.conn.stream().as_raw_fd();
        let sfd = server.listener_fd();
        let snifd = self.sni.wake_fd();
        let dbusfd = self.dbus_hooks.wake_fd();
        let batfd = self.battery_refresher.wake_fd();

        // Compile-time leak-proof RAII grab guard held ONLY during active unlocked bar drag or tray drag!
        let mut active_drag_grab: Option<DragGrabGuard> = None;
        let mut flyout_saw_release = false;
        self.sync_super_digit_keys();
        self.sync_super_space_keys();

        while !STOP_REQUESTED.load(Ordering::SeqCst) {
            let wfd = self.watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
            // Sync RAII grabs with active drag state (bar move/resize, tray drag, or task drag)
            let want_grab = self.bar_drag.is_some()
                || self.tray_drag.as_ref().is_some_and(|d| d.active)
                || self.task_drag.as_ref().is_some_and(|d| d.active);
            if want_grab && active_drag_grab.is_none() {
                active_drag_grab = Some(DragGrabGuard::acquire(Rc::clone(&self.conn), self.win));
            } else if !want_grab && active_drag_grab.is_some() {
                active_drag_grab = None;
            }

            let any_flyout_open = self.overflow_popup.visible()
                || self.clock_popup.visible()
                || self.volume_popup.visible()
                || self.battery_popup.visible()
                || self.drives_popup.visible();
            if !any_flyout_open {
                flyout_saw_release = false;
            }

            self.wall_pidfds.sync(&self.wall_entries);
            let has_wall_any = !self.wall_entries.is_empty();
            let has_wall_timer = self
                .wall_entries
                .values()
                .any(|we| we.pending_until.is_some() || we.kill_escalate_at.is_some());
            let has_wall_fallback = has_wall_any && self.wall_pidfds.has_fallback_pids();
            let hard_edge_dragging = self.hard_edge.as_ref().is_some_and(|h| h.is_dragging());
            let hard_edge_active = self.hard_edge.as_ref().is_some_and(|h| h.has_barrier());
            let hover_pending = self.hover_since.is_some()
                || self.overflow_hover_since.is_some()
                || self.preview_hide_at.is_some()
                || self.preview_popup.visible()
                || self.xdnd_state.has_pending_timer()
                || hard_edge_active;

            let mut timeout_ms = if hard_edge_dragging {
                8
            } else if self.autohide.needs_timer() {
                15
            } else if hover_pending || want_grab || any_flyout_open {
                25
            } else if self.calendar.is_busy() {
                100
            } else if has_wall_timer {
                250
            } else if self.cfg.clock_seconds {
                500
            } else {
                let secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                clock_minute_timeout_ms(secs)
            };
            if has_wall_fallback {
                timeout_ms = timeout_ms.min(2_000);
            }
            if self.cfg.use_solar_clock {
                timeout_ms = timeout_ms.min((self.cfg.solar_refresh.max(10) as i32) * 1000);
            }
            if let Some(exp_ms) = self.next_logo_state_expiry_ms() {
                timeout_ms = timeout_ms.min(exp_ms.max(10));
            }
            if let Some(anim_ms) = self.next_logo_anim_timeout_ms(wall_secs_now(), Instant::now()) {
                timeout_ms = timeout_ms.min(anim_ms.max(10));
            }
            if self.lang_overlay.visible() {
                timeout_ms = timeout_ms.min(20);
            }
            if self.cfg.drives_enabled && !self.drive_monitor.has_event_fds() {
                timeout_ms = timeout_ms.min(15_000);
            }

            if let Some(ms) = self.audio.link.retry_timeout_ms() {
                timeout_ms = timeout_ms.min(ms.max(10));
            }
            if let (_, Some(rem_ms)) = drain_blur_refresh_due(
                self.glass_backdrop_dirty,
                glass::should_refresh_glass(self.glass_cfg.glass_enabled, self.fullscreen_active),
                self.last_glass_backdrop_at,
                Instant::now(),
                BLUR_REFRESH_MIN_INTERVAL,
            ) {
                timeout_ms = timeout_ms.min(rem_ms);
            }
            let (audiofd, audio_ev) = self.audio.link.session_fd();
            let audio_watch_fd = self.audio.link.watch_fd();
            let xkbfd = self.xkb.as_ref().and_then(XkbHandle::fd).unwrap_or(-1);
            let uevfd = if self.cfg.drives_enabled { self.drive_monitor.uevent_fd } else { -1 };
            let mntfd = if self.cfg.drives_enabled { self.drive_monitor.mounts_fd } else { -1 };
            let drv_test_fd = if self.cfg.drives_enabled { self.drive_monitor.test_inotify_fd } else { -1 };
            let mut fds = vec![
                libc::pollfd {
                    fd: xfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: sfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: snifd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: dbusfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: xkbfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: audiofd,
                    events: audio_ev,
                    revents: 0,
                },
                libc::pollfd {
                    fd: uevfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: mntfd,
                    events: libc::POLLPRI | libc::POLLERR,
                    revents: 0,
                },
                libc::pollfd {
                    fd: drv_test_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: batfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: audio_watch_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            const WALL_FD_START: usize = 12;
            let wall_poll_keys = self.wall_pidfds.append_poll_fds(&mut fds);
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
            if rc < 0 {
                continue;
            }

            if batfd >= 0 && (fds[10].revents & libc::POLLIN) != 0 {
                self.battery_refresher.drain_wake();
                if let Some(res) = self.battery_refresher.take_result() {
                    self.apply_battery_refresh(res);
                }
            }

            let mut wall_fired_keys: Vec<(u32, u64)> = Vec::new();
            for (i, &key) in wall_poll_keys.iter().enumerate() {
                if (fds[WALL_FD_START + i].revents
                    & (libc::POLLIN | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL))
                    != 0
                {
                    wall_fired_keys.push(key);
                }
            }

            // Sound server: tray volume, microphone indicator, routes and the open mixer, all
            // from one subscribed socket that stays silent while nothing changes.
            let mut audio_changes = audio_link::Changes::default();
            if audiofd >= 0 && fds[6].revents != 0 {
                audio_changes = self.audio.link.on_session_ready(fds[6].revents);
            }
            if audio_watch_fd >= 0 && (fds[11].revents & libc::POLLIN) != 0 {
                let ch = self.audio.link.on_watch_ready();
                audio_changes.master |= ch.master || ch.link;
                audio_changes.mic |= ch.mic;
                audio_changes.mixer |= ch.mixer || ch.link;
            }
            let ch = self.audio.link.on_tick();
            audio_changes.master |= ch.master || ch.link;
            audio_changes.mixer |= ch.mixer || ch.link;
            self.on_audio_changes(audio_changes);

            // Instant (<1 ms) XKB keyboard layout indicator update on Ctrl+Shift / group change.
            if xkbfd >= 0 && (fds[5].revents & libc::POLLIN) != 0 {
                if let Some(ref xkb) = self.xkb {
                    let _ = xkb.drain_events();
                    let g = xkb.active_group();
                    if g != self.xkb_group {
                        self.xkb_group = g;
                        self.paint();
                    }
                }
            }

            let mut quit_now = false;
            let mut open_winx_deferred = false;
            let mut open_mixer_deferred = false;

            // Process D-Bus Hooks (`io.github.nfuaos.Taskbar.Hooks` + `org.gtk.Actions`)
            // and LockWatch signals (`PrepareForSleep`, `Session.Lock`, `LockScreen.Locking`).
            if dbusfd >= 0 && (fds[4].revents & libc::POLLIN) != 0 {
                for req in self.dbus_hooks.drain_requests() {
                    match req {
                        HooksRequest::Status { reply } => {
                            let text = serde_json::to_string_pretty(&Value::Object(self.state_map()))
                                .unwrap_or_else(|_| "{}".into());
                            let _ = reply.send(text);
                        }
                        HooksRequest::Get { key, reply } => {
                            let flat = flatten_for_hooks(&self.raw_cfg, &self.table);
                            let res = if let Some(val) = flat.get(&key) {
                                (true, serde_json::to_string(val).unwrap_or_else(|_| "null".into()))
                            } else {
                                (false, format!("unknown key: {key}"))
                            };
                            let _ = reply.send(res);
                        }
                        HooksRequest::Set {
                            key,
                            value_json,
                            reply,
                        } => {
                            let res = match serde_json::from_str::<Value>(&value_json) {
                                Ok(v) => match self.apply_setting_pair(&key, v) {
                                    Ok(applied) => {
                                        self.reload_config_and_theme();
                                        let _ = self.conn.flush();
                                        (
                                            true,
                                            serde_json::to_string(&applied)
                                                .unwrap_or_else(|_| "null".into()),
                                        )
                                    }
                                    Err(e) => (false, e),
                                },
                                Err(e) => (false, format!("invalid JSON: {e}")),
                            };
                            let _ = reply.send(res);
                        }
                        HooksRequest::SetMany { json_obj, reply } => {
                            let res = match serde_json::from_str::<Map<String, Value>>(&json_obj) {
                                Ok(map) => {
                                    let mut checked = Vec::new();
                                    let mut err_msg = None;
                                    for (k, v) in &map {
                                        match self.table.get(k) {
                                            Some(spec) => match spec.parse_value(v) {
                                                Ok(cv) => checked.push((k.clone(), cv)),
                                                Err(e) => {
                                                    err_msg = Some(e);
                                                    break;
                                                }
                                            },
                                            None => {
                                                err_msg = Some(format!("unknown key: {k}"));
                                                break;
                                            }
                                        }
                                    }
                                    if let Some(e) = err_msg {
                                        (false, e)
                                    } else {
                                        let mut applied_map = Map::new();
                                        let mut write_err = None;
                                        for (k, v) in checked {
                                            match self.apply_setting_pair(&k, v) {
                                                Ok(av) => {
                                                    applied_map.insert(k, av);
                                                }
                                                Err(e) => {
                                                    write_err = Some(e);
                                                    break;
                                                }
                                            }
                                        }
                                        self.reload_config_and_theme();
                                        let _ = self.conn.flush();
                                        if let Some(e) = write_err {
                                            (false, e)
                                        } else {
                                            (
                                                true,
                                                serde_json::to_string(&Value::Object(applied_map))
                                                    .unwrap_or_else(|_| "{}".into()),
                                            )
                                        }
                                    }
                                }
                                Err(e) => (false, format!("invalid JSON object: {e}")),
                            };
                            let _ = reply.send(res);
                        }
                        HooksRequest::LogoState {
                            name,
                            word,
                            seconds,
                            reply,
                        } => {
                            let res = if name.trim().is_empty()
                                || !matches!(word.as_str(), "on" | "off")
                            {
                                (false, "usage: LogoState(name, 'on'|'off', seconds)".into())
                            } else {
                                self.set_logo_state(&name, word == "on", seconds);
                                self.paint();
                                let _ = self.conn.flush();
                                (true, String::new())
                            };
                            let _ = reply.send(res);
                        }
                        HooksRequest::ReleaseGrabs { why, reply } => {
                            active_drag_grab = None;
                            let closed = self.release_grabs(&why);
                            if let Some(tx) = reply {
                                let _ = tx.send(closed);
                            }
                        }
                        HooksRequest::ActivateAction { action, param } => match action.as_str() {
                            "quit" => quit_now = true,
                            "winx" => open_winx_deferred = true,
                            "mixer" => open_mixer_deferred = true,
                            "reload" => {
                                self.reload_config_and_theme();
                                let _ = self.conn.flush();
                            }
                            "refresh" => {
                                self.reload_logo_patterns();
                                self.refresh_windows(true);
                                self.relayout_and_paint();
                                self.write_geometry_atomic();
                                let _ = self.conn.flush();
                            }
                            "pin" => {
                                if let Some(id) = param {
                                    if !id.is_empty() && !self.cfg.pinned.contains(&id) {
                                        self.cfg.pinned.push(id);
                                        let _ = write_nested_config(
                                            &config_path(),
                                            "tasks.pinned",
                                            json!(self.cfg.pinned),
                                        );
                                        self.refresh_windows(false);
                                        self.relayout_and_paint();
                                    }
                                }
                            }
                            "unpin" => {
                                if let Some(id) = param {
                                    self.cfg.pinned.retain(|p| p != &id);
                                    let _ = write_nested_config(
                                        &config_path(),
                                        "tasks.pinned",
                                        json!(self.cfg.pinned),
                                    );
                                    self.refresh_windows(false);
                                    self.relayout_and_paint();
                                }
                            }
                            "tray-set" => {
                                if let Some(raw) = param {
                                    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                                        if let Some(v) = obj.get("shown") {
                                            let _ = write_nested_config(&config_path(), "tray.shown", v.clone());
                                        }
                                        if let Some(v) = obj.get("order") {
                                            let _ = write_nested_config(&config_path(), "tray.order", v.clone());
                                        }
                                        if let Some(v) = obj.get("new_icons") {
                                            let _ = write_nested_config(&config_path(), "tray.new_icons", v.clone());
                                        }
                                        self.reload_config_and_theme();
                                    }
                                }
                            }
                            "items-set" => {
                                if let Some(raw) = param {
                                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                                        let _ = write_nested_config(&config_path(), "items", val);
                                        self.reload_config_and_theme();
                                    }
                                }
                            }
                            "set" => {
                                if let Some(raw) = param {
                                    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                                        for (k, v) in obj {
                                            let _ = self.apply_setting_pair(&k, v);
                                        }
                                        self.reload_config_and_theme();
                                    }
                                }
                            }
                            _ => {}
                        },
                    }
                }
            }

            // Fast lockwatch check (fail_closed = false when query_logind = false so an unlocked
            // desktop never false-locks!): release grabs & dismiss popups immediately if locked!
            if want_grab
                || self.tooltip_popup.visible()
                || self.preview_popup.visible()
                || self.lang_overlay.visible()
                || any_flyout_open
            {
                let opts = LockCheckOptions {
                    fail_closed: false,
                    query_logind: false,
                    ..LockCheckOptions::default()
                };
                if lockwatch::session_lock_state(&opts).is_locked() {
                    active_drag_grab = None;
                    self.finish_bar_drag(false);
                    self.finish_tray_drag(false, 0, 0);
                    self.finish_task_drag(false, 0, 0);
                    self.dismiss_popups();
                }
            }

            let mut need_win_refresh = false;
            let mut need_paint = false;
            let mut need_relocate = false;
            let mut need_hard_edge = false;
            let mut latest_bar_motion: Option<(i32, i32, i32, i32)> = None;
            let mut latest_task_drag_motion: Option<(i32, i32)> = None;

            if hard_edge_active {
                if let Some(ref mut he) = self.hard_edge {
                    if he.tick_drag(&self.conn, self.root, self.cfg.edge, self.screen_size) {
                        need_hard_edge = true;
                    }
                }
            }

            while let Ok(Some(ev)) = self.conn.poll_for_event() {
                match ev {
                    Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                        need_relocate = true;
                    }
                    Event::ConfigureNotify(cn) => {
                        let own_win = cn.window == self.win
                            || Some(cn.window) == self.autohide_sensor
                            || Some(cn.window) == self.preview_popup.window()
                            || Some(cn.window) == self.overflow_popup.window()
                            || Some(cn.window) == self.tray_ghost.window()
                            || Some(cn.window) == self.clock_popup.window()
                            || Some(cn.window) == self.volume_popup.window()
                            || Some(cn.window) == self.battery_popup.window()
                            || Some(cn.window) == self.drives_popup.window()
                            || Some(cn.window) == self.lang_overlay.window();
                        if !own_win {
                            need_hard_edge = true;
                        }
                    }
                    Event::ClientMessage(cm) => {
                        if Some(cm.window) == self.autohide_sensor && self.cfg.autohide {
                            self.autohide.reveal("drag", true, Instant::now());
                            self.sync_autohide_window(false);
                        }
                        self.handle_xdnd_message(&cm);
                    }
                    Event::SelectionNotify(sn) => {
                        if sn.selection == self.atoms.xdnd.selection {
                            self.handle_xdnd_selection_notify(sn.property);
                        }
                    }
                    Event::FocusOut(fo) => {
                        // A click into another program took the focus from the open flyout:
                        // close it like a click outside (catches taps too quick for the poll).
                        if self.flyout_focus.is_some_and(|(w, _)| w == fo.event)
                            && fo.mode == NotifyMode::NORMAL
                        {
                            let chain = self.focus_ancestry();
                            let ours = self.own_focus_windows();
                            let (clients, _) = self.query_ewmh_window_list();
                            if focus_moved_to_other_app(&chain, &ours, &clients) {
                                self.flyout_focus = None;
                                self.hide_click_flyouts();
                                need_paint = true;
                            }
                        }
                    }
                    Event::KeyPress(kp) if self.lang_overlay.is_interactive() => {
                        self.handle_lang_overlay_key_press(kp.detail, u16::from(kp.state));
                    }
                    Event::KeyRelease(kr) if self.lang_overlay.is_interactive() => {
                        self.handle_lang_overlay_key_release(kr.detail);
                    }
                    Event::KeyPress(kp)
                        if self
                            .super_space
                            .direction(u16::from(kp.state), kp.detail)
                            .is_some() =>
                    {
                        if let Some(dir) =
                            self.super_space.direction(u16::from(kp.state), kp.detail)
                        {
                            self.open_lang_overlay(dir);
                        }
                    }
                    Event::KeyPress(kp)
                        if self
                            .super_digits
                            .action(u16::from(kp.state), kp.detail)
                            .is_some() =>
                    {
                        if let Some(act) =
                            self.super_digits.action(u16::from(kp.state), kp.detail)
                        {
                            self.activate_task_slot(act.slot, act.new_instance);
                            need_paint = true;
                        }
                    }
                    Event::KeyPress(kp) => {
                        if let Some((dx, dy)) = latest_task_drag_motion.take() {
                            self.handle_task_drag_motion(dx, dy);
                        }
                        if self.pkeys.is_keycode(kp.detail, XK_ESCAPE) {
                            self.bar_press = None;
                            self.sni_middle_press = None;
                            self.sni_right_press = None;
                            self.task_middle_press = None;
                            if self.bar_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_bar_drag(false);
                            } else if self.tray_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_tray_drag(false, 0, 0);
                            } else if self.task_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_task_drag(false, 0, 0);
                            } else if self.volume_popup.visible() && self.volume_popup.close_menu() {
                                self.repaint_volume_flyout();
                            } else {
                                self.flyout_restore_focus = self.flyout_focus.is_some();
                                self.dismiss_popups();
                                need_paint = true;
                            }
                        } else {
                            let sym = keysym_for_keycode(&self.conn, kp.detail);
                            let shift = u16::from(kp.state) & u16::from(x11rb::protocol::xproto::ModMask::SHIFT) != 0;
                            let flyout_key = if self.volume_popup.visible() {
                                self.volume_popup.handle_key(
                                    sym,
                                    shift,
                                    self.cfg.volume_step,
                                    self.audio.level,
                                )
                            } else {
                                None
                            };
                            if let Some(hit) = flyout_key {
                                need_paint |= self.on_volume_hit(hit);
                                self.repaint_volume_flyout();
                            } else if self.volume_popup.visible() && is_mic_mute_key(sym, u16::from(kp.state)) {
                                if self.volume_popup.toggle_mic() {
                                    self.repaint_volume_flyout();
                                }
                            } else if let Some(hw_act) = classify_hardware_keysym(sym) {
                                match hw_act {
                                    HardwareKeyAction::VolumeUp => {
                                        self.audio.step(self.cfg.volume_step);
                                        if self.volume_popup.visible() {
                                            let pal = self.current_palette();
                                            self.volume_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                self.audio.level,
                                                self.audio.muted,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                        need_paint = true;
                                    }
                                    HardwareKeyAction::VolumeDown => {
                                        self.audio.step(-self.cfg.volume_step);
                                        if self.volume_popup.visible() {
                                            let pal = self.current_palette();
                                            self.volume_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                self.audio.level,
                                                self.audio.muted,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                        need_paint = true;
                                    }
                                    HardwareKeyAction::VolumeMute => {
                                        self.audio.toggle_mute();
                                        if self.volume_popup.visible() {
                                            let pal = self.current_palette();
                                            self.volume_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                self.audio.level,
                                                self.audio.muted,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                        need_paint = true;
                                    }
                                    HardwareKeyAction::Replay => {
                                        active_drag_grab = None;
                                        self.release_grabs("hwkey");
                                        replay_keycode_async(kp.detail);
                                        need_paint = true;
                                    }
                                }
                            }
                        }
                    }
                    Event::Expose(ex) => {
                        let pal = self.current_palette();
                        let ui_style = self.ui_style;
                        if ex.window == self.win {
                            need_paint = true;
                        } else if Some(ex.window) == self.preview_popup.window() {
                            self.preview_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                self.cfg.previews,
                                ui_style,
                            );
                        } else if Some(ex.window) == self.overflow_popup.window() {
                            self.overflow_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                ui_style,
                            );
                        } else if Some(ex.window) == self.clock_popup.window() {
                            self.paint_clock_flyout();
                        } else if Some(ex.window) == self.volume_popup.window() {
                            self.volume_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.audio.level,
                                self.audio.muted,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                ui_style,
                            );
                        } else if Some(ex.window) == self.battery_popup.window() {
                            if let Some(ref info) = self.battery.clone() {
                                self.battery_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    info,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    ui_style,
                                );
                            }
                        } else if Some(ex.window) == self.drives_popup.window() {
                            self.drives_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                ui_style,
                            );
                        } else if Some(ex.window) == self.lang_overlay.window() {
                            self.paint_lang_overlay();
                        }
                    }
                    Event::PropertyNotify(pn) => {
                        if pn.window == self.root {
                            if pn.atom == self.atoms.client_list
                                || pn.atom == self.atoms.active_window
                            {
                                need_win_refresh = true;
                            } else if pn.atom == self.atoms.xkb_rules_names {
                                self.xkb_layouts = read_xkb_layouts(
                                    &self.conn,
                                    self.root,
                                    self.atoms.xkb_rules_names,
                                );
                                need_paint = true;
                            } else if pn.atom == self.atoms.nfua_fullscreen_active {
                                let next_fs = glass::is_fullscreen_active(&self.conn, self.root);
                                let exited_fs = self.fullscreen_active && !next_fs;
                                let changed_fs = self.fullscreen_active != next_fs;
                                self.fullscreen_active = next_fs;
                                self.sync_popup_glass_config();
                                if changed_fs {
                                    self.repaint_visible_popups();
                                }
                                if exited_fs && self.glass_cfg.glass_enabled {
                                    need_paint = true;
                                }
                            } else if pn.atom == self.atoms.nfua_monitor_scales {
                                self.relocate_bar_window(true);
                                need_paint = true;
                            } else if (pn.atom == self.atoms.nfua_wallpaper_blur_seq
                                || pn.atom == self.atoms.nfua_glass_backdrop_gen)
                                && glass::should_refresh_glass(
                                    self.glass_cfg.glass_enabled,
                                    self.fullscreen_active,
                                )
                            {
                                self.glass_backdrop_dirty = true;
                            }
                        } else if pn.window != self.win {
                            if let Some(meta) = self.win_meta_cache.get_mut(&pn.window) {
                                let mut invalidated = false;
                                if pn.atom == self.atoms.wm_window_type {
                                    meta.wanted = None;
                                    invalidated = true;
                                } else if pn.atom == self.atoms.wm_state {
                                    meta.states = None;
                                    invalidated = true;
                                } else if pn.atom == self.atoms.wm_name
                                    || pn.atom == u32::from(AtomEnum::WM_NAME)
                                {
                                    meta.title = None;
                                    invalidated = true;
                                } else if pn.atom == u32::from(AtomEnum::WM_CLASS) {
                                    meta.app_id = None;
                                    meta.icon_probed_px = None;
                                    invalidated = true;
                                } else if pn.atom == self.atoms.wm_pid {
                                    meta.pid = None;
                                    invalidated = true;
                                } else if pn.atom == self.atoms.wm_icon
                                    || pn.atom == self.atoms.kde_desktop_file
                                    || pn.atom == self.atoms.gtk_application_id
                                {
                                    meta.icon_probed_px = None;
                                    invalidated = true;
                                }
                                if invalidated {
                                    need_win_refresh = true;
                                }
                            }
                        }
                    }
                    Event::ButtonPress(bp) => {
                        if Some(bp.event) == self.preview_popup.window() {
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                if self.wheel.accept(dir, bp.time)
                                    && self.preview_popup.handle_wheel(
                                        dir,
                                        self.scale,
                                        self.cfg.previews,
                                        self.ui_style,
                                    )
                                {
                                    let pal = self.current_palette();
                                    self.preview_popup.paint(
                                        &self.conn,
                                        self.depth,
                                        &mut self.text_engine,
                                        self.scale,
                                        self.theme_mode,
                                        pal.flyout_bg,
                                        pal.effective_accent,
                                        self.cfg.previews,
                                        self.ui_style,
                                    );
                                }
                            } else if (bp.detail == 1 || bp.detail == 2) && {
                                let (px, py) = self
                                    .preview_popup
                                    .to_card_xy(bp.event_x as i32, bp.event_y as i32);
                                self.preview_popup.handle_press(px, py, bp.detail)
                            } {
                                let pal = self.current_palette();
                                self.preview_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.cfg.previews,
                                    self.ui_style,
                                );
                            }
                        } else if Some(bp.event) == self.overflow_popup.window() {
                            self.overflow_hover_since = None;
                            self.tooltip_popup.hide(&self.conn);
                            let (ox, oy) = self
                                .overflow_popup
                                .to_card_xy(bp.event_x as i32, bp.event_y as i32);
                            if let Some(slot) = self.overflow_popup.hit_slot(ox, oy).cloned() {
                                if bp.detail == 1 {
                                    // Button 1 in overflow starts potential drag-to-bar or activates on release
                                    self.tray_drag = Some(TrayDragState {
                                        id: slot.id,
                                        bus: slot.bus,
                                        path: slot.path,
                                        from_bar: false,
                                        start_root: (bp.root_x as i32, bp.root_y as i32),
                                        active: false,
                                        over_overflow: true,
                                        drop_bar_idx: None,
                                        drop_overflow_idx: None,
                                    });
                                } else if bp.detail == 3 {
                                    // Arm on Mouse-Down and open SNI ContextMenu on Mouse-Up so X11
                                    // drops our implicit passive pointer grab before the remote SNI
                                    // client tries grab_pointer() for its popup menu.
                                    self.tooltip_popup.hide(&self.conn);
                                    self.sni_right_press = Some(SniMiddlePress {
                                        bus: slot.bus,
                                        path: slot.path,
                                        from_bar: false,
                                    });
                                } else if bp.detail == 2 {
                                    self.sni_middle_press = Some(SniMiddlePress {
                                        bus: slot.bus,
                                        path: slot.path,
                                        from_bar: false,
                                    });
                                }
                            }
                        } else if Some(bp.event) == self.clock_popup.window() {
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                if !self.cfg.use_solar_clock && self.wheel.accept(dir, bp.time) {
                                    self.clock_popup.step_month(-dir);
                                    self.paint_clock_flyout();
                                }
                            } else if bp.detail == 1 {
                                let (cx, cy) = self
                                    .clock_popup
                                    .to_card_xy(bp.event_x as i32, bp.event_y as i32);
                                self.clock_popup.handle_press(cx, cy);
                            }
                        } else if Some(bp.event) == self.volume_popup.window() {
                            let (vx, vy) = self
                                .volume_popup
                                .to_card_xy(bp.event_x as i32, bp.event_y as i32);
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                if self.wheel.accept(dir, bp.time) {
                                    let step = self.cfg.volume_step;
                                    if !self.volume_popup.handle_wheel(vx, vy, dir, step) {
                                        self.audio.step(dir * step);
                                    }
                                    let pal = self.current_palette();
                                    self.volume_popup.paint(
                                        &self.conn,
                                        self.depth,
                                        &mut self.text_engine,
                                        self.audio.level,
                                        self.audio.muted,
                                        self.scale,
                                        self.theme_mode,
                                        pal.flyout_bg,
                                        pal.effective_accent,
                                        self.ui_style,
                                    );
                                    need_paint = true;
                                }
                            } else if bp.detail == 1 {
                                let hit = self.volume_popup.handle_press(vx, vy);
                                need_paint |= self.on_volume_hit(hit);
                            }
                        } else if Some(bp.event) == self.battery_popup.window() {
                            if bp.detail == 1 {
                                let (bx, by) = self
                                    .battery_popup
                                    .to_card_xy(bp.event_x as i32, bp.event_y as i32);
                                if let BatteryFlyoutHit::SetBrightness(lvl) =
                                    self.battery_popup.handle_press(bx, by)
                                {
                                    let lvl = lvl.clamp(5, 100);
                                    self.cached_backlight = Some(lvl);
                                    self.battery_popup.brightness = Some(lvl);
                                    let s = lvl.to_string();
                                    self.spawn_cmd("nfua-osd", &["brightness", &s, "--no-show"]);
                                    if let Some(ref info) = self.battery.clone() {
                                        let pal = self.current_palette();
                                        self.battery_popup.paint(
                                            &self.conn,
                                            self.depth,
                                            &mut self.text_engine,
                                            info,
                                            self.scale,
                                            self.theme_mode,
                                            pal.flyout_bg,
                                            pal.effective_accent,
                                            self.ui_style,
                                        );
                                    }
                                }
                            }
                        } else if Some(bp.event) == self.drives_popup.window() {
                            if bp.detail == 1 {
                                let (dx, dy) = self
                                    .drives_popup
                                    .to_card_xy(bp.event_x as i32, bp.event_y as i32);
                                self.drives_popup.handle_press(dx, dy);
                            }
                        } else if Some(bp.event) == self.lang_overlay.window() {
                            if bp.detail == 1 {
                                if let Some(idx) = self
                                    .lang_overlay
                                    .hit_row(bp.event_x as i32, bp.event_y as i32)
                                {
                                    self.commit_lang_overlay(idx);
                                }
                            }
                        } else if bp.event == self.win {
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                if self.wheel.accept(dir, bp.time) {
                                    let vertical = matches!(bp.detail, 4 | 5);
                                    self.handle_wheel(
                                        bp.event_x as i32,
                                        bp.event_y as i32,
                                        dir,
                                        vertical,
                                    );
                                }
                            } else if matches!(bp.detail, 1..=3) {
                                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                                // Static taskbar buttons (Start, Search, Task View, Layout EN/UA,
                                // Volume, Network, Battery, Drives, Clock, Action Center, Peek)
                                // arm on Mouse-Down and activate on Mouse-Up over the same button!
                                let static_part = if !(bp.detail == 1 && self.is_on_inner_resize_edge(mx, my)) {
                                    self.bar_static_part_at(mx, my)
                                } else {
                                    None
                                };
                                if let Some(part) = static_part {
                                    self.tooltip_popup.hide(&self.conn);
                                    self.bar_press = Some((bp.detail, part.to_string()));
                                } else if bp.detail == 3 {
                                    // If right-clicking an SNI tray icon, arm on Mouse-Down and open
                                    // its ContextMenu on Mouse-Up so X11 releases our passive grab
                                    // before the remote SNI app calls grab_pointer().
                                    let hit_sni = self
                                        .bar_tray_items
                                        .iter()
                                        .zip(self.layout.tray_icon_rects.iter())
                                        .find(|(_, r)| {
                                            mx >= r[0]
                                                && mx < r[0] + r[2]
                                                && my >= r[1]
                                                && my < r[1] + r[3]
                                        })
                                        .map(|(item, _)| (item.bus.clone(), item.path.clone()));
                                    if let Some((bus, path)) = hit_sni {
                                        self.tooltip_popup.hide(&self.conn);
                                        self.sni_right_press = Some(SniMiddlePress {
                                            bus,
                                            path,
                                            from_bar: true,
                                        });
                                    } else {
                                        self.handle_right_click(
                                            mx,
                                            my,
                                            bp.root_x as i32,
                                            bp.root_y as i32,
                                        );
                                    }
                                } else {
                                    self.handle_click(
                                        mx,
                                        my,
                                        bp.root_x as i32,
                                        bp.root_y as i32,
                                        bp.detail,
                                    );
                                }
                            }
                        }
                    }
                    Event::ButtonRelease(br) => {
                        if let Some((dx, dy)) = latest_task_drag_motion.take() {
                            self.handle_task_drag_motion(dx, dy);
                        }
                        if self.preview_popup.has_press() && (br.detail == 1 || br.detail == 2) {
                            let (x, y) = if Some(br.event) == self.preview_popup.window() {
                                self.preview_popup
                                    .to_card_xy(br.event_x as i32, br.event_y as i32)
                            } else {
                                (-1, -1)
                            };
                            match self.preview_popup.handle_release(x, y, br.detail) {
                                PreviewHit::Activate(xid) => {
                                    self.activate_window(xid);
                                    self.preview_popup.hide(&self.conn);
                                }
                                PreviewHit::Close(xid) => {
                                    self.close_window(xid);
                                    if self.preview_popup.cards.len() > 1 {
                                        let pal = self.current_palette();
                                        self.preview_popup.remove_card_in_place(
                                            &self.conn,
                                            self.depth,
                                            &mut self.text_engine,
                                            xid,
                                            self.scale,
                                            self.theme_mode,
                                            pal.flyout_bg,
                                            pal.effective_accent,
                                            self.cfg.previews,
                                            self.ui_style,
                                        );
                                        self.preview_hide_at = None;
                                    } else {
                                        self.preview_popup.hide(&self.conn);
                                    }
                                }
                                PreviewHit::None => {}
                            }
                        } else if self.bar_press.as_ref().is_some_and(|(b, _)| *b == br.detail) {
                            if let Some((btn, part)) = self.bar_press.take() {
                                if br.event == self.win
                                    && br.detail == btn
                                    && self.bar_static_part_at(br.event_x as i32, br.event_y as i32)
                                        == Some(part.as_str())
                                {
                                    if btn == 3 {
                                        self.handle_right_click(
                                            br.event_x as i32,
                                            br.event_y as i32,
                                            br.root_x as i32,
                                            br.root_y as i32,
                                        );
                                    } else {
                                        self.handle_click(
                                            br.event_x as i32,
                                            br.event_y as i32,
                                            br.root_x as i32,
                                            br.root_y as i32,
                                            btn,
                                        );
                                    }
                                }
                            }
                        } else if br.detail == 3 {
                            if let Some(rp) = self.sni_right_press.take() {
                                let still_same = if rp.from_bar {
                                    if br.event == self.win {
                                        let (mx, my) = (br.event_x as i32, br.event_y as i32);
                                        self.bar_tray_items
                                            .iter()
                                            .zip(self.layout.tray_icon_rects.iter())
                                            .any(|(item, r)| {
                                                mx >= r[0]
                                                    && mx < r[0] + r[2]
                                                    && my >= r[1]
                                                    && my < r[1] + r[3]
                                                    && item.bus == rp.bus
                                                    && item.path == rp.path
                                            })
                                    } else {
                                        false
                                    }
                                } else if Some(br.event) == self.overflow_popup.window() {
                                    let (ox, oy) = self
                                        .overflow_popup
                                        .to_card_xy(br.event_x as i32, br.event_y as i32);
                                    self.overflow_popup
                                        .hit_slot(ox, oy)
                                        .is_some_and(|slot| slot.bus == rp.bus && slot.path == rp.path)
                                } else {
                                    false
                                };
                                if still_same {
                                    let (menu_path, _) = self.sni_menu_info(&rp.bus, &rp.path);
                                    self.open_sni_context_menu(
                                        &rp.bus,
                                        &rp.path,
                                        menu_path.as_deref(),
                                        br.root_x as i32,
                                        br.root_y as i32,
                                    );
                                    need_paint = true;
                                }
                            }
                        } else if br.detail == 2 {
                            if let Some(tid) = self.task_middle_press.take() {
                                if br.event == self.win {
                                    let (mx, my) = (br.event_x as i32, br.event_y as i32);
                                    let released_btn = self
                                        .layout
                                        .task_rects
                                        .iter()
                                        .enumerate()
                                        .find(|(_, r)| {
                                            mx >= r[0]
                                                && mx < r[0] + r[2]
                                                && my >= r[1]
                                                && my < r[1] + r[3]
                                        })
                                        .and_then(|(idx, _)| self.buttons.get(idx).cloned());
                                    if let Some(btn) = released_btn.filter(|b| b.id == tid) {
                                        match resolve_middle_click_action(
                                            &self.cfg.tasks_middle_click,
                                            !btn.windows.is_empty(),
                                        ) {
                                            MiddleClickAction::LaunchNew => {
                                                self.dismiss_popups();
                                                self.launch_app_id(&btn.id);
                                            }
                                            MiddleClickAction::CloseWindows => {
                                                self.dismiss_popups();
                                                for tw in &btn.windows {
                                                    self.close_window(tw.win);
                                                }
                                            }
                                            MiddleClickAction::None => {}
                                        }
                                    }
                                }
                            } else if let Some(mp) = self.sni_middle_press.take() {
                                if mp.from_bar {
                                    if br.event == self.win {
                                        let (mx, my) = (br.event_x as i32, br.event_y as i32);
                                        let still_same = self
                                            .bar_tray_items
                                            .iter()
                                            .zip(self.layout.tray_icon_rects.iter())
                                            .any(|(item, r)| {
                                                mx >= r[0]
                                                    && mx < r[0] + r[2]
                                                    && my >= r[1]
                                                    && my < r[1] + r[3]
                                                    && item.bus == mp.bus
                                                    && item.path == mp.path
                                            });
                                        if still_same {
                                            self.dismiss_popups();
                                            self.sni.send_command(SniCommand::SecondaryActivate {
                                                bus: mp.bus,
                                                path: mp.path,
                                                x: br.root_x as i32,
                                                y: br.root_y as i32,
                                            });
                                        }
                                    }
                                } else if Some(br.event) == self.overflow_popup.window() {
                                    let (ox, oy) = self
                                        .overflow_popup
                                        .to_card_xy(br.event_x as i32, br.event_y as i32);
                                    let still_same = self
                                        .overflow_popup
                                        .hit_slot(ox, oy)
                                        .is_some_and(|slot| slot.bus == mp.bus && slot.path == mp.path);
                                    if still_same {
                                        self.sni.send_command(SniCommand::SecondaryActivate {
                                            bus: mp.bus,
                                            path: mp.path,
                                            x: br.root_x as i32,
                                            y: br.root_y as i32,
                                        });
                                        self.overflow_hover_since = None;
                                        self.tooltip_popup.hide(&self.conn);
                                        self.overflow_popup.hide(&self.conn);
                                        need_paint = true;
                                    }
                                }
                            }
                        } else if br.detail == 1 {
                            if self.bar_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_bar_drag(true);
                            } else if self.tray_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_tray_drag(true, br.root_x as i32, br.root_y as i32);
                            } else if self.task_drag.is_some() {
                                active_drag_grab = None;
                                self.finish_task_drag(true, br.root_x as i32, br.root_y as i32);
                            } else if self.volume_popup.visible()
                                && (Some(br.event) == self.volume_popup.window()
                                    || self.volume_popup.dragging_slider
                                    || self.volume_popup.dragging_stream.is_some())
                            {
                                // Buttons act on release over the pressed target; released
                                // anywhere else, the press is cancelled.
                                let (x, y) = if Some(br.event) == self.volume_popup.window() {
                                    self.volume_popup
                                        .to_card_xy(br.event_x as i32, br.event_y as i32)
                                } else {
                                    (-1, -1)
                                };
                                let hit = self.volume_popup.handle_release(x, y);
                                need_paint |= self.on_volume_hit(hit);
                            } else if self.clock_popup.visible() && self.clock_popup.has_press() {
                                let (x, y) = if Some(br.event) == self.clock_popup.window() {
                                    self.clock_popup
                                        .to_card_xy(br.event_x as i32, br.event_y as i32)
                                } else {
                                    (-1, -1)
                                };
                                match self.clock_popup.handle_release(x, y) {
                                    ClockFlyoutHit::PrevMonth => {
                                        self.clock_popup.step_month(-1);
                                        self.paint_clock_flyout();
                                    }
                                    ClockFlyoutHit::NextMonth => {
                                        self.clock_popup.step_month(1);
                                        self.paint_clock_flyout();
                                    }
                                    ClockFlyoutHit::GoToday => {
                                        self.clock_popup.go_today();
                                        self.paint_clock_flyout();
                                    }
                                    ClockFlyoutHit::SelectDay(y, m, d) => {
                                        self.clock_popup.select_day(y, m, d);
                                        self.paint_clock_flyout();
                                    }
                                    ClockFlyoutHit::OpenClockApp => {
                                        self.clock_popup.hide(&self.conn);
                                        self.spawn_cmd("nfua-clock", &[]);
                                    }
                                    ClockFlyoutHit::OpenCalendars => {
                                        self.open_calendars_dialog();
                                    }
                                    ClockFlyoutHit::OpenDateSettings => {
                                        self.clock_popup.hide(&self.conn);
                                        self.spawn_cmd("nfua-settings", &["--page", "dateandtime"]);
                                    }
                                    ClockFlyoutHit::None => {}
                                }
                            } else if self.battery_popup.visible() && self.battery_popup.has_press() {
                                let (x, y) = if Some(br.event) == self.battery_popup.window() {
                                    self.battery_popup
                                        .to_card_xy(br.event_x as i32, br.event_y as i32)
                                } else {
                                    (-1, -1)
                                };
                                match self.battery_popup.handle_release(x, y) {
                                    BatteryFlyoutHit::SetProfile(prof) => {
                                        self.cached_power_profile = prof.to_string();
                                        self.spawn_cmd("powerprofilesctl", &["set", prof]);
                                        if let Some(ref info) = self.battery.clone() {
                                            let pal = self.current_palette();
                                            self.battery_popup.paint(
                                                &self.conn,
                                                self.depth,
                                                &mut self.text_engine,
                                                info,
                                                self.scale,
                                                self.theme_mode,
                                                pal.flyout_bg,
                                                pal.effective_accent,
                                                self.ui_style,
                                            );
                                        }
                                    }
                                    BatteryFlyoutHit::OpenSettings => {
                                        self.battery_popup.hide(&self.conn);
                                        self.spawn_cmd("nfua-settings", &["--page", "batterysaver"]);
                                    }
                                    BatteryFlyoutHit::SetBrightness(_) | BatteryFlyoutHit::None => {}
                                }
                            } else if self.drives_popup.visible() && self.drives_popup.has_press() {
                                let (x, y) = if Some(br.event) == self.drives_popup.window() {
                                    self.drives_popup
                                        .to_card_xy(br.event_x as i32, br.event_y as i32)
                                } else {
                                    (-1, -1)
                                };
                                if let DrivesFlyoutHit::Eject(idx) =
                                    self.drives_popup.handle_release(x, y)
                                {
                                    if let Some(drive) = self.drives_popup.drives.get(idx).cloned() {
                                        self.drives_popup.hide(&self.conn);
                                        self.spawn_cmd("nfua-devices", &["--eject", &drive.dev_path]);
                                        need_paint = true;
                                    }
                                }
                            }
                        }
                    }
                    Event::EnterNotify(en) => {
                        if Some(en.event) == self.autohide_sensor || en.event == self.win {
                            if self.cfg.autohide {
                                self.autohide.entered(Instant::now());
                                self.sync_autohide_window(false);
                                self.write_geometry_atomic();
                            }
                        } else if Some(en.event) == self.preview_popup.window() {
                            self.pointer_in_preview = true;
                            self.preview_hide_at = None;
                        }
                    }
                    Event::MotionNotify(mn) => {
                        if Some(mn.event) == self.autohide_sensor {
                            if self.cfg.autohide {
                                self.autohide.entered(Instant::now());
                                self.sync_autohide_window(false);
                                self.write_geometry_atomic();
                            }
                        } else if self.bar_drag.is_some() {
                            self.handle_bar_drag_motion(mn.root_x as i32, mn.root_y as i32);
                        } else if self.tray_drag.is_some() {
                            self.handle_tray_drag_motion(mn.root_x as i32, mn.root_y as i32);
                        } else if self.task_drag.is_some() {
                            latest_task_drag_motion = Some((mn.root_x as i32, mn.root_y as i32));
                        } else if mn.event == self.win {
                            latest_bar_motion = Some((
                                mn.event_x as i32,
                                mn.event_y as i32,
                                mn.root_x as i32,
                                mn.root_y as i32,
                            ));
                        } else if Some(mn.event) == self.preview_popup.window() {
                            self.pointer_in_preview = true;
                            self.preview_hide_at = None;
                            let (px, py) = self
                                .preview_popup
                                .to_card_xy(mn.event_x as i32, mn.event_y as i32);
                            if self.preview_popup.handle_motion(px, py) {
                                let pal = self.current_palette();
                                self.preview_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.cfg.previews,
                                    self.ui_style,
                                );
                            }
                        } else if Some(mn.event) == self.overflow_popup.window() {
                            let (ox, oy) = self
                                .overflow_popup
                                .to_card_xy(mn.event_x as i32, mn.event_y as i32);
                            if self.overflow_popup.handle_motion(ox, oy) {
                                self.tooltip_popup.hide(&self.conn);
                                self.overflow_hover_since =
                                    self.overflow_popup.hover_slot().map(|_| Instant::now());
                                let pal = self.current_palette();
                                self.overflow_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.ui_style,
                                );
                            }
                        } else if Some(mn.event) == self.clock_popup.window() {
                            let (cx, cy) = self
                                .clock_popup
                                .to_card_xy(mn.event_x as i32, mn.event_y as i32);
                            if self.clock_popup.handle_motion(cx, cy) {
                                self.paint_clock_flyout();
                            }
                        } else if Some(mn.event) == self.volume_popup.window() {
                            let (vx, vy) = self
                                .volume_popup
                                .to_card_xy(mn.event_x as i32, mn.event_y as i32);
                            let (repaint_v, new_lvl) = self.volume_popup.handle_motion(vx, vy);
                            if let Some(lvl) = new_lvl {
                                self.audio.set_level(lvl);
                                need_paint = true;
                            }
                            if repaint_v {
                                let pal = self.current_palette();
                                self.volume_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.audio.level,
                                    self.audio.muted,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.ui_style,
                                );
                            }
                        } else if Some(mn.event) == self.battery_popup.window() {
                            let (bx, by) = self
                                .battery_popup
                                .to_card_xy(mn.event_x as i32, mn.event_y as i32);
                            let (repaint_b, new_br) = self.battery_popup.handle_motion(bx, by);
                            if let Some(br) = new_br {
                                self.cached_backlight = Some(br);
                                let s = br.to_string();
                                self.spawn_cmd("nfua-osd", &["brightness", &s, "--no-show"]);
                            }
                            if repaint_b {
                                if let Some(ref info) = self.battery.clone() {
                                    let pal = self.current_palette();
                                    self.battery_popup.paint(
                                        &self.conn,
                                        self.depth,
                                        &mut self.text_engine,
                                        info,
                                        self.scale,
                                        self.theme_mode,
                                        pal.flyout_bg,
                                        pal.effective_accent,
                                        self.ui_style,
                                    );
                                }
                            }
                        } else if Some(mn.event) == self.drives_popup.window() && {
                            let (dx, dy) = self
                                .drives_popup
                                .to_card_xy(mn.event_x as i32, mn.event_y as i32);
                            self.drives_popup.handle_motion(dx, dy)
                        } {
                            let pal = self.current_palette();
                            self.drives_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                self.ui_style,
                            );
                        } else if Some(mn.event) == self.lang_overlay.window()
                            && self
                                .lang_overlay
                                .handle_motion(mn.event_x as i32, mn.event_y as i32)
                        {
                            self.paint_lang_overlay();
                        }
                    }
                    Event::LeaveNotify(ln) => {
                        if self.bar_drag.is_some()
                            || self.tray_drag.is_some()
                            || self.task_drag.is_some()
                        {
                            continue;
                        }
                        if ln.event == self.win {
                            if self.cfg.autohide {
                                self.autohide.left(Instant::now());
                            }
                            if self.hover_part.is_some()
                                || self.hover_task.is_some()
                                || self.hover_tray_idx.is_some()
                            {
                                self.hover_part = None;
                                self.hover_task = None;
                                self.hover_tray_idx = None;
                                self.hover_since = None;
                                self.cursors.set(&self.conn, self.win, CursorKind::Arrow);
                                self.tooltip_popup.hide(&self.conn);
                                if self.preview_popup.visible() {
                                    self.preview_hide_at = Some(
                                        Instant::now()
                                            + Duration::from_millis(self.cfg.hover_hide_ms),
                                    );
                                }
                                need_paint = true;
                            }
                        } else if Some(ln.event) == self.preview_popup.window() {
                            self.pointer_in_preview = false;
                            self.preview_hide_at = Some(
                                Instant::now() + Duration::from_millis(self.cfg.hover_hide_ms),
                            );
                        } else if Some(ln.event) == self.clock_popup.window()
                            && self.clock_popup.clear_hover()
                        {
                            self.paint_clock_flyout();
                        } else if Some(ln.event) == self.overflow_popup.window() {
                            self.overflow_hover_since = None;
                            self.tooltip_popup.hide(&self.conn);
                            if self.overflow_popup.clear_hover() {
                                let pal = self.current_palette();
                                self.overflow_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.ui_style,
                                );
                            }
                        } else if Some(ln.event) == self.volume_popup.window()
                            && self.volume_popup.clear_hover()
                        {
                            let pal = self.current_palette();
                            self.volume_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.audio.level,
                                self.audio.muted,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                self.ui_style,
                            );
                        } else if Some(ln.event) == self.battery_popup.window()
                            && self.battery_popup.clear_hover()
                        {
                            if let Some(ref info) = self.battery.clone() {
                                let pal = self.current_palette();
                                self.battery_popup.paint(
                                    &self.conn,
                                    self.depth,
                                    &mut self.text_engine,
                                    info,
                                    self.scale,
                                    self.theme_mode,
                                    pal.flyout_bg,
                                    pal.effective_accent,
                                    self.ui_style,
                                );
                            }
                        } else if Some(ln.event) == self.drives_popup.window()
                            && self.drives_popup.clear_hover()
                        {
                            let pal = self.current_palette();
                            self.drives_popup.paint(
                                &self.conn,
                                self.depth,
                                &mut self.text_engine,
                                self.scale,
                                self.theme_mode,
                                pal.flyout_bg,
                                pal.effective_accent,
                                self.ui_style,
                            );
                        } else if Some(ln.event) == self.lang_overlay.window()
                            && self.lang_overlay.clear_hover()
                        {
                            self.paint_lang_overlay();
                        }
                    }
                    _ => {}
                }
            }

            if let Some((dx, dy)) = latest_task_drag_motion.take() {
                self.handle_task_drag_motion(dx, dy);
                if self.task_drag.as_ref().is_some_and(|d| d.active) && active_drag_grab.is_none() {
                    active_drag_grab =
                        Some(DragGrabGuard::acquire(Rc::clone(&self.conn), self.win));
                }
            }
            if self.tray_drag.as_ref().is_some_and(|d| d.active) && active_drag_grab.is_none() {
                active_drag_grab = Some(DragGrabGuard::acquire(Rc::clone(&self.conn), self.win));
            }

            // Close click-opened flyouts cleanly on click outside (never on simple mouse leave
            // and never mid-drag of a tray icon out of the overflow popup!).
            let want_grab_now = self.bar_drag.is_some()
                || self.tray_drag.is_some()
                || self.task_drag.is_some();
            let any_flyout_now = self.overflow_popup.visible()
                || self.clock_popup.visible()
                || self.volume_popup.visible()
                || self.battery_popup.visible()
                || self.drives_popup.visible();
            if any_flyout_now
                && !want_grab_now
                && !self.volume_popup.dragging_slider
                && self.volume_popup.dragging_stream.is_none()
                && !self.battery_popup.dragging_bright
            {
                let pointer = self.conn.query_pointer(self.root).ok().and_then(|c| c.reply().ok());
                {
                    if let Some(p) = pointer {
                        let btn_down = (p.mask.bits() & 0x0700) != 0;
                        if !btn_down {
                            flyout_saw_release = true;
                        } else if flyout_saw_release {
                            let rx = p.root_x as i32;
                            let ry = p.root_y as i32;
                            let in_rect = |r: [i32; 4]| {
                                rx >= r[0] && rx < r[0] + r[2] && ry >= r[1] && ry < r[1] + r[3]
                            };
                            let inside = in_rect(self.bar_rect)
                                || (self.overflow_popup.visible()
                                    && in_rect(self.overflow_popup.rect))
                                || (self.clock_popup.visible() && in_rect(self.clock_popup.rect))
                                || (self.volume_popup.visible()
                                    && in_rect(self.volume_popup.rect))
                                || (self.battery_popup.visible()
                                    && in_rect(self.battery_popup.rect))
                                || (self.drives_popup.visible()
                                    && in_rect(self.drives_popup.rect));
                            if !inside {
                                self.hide_click_flyouts();
                                flyout_saw_release = false;
                                need_paint = true;
                            }
                        }
                    }
                }
            }

            if let Some(chosen) = self.lang_overlay.watchdog_tick(
                &self.conn,
                self.root,
                self.super_space.super_mask(),
                Instant::now(),
            ) {
                self.apply_xkb_group(chosen);
            }

            self.sync_flyout_focus();

            // Autohide slide animation & hide delay tick
            if self.cfg.autohide {
                let busy = self.is_autohide_busy();
                if self.autohide.tick(Instant::now(), busy) {
                    self.sync_autohide_window(false);
                    self.write_geometry_atomic();
                }
            }

            // Logo-state TTL expiration tick
            if self.expire_logo_states() {
                need_paint = true;
            }

            if need_relocate {
                self.relocate_bar_window(true);
                self.relayout_and_paint();
                self.write_geometry_atomic();
            }

            // Coalesced bar MotionNotify handling (zero hover flicker!)
            if let Some((mx, my, _rx, _ry)) = latest_bar_motion {
                let hit =
                    |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
                let on_resize = self.is_on_inner_resize_edge(mx, my);
                let hp = if on_resize {
                    None
                } else if hit(self.layout.start) {
                    Some("start".into())
                } else if self.layout.search.map(hit).unwrap_or(false) {
                    Some("search".into())
                } else if self.layout.taskview.map(hit).unwrap_or(false) {
                    Some("taskview".into())
                } else if self.layout.chevron.map(hit).unwrap_or(false) {
                    Some("chevron".into())
                } else if self.layout.drives.map(hit).unwrap_or(false) {
                    Some("drives".into())
                } else if self.layout.battery.map(hit).unwrap_or(false) {
                    Some("battery".into())
                } else if self.layout.network.map(hit).unwrap_or(false) {
                    Some("network".into())
                } else if self.layout.volume.map(hit).unwrap_or(false) {
                    Some("volume".into())
                } else if self.layout.layout_ind.map(hit).unwrap_or(false) {
                    Some("layout".into())
                } else if self.layout.clock.map(hit).unwrap_or(false) {
                    Some("clock".into())
                } else if self.layout.actioncenter.map(hit).unwrap_or(false) {
                    Some("actioncenter".into())
                } else if hit(self.layout.peek) {
                    Some("peek".into())
                } else {
                    None
                };
                let ht = if on_resize {
                    None
                } else {
                    self.layout.task_rects.iter().position(|r| hit(*r))
                };
                let htr = if on_resize {
                    None
                } else {
                    self.layout.tray_icon_rects.iter().position(|r| hit(*r))
                };

                let interactive = hp.is_some() || ht.is_some() || htr.is_some();
                let cursor_kind = if on_resize {
                    if self.cfg.edge.is_vertical() {
                        CursorKind::ResizeEW
                    } else {
                        CursorKind::ResizeNS
                    }
                } else if interactive {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                self.cursors.set(&self.conn, self.win, cursor_kind);

                if let Some(ti) = ht {
                    if self.preview_popup.visible()
                        && self.buttons.get(ti).is_some_and(|b| b.id == self.preview_popup.group_id)
                    {
                        self.preview_hide_at = None;
                    }
                }

                if hp != self.hover_part || ht != self.hover_task || htr != self.hover_tray_idx {
                    self.hover_part = hp;
                    self.hover_task = ht;
                    self.hover_tray_idx = htr;
                    self.hover_since = if interactive {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    self.tooltip_popup.hide(&self.conn);
                    if ht.is_none() && self.preview_popup.visible() {
                        self.preview_hide_at = Some(
                            Instant::now() + Duration::from_millis(self.cfg.hover_hide_ms),
                        );
                    }
                    need_paint = true;
                }
            }

            // Check SNI / D-Bus wakeup pipe
            if snifd >= 0 && (fds[3].revents & libc::POLLIN) != 0 {
                let prev_sig = TraySyncSig::capture(self);
                self.sni.drain_wake();
                self.sync_sni();
                let next_sig = TraySyncSig::capture(self);
                if next_sig.all_keys != prev_sig.all_keys
                    || next_sig.bar_visuals.len() != prev_sig.bar_visuals.len()
                    || next_sig.overflow_len != prev_sig.overflow_len
                {
                    need_win_refresh = true;
                } else if next_sig.bar_visuals != prev_sig.bar_visuals
                    || next_sig.unread_count != prev_sig.unread_count
                    || next_sig.own_watcher != prev_sig.own_watcher
                {
                    need_paint = true;
                }
                if self.overflow_popup.visible() {
                    let for_drag = self.overflow_popup.drop_highlight;
                    self.open_overflow_popup(for_drag);
                }
            }

            // Drain coalesced live-wallpaper SHM blur notifications strictly AFTER all X11
            // input events, rate-capped to >=33 ms (~30 Hz) using cached `self.glass_cfg`.
            if self.glass_backdrop_dirty {
                let glass_active =
                    glass::should_refresh_glass(self.glass_cfg.glass_enabled, self.fullscreen_active);
                let now = Instant::now();
                let (do_drain, _wait_ms) = drain_blur_refresh_due(
                    self.glass_backdrop_dirty,
                    glass_active,
                    self.last_glass_backdrop_at,
                    now,
                    BLUR_REFRESH_MIN_INTERVAL,
                );
                if !glass_active {
                    self.glass_backdrop_dirty = false;
                } else if do_drain {
                    self.glass_backdrop_dirty = false;
                    self.last_glass_backdrop_at = Some(now);
                    self.refresh_visible_popups_wallpaper_glass();
                    need_paint = true;
                }
            }

            if need_win_refresh {
                self.refresh_windows(false);
                self.relayout_and_paint();
                self.write_geometry_atomic();
                self.enforce_hard_edge();
            } else {
                if need_paint {
                    self.paint();
                }
                if need_hard_edge {
                    self.enforce_hard_edge();
                }
            }

            // Poll XDND spring-load timer
            self.poll_xdnd_spring();

            // Update hover tooltips & live previews
            self.update_hover_popups(false);

            // R25 Wall liveness (event-driven via pidfd_open) + finite grace/escalation timers
            if !self.wall_entries.is_empty() {
                let wall_pidfd_ready = !wall_fired_keys.is_empty();
                let fallback_due = self.wall_pidfds.has_fallback_pids()
                    && self.last_wall_fallback_poll.elapsed() >= Duration::from_secs(2);
                if fallback_due {
                    self.last_wall_fallback_poll = Instant::now();
                }
                let any_timer = self
                    .wall_entries
                    .values()
                    .any(|we| we.pending_until.is_some() || we.kill_escalate_at.is_some());
                if wall_pidfd_ready || any_timer || fallback_due {
                    let now = Instant::now();
                    let mut wall_changed = false;
                    for we in self.wall_entries.values_mut() {
                        if wall::check_escalation(we) {
                            wall_changed = true;
                        }
                        if !we.is_alive() {
                            wall_changed = true;
                        }
                        if let Some(until) = we.pending_until {
                            if now >= until {
                                we.pending_until = None;
                                wall_changed = true;
                            }
                        }
                    }
                    if wall_pidfd_ready && !wall_changed {
                        for key in wall_fired_keys {
                            self.wall_pidfds.downgrade_to_fallback(key);
                        }
                    }
                    if wall_changed {
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                    }
                }
            }

            // Periodic low-frequency XKB/network/solar/theme check
            if self.last_sys_poll.elapsed() >= Duration::from_secs(2) {
                self.last_sys_poll = Instant::now();
                self.audio.link.sync_routes();
                let next_theme_sig = common_cfg::signature(&theme::theme_file());
                let next_locale_sig = common_cfg::signature(&i18n::locale_file());
                if self.theme_cache.refresh()
                    || std::mem::take(&mut self.theme_dirty)
                    || next_theme_sig != self.shell_theme_sig
                    || next_locale_sig != self.locale_sig
                {
                    self.reload_config_and_theme();
                }
                let mut sys_changed = false;
                if let Some(ref xkb) = self.xkb {
                    let g = xkb.active_group();
                    if g != self.xkb_group {
                        self.xkb_group = g;
                        sys_changed = true;
                    }
                }
                let prev_net = self.network.kind;
                self.network.refresh();
                if self.network.kind != prev_net {
                    sys_changed = true;
                }
                if self.cfg.use_solar_clock {
                    let step = self.cfg.solar_refresh.max(10) as i64;
                    let now_tick = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64
                        / step;
                    if now_tick != self.last_solar_min {
                        self.last_solar_min = now_tick;
                        self.solar_state =
                            Some(SolarState::now(self.solar_loc.0, self.solar_loc.1));
                        sys_changed = true;
                    }
                }
                if sys_changed {
                    self.paint();
                }
            }

            // Event-driven removable drives check (USB / SD hot-plug via uevent + mounts FD)
            let mut drives_dirty = false;
            if self.cfg.drives_enabled {
                if uevfd >= 0 && (fds[7].revents & libc::POLLIN) != 0 && self.drive_monitor.drain_uevent() {
                    drives_dirty = true;
                }
                if mntfd >= 0 && (fds[8].revents & (libc::POLLPRI | libc::POLLERR)) != 0 {
                    self.drive_monitor.drain_mounts();
                    drives_dirty = true;
                }
                if drv_test_fd >= 0 && (fds[9].revents & libc::POLLIN) != 0 && self.drive_monitor.drain_test_inotify() {
                    drives_dirty = true;
                }
                if !self.drive_monitor.has_event_fds()
                    && self.last_drives_poll.elapsed() >= Duration::from_secs(15)
                {
                    self.last_drives_poll = Instant::now();
                    drives_dirty = true;
                }
            }
            if drives_dirty {
                let next_drives = scan_removable_drives();
                if next_drives != self.drives {
                    let presence_changed = next_drives.is_empty() != self.drives.is_empty();
                    self.drives = next_drives;
                    if presence_changed {
                        self.relayout_and_paint();
                        self.write_geometry_atomic();
                    }
                    if self.drives_popup.visible() {
                        if self.drives.is_empty() {
                            self.drives_popup.hide(&self.conn);
                        } else {
                            self.open_drives_flyout();
                        }
                    }
                }
            }

            // Periodic 30s laptop + wireless peripheral battery refresh (non-blocking background task)
            if self.last_battery_poll.elapsed() >= Duration::from_secs(30) {
                self.last_battery_poll = Instant::now();
                self.battery_refresher
                    .trigger(true, self.battery_popup.visible());
            }

            let cal_updated = self.calendar.poll_refresh();
            let (now_clk, _) = format_clock_now(
                &self.cfg.clock_time_fmt,
                &self.cfg.clock_date_fmt,
                self.cfg.clock_seconds,
            );
            if now_clk != self.last_clock_key && self.cfg.show_clock && !self.cfg.use_solar_clock {
                self.paint();
            }
            if self.clock_popup.visible()
                && (cal_updated || self.clock_popup.tick_needs_repaint())
            {
                self.paint_clock_flyout();
            }

            // Live inotify watcher on config.json, shell/theme.json, fonts.json, state files
            if wfd >= 0 && (fds[2].revents & libc::POLLIN) != 0 {
                let changes = self
                    .watcher
                    .as_mut()
                    .map(|w| w.drain_changes())
                    .unwrap_or_default();
                if !changes.is_empty() {
                    let cfg_files = [
                        config_path(),
                        logo_patterns_path(),
                        theme::theme_file(),
                        theme::fonts_file(),
                        i18n::locale_file(),
                        paths::shell_file("region.json"),
                    ];
                    let need_cfg_reload = changes.iter().any(|p| cfg_files.contains(p));
                    self.refresh_runtime_states();
                    if need_cfg_reload {
                        self.reload_config_and_theme();
                    } else {
                        self.paint();
                    }
                }
            }

            if self.tick_logo_animations(wall_secs_now(), Instant::now()) {
                self.paint();
            }

            server.poll_once(|msg, _peer| {
                let msg = msg.trim();
                if msg == "PING" {
                    return Some("PONG".into());
                }
                if msg == "QUIT" || msg == "q" {
                    quit_now = true;
                    return Some("OK".into());
                }
                if msg == "WINX" {
                    open_winx_deferred = true;
                    return Some("OK".into());
                }
                if msg == "MIXER" {
                    open_mixer_deferred = true;
                    return Some("OK".into());
                }
                if msg == "RELOAD" {
                    self.reload_config_and_theme();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if msg == "REFRESH" || msg.starts_with("REFRESH ") {
                    self.reload_logo_patterns();
                    if self.cfg.drives_enabled {
                        self.drives = scan_removable_drives();
                    }
                    self.refresh_windows(true);
                    self.relayout_and_paint();
                    self.write_geometry_atomic();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if msg == "REFRESH_WINDOWS" {
                    self.refresh_windows(true);
                    self.relayout_and_paint();
                    self.write_geometry_atomic();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if msg == "HIDE_POPUPS" {
                    self.dismiss_popups();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if msg == "RELEASE_GRABS" || msg.starts_with("RELEASE_GRABS ") {
                    let why = msg.strip_prefix("RELEASE_GRABS").unwrap_or("").trim();
                    active_drag_grab = None;
                    let closed = self.release_grabs(if why.is_empty() { "ipc" } else { why });
                    return Some(json!(closed).to_string());
                }
                if msg == "REFRESH_CALENDAR" {
                    self.calendar.maybe_refresh(true);
                    return Some("OK".into());
                }
                if let Some(out) = msg.strip_prefix("SHOT ") {
                    if !is_test_display_mode() {
                        return Some("ERR SHOT disabled outside test mode".into());
                    }
                    return match self.save_surface_png(Path::new(out.trim())) {
                        Ok(()) => Some("OK".into()),
                        Err(e) => Some(format!("ERR {e}")),
                    };
                }
                if let Some(idx_s) = msg.strip_prefix("HOVER_TASK ") {
                    if let Ok(idx) = idx_s.trim().parse::<usize>() {
                        self.hover_task = Some(idx);
                        self.hover_part = None;
                        self.hover_tray_idx = None;
                        self.hover_since = Some(Instant::now());
                        self.paint();
                        self.update_hover_popups(true);
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(rest) = msg.strip_prefix("TRAY_ADD ") {
                    let mut sp = rest.splitn(2, ' ');
                    let id = sp.next().unwrap_or("tray-item").to_string();
                    let title = sp.next().unwrap_or(&id).to_string();
                    self.sni.inject_test_item(SniItem {
                        service: format!(":test/{id}"),
                        bus: ":test".into(),
                        path: "/StatusNotifierItem".into(),
                        id: id.clone(),
                        title,
                        status: "Active".into(),
                        icon_name: id,
                        icon_theme_path: String::new(),
                        pixmap: None,
                        pid: 0,
                        menu_path: None,
                        item_is_menu: false,
                    });
                    self.sync_sni();
                    self.relayout_and_paint();
                    self.write_geometry_atomic();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(id) = msg.strip_prefix("TRAY_REMOVE ") {
                    self.sni.remove_test_item(id.trim());
                    self.sync_sni();
                    self.relayout_and_paint();
                    self.write_geometry_atomic();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(pid_s) = msg.strip_prefix("WALL_BRING ") {
                    if let Ok(pid) = pid_s.trim().parse::<u32>() {
                        if let Some(we) = self.wall_entries.values().find(|w| w.pid == pid).cloned()
                        {
                            let res = self.bring_wall_entry_back(we.xid, we.pid);
                            self.last_wall_action = Some(res);
                        }
                    }
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(pid_s) = msg.strip_prefix("WALL_DISMISS ") {
                    if let Ok(pid) = pid_s.trim().parse::<u32>() {
                        if let Some(res) = wall::dismiss_wall_pid(
                            &mut self.wall_entries,
                            &mut self.window_order,
                            pid,
                        ) {
                            self.last_wall_action = Some(res);
                        }
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(pid_s) = msg.strip_prefix("WALL_FORCE_CLOSE ") {
                    if !is_test_display_mode() {
                        return Some("ERR WALL_FORCE_CLOSE disabled outside test mode".into());
                    }
                    if let Ok(pid) = pid_s.trim().parse::<u32>() {
                        if let Some(we) = self.wall_entries.values_mut().find(|w| w.pid == pid) {
                            let res = wall::force_close_entry(we);
                            self.last_wall_action = Some(res);
                        } else if wall::is_protected_pid(pid) {
                            self.last_wall_action = Some(WallActionResult {
                                action: "force_close".into(),
                                pid,
                                ok: false,
                                refused: true,
                                reason: "protected process".into(),
                                signals: Vec::new(),
                            });
                        }
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(rest) = msg.strip_prefix("LOGO_STATE ") {
                    let mut sp = rest.split_whitespace();
                    if let (Some(name), Some(state)) = (sp.next(), sp.next()) {
                        let secs: u32 = sp.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                        self.set_logo_state(name, state == "on", secs);
                        self.paint();
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(id) = msg.strip_prefix("PIN ") {
                    if !id.is_empty() && !self.cfg.pinned.contains(&id.to_string()) {
                        self.cfg.pinned.push(id.to_string());
                        let _ = write_nested_config(
                            &config_path(),
                            "tasks.pinned",
                            json!(self.cfg.pinned),
                        );
                        self.refresh_windows(false);
                        self.relayout_and_paint();
                        let _ = self.conn.flush();
                    }
                    return Some("OK".into());
                }
                if let Some(id) = msg.strip_prefix("UNPIN ") {
                    self.cfg.pinned.retain(|p| p != id);
                    let _ = write_nested_config(
                        &config_path(),
                        "tasks.pinned",
                        json!(self.cfg.pinned),
                    );
                    self.refresh_windows(false);
                    self.relayout_and_paint();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(n) = msg.strip_prefix("UNREAD ") {
                    let val = n.trim().parse().unwrap_or(0);
                    self.manual_unread = Some(val);
                    self.unread_count = val;
                    self.paint();
                    let _ = self.conn.flush();
                    return Some("OK".into());
                }
                if let Some(out) = msg.strip_prefix("WINX_SHOT ") {
                    if !is_test_display_mode() {
                        return Some("ERR WINX_SHOT disabled outside test mode".into());
                    }
                    let dest = Path::new(out.trim());
                    let file = match create_exclusive_png_file(dest) {
                        Ok(f) => f,
                        Err(e) => return Some(format!("ERR {e}")),
                    };
                    if let Some(ref mut eng) = self.text_engine {
                        let m = build_winx_menu();
                        let geom = context_menu::measure_menu(&m, eng, self.scale);
                        let mut surf = ShmSurface::new(&self.conn);
                        surf.ensure_size(&self.conn, geom.width, geom.height);
                        context_menu::render_menu_into(
                            &mut surf,
                            eng,
                            &mut self.icon_loader,
                            &m,
                            &geom,
                            Some(12),
                            self.scale,
                        );
                        let src = surf.pixels();
                        let mut rgba = vec![0u8; (geom.width as usize) * (geom.height as usize) * 4];
                        for (s, d) in src.as_chunks::<4>().0.iter().zip(rgba.as_chunks_mut::<4>().0.iter_mut()) {
                            d[0] = s[2];
                            d[1] = s[1];
                            d[2] = s[0];
                            d[3] = 255;
                        }
                        let mut enc = png::Encoder::new(BufWriter::new(file), geom.width, geom.height);
                        enc.set_color(png::ColorType::Rgba);
                        enc.set_depth(png::BitDepth::Eight);
                        let res = enc
                            .write_header()
                            .map_err(|e| e.to_string())
                            .and_then(|mut wr| wr.write_image_data(&rgba).map_err(|e| e.to_string()));
                        surf.release(&self.conn);
                        if let Err(e) = res {
                            return Some(format!("ERR {e}"));
                        }
                    }
                    return Some("OK".into());
                }
                let mut apply_updates: Vec<(String, Value)> = Vec::new();
                let hook_reply = cli::serve_hook(
                    msg,
                    &self.table,
                    || flatten_for_hooks(&self.raw_cfg, &self.table),
                    |k, v| {
                        apply_updates.push((k.to_string(), v));
                        Ok(())
                    },
                    || self.state_map(),
                );
                if let Some(reply) = hook_reply {
                    if !apply_updates.is_empty() {
                        for (k, v) in apply_updates {
                            if k == "size" {
                                let is_small = v.as_str() == Some("small");
                                let _ = write_nested_config(
                                    &config_path(),
                                    "small_buttons",
                                    json!(is_small),
                                );
                                let _ =
                                    write_nested_config(&config_path(), "height", json!("auto"));
                            } else if k == "small_buttons" {
                                let sz = if v.as_bool().unwrap_or(false) {
                                    "small"
                                } else {
                                    "normal"
                                };
                                let _ = write_nested_config(&config_path(), "size", json!(sz));
                                let _ =
                                    write_nested_config(&config_path(), "height", json!("auto"));
                            }
                            let _ = write_nested_config(&config_path(), &k, v);
                        }
                        self.reload_config_and_theme();
                        let _ = self.conn.flush();
                    }
                    return Some(reply);
                }
                Some("ERR unknown command".into())
            });

            if open_winx_deferred {
                if self.cfg.autohide {
                    self.autohide.reveal("winx", true, Instant::now());
                    self.sync_autohide_window(false);
                }
                let anchor_y = if self.cfg.edge == BarEdge::Bottom {
                    (self.bar_rect[1] - 4).max(2)
                } else {
                    self.bar_rect[1] + self.bar_rect[3] + 2
                };
                self.open_winx_menu(self.bar_rect[0] + self.layout.start[0], anchor_y);
            }

            if open_mixer_deferred {
                self.dismiss_popups();
                self.open_volume_flyout();
                self.paint();
            }

            // Flyout input of this round goes out now; a closed flyout narrows the subscription
            // and a finished drag shows the server's state again.
            self.on_audio_changes(audio_link::Changes::default());

            if quit_now {
                break;
            }
        }

        // Clean shutdown: drop grabs, clear XFixes barriers, remove geometry file, release SHM
        drop(active_drag_grab);
        if let Some(ref mut he) = self.hard_edge {
            he.clear_barriers(&self.conn);
        }
        self.super_space.release(&self.conn, self.root);
        self.super_digits.release(&self.conn, self.root);
        self.dismiss_popups();
        if let Some(sw) = self.autohide_sensor.take() {
            let _ = self.conn.destroy_window(sw);
        }
        self.cursors.release(&self.conn);
        let gpath = geometry_path();
        if let Ok(raw) = fs::read_to_string(&gpath) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.get("pid").and_then(|p| p.as_u64()) == Some(std::process::id() as u64) {
                    let _ = fs::remove_file(&gpath);
                }
            }
        }
        self.surface.release(&self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlassSlotKind {
    Hover,
    Active,
    ActiveHover,
    Running,
}

type Rgba8 = (u8, u8, u8, u8);

#[inline]
fn glass_slot_colors(light: bool, kind: GlassSlotKind) -> (Rgba8, Option<Rgba8>) {
    if light {
        match kind {
            GlassSlotKind::Hover => ((20, 28, 42, 24), None),
            GlassSlotKind::Active => ((255, 255, 255, 138), Some((20, 28, 42, 34))),
            GlassSlotKind::ActiveHover => ((255, 255, 255, 174), Some((20, 28, 42, 46))),
            GlassSlotKind::Running => ((255, 255, 255, 84), None),
        }
    } else {
        match kind {
            GlassSlotKind::Hover => ((255, 255, 255, 34), None),
            GlassSlotKind::Active => ((255, 255, 255, 46), Some((255, 255, 255, 56))),
            GlassSlotKind::ActiveHover => ((255, 255, 255, 62), Some((255, 255, 255, 72))),
            GlassSlotKind::Running => ((255, 255, 255, 20), None),
        }
    }
}

/// Paint a sleek translucent rounded glass highlight pill for a taskbar button (Start, Search,
/// Task View, running/active apps, tray/clock) with ZERO opaque dark square cutout.
#[allow(clippy::too_many_arguments)]
fn paint_glass_pill_into(
    surface: &mut ShmSurface,
    rect: [i32; 4],
    scale: f32,
    tile_px: Option<i32>,
    light: bool,
    kind: GlassSlotKind,
) {
    let [x, y, w, h] = rect;
    let (px, py, pw, ph) = if let Some(tsz_max) = tile_px {
        let tsz = tsz_max
            .min(w - (4.0 * scale).round() as i32)
            .min(h - (6.0 * scale).round() as i32)
            .max(8);
        (x + (w - tsz) / 2, y + (h - tsz) / 2, tsz, tsz)
    } else {
        let ins_x = (2.0 * scale).round() as i32;
        let ins_y = (4.0 * scale).round() as i32;
        (
            x + ins_x,
            y + ins_y,
            (w - ins_x * 2).max(4),
            (h - ins_y * 2).max(4),
        )
    };
    let r = ModernTokens::radius_px(7, pw, ph, scale);
    let (fill, rim) = glass_slot_colors(light, kind);
    glass::blend_rounded_rect_rgba(surface, px, py, pw, ph, r, fill);
    if let Some(rim_col) = rim {
        glass::stroke_rounded_rect_rgba(surface, px, py, pw, ph, r, 1.0, rim_col);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_part_hover_into(
    surface: &mut ShmSurface,
    rect: [i32; 4],
    edge: BarEdge,
    scale: f32,
    tile_r: f32,
    modern: bool,
    top_inset: i32,
    bg: Rgb,
) {
    let [x, y, w, h] = rect;
    if modern {
        let ins = (4.0 * scale).round() as i32;
        let tw = (w - (2.0 * scale).round() as i32 * 2).max(4);
        let th = (h - ins * 2).max(4);
        draw_rounded_tile(
            surface,
            x + (w - tw) / 2,
            y + (h - th) / 2,
            tw,
            th,
            tile_r,
            bg,
            None,
        );
    } else {
        let (rx, ry, rw, rh) = match edge {
            BarEdge::Bottom => (x, y + top_inset, w, h - top_inset),
            BarEdge::Top => (x, y, w, h - top_inset),
            BarEdge::Left => (x, y, w - top_inset, h),
            BarEdge::Right => (x + top_inset, y, w - top_inset, h),
        };
        surface.fill_rect(rx, ry, rw.max(1), rh.max(1), bg);
    }
}

/// Safe Pass-2 fallback matching reverse-DNS desktop/window IDs (e.g. `org.mozilla.firefox` <->
/// `firefox`) without ever cross-matching distinct hyphenated channels like `google-chrome` vs
/// `google-chrome-canary` or `google-chrome-beta`.
fn pin_matches_rdns_fallback(pin_l: &str, app_id: &str) -> bool {
    if pin_l.is_empty() || app_id.is_empty() {
        return false;
    }
    let pin_tail = pin_l.rsplit('.').next().unwrap_or(pin_l);
    let app_tail = app_id.rsplit('.').next().unwrap_or(app_id);
    pin_tail == app_tail && (pin_l.contains('.') || app_id.contains('.'))
}

fn pretty_app_name(id: &str) -> String {
    match id {
        "nfua-explorer" => "File Explorer".into(),
        "nfua-settings" => "Settings".into(),
        "nfua-install" => "App Installer".into(),
        "firefox" => "Firefox".into(),
        "nfua-terminal" => "Terminal".into(),
        "nfua-taskmgr" => "Task Manager".into(),
        _ => id.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskbarCli {
    Help,
    Version,
    Hooks,
    Quit,
    Reload,
    Refresh(String),
    WinX,
    Mixer,
    ShutdownDialog(shutdown_dialog::DialogArgs),
    LogoState {
        name: String,
        on: bool,
        seconds: u32,
    },
    LogoPatterns {
        json_only: bool,
    },
    LogoCheck(String),
    LogoRender(Vec<String>),
    Windows,
    Pin(String),
    Unpin(String),
    Daemon {
        standalone: bool,
        restart: bool,
    },
}

pub(crate) fn parse_cli_args(args: &[String]) -> Result<TaskbarCli, (i32, String)> {
    if args.is_empty() {
        return Ok(TaskbarCli::Daemon {
            standalone: false,
            restart: false,
        });
    }
    let cmd = args[0].as_str();
    match cmd {
        "--help" | "-h" => Ok(TaskbarCli::Help),
        "--version" | "-V" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Version)
        }
        "--status" | "--get" | "--set" | "--keys" => Ok(TaskbarCli::Hooks),
        "--quit" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Quit)
        }
        "--reload" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Reload)
        }
        "--refresh" => {
            if args.len() > 2 {
                return Err((2, format!("usage: {APP} --refresh [WHAT]")));
            }
            Ok(TaskbarCli::Refresh(args.get(1).cloned().unwrap_or_default()))
        }
        "--winx" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::WinX)
        }
        "--mixer" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Mixer)
        }
        "--shutdown-dialog" => shutdown_dialog::parse_args(&args[1..])
            .map(TaskbarCli::ShutdownDialog)
            .map_err(|e| (2, e)),
        "--logo-state" => {
            let name = args.get(1).map(String::as_str).unwrap_or("");
            let word = args.get(2).map(String::as_str).unwrap_or("");
            let sec_str = args.get(3).map(String::as_str).unwrap_or("0");
            if args.len() < 3
                || args.len() > 4
                || name.is_empty()
                || name.starts_with("--")
                || !matches!(word, "on" | "off")
            {
                return Err((
                    2,
                    format!("usage: {APP} --logo-state NAME on|off [SECONDS]"),
                ));
            }
            let seconds = sec_str.parse::<u32>().map_err(|_| {
                (
                    2,
                    format!("usage: {APP} --logo-state NAME on|off [SECONDS]"),
                )
            })?;
            Ok(TaskbarCli::LogoState {
                name: name.to_string(),
                on: word == "on",
                seconds,
            })
        }
        "--logo-patterns" => {
            if args.len() > 2 || (args.len() == 2 && args[1] != "--json") {
                return Err((2, format!("usage: {APP} --logo-patterns [--json]")));
            }
            Ok(TaskbarCli::LogoPatterns {
                json_only: args.get(1).map(String::as_str) == Some("--json"),
            })
        }
        "--logo-check" => {
            if args.len() != 2 || args[1].starts_with("--") {
                return Err((2, format!("usage: {APP} --logo-check FILE")));
            }
            Ok(TaskbarCli::LogoCheck(args[1].clone()))
        }
        "--logo-render" => Ok(TaskbarCli::LogoRender(args[1..].to_vec())),
        "--windows" => {
            if args.len() > 1 {
                return Err((2, format!("{APP}: unexpected argument: {}", args[1])));
            }
            Ok(TaskbarCli::Windows)
        }
        "--pin" => {
            if args.len() != 2 || args[1].is_empty() || args[1].starts_with("--") {
                return Err((2, format!("usage: {APP} --pin ID")));
            }
            Ok(TaskbarCli::Pin(args[1].clone()))
        }
        "--unpin" => {
            if args.len() != 2 || args[1].is_empty() || args[1].starts_with("--") {
                return Err((2, format!("usage: {APP} --unpin ID")));
            }
            Ok(TaskbarCli::Unpin(args[1].clone()))
        }
        "--daemon" | "--standalone" | "--restart" => {
            let mut standalone = false;
            let mut restart = false;
            for a in args {
                match a.as_str() {
                    "--daemon" => {}
                    "--standalone" => standalone = true,
                    "--restart" => restart = true,
                    other => {
                        return Err((2, format!("{APP}: unknown option: {other}")));
                    }
                }
            }
            Ok(TaskbarCli::Daemon {
                standalone,
                restart,
            })
        }
        other => Err((2, format!("{APP}: unknown option: {other}"))),
    }
}

fn list_open_windows_json() -> Result<Value, String> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|_| "no display".to_string())?;
    let root = conn.setup().roots[screen_num].root;
    let atoms = Atoms::intern(&conn)?;

    let client_list: Vec<Window> = conn
        .get_property(false, root, atoms.client_list, AtomEnum::WINDOW, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default();
    let active_win: Window = conn
        .get_property(false, root, atoms.active_window, AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .unwrap_or(0);

    let mut out = Vec::new();
    for w in client_list {
        let pid = conn
            .get_property(false, w, atoms.wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0);
        let cls_parts: Vec<String> = conn
            .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|rep| {
                rep.value
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let instance = cls_parts.first().cloned().unwrap_or_default();
        let wm_class = cls_parts.get(1).cloned().unwrap_or_else(|| instance.clone());
        let title = conn
            .get_property(false, w, atoms.wm_name, atoms.utf8_string, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|r| !r.value.is_empty())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        let pr = program_of(pid, &wm_class, &instance, &title, w == active_win);
        out.push(json!({
            "process": pr.process,
            "exe": pr.exe,
            "wm_class": pr.wm_class,
            "instance": pr.instance,
            "title": pr.title,
            "pid": pr.pid,
            "front": pr.front,
        }));
    }
    Ok(Value::Array(out))
}

// ---------------------------------------------------------------------------
// Entrypoint & Front-End CLI Hooks
// ---------------------------------------------------------------------------

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    install_signals();
    let args: Vec<String> = env::args().skip(1).collect();
    let parsed = match parse_cli_args(&args) {
        Ok(c) => c,
        Err((code, msg)) => {
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };

    let table = key_table();
    let sock = socket_path();
    let cfg_path = config_path();

    let (standalone, restart) = match parsed {
        TaskbarCli::Help => {
            println!(
                "Usage: nfua-taskbar-rs [--daemon | --standalone | --restart | --reload | \
                 --refresh [WHAT] | --winx | --mixer | --shutdown-dialog [ACTION] [--shot FILE] [--theme dark|light] [--dry-run] | \
                 --logo-state NAME on|off [SECONDS] | --logo-patterns [--json] | \
                 --logo-check FILE | --logo-render ... | --windows | --pin ID | --unpin ID | \
                 --status | --get KEY | --set KEY VAL | --keys [--json] | --quit | --version]"
            );
            return;
        }
        TaskbarCli::Version => {
            println!("nfua-taskbar-rs {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        TaskbarCli::Hooks => {
            let mut out = io::stdout();
            let mut err = io::stderr();
            let code = cli::run_hooks(
                &args,
                APP,
                &table,
                Some(&sock),
                &cfg_path,
                false,
                || {
                    let mut m = Map::new();
                    m.insert("running".into(), json!(false));
                    m.insert("config".into(), json!(cfg_path.to_string_lossy()));
                    m.insert("socket".into(), json!(sock.to_string_lossy()));
                    m
                },
                || None,
                &mut out,
                &mut err,
            )
            .unwrap_or(2);
            std::process::exit(code);
        }
        TaskbarCli::Quit => {
            let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
            return;
        }
        TaskbarCli::Reload => {
            let _ = ipc::ask(&sock, "RELOAD", Duration::from_secs(2));
            return;
        }
        TaskbarCli::Refresh(what) => {
            let cmd = if what.is_empty() {
                "REFRESH".to_string()
            } else {
                format!("REFRESH {what}")
            };
            let _ = ipc::ask(&sock, &cmd, Duration::from_secs(2));
            return;
        }
        TaskbarCli::WinX => {
            let _ = ipc::ask(&sock, "WINX", Duration::from_secs(2));
            return;
        }
        TaskbarCli::Mixer => {
            if !matches!(
                ipc::ask(&sock, "MIXER", Duration::from_secs(2)),
                ipc::AskResult::Reply(_)
            ) && !is_dryrun()
            {
                let _ = Command::new("nfua-sound")
                    .args(["--tab", "playback"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
            return;
        }
        TaskbarCli::ShutdownDialog(opts) => {
            std::process::exit(shutdown_dialog::run(&opts));
        }
        TaskbarCli::LogoState { name, on, seconds } => {
            let word = if on { "on" } else { "off" };
            let cmd = if seconds > 0 {
                format!("LOGO_STATE {name} {word} {seconds}")
            } else {
                format!("LOGO_STATE {name} {word}")
            };
            let _ = ipc::ask(&sock, &cmd, Duration::from_secs(2));
            return;
        }
        TaskbarCli::LogoPatterns { json_only } => {
            let path = logo_patterns_path();
            let (data, err) = match read_patterns_file(&path) {
                Ok(d) => (d, None),
                Err(e) => (LogoPatternsFile::default(), Some(e)),
            };
            let val = if json_only {
                Value::Array(listing_json(&data))
            } else {
                json!({
                    "file": path.to_string_lossy(),
                    "error": err,
                    "patterns": listing_json(&data),
                })
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into())
            );
            return;
        }
        TaskbarCli::LogoCheck(file) => match read_patterns_file(Path::new(&file)) {
            Ok(data) => {
                println!(
                    "ok: {} patterns, {} rules",
                    data.patterns.len(),
                    data.rules.len()
                );
                return;
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        TaskbarCli::LogoRender(rest) => {
            let raw = common_cfg::read(&cfg_path);
            let cfg = TaskbarConfig::from_raw(&raw);
            let accent = theme::hex_to_rgb(&theme::current_theme().accent).unwrap_or(DEFAULT_ACCENT);
            let (code, text) = cli_logo_render(&rest, &cfg.logo_pattern, &cfg.logo_colours, accent);
            if code == 0 {
                println!("{text}");
            } else {
                eprintln!("{text}");
            }
            std::process::exit(code);
        }
        TaskbarCli::Windows => match list_open_windows_json() {
            Ok(v) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&v).unwrap_or_else(|_| "[]".into())
                );
                return;
            }
            Err(e) => {
                eprintln!("{APP}: {e}");
                std::process::exit(1);
            }
        },
        TaskbarCli::Pin(id) => {
            let _ = ipc::ask(&sock, &format!("PIN {id}"), Duration::from_secs(2));
            return;
        }
        TaskbarCli::Unpin(id) => {
            let _ = ipc::ask(&sock, &format!("UNPIN {id}"), Duration::from_secs(2));
            return;
        }
        TaskbarCli::Daemon {
            standalone,
            restart,
        } => (standalone, restart),
    };

    if restart {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(120));
    }
    let _lock = if standalone {
        None
    } else {
        let lock_path = PathBuf::from(format!("{}.lock", sock.to_string_lossy()));
        match InstanceLock::acquire_at(&lock_path, Duration::from_secs(1)) {
            Ok(Some(l)) => Some(l),
            Ok(None) => return,
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                std::process::exit(1);
            }
        }
    };

    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(e) => {
            eprintln!("{APP}: cannot bind {}: {e}", sock.display());
            std::process::exit(1);
        }
    };

    let mut daemon = match TaskbarDaemon::new(table) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{APP}: init failed: {e}");
            std::process::exit(1);
        }
    };

    daemon.run_daemon(&mut server);
}

/// Resolve `nfua-search-ui`'s single-instance IPC socket path (matching `nfua-search-ui-rs`).
fn search_flyout_socket_path() -> PathBuf {
    let rdir = env::var("NFUA_SEARCH_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(paths::runtime_dir);
    for var in ["NFUA_SEARCH_FLYOUT_SOCKET", "NFUA_SEARCH_FLYOUT_SERVER"] {
        if let Ok(s) = env::var(var) {
            if !s.is_empty() {
                return if s.starts_with('/') {
                    PathBuf::from(s)
                } else {
                    rdir.join(format!("{s}.sock"))
                };
            }
        }
    }
    let uid = paths::real_uid();
    rdir.join(format!("nfua-search-flyout-{uid}.sock"))
}

/// Compute the exact root-screen physical rectangle `[x, y, w, h]` of the drawn taskbar search pill,
/// matching `render_bar_pixels` 1:1 in both Modern and Classic styles.
fn compute_search_pill_root_rect(
    bar_rect: [i32; 4],
    sr: [i32; 4],
    cfg: &TaskbarConfig,
    scale: f32,
) -> [i32; 4] {
    let [bx, by, bw, bh] = sr;
    let modern = cfg.style == BarStyle::Modern;
    let p = |l: i32| (l as f32 * scale).round() as i32;
    let edge_px = p(1).max(1);
    let show_bar_hairline = modern || cfg.running_button_plate || cfg.accent;
    let top_inset = if show_bar_hairline && cfg.edge == BarEdge::Bottom {
        edge_px
    } else {
        0
    };
    let inset_y = if modern { p(7) } else { top_inset };
    let box_y = by + inset_y;
    let box_h = (bh - inset_y * if modern { 2 } else { 1 }).max(p(20));
    let (pill_x, pill_w) = if modern {
        (bx + p(2), (bw - p(4)).max(p(20)))
    } else {
        (bx, bw.max(p(20)))
    };
    [
        bar_rect[0] + pill_x,
        bar_rect[1] + box_y,
        pill_w,
        box_h,
    ]
}

/// `M` (any layout: the key's first keysym) without Ctrl, Alt or Super: mutes the microphone
/// while the volume flyout is open.
fn is_mic_mute_key(sym: u32, state: u16) -> bool {
    const SHIFT_LOCK_NUM: u16 = 0x0001 | 0x0002 | 0x0010;
    matches!(sym, 0x6d | 0x4d) && state & !SHIFT_LOCK_NUM & 0x00ff == 0
}

#[cfg(test)]
mod tests {

    #[test]
    fn mic_mute_key_is_plain_m_in_any_lock_state() {
        use super::is_mic_mute_key;
        for state in [0u16, 0x0001, 0x0002, 0x0010, 0x0013, 0x0100] {
            assert!(is_mic_mute_key(0x6d, state), "{state:#x}");
            assert!(is_mic_mute_key(0x4d, state), "{state:#x}");
        }
        for state in [0x0004u16, 0x0008, 0x0040, 0x0080] {
            assert!(!is_mic_mute_key(0x6d, state), "{state:#x}: a shortcut, not the mic");
        }
        assert!(!is_mic_mute_key(0x6e, 0));
    }

    #[test]
    fn quick_second_click_minimizes_with_live_active_state() {
        let tw = |active: bool, minimized: bool| TrackedWindow {
            win: 0x400_0001,
            app_id: "demo".into(),
            title: "Demo".into(),
            pid: 42,
            active,
            urgent: false,
            minimized,
            icon: None,
        };
        // Cached snapshot still says "inactive" (refresh pending), but the WM already made it
        // active: the quick 2nd click must minimize.
        assert_eq!(
            single_window_click_action(&tw(false, false), Some(0x400_0001), Some(false)),
            TaskClickAction::Minimize
        );
        // Cached says active, but another window is active now: never minimize it.
        assert_eq!(
            single_window_click_action(&tw(true, false), Some(0x500_0002), Some(false)),
            TaskClickAction::Activate
        );
        // No active window at all.
        assert_eq!(
            single_window_click_action(&tw(true, false), Some(0), Some(false)),
            TaskClickAction::Activate
        );
        // Active but minimized (iconified keeps focus on some WMs): restore, not minimize.
        assert_eq!(
            single_window_click_action(&tw(false, false), Some(0x400_0001), Some(true)),
            TaskClickAction::Activate
        );
        // Live query failed: fall back to the cached snapshot.
        assert_eq!(single_window_click_action(&tw(true, false), None, None), TaskClickAction::Minimize);
        assert_eq!(single_window_click_action(&tw(false, false), None, None), TaskClickAction::Activate);
    }

    use super::*;
    use crate::battery::read_battery_in;
    use crate::config::{compute_bar_rect, compute_horizontal_layout, compute_layout};
    use crate::desktop_launch::{parse_desktop_exec, resolve_app_command_in};
    use crate::glyphs::logo_grid_geometry;
    use crate::palette::{compute_accent_palette, TaskbarColors};
    use crate::solar::{zone_coords, ZONE_TAB};
    use crate::sysinfo::format_clock_tm;

    pub(crate) static I18N_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) struct LocaleTestGuard {
        prev_locale: String,
        prev_env: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl LocaleTestGuard {
        pub(crate) fn acquire(locale: &str) -> Self {
            let lock = I18N_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev_locale = i18n::active_locale();
            let prev_env = env::var_os("NFUA_LOCALE_FILE");
            i18n::set_active_locale(locale).expect("valid test locale");
            Self {
                prev_locale,
                prev_env,
                _lock: lock,
            }
        }
    }

    impl Drop for LocaleTestGuard {
        fn drop(&mut self) {
            match self.prev_env.as_ref() {
                Some(v) => unsafe { env::set_var("NFUA_LOCALE_FILE", v) },
                None => unsafe { env::remove_var("NFUA_LOCALE_FILE") },
            }
            let _ = i18n::set_active_locale(&self.prev_locale);
        }
    }

    #[test]
    fn test_search_box_default_width_is_laptop_friendly_and_user_value_kept() {
        let mut raw = Map::new();
        raw.insert("search".into(), json!({"mode": "box"}));
        assert_eq!(TaskbarConfig::from_raw(&raw).search_box_width, 220);
        assert_eq!(TaskbarConfig::from_raw(&Map::new()).search_box_width, 220);
        // An explicit user width in config.json wins over the default.
        raw.insert("search".into(), json!({"mode": "box", "box_width": 300}));
        assert_eq!(TaskbarConfig::from_raw(&raw).search_box_width, 300);
        raw.insert("search".into(), json!({"mode": "box", "box_width": 180}));
        assert_eq!(TaskbarConfig::from_raw(&raw).search_box_width, 180);
    }

    #[test]
    fn test_r13_zero_gap_search_box_and_modern_center_layout() {
        let mut raw = Map::new();
        raw.insert("style".into(), json!("classic"));
        raw.insert("alignment".into(), json!("left"));
        raw.insert("search".into(), json!({"mode": "box", "box_width": 300}));
        let cfg = TaskbarConfig::from_raw(&raw);
        let lay = compute_horizontal_layout(&cfg, 3840, 80, 2.0, 4, 0, false);
        let search = lay.search.expect("search box rect must exist");
        assert_eq!(
            search[0],
            lay.start[0] + lay.start[2],
            "R13 violation: search box must touch Start button with 0 px gap!"
        );
        assert_eq!(search[2], 600);

        let mut mraw = Map::new();
        mraw.insert("style".into(), json!("modern"));
        mraw.insert("alignment".into(), json!("center"));
        let mcfg = TaskbarConfig::from_raw(&mraw);
        assert_eq!(mcfg.height_logical, 48);
        let mlay = compute_horizontal_layout(&mcfg, 3840, 96, 2.0, 4, 0, false);
        assert!(
            mlay.start[0] > 1000 && mlay.start[0] < 2000,
            "modern centered start.x should be near horizontal center, got {}",
            mlay.start[0]
        );
    }

    #[test]
    fn test_exact_python_right_cluster_widths_at_200_hidpi() {
        let default_cfg = TaskbarConfig::from_raw(&Map::new());
        let default_lay = compute_horizontal_layout(&default_cfg, 3840, 80, 2.0, 4, 0, false);
        assert!(
            default_lay.start[0] > 1000 && default_lay.start[0] < 2000,
            "default taskbar alignment should be centered, got start={:?}",
            default_lay.start
        );
        let mut left_raw = Map::new();
        left_raw.insert("alignment".into(), json!("left"));
        let cfg = TaskbarConfig::from_raw(&left_raw);
        let lay = compute_horizontal_layout(&cfg, 3840, 80, 2.0, 4, 0, false);
        assert_eq!(lay.start, [0, 0, 100, 80]);
        assert_eq!(lay.search, Some([100, 0, 96, 80]));
        assert_eq!(lay.taskview, Some([196, 0, 96, 80]));
        assert_eq!(lay.peek, [3828, 0, 12, 80]);
        assert_eq!(lay.actioncenter, Some([3734, 0, 94, 80]));
        assert_eq!(lay.clock, Some([3578, 0, 156, 80]));
        assert_eq!(lay.layout_ind, Some([3512, 0, 66, 80]));
        assert_eq!(lay.volume, Some([3464, 0, 48, 80]));
        assert_eq!(lay.network, Some([3416, 0, 48, 80]));
    }

    #[test]
    fn test_live_color_resolution_dark_light_custom_and_accent() {
        let none_cols = TaskbarColors::default();
        // 1. Dark Classic default = #101010
        let p_dark = ResolvedPalette::resolve(
            ThemeMode::Dark,
            BarStyle::Classic,
            false,
            (0x00, 0x78, 0xd7),
            None,
            &none_cols,
        );
        assert_eq!(p_dark.bar_bg, (0x10, 0x10, 0x10));

        // 2. Light Classic default = #eeeeee (clean crisp light taskbar)
        let p_light = ResolvedPalette::resolve(
            ThemeMode::Light,
            BarStyle::Classic,
            false,
            (0x00, 0x78, 0xd7),
            None,
            &none_cols,
        );
        assert_eq!(p_light.bar_bg, (0xee, 0xee, 0xee));
        assert_ne!(p_dark.bar_bg, p_light.bar_bg);

        // 3. User's live config bug: accent=true + colors.accent=#000000 MUST yield pitch black, NOT blue!
        let black_acc = TaskbarColors {
            accent: Some((0x00, 0x00, 0x00)),
            ..TaskbarColors::default()
        };
        let p_black = ResolvedPalette::resolve(
            ThemeMode::Dark,
            BarStyle::Modern,
            true,
            (0x00, 0x78, 0xd7),
            None,
            &black_acc,
        );
        assert_eq!(p_black.bar_bg, (0x00, 0x00, 0x00));

        // 4. accent=true + colors.accent=None follows shell accent #0078d7 -> deep blue tint!
        let p_blue = ResolvedPalette::resolve(
            ThemeMode::Dark,
            BarStyle::Modern,
            true,
            (0x00, 0x78, 0xd7),
            None,
            &none_cols,
        );
        assert!(p_blue.bar_bg.2 > p_blue.bar_bg.0 + 40, "expected blue tint, got {:?}", p_blue.bar_bg);
        // Hover on blue bar must be translucent blue-tinted overlay, NOT opaque grey!
        assert!(p_blue.hover_bg.2 > p_blue.hover_bg.0 + 30);

        // 5. Explicit colors.background always wins over everything!
        let custom_bg = TaskbarColors {
            background: Some((0x22, 0x44, 0x11)),
            ..TaskbarColors::default()
        };
        let p_custom = ResolvedPalette::resolve(
            ThemeMode::Dark,
            BarStyle::Classic,
            true,
            (0x00, 0x78, 0xd7),
            None,
            &custom_bg,
        );
        assert_eq!(p_custom.bar_bg, (0x22, 0x44, 0x11));

        // 6. WCAG contrast check on compute_accent_palette
        let ap = compute_accent_palette((0x10, 0x7c, 0x10), false);
        assert_eq!(ap.ink, (255, 255, 255));
    }

    #[test]
    fn test_classic_vs_modern_sizes_and_left_vs_center_math() {
        for (style, size, expected_h) in [
            ("classic", "small", 30),
            ("classic", "normal", 40),
            ("classic", "large", 52),
            ("modern", "small", 30),
            ("modern", "normal", 48),
            ("modern", "large", 60),
        ] {
            let mut raw = Map::new();
            raw.insert("style".into(), json!(style));
            raw.insert("size".into(), json!(size));
            let cfg = TaskbarConfig::from_raw(&raw);
            assert_eq!(cfg.height_logical, expected_h, "mismatch for {style}/{size}");
        }

        // Left vs Center alignment
        let mut raw_l = Map::new();
        raw_l.insert("style".into(), json!("classic"));
        raw_l.insert("alignment".into(), json!("left"));
        let lay_l = compute_horizontal_layout(&TaskbarConfig::from_raw(&raw_l), 3840, 80, 2.0, 5, 0, false);
        assert_eq!(lay_l.start[0], 0);

        let mut raw_c = Map::new();
        raw_c.insert("style".into(), json!("classic"));
        raw_c.insert("alignment".into(), json!("center"));
        let lay_c = compute_horizontal_layout(&TaskbarConfig::from_raw(&raw_c), 3840, 80, 2.0, 5, 0, false);
        assert!(lay_c.start[0] > 1200);
        // Must never overlap right-hand tray!
        let last_task = lay_c.task_rects.last().unwrap();
        assert!(last_task[0] + last_task[2] <= lay_c.tray[0]);
    }

    #[test]
    fn test_all_four_edge_struts_and_nearest_edge_snap() {
        let mon = [0, 0, 3840, 2160];
        let scr = (3840, 2160);

        // Bottom
        let (p_bot, l_bot) = compute_struts(BarEdge::Bottom, [0, 2080, 3840, 80], mon, scr, false);
        assert_eq!(p_bot, [0, 0, 0, 80, 0, 0, 0, 0, 0, 0, 0, 3839]);
        assert_eq!(l_bot, Some([0, 0, 0, 80]));

        // Top
        let (p_top, l_top) = compute_struts(BarEdge::Top, [0, 0, 3840, 80], mon, scr, false);
        assert_eq!(p_top, [0, 0, 80, 0, 0, 0, 0, 0, 0, 3839, 0, 0]);
        assert_eq!(l_top, Some([0, 0, 80, 0]));

        // Left
        let (p_left, l_left) = compute_struts(BarEdge::Left, [0, 0, 160, 2160], mon, scr, false);
        assert_eq!(p_left, [160, 0, 0, 0, 0, 2159, 0, 0, 0, 0, 0, 0]);
        assert_eq!(l_left, Some([160, 0, 0, 0]));

        // Right
        let (p_right, l_right) = compute_struts(BarEdge::Right, [3680, 0, 160, 2160], mon, scr, false);
        assert_eq!(p_right, [0, 160, 0, 0, 0, 0, 0, 2159, 0, 0, 0, 0]);
        assert_eq!(l_right, Some([0, 160, 0, 0]));

        // Autohide reserves zero strut
        let (p_auto, l_auto) = compute_struts(BarEdge::Bottom, [0, 2080, 3840, 80], mon, scr, true);
        assert_eq!(p_auto, [0; 12]);
        assert_eq!(l_auto, Some([0; 4]));

        // Diagonal-triangle edge snap (move.py 1:1)
        assert_eq!(nearest_edge(1920, 2100, mon), BarEdge::Bottom);
        assert_eq!(nearest_edge(1920, 40, mon), BarEdge::Top);
        assert_eq!(nearest_edge(50, 1080, mon), BarEdge::Left);
        assert_eq!(nearest_edge(3800, 1080, mon), BarEdge::Right);
    }

    #[test]
    fn test_xdnd_hover_to_raise_state_machine_and_desktop_drop() {
        let mut st = XdndHoverState::new(400);
        let t0 = Instant::now();
        st.on_enter(42, true);
        st.on_position(42, XdndTarget::TaskButton(1), t0);
        assert_eq!(st.poll_due(t0 + Duration::from_millis(200)), None);
        assert_eq!(
            st.poll_due(t0 + Duration::from_millis(410)),
            Some(XdndAction::SpringTask(1))
        );
        // Does not fire twice on the same button
        assert_eq!(st.poll_due(t0 + Duration::from_millis(900)), None);

        // Moving to peek strip triggers ShowDesktop after 500ms
        let t1 = t0 + Duration::from_secs(1);
        st.on_position(42, XdndTarget::Peek, t1);
        assert_eq!(st.poll_due(t1 + Duration::from_millis(300)), None);
        assert_eq!(
            st.poll_due(t1 + Duration::from_millis(520)),
            Some(XdndAction::ShowDesktop)
        );

        // Leaving cancels any pending dwell
        let t2 = t1 + Duration::from_secs(1);
        st.on_position(42, XdndTarget::TaskButton(2), t2);
        st.on_leave();
        assert_eq!(st.poll_due(t2 + Duration::from_secs(2)), None);

        // .desktop URI list parser
        let pins = parse_desktop_pins_from_uri_list(
            "file:///usr/share/applications/nfua-explorer.desktop\r\nfile:///tmp/photo.png\n",
        );
        assert_eq!(pins, vec!["nfua-explorer".to_string()]);
    }

    #[test]
    fn test_solar_math_zone_lookup_and_clock_mode_switch() {
        let _guard = LocaleTestGuard::acquire("en");
        // Noon UTC at 50N, 24E on summer solstice (2026-06-21 10:00 UTC)
        let st = SolarState::compute(49.84, 24.03, 1782036000.0);
        assert!(st.day, "should be daytime at 10:00 UTC in +2/+3 timezone");
        assert!(st.elevation > 40.0, "summer sun elevation should be > 40 deg, got {}", st.elevation);
        assert!(st.today_rise.is_some() && st.today_set.is_some());
        assert!(st.daylight_sec.unwrap() > 14.0 * 3600.0);
        assert!(!st.countdown_hm().is_empty());
        assert!(st.event_text().starts_with("Sunset ") || st.event_text().starts_with("Sunrise "));

        // Real zone1970.tab lookup
        if Path::new(ZONE_TAB).is_file() {
            let coords = zone_coords("Europe/Kyiv", ZONE_TAB)
                .or_else(|| zone_coords("Europe/London", ZONE_TAB));
            assert!(coords.is_some(), "expected zone1970.tab lookup to succeed");
        }

        // Switching items between clock and solarclock
        let base = config::default_items();
        let to_solar = switched_clock_items(&base, "solarclock");
        assert!(to_solar.contains(&"solarclock".to_string()));
        assert!(!to_solar.contains(&"clock".to_string()));
        let back = switched_clock_items(&to_solar, "clock");
        assert!(back.contains(&"clock".to_string()));
        assert!(!back.contains(&"solarclock".to_string()));
    }

    #[test]
    fn test_stream_icon_names_and_desktop_entry_lookup() {
        assert_eq!(
            stream_icon_names("/opt/x/browser", "Sample Browser", "web-runtime"),
            ["browser", "Sample Browser", "sample-browser", "web-runtime"]
        );
        assert_eq!(stream_icon_names("python3", "player", ""), ["player"]);
        assert!(stream_icon_names("", " ", "").is_empty());

        let dir = env::temp_dir().join(format!("nfua-stream-icons-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (file, body) in [
            ("org.sample.browser", "Name=Sample Browser\nExec=/opt/b/browser-stable %U\nIcon=browser-icon"),
            ("voice", "Name=Voice\nExec=voice-app --x\nIcon=voice-icon\nStartupWMClass=VoiceWin"),
            ("plain", "Name=Plain\nExec=plain"),
        ] {
            let text = format!("[Desktop Entry]\n{body}\n[Desktop Action new]\nIcon=wrong\n");
            fs::write(dir.join(format!("{file}.desktop")), text).unwrap();
        }
        let dirs = [dir.clone()];
        let find = |names: &[&str]| {
            desktop_icon_in(&names.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &dirs)
        };
        assert_eq!(find(&["browser", "Sample Browser"]).as_deref(), Some("browser-icon"));
        assert_eq!(find(&["Voice-App"]).as_deref(), Some("voice-icon"));
        assert_eq!(find(&["voicewin"]).as_deref(), Some("voice-icon"));
        assert_eq!(find(&["plain", "unknown", ""]), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `px`×`px` straight-RGBA canvas with an opaque red square inset by `pad` on every side:
    /// the shape of an app tray icon with transparent padding baked into its pixmap.
    fn padded_icon(px: u32, pad: u32) -> IconRgba {
        let mut rgba = vec![0u8; (px * px * 4) as usize];
        for y in pad..px - pad {
            for x in pad..px - pad {
                let o = ((y * px + x) * 4) as usize;
                rgba[o..o + 4].copy_from_slice(&[230, 20, 20, 255]);
            }
        }
        IconRgba { w: px, h: px, rgba }
    }

    /// Opaque bounding box `(x0, y0, x1, y1)` (exclusive end) of a straight-RGBA icon.
    fn opaque_bbox(ic: &IconRgba) -> (u32, u32, u32, u32) {
        let (mut x0, mut y0, mut x1, mut y1) = (ic.w, ic.h, 0, 0);
        for y in 0..ic.h {
            for x in 0..ic.w {
                if ic.rgba[((y * ic.w + x) * 4 + 3) as usize] > 128 {
                    (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                }
            }
        }
        (x0, y0, x1, y1)
    }

    fn sni_with_pixmap(id: &str, pm: IconRgba) -> SniItem {
        SniItem {
            service: String::new(),
            bus: String::new(),
            path: String::new(),
            id: id.into(),
            title: String::new(),
            status: "Active".into(),
            icon_name: String::new(),
            icon_theme_path: String::new(),
            pixmap: Some(pm),
            pid: 0,
            menu_path: None,
            item_is_menu: false,
        }
    }

    #[test]
    fn test_tray_icon_px_matches_scale() {
        assert_eq!(tray_icon_px(1.0), 16);
        assert_eq!(tray_icon_px(1.25), 20);
        assert_eq!(tray_icon_px(1.5), 24);
        assert_eq!(tray_icon_px(2.0), 32);
        assert_eq!(tray_icon_px(0.5), 16, "never below 16 px");
    }

    #[test]
    fn test_small_and_padded_sni_pixmaps_fill_exact_icon_px() {
        for scale in [1.0f32, 1.5, 2.0] {
            let target = tray_icon_px(scale);
            // Edge-to-edge and padded pixmaps of the sizes apps typically send.
            for (px, pad) in [(16, 0), (22, 0), (24, 0), (64, 0), (16, 2), (22, 2), (24, 3), (64, 8)] {
                let item = sni_with_pixmap("sampleapp", padded_icon(px, pad));
                let ic = resolve_sni_icon_with(&item, target, target, &mut |_, _| None).unwrap();
                assert_eq!((ic.w, ic.h), (target, target), "{px}px pad {pad} at {scale}x");
                assert_eq!(
                    opaque_bbox(&ic),
                    (0, 0, target, target),
                    "{px}px pad {pad} at {scale}x must fill the whole {target}px slot"
                );
            }
        }
    }

    #[test]
    fn test_themed_icon_of_wrong_size_is_normalized_to_icon_px() {
        // A theme that only ships a padded 24 px PNG for the requested 32 px.
        let mut item = sni_with_pixmap("sampleapp", padded_icon(16, 0));
        item.icon_name = "sample-status".into();
        let ic = resolve_sni_icon_with(&item, 32, 32, &mut |key, _| {
            (key == "sample-status").then(|| padded_icon(24, 2))
        })
        .unwrap();
        assert_eq!((ic.w, ic.h), (32, 32));
        assert_eq!(opaque_bbox(&ic), (0, 0, 32, 32));
    }

    #[test]
    fn test_icon_content_crop_keeps_layout_and_limits_zoom() {
        // The shell's own live icons are drawn to the slot by design: scaled, never cropped.
        let own = sni_with_pixmap("nfua-sample", padded_icon(32, 4));
        let ic = resolve_sni_icon_with(&own, 32, 32, &mut |_, _| None).unwrap();
        assert_eq!(opaque_bbox(&ic), (4, 4, 28, 28));

        // A tiny status dot is enlarged at most ICON_MAX_CONTENT_ZOOM, not blown up to the slot.
        let dot = fit_icon_content(&padded_icon(32, 13), 32);
        let (x0, _, x1, _) = opaque_bbox(&dot);
        assert!(x1 - x0 <= 10 && x1 - x0 >= 6, "dot width {}", x1 - x0);

        // Off-centre artwork: the same margin is cut on every side, so it keeps its placement.
        let mut off = padded_icon(32, 0);
        for y in 0..32u32 {
            for x in 0..32u32 {
                let keep = (2..26).contains(&x) && (4..28).contains(&y);
                off.rgba[((y * 32 + x) * 4 + 3) as usize] = if keep { 255 } else { 0 };
            }
        }
        let ic = fit_icon_content(&off, 28);
        assert_eq!(opaque_bbox(&ic), (0, 2, 24, 26));

        // A wide pixmap is centred on a square canvas, never stretched.
        let mut wide = IconRgba { w: 32, h: 16, rgba: [9, 9, 9, 255].repeat(32 * 16) };
        wide.rgba[3] = 255;
        let ic = fit_icon_content(&wide, 32);
        assert_eq!((ic.w, ic.h), (32, 32));
        assert_eq!(opaque_bbox(&ic), (0, 8, 32, 24));

        // Fully transparent or empty input still yields a slot-sized (blank) icon.
        let blank = fit_icon_content(&IconRgba { w: 8, h: 8, rgba: vec![0; 256] }, 16);
        assert_eq!((blank.w, blank.h), (16, 16));
        let bad = fit_icon_content(&IconRgba { w: 4, h: 4, rgba: vec![] }, 16);
        assert_eq!((bad.w, bad.h, bad.rgba.len()), (16, 16, 1024));
    }

    #[test]
    fn test_window_without_net_wm_icon_resolves_its_desktop_icon() {
        // A Qt-style app: WM_CLASS `rec`, empty `_NET_WM_ICON`, reverse-DNS desktop id published in
        // `_KDE_NET_WM_DESKTOP_FILE` / `_GTK_APPLICATION_ID`, `StartupWMClass=rec` in the entry.
        let hints = vec![
            "org.example.Recorder".to_string(),
            "org.example.Recorder\0".to_string(),
            String::new(),
            "rec".to_string(),
            "/abs/path.desktop".to_string(),
        ];
        assert_eq!(app_hint_candidates(&hints, "rec"), ["org.example.Recorder"]);
        assert_eq!(app_hint_candidates(&["x.desktop".into()], "rec"), ["x"]);
        assert!(app_hint_candidates(&[], "rec").is_empty());

        // The shared loader index maps the bare WM_CLASS to the entry's real `Icon=`, so the
        // taskbar's exact app icon never falls through to the generic executable icon.
        let dir = env::temp_dir().join(format!("nfua-taskbar-wmclass-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("org.example.Recorder.desktop"),
            "[Desktop Entry]\nName=Recorder\nExec=recorder\nIcon=org.example.Recorder\nStartupWMClass=rec\n",
        )
        .unwrap();
        let index = nfua_common_rs::icon_loader::build_desktop_index(std::slice::from_ref(&dir));
        let _ = fs::remove_dir_all(&dir);
        use nfua_common_rs::icon_loader::match_desktop_index;
        assert_eq!(match_desktop_index("rec", &index).as_deref(), Some("org.example.Recorder"));
        assert_eq!(match_desktop_index("Rec", &index).as_deref(), Some("org.example.Recorder"));
    }

    #[test]
    fn test_default_settings_pin_resolves_to_the_settings_icon_when_installed() {
        // `nfua-settings` is pinned on fresh installs; its taskbar button must show the Settings
        // cogwheel (`nfua-settings-control`, else `nfua-settings`) wherever NFUA icons are installed.
        assert!(crate::config::default_pinned().iter().any(|p| p == "nfua-settings"));
        let mut roots: Vec<std::path::PathBuf> = vec!["/usr/share/icons/hicolor".into(), "/usr/share/nfua/icons".into()];
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(std::path::Path::new(&home).join(".local/share/icons/hicolor"));
            roots.push(std::path::Path::new(&home).join(".local/share/nfua/icons"));
        }
        let installed = roots.iter().any(|r| {
            ["32x32/apps", "48x48/apps", "scalable/apps", ""].iter().any(|sub| {
                ["nfua-settings-control", "nfua-settings"]
                    .iter()
                    .any(|n| ["png", "svg"].iter().any(|ext| r.join(sub).join(format!("{n}.{ext}")).is_file()))
            })
        });
        if !installed {
            return; // no NFUA icons on this machine: nothing to resolve against
        }
        let mut loader = IconLoader::new();
        let ic = load_app_icon_exact(&mut loader, "nfua-settings", 32).expect("Settings cogwheel resolves");
        assert_eq!((ic.w, ic.h), (32, 32));
        assert!(ic.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0), "not a blank icon");
    }

    #[test]
    fn test_personalize_window_gets_native_icon_on_the_bar() {
        // The Personalization window's WM_CLASS instance is `nfua-personalize`; its button icon must
        // be the built-in NFUA one, not the icon theme's desktop / wallpaper icon.
        let mut loader = IconLoader::new();
        let ic = load_app_icon_exact(&mut loader, "nfua-personalize", 32).expect("native icon");
        assert_eq!((ic.w, ic.h), (32, 32));
        let native = nfua_common_rs::icon_loader::decode_svg_bytes(
            nfua_common_rs::native_icons::PERSONALIZE_SVG.as_bytes(),
            32,
        )
        .unwrap();
        if find_no_margins_icon("nfua-personalize", 32).is_none() {
            assert_eq!(ic.rgba, native.rgba);
        }
    }

    #[test]
    fn test_low_res_tray_pixmap_prefers_themed_icon() {
        let item = |id: &str, name: &str, px: u32| SniItem {
            service: String::new(),
            bus: String::new(),
            path: String::new(),
            id: id.into(),
            title: String::new(),
            status: "Active".into(),
            icon_name: name.into(),
            icon_theme_path: String::new(),
            pixmap: Some(IconRgba {
                w: px,
                h: px,
                rgba: vec![7; (px * px * 4) as usize],
            }),
            pid: 0,
            menu_path: None,
            item_is_menu: false,
        };
        // Runs the resolver against a fake theme; returns (first red byte, size, names asked for).
        let run = |it: &SniItem, target: u32, min: u32, theme: &[&str]| {
            let mut asked: Vec<String> = Vec::new();
            let ic = resolve_sni_icon_with(it, target, min, &mut |key, px| {
                asked.push(key.to_string());
                theme.contains(&key).then(|| IconRgba {
                    w: px,
                    h: px,
                    rgba: vec![200; (px * px * 4) as usize],
                })
            })
            .unwrap();
            (ic.rgba[0], ic.w, asked)
        };

        // 22x22 with an empty name: resolved through the id, the "-tray" and the dashed variant.
        let (v, w, _) = run(&item("SampleApp", "", 22), 32, 32, &["sampleapp"]);
        assert_eq!((v, w), (200, 32));
        let (v, _, _) = run(&item("SampleApp", "", 22), 32, 32, &["sampleapp-tray"]);
        assert_eq!(v, 200);
        let (v, _, _) = run(&item("Sample App", "", 22), 32, 32, &["sample-app"]);
        assert_eq!(v, 200);
        // An explicit icon name wins over the id, and the id never replaces a named status icon.
        let (v, _, asked) = run(&item("sampleapp", "app-busy", 22), 32, 32, &["app-busy"]);
        assert_eq!((v, asked), (200, vec!["app-busy".to_string()]));
        let (v, w, _) = run(&item("sampleapp", "app-busy", 22), 32, 32, &["sampleapp"]);
        assert_eq!((v, w), (7, 32));
        // Nothing in the theme: upscaled pixmap, not the generic executable icon.
        let (v, w, _) = run(&item("x", "", 22), 32, 32, &["application-x-executable"]);
        assert_eq!((v, w), (7, 32));

        // 32x32 live pixmap: kept verbatim, the theme is never asked.
        let live = item("sampleapp", "", 32);
        let ic = resolve_sni_icon_with(&live, 32, 32, &mut |_, _| panic!("theme lookup")).unwrap();
        assert_eq!(ic.rgba, live.pixmap.as_ref().unwrap().rgba);
        // ... also for the larger drag ghost (36 px) at 200 %, and own live icons at 250 %.
        let (v, w, asked) = run(&live, 36, 32, &["sampleapp"]);
        assert_eq!((v, w, asked.len()), (7, 36, 0));
        let (v, _, asked) = run(&item("nfua-taskmgr", "", 32), 40, 40, &["nfua-taskmgr"]);
        assert_eq!((v, asked.len()), (7, 0));
    }

    #[test]
    fn test_tray_drop_slot_index_and_indicator_position() {
        // Three 48 px cells right of a chevron at x = 952 (200 % scale, 80 px bar, 4 px drop bar).
        let chev = [952, 0, 48, 80];
        let row = [[1000, 0, 48, 80], [1048, 0, 48, 80], [1096, 0, 48, 80]];
        for (lx, gap, bar_x) in [
            (1001, 0, 998),
            (1024, 0, 998),
            (1025, 1, 1046),
            (1072, 1, 1046),
            (1073, 2, 1094),
            (1121, 3, 1142),
            (1400, 3, 1142),
        ] {
            assert_eq!(tray_drop_gap(&row, lx, 40, false), gap, "lx={lx}");
            assert_eq!(
                tray_drop_indicator_rect(&row, gap, chev, false, 4),
                [bar_x, 0, 4, 80],
                "lx={lx}"
            );
        }
        // No visible icon yet: directly after the chevron.
        assert_eq!(tray_drop_gap(&[], 1010, 40, false), 0);
        assert_eq!(tray_drop_indicator_rect(&[], 0, chev, false, 4), [998, 0, 4, 80]);

        // Vertical bar, one column: horizontal line between rows.
        let col = [[0, 500, 80, 48], [0, 548, 80, 48]];
        assert_eq!(tray_drop_gap(&col, 40, 530, true), 1);
        assert_eq!(tray_drop_indicator_rect(&col, 1, [0, 452, 80, 48], true, 4), [0, 546, 80, 4]);
        assert_eq!(tray_drop_indicator_rect(&col, 2, [0, 452, 80, 48], true, 4), [0, 594, 80, 4]);
        // Vertical bar, two columns: reading order.
        let grid = [[0, 500, 48, 48], [48, 500, 48, 48], [0, 548, 48, 48]];
        assert_eq!(tray_drop_gap(&grid, 30, 510, true), 1);
        assert_eq!(tray_drop_gap(&grid, 10, 560, true), 2);
        assert_eq!(tray_drop_indicator_rect(&grid, 1, [0, 452, 96, 48], true, 4), [46, 500, 4, 48]);

        // The icon lands exactly in the marked gap, from overflow and when reordering on the bar.
        assert_eq!(tray_landing_index(2, None), 2);
        assert_eq!(tray_landing_index(2, Some(0)), 1);
        assert_eq!(tray_landing_index(1, Some(2)), 1);
        let ids: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        let (mut shown, mut order) = (Some(ids.clone()), ids.clone());
        let idx = tray_landing_index(2, Some(0));
        apply_tray_move(&ids, &ids, &[], &mut shown, &mut order, "a", true, Some(idx));
        assert_eq!(order, vec!["b", "a", "c"]);
    }

    #[test]
    fn test_tray_drag_hide_show_reorder_persistence() {
        let all = vec!["steam".into(), "obs".into(), "clip".into()];
        let mut shown: Option<Vec<String>> = Some(vec!["steam".into(), "obs".into(), "clip".into()]);
        let mut order: Vec<String> = vec!["steam".into(), "obs".into(), "clip".into()];

        // 1. Drag "obs" to overflow -> hidden!
        apply_tray_move(
            &all,
            &["steam".into(), "obs".into(), "clip".into()],
            &[],
            &mut shown,
            &mut order,
            "obs",
            false,
            None,
        );
        assert_eq!(shown.as_deref(), Some(&["steam".into(), "clip".into()][..]));

        // 2. Drag "clip" before "steam" on bar -> reordered!
        apply_tray_move(
            &all,
            &["steam".into(), "clip".into()],
            &["obs".into()],
            &mut shown,
            &mut order,
            "clip",
            true,
            Some(0),
        );
        assert_eq!(order[0], "clip");
        assert_eq!(order[1], "steam");

        // 3. Drag "obs" out of overflow back onto bar at index 1 -> shown!
        apply_tray_move(
            &all,
            &["clip".into(), "steam".into()],
            &["obs".into()],
            &mut shown,
            &mut order,
            "obs",
            true,
            Some(1),
        );
        assert!(shown.as_ref().unwrap().contains(&"obs".to_string()));
        assert_eq!(order, vec!["clip", "obs", "steam"]);
    }

    #[test]
    fn test_desktop_exec_resolution_and_field_code_stripping() {
        let parsed = parse_desktop_exec("\"/usr/bin/python3\" /opt/nfua/explorer/run.py --open %U %f").unwrap();
        assert_eq!(parsed.0, "/usr/bin/python3");
        assert_eq!(parsed.1, vec!["/opt/nfua/explorer/run.py", "--open"]);

        let tmp = env::temp_dir().join(format!("nfua-rust-lab-desk-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        fs::write(
            tmp.join("nfua-explorer.desktop"),
            "[Desktop Entry]\nType=Application\nName=File Explorer\nExec=env FOO=1 /usr/local/bin/my-explorer --window %F\nStartupWMClass=NfuaExplorer\n",
        )
        .unwrap();
        let got = resolve_app_command_in("nfua-explorer", std::slice::from_ref(&tmp)).unwrap();
        assert_eq!(got.0, "env");
        assert_eq!(got.1, vec!["FOO=1", "/usr/local/bin/my-explorer", "--window"]);
        let by_class = resolve_app_command_in("nfuaexplorer", std::slice::from_ref(&tmp)).unwrap();
        assert_eq!(by_class.0, "env");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_settings_cross_audit_keys_and_clock_formats() {
        let _guard = LocaleTestGuard::acquire("en");
        let table = key_table();
        for key in [
            "tasks.combine",
            "tasks.badges",
            "tasks.this_workspace_only",
            "tasks.super_number_keys",
            "peek.use_peek",
            "drives.enabled",
            "drives.autoplay",
            "clock.time",
            "clock.date",
            "clock.week_start",
            "colors.accent",
            "colors.background",
            "accent",
            "edge",
            "rows",
            "vertical_width",
            "solarclock.lat",
            "solarclock.lon",
        ] {
            assert!(table.get(key).is_some(), "missing Settings-contract key: {key}");
        }

        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = 126; // 2026
        tm.tm_mon = 11; // Dec
        tm.tm_mday = 2;
        tm.tm_wday = 3; // Wed
        tm.tm_hour = 14;
        tm.tm_min = 5;
        tm.tm_sec = 9;
        let (t12, d_short) = format_clock_tm(&tm, "%I:%M %p", "%a %d %b", false);
        assert_eq!(t12, "02:05 PM");
        assert_eq!(d_short, "Wed 02 Dec");
        let (t24s, d_iso) = format_clock_tm(&tm, "%H:%M", "%Y-%m-%d", true);
        assert_eq!(t24s, "14:05:09");
        assert_eq!(d_iso, "2026-12-02");
    }

    #[test]
    fn test_layout_never_panics_on_tiny_bars_or_odd_sizes() {
        let mut cfg = TaskbarConfig::from_raw(&Map::new());
        // Icon bigger than the button: the shrink clamp's min > max must not panic.
        cfg.task_icon_size = cfg.task_btn_w + 40;
        for (w, h, n) in [(1, 1, 50), (0, 0, 3), (40, 80, 200), (3840, 80, 500), (200, 30, 7)] {
            for scale in [0.5_f32, 1.0, 2.0] {
                let _ = compute_layout(&cfg, w, h, scale, n, 9, true, true);
            }
        }
        for edge in ["left", "right", "top"] {
            let mut raw = Map::new();
            raw.insert("edge".into(), json!(edge));
            let c = TaskbarConfig::from_raw(&raw);
            let _ = compute_layout(&c, 1, 1, 2.0, 40, 9, true, true);
        }
    }

    #[test]
    fn test_corrupt_config_values_fall_back_safely() {
        let raw: Map<String, Value> = serde_json::from_str(
            r#"{"height": -99999, "rows": 1e300, "tasks": {"drag_threshold": "x", "hover_delay_ms": -5},
                "start": {"glow_strength": 1e9}, "clock": {"week_start": 99}, "edge": 7,
                "items": [1, null, {}], "tray": {"pitch": 9999999999999}}"#,
        )
        .unwrap();
        let cfg = TaskbarConfig::from_raw(&raw);
        assert!(cfg.rows >= 1 && cfg.rows <= 4);
        assert!((0..=6).contains(&cfg.clock_week_start));
        let bar = compute_bar_rect(&cfg, 3840, 2160, 2.0);
        assert!(bar[2] > 0 && bar[3] > 0);
    }

    #[test]
    fn test_vertical_left_edge_layout() {
        let mut raw = Map::new();
        raw.insert("edge".into(), json!("left"));
        let cfg = TaskbarConfig::from_raw(&raw);
        let bar = compute_bar_rect(&cfg, 3840, 2160, 2.0);
        assert_eq!(bar, [0, 0, 164, 2160]);
        let lay = compute_layout(&cfg, bar[2], bar[3], 2.0, 3, 2, true, false);
        assert_eq!(lay.start, [0, 0, 164, 80]);
        assert_eq!(lay.task_rects.len(), 3);
        assert!(lay.chevron.is_some());
        assert_eq!(lay.peek, [0, 2148, 164, 12]);
    }

    #[test]
    fn test_start_logo_1_4_1_exact_grid_and_no_default_tooltip() {
        assert_eq!(logo_grid_geometry(32), (2, 8, 2));
        assert_eq!(logo_grid_geometry(48), (3, 12, 3));
        let cfg = TaskbarConfig::from_raw(&Map::new());
        assert!(cfg.start_tooltip.is_empty(), "Start tooltip must be disabled by default!");
    }

    #[test]
    fn test_context_menu_and_clock_menu_match_spec() {
        let _guard = LocaleTestGuard::acquire("en");
        let cfg = TaskbarConfig::from_raw(&Map::new());
        let empty = build_taskbar_empty_menu(&cfg, false, false);
        let labels: Vec<&str> = empty
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.as_str()),
                MenuItem::Separator => None,
            })
            .collect();
        for want in [
            "Search",
            "Show Task View button",
            "Show desktop",
            "Task Manager",
            "Lock the taskbar",
            "Taskbar size",
            "Taskbar style",
            "Icon position",
            "Running app indicator",
            "Customize notification area icons...",
            "Turn system icons on or off",
            "Personalize",
            "Taskbar settings",
        ] {
            assert!(labels.contains(&want), "missing menu item: {want}");
        }
        // Task Manager sits right above Taskbar settings at the bottom, separated cleanly above.
        let n = empty.len();
        assert!(n >= 3);
        assert!(matches!(empty[n - 3], MenuItem::Separator));
        assert!(matches!(
            &empty[n - 2],
            MenuItem::Action { id, label, .. } if id == "task_mgr" && label == "Task Manager"
        ));
        assert!(matches!(
            &empty[n - 1],
            MenuItem::Action { id, label, .. } if id == "taskbar_settings" && label == "Taskbar settings"
        ));

        let clk = build_clock_menu(&cfg);
        let clk_labels: Vec<&str> = clk
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.as_str()),
                MenuItem::Separator => None,
            })
            .collect();
        assert!(clk_labels.contains(&"Solar clock"));
        assert!(clk_labels.contains(&"System clock and calendar"));
        assert!(clk_labels.contains(&"Show seconds"));
        assert!(clk_labels.contains(&"Adjust date/time"));
        assert!(clk_labels.contains(&"Open Clock"));
        assert!(
            !clk_labels.contains(&"Taskbar settings") && !clk_labels.contains(&"Cascade windows"),
            "clock right-click menu must stay focused on clock/calendar settings"
        );

        let ac = build_actioncenter_menu(true);
        let ac_labels: Vec<&str> = ac
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.as_str()),
                MenuItem::Separator => None,
            })
            .collect();
        assert!(ac_labels.contains(&"Open Action Center"));
        assert!(ac_labels.contains(&"Focus Assist (Do Not Disturb)"));
        assert!(ac_labels.contains(&"Notification & Action Center settings"));
        assert!(
            !ac_labels.contains(&"Taskbar settings") && !ac_labels.contains(&"Lock the taskbar"),
            "Action Center right-click menu must stay focused on notifications/Focus Assist"
        );
    }

    #[test]
    fn test_r25_wall_protected_pid_and_tooltip() {
        assert_eq!(WALL_TOOLTIP, "Window hidden — process still running");
        assert!(wall::is_protected_pid(1), "PID 1 must always be protected");
        assert!(
            wall::is_protected_pid(std::process::id()),
            "Taskbar own PID must always be protected"
        );
        let gi = wall::classify_game(0, "steam_app_730");
        assert!(gi.is_game);
        assert_eq!(gi.steam_app_id.as_deref(), Some("730"));
        assert!(wall::is_resident_shell_daemon(0, "nfua-settings"));
        assert!(!wall::is_resident_shell_daemon(0, "steam_app_730"));
    }

    #[test]
    fn test_r25_task_button_menu_has_bring_back_and_force_close() {
        let _guard = LocaleTestGuard::acquire("en");
        let we = WallEntry {
            xid: 1234,
            pid: 999999,
            starttime: 42,
            comm: "game".into(),
            app_id: "steam_app_730".into(),
            title: "Counter-Strike 2".into(),
            icon: None,
            is_game: true,
            game_reason: "wm_class:steam_app".into(),
            steam_app_id: Some("730".into()),
            pending_until: None,
            kill_escalate_at: None,
        };
        let btn = TaskButton {
            id: "steam_app_730".into(),
            title: "Counter-Strike 2".into(),
            pinned: false,
            windows: Vec::new(),
            wall_entry: Some(we),
            active: false,
            urgent: false,
            icon: None,
            wall_dot_rect: None,
        };
        assert!(btn.is_withdrawn());
        assert_eq!(btn.hover_tooltip().as_deref(), Some(WALL_TOOLTIP));
        let menu = build_task_button_menu(&btn);
        let labels: Vec<&str> = menu
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert!(labels.contains(&"Bring back"));
        assert!(labels.contains(&"Dismiss"));
        assert!(labels.contains(&"Force close"));

        // Even if a Wall entry happens to hold a protected PID (Force close disabled),
        // Dismiss MUST remain enabled so the user can always clear it in one click.
        let mut prot_btn = btn;
        prot_btn.wall_entry.as_mut().unwrap().pid = std::process::id();
        let prot_menu = build_task_button_menu(&prot_btn);
        let dismiss_enabled = prot_menu.iter().find_map(|it| match it {
            MenuItem::Action { id, enabled, .. } if id == "dismiss_wall" => Some(*enabled),
            _ => None,
        });
        let fc_enabled = prot_menu.iter().find_map(|it| match it {
            MenuItem::Action { id, enabled, .. } if id == "force_close" => Some(*enabled),
            _ => None,
        });
        assert_eq!(dismiss_enabled, Some(true), "Dismiss must always be enabled");
        assert_eq!(fc_enabled, Some(false), "Force close stays disabled for protected PIDs");
        assert!(wall::should_exclude_from_wall(0, "xdg-desktop-portal-gtk"));
        assert!(wall::should_exclude_from_wall(std::process::id(), "steam_app_730"));
    }

    #[test]
    fn test_laptop_battery_detection_and_desktop_auto_hide() {
        let _guard = LocaleTestGuard::acquire("en");
        let base = env::temp_dir().join(format!("nfua-rust-lab-bat-{}", std::process::id()));
        let empty_ps = base.join("desktop_ps");
        let laptop_ps = base.join("laptop_ps");
        let _ = fs::create_dir_all(&empty_ps);
        let _ = fs::create_dir_all(laptop_ps.join("BAT0"));
        let _ = fs::create_dir_all(laptop_ps.join("AC"));

        // Desktop PC (no BAT*) -> None -> battery icon hidden in layout!
        assert!(read_battery_in(&empty_ps).is_none());
        let cfg = TaskbarConfig::from_raw(&Map::new());
        let desk_lay = compute_layout(&cfg, 3840, 80, 2.0, 2, 0, false, false);
        assert!(desk_lay.battery.is_none());

        // Laptop (BAT0 + AC online, 72%, Charging) -> Some(BatteryInfo) -> battery icon shown!
        fs::write(laptop_ps.join("BAT0/type"), "Battery\n").unwrap();
        fs::write(laptop_ps.join("BAT0/present"), "1\n").unwrap();
        fs::write(laptop_ps.join("BAT0/status"), "Charging\n").unwrap();
        fs::write(laptop_ps.join("BAT0/energy_now"), "36000000\n").unwrap();
        fs::write(laptop_ps.join("BAT0/energy_full"), "50000000\n").unwrap();
        fs::write(laptop_ps.join("BAT0/power_now"), "14000000\n").unwrap();
        fs::write(laptop_ps.join("AC/type"), "Mains\n").unwrap();
        fs::write(laptop_ps.join("AC/online"), "1\n").unwrap();

        let info = read_battery_in(&laptop_ps).expect("expected laptop battery");
        assert_eq!(info.percent, 72);
        assert_eq!(info.state, ChargeState::Charging);
        assert!(info.plugged);
        assert_eq!(info.minutes, Some(60));
        assert!(info.describe().contains("72%"));
        assert!(info.describe().contains("until full"));

        let lap_lay = compute_layout(&cfg, 3840, 80, 2.0, 2, 0, false, true);
        assert!(lap_lay.battery.is_some());
        let bmenu = build_battery_menu(&cfg);
        assert!(bmenu.len() >= 3);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_dbus_menu_to_items_conversion() {
        let raw = vec![
            DbusMenuItem {
                id: 434,
                label: "Dota 2".into(),
                enabled: true,
                is_separator: false,
                checked: None,
                children: vec![],
            },
            DbusMenuItem {
                id: 435,
                label: "Ultra plan".into(),
                enabled: false,
                is_separator: false,
                checked: None,
                children: vec![],
            },
            DbusMenuItem {
                id: 439,
                label: String::new(),
                enabled: false,
                is_separator: true,
                checked: None,
                children: vec![],
            },
            DbusMenuItem {
                id: 440,
                label: "Auto-start".into(),
                enabled: true,
                is_separator: false,
                checked: Some(true),
                children: vec![],
            },
            DbusMenuItem {
                id: 441,
                label: "Status".into(),
                enabled: true,
                is_separator: false,
                checked: None,
                children: vec![DbusMenuItem {
                    id: 442,
                    label: "Online".into(),
                    enabled: true,
                    is_separator: false,
                    checked: Some(true),
                    children: vec![],
                }],
            },
        ];
        let items = dbus_menu_to_items(&raw);
        assert_eq!(items.len(), 5);
        assert!(matches!(
            &items[0],
            MenuItem::Action { id, label, enabled: true, mark: MenuMark::None, .. }
            if id == "dbusmenu:434" && label == "Dota 2"
        ));
        assert!(matches!(
            &items[1],
            MenuItem::Action { id, label, enabled: false, .. }
            if id == "dbusmenu:435" && label == "Ultra plan"
        ));
        assert!(matches!(items[2], MenuItem::Separator));
        assert!(matches!(
            &items[3],
            MenuItem::Action { id, mark: MenuMark::Check, .. }
            if id == "dbusmenu:440"
        ));
        assert!(matches!(
            &items[4],
            MenuItem::Submenu { label, items: sub, .. }
            if label == "Status" && sub.len() == 1
        ));
    }

    #[test]
    fn test_taskbar_dbus_hooks_interface_contract() {
        use crate::dbus_hooks::{
            hooks_method_signatures, taskbar_dbus_names, DEFAULT_APP_ID, DEFAULT_OBJECT_PATH,
            HOOKS_IFACE,
        };
        assert_eq!(DEFAULT_APP_ID, "io.github.nfuaos.Taskbar");
        assert_eq!(DEFAULT_OBJECT_PATH, "/io/github/nfuaos/Taskbar");
        assert_eq!(HOOKS_IFACE, "io.github.nfuaos.Taskbar.Hooks");

        let (app_id, path, iface) = taskbar_dbus_names();
        assert_eq!(path, format!("/{}", app_id.replace('.', "/")));
        assert_eq!(iface, format!("{app_id}.Hooks"));

        let sigs = hooks_method_signatures();
        assert!(sigs.contains(&("Status", "", "s")));
        assert!(sigs.contains(&("Get", "s", "(bs)")));
        assert!(sigs.contains(&("Set", "ss", "(bs)")));
        assert!(sigs.contains(&("SetMany", "s", "(bs)")));
        assert!(sigs.contains(&("LogoState", "ssu", "(bs)")));
        assert!(sigs.contains(&("ReleaseGrabs", "s", "as")));
    }

    #[test]
    fn test_taskbar_autohide_state_transitions_and_sensor() {
        use crate::autohide::{HIDE_MS, SENSOR_PX, SHOW_MS};

        let mon = [0, 0, 3840, 2160];
        let shown_rect = [0, 2080, 3840, 80];

        assert_eq!(
            AutoHideState::sensor_rect(mon, BarEdge::Bottom),
            [0, 2160 - SENSOR_PX, 3840, SENSOR_PX]
        );
        assert_eq!(
            AutoHideState::sensor_rect(mon, BarEdge::Top),
            [0, 0, 3840, SENSOR_PX]
        );
        assert_eq!(
            AutoHideState::sensor_rect(mon, BarEdge::Left),
            [0, 0, SENSOR_PX, 2160]
        );
        assert_eq!(
            AutoHideState::sensor_rect(mon, BarEdge::Right),
            [3840 - SENSOR_PX, 0, SENSOR_PX, 2160]
        );

        let t0 = Instant::now();
        let mut ah = AutoHideState::new(true);
        assert!(ah.is_fully_hidden());
        assert!(!ah.shown);
        assert_eq!(ah.bar_position(shown_rect, mon, BarEdge::Bottom)[1], 2159);

        // Edge hover reveals smoothly
        ah.entered(t0);
        assert!(ah.shown);
        assert!(ah.inside);
        let t_mid = t0 + Duration::from_millis(SHOW_MS / 2);
        assert!(ah.tick(t_mid, false));
        assert!(ah.offset > 0.0 && ah.offset < 1.0);
        let t_done = t0 + Duration::from_millis(SHOW_MS + 10);
        assert!(ah.tick(t_done, false));
        assert!((ah.offset - 0.0).abs() < 0.001);
        assert_eq!(ah.bar_position(shown_rect, mon, BarEdge::Bottom), shown_rect);

        // Pointer leaves -> stays shown while busy (e.g. open flyout)
        ah.left(t_done);
        assert!(!ah.inside);
        let t_busy = t_done + Duration::from_millis(HIDE_MS + 10);
        ah.tick(t_busy, true);
        assert!(ah.shown, "must stay visible while flyout/menu is busy");

        // Once no longer busy -> hides after HIDE_MS + SHOW_MS
        let t_hide_start = t_busy + Duration::from_millis(HIDE_MS + 10);
        assert!(ah.tick(t_hide_start, false));
        assert!(!ah.shown);
        let t_hidden = t_hide_start + Duration::from_millis(SHOW_MS + 10);
        assert!(ah.tick(t_hidden, false));
        assert!(ah.is_fully_hidden());
    }

    #[test]
    fn test_taskbar_cli_flags_and_unknown_rejection() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| (*x).to_string()).collect() };

        assert_eq!(parse_cli_args(&s(&["--version"])), Ok(TaskbarCli::Version));
        assert_eq!(parse_cli_args(&s(&["--windows"])), Ok(TaskbarCli::Windows));
        assert_eq!(parse_cli_args(&s(&["--mixer"])), Ok(TaskbarCli::Mixer));
        assert_eq!(
            parse_cli_args(&s(&["--refresh"])),
            Ok(TaskbarCli::Refresh(String::new()))
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-patterns", "--json"])),
            Ok(TaskbarCli::LogoPatterns { json_only: true })
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-check", "/tmp/p.json"])),
            Ok(TaskbarCli::LogoCheck("/tmp/p.json".into()))
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-state", "mic", "on", "30"])),
            Ok(TaskbarCli::LogoState {
                name: "mic".into(),
                on: true,
                seconds: 30,
            })
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-state", "mic", "off"])),
            Ok(TaskbarCli::LogoState {
                name: "mic".into(),
                on: false,
                seconds: 0,
            })
        );

        // Invalid --logo-state arguments exit 2
        assert_eq!(
            parse_cli_args(&s(&["--logo-state", "mic", "maybe"])).map_err(|(c, _)| c),
            Err(2)
        );
        assert_eq!(
            parse_cli_args(&s(&["--logo-state", "mic", "on", "notanumber"])).map_err(|(c, _)| c),
            Err(2)
        );

        // Unknown flags exit 2 (never silently start daemon!)
        assert_eq!(
            parse_cli_args(&s(&["--totally-unknown-flag"])).map_err(|(c, _)| c),
            Err(2)
        );
        assert_eq!(
            parse_cli_args(&s(&["--daemon", "--bogus"])).map_err(|(c, _)| c),
            Err(2)
        );
    }

    #[test]
    fn test_jump_list_desktop_actions_xbel_and_window_arrangement() {
        let _guard = LocaleTestGuard::acquire("en");
        use crate::jump::{parse_desktop_jump_info, recent_files_from_xbel_text};

        let desktop = "\
[Desktop Entry]
Name=Code Editor
Exec=/usr/bin/code-editor %F
MimeType=text/plain;text/x-rust;
Actions=new-window;private;

[Desktop Action new-window]
Name=New Window
Icon=window-new
Exec=/usr/bin/code-editor --new-window

[Desktop Action private]
Name=Empty Workspace
Exec=/usr/bin/code-editor --empty
";
        let info = parse_desktop_jump_info(desktop);
        assert_eq!(info.name, "Code Editor");
        assert_eq!(info.exe_base, "code-editor");
        assert_eq!(info.actions.len(), 2);
        assert_eq!(info.actions[0].name, "New Window");
        assert_eq!(info.actions[1].name, "Empty Workspace");

        let xbel = r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0"
      xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks"
      xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
  <bookmark href="file:///tmp/alpha%20notes.txt" added="2026-12-01T10:00:00Z" modified="2026-12-01T12:00:00Z">
    <info><metadata>
      <mime:mime-type type="text/plain"/>
      <bookmark:applications>
        <bookmark:application name="Code Editor" exec="&apos;code-editor&apos; %u" modified="2026-12-01T12:00:00Z"/>
      </bookmark:applications>
    </metadata></info>
  </bookmark>
  <bookmark href="file:///tmp/beta.rs" added="2026-12-02T10:00:00Z" modified="2026-12-02T14:00:00Z">
    <info><metadata>
      <mime:mime-type type="text/x-rust"/>
      <bookmark:applications>
        <bookmark:application name="Code Editor" exec="code-editor %f" modified="2026-12-02T14:00:00Z"/>
      </bookmark:applications>
    </metadata></info>
  </bookmark>
</xbel>"#;
        let rec = recent_files_from_xbel_text(
            xbel,
            &["code-editor", &info.name],
            &info.exe_base,
            &info.mime_types,
            6,
            false,
        );
        assert_eq!(rec.len(), 2);
        assert_eq!(rec[0].name, "beta.rs"); // newest first!
        assert_eq!(rec[1].name, "alpha notes.txt"); // %20 decoded!

        // Build task button menu with jump list
        let btn = TaskButton {
            id: "code-editor".into(),
            title: "Code Editor".into(),
            pinned: true,
            windows: Vec::new(),
            wall_entry: None,
            active: false,
            urgent: false,
            icon: None,
            wall_dot_rect: None,
        };
        let menu = build_task_button_menu_with_jump(&btn, &info.actions, &rec);
        assert!(menu.iter().any(|m| matches!(m, MenuItem::Action { id, label, .. } if id == "jump_recent:0" && label == "beta.rs")));
        assert!(menu.iter().any(|m| matches!(m, MenuItem::Action { id, label, .. } if id == "jump_action:0" && label == "New Window")));

        // Window Arrangement geometry calculations
        let wa = [0, 0, 1920, 1040];
        let casc = compute_arrange_rects(ArrangeKind::Cascade, 3, wa, 1.0);
        assert_eq!(casc.len(), 3);
        // Front window (idx 0) has largest offset, back window (idx 2) starts at (0, 0)
        assert_eq!(casc[2][0], 0);
        assert_eq!(casc[2][1], 0);
        assert_eq!(casc[0][0], 60);
        assert_eq!(casc[0][1], 60);

        let stacked = compute_arrange_rects(ArrangeKind::Stacked, 2, wa, 1.0);
        assert_eq!(stacked, vec![[0, 0, 1920, 520], [0, 520, 1920, 520]]);

        let side = compute_arrange_rects(ArrangeKind::SideBySide, 2, wa, 1.0);
        assert_eq!(side, vec![[0, 0, 960, 1040], [960, 0, 960, 1040]]);

        // Empty taskbar menu includes arrange items + optional undo, with Task Manager above Taskbar settings
        let cfg = TaskbarConfig::from_raw(&Map::new());
        let empty = build_taskbar_empty_menu_with_undo(
            &cfg,
            false,
            false,
            Some(ArrangeKind::Cascade.undo_label()),
        );
        assert!(empty.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if id == "arrange_cascade")));
        assert!(empty.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if id == "arrange_stacked")));
        assert!(empty.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if id == "arrange_side")));
        assert!(empty.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if id == "arrange_undo")));
        let n = empty.len();
        assert!(matches!(&empty[n - 2], MenuItem::Action { id, .. } if id == "task_mgr"));
        assert!(matches!(&empty[n - 1], MenuItem::Action { id, .. } if id == "taskbar_settings"));
    }

    #[test]
    fn test_logo_patterns_rules_drives_and_hwkeys() {
        use crate::hwkeys::{
            is_hardware_keysym, XK_XF86_AUDIO_NEXT, XK_XF86_AUDIO_RAISE_VOLUME,
            XK_XF86_MON_BRIGHTNESS_UP,
        };
        use crate::logo_patterns::{check_patterns_json, render_logo_rgba, WindowProgram};

        // Logo patterns validation & rule matching
        let raw = json!({
            "version": 1,
            "patterns": {
                "gaming": {
                    "name": "Gaming Red",
                    "squares": ["#ff0000", "off", "#ff0000", "off", "#ffd400", "off", "#ff0000", "off", "#ff0000"],
                    "off": "hidden",
                    "glow": {"colour": "#ff0000", "strength": 75, "size": 90},
                    "anim": "pulse",
                    "period_ms": 1800
                }
            },
            "rules": [
                {"program": {"by": "wm_class", "value": "hero-game"}, "when": "front", "pattern": "gaming", "enabled": true}
            ]
        });
        let checked = check_patterns_json(&raw).expect("valid logo-patterns.json");
        assert_eq!(checked.patterns.len(), 1);
        assert_eq!(checked.rules.len(), 1);

        let bg_prog = WindowProgram {
            wm_class: "Hero-Game".into(),
            front: false,
            ..Default::default()
        };
        assert_eq!(winning_rule(&checked, &[bg_prog]), None);

        let fg_prog = WindowProgram {
            wm_class: "Hero-Game".into(),
            front: true,
            ..Default::default()
        };
        assert_eq!(
            winning_rule(&checked, &[fg_prog]),
            Some((0, "gaming".to_string()))
        );

        // Strict 90° sharp corners render (every rendered corner pixel of square 0 is opaque!)
        let pat = checked.patterns.get("gaming").unwrap();
        let rgba = render_logo_rgba(pat, 32, false, (0x00, 0x78, 0xd7), "all", "mono");
        let (m, sq, _gap) = logo_grid_geometry(32);
        let corner_alpha = |x: i32, y: i32| rgba[((y * 32 + x) as usize) * 4 + 3];
        assert_eq!(corner_alpha(m, m), 255);
        assert_eq!(corner_alpha(m + sq - 1, m), 255);
        assert_eq!(corner_alpha(m, m + sq - 1), 255);
        assert_eq!(corner_alpha(m + sq - 1, m + sq - 1), 255);

        // Hardware keys classification
        assert_eq!(
            classify_hardware_keysym(XK_XF86_AUDIO_RAISE_VOLUME),
            Some(HardwareKeyAction::VolumeUp)
        );
        assert_eq!(
            classify_hardware_keysym(XK_XF86_MON_BRIGHTNESS_UP),
            Some(HardwareKeyAction::Replay)
        );
        assert_eq!(
            classify_hardware_keysym(XK_XF86_AUDIO_NEXT),
            Some(HardwareKeyAction::Replay)
        );
        assert!(is_hardware_keysym(XK_XF86_MON_BRIGHTNESS_UP));
        assert!(!is_hardware_keysym(0x0041)); // 'A'

        let cfg = TaskbarConfig::from_raw(&Map::new());
        // The tray slot exists only while a drive is connected, on horizontal and vertical bars
        for (w, h) in [(3840, 80), (80, 2160)] {
            let mut cfg = cfg.clone();
            if h > w {
                cfg.edge = BarEdge::Left;
            }
            let slot = |has| compute_layout_with_drives(&cfg, w, h, 2.0, 2, 0, false, false, has).drives;
            assert!(slot(true).is_some());
            assert!(slot(false).is_none());
        }
    }

    #[test]
    fn test_search_pill_root_rect_modern_and_classic() {
        let mut mraw = Map::new();
        mraw.insert("style".into(), json!("modern"));
        mraw.insert("search".into(), json!({"mode": "box", "box_width": 300}));
        let mcfg = TaskbarConfig::from_raw(&mraw);
        let bar_rect = [0, 2064, 3840, 96];
        let sr = [104, 0, 600, 96];
        // Modern @ 200%: inset_y = 14px top & bottom, horizontal inset = 4px left & right
        assert_eq!(
            compute_search_pill_root_rect(bar_rect, sr, &mcfg, 2.0),
            [108, 2078, 592, 68]
        );

        let mut craw = Map::new();
        craw.insert("style".into(), json!("classic"));
        craw.insert("search".into(), json!({"mode": "box", "box_width": 300}));
        let ccfg = TaskbarConfig::from_raw(&craw);
        let cbar_rect = [0, 2080, 3840, 80];
        let csr = [96, 0, 600, 80];
        // Classic bottom @ 200%: flush horizontally, respects hairline top_inset (2px if plate on, 0 otherwise)
        let [rx, ry, rw, rh] = compute_search_pill_root_rect(cbar_rect, csr, &ccfg, 2.0);
        assert_eq!(rx, 96);
        assert_eq!(rw, 600);
        assert!(ry >= 2080 && ry + rh == 2160);
    }

    #[test]
    fn test_chrome_and_chrome_canary_never_cross_match() {
        assert!(!pin_matches_rdns_fallback("google-chrome-canary", "google-chrome"));
        assert!(!pin_matches_rdns_fallback("google-chrome", "google-chrome-canary"));
        assert!(!pin_matches_rdns_fallback("google-chrome-beta", "google-chrome"));
        assert!(pin_matches_rdns_fallback("firefox", "org.mozilla.firefox"));
        assert!(pin_matches_rdns_fallback("org.mozilla.firefox", "firefox"));
    }

    #[test]
    fn test_flyout_focus_moves_only_to_real_app_windows() {
        let ours = [0x200000, 0x200003];
        let clients = [0x600010, 0x600020];
        // Focus in a managed app window, or in a child of one: another app took it.
        assert!(focus_moved_to_other_app(&[0x600010], &ours, &clients));
        assert!(focus_moved_to_other_app(&[0x600099, 0x600020], &ours, &clients));
        // None / PointerRoot / root / the WM's own fallback window / our windows: not an app.
        assert!(!focus_moved_to_other_app(&[x11rb::NONE], &ours, &clients));
        assert!(!focus_moved_to_other_app(&[FOCUS_POINTER_ROOT], &ours, &clients));
        assert!(!focus_moved_to_other_app(&[], &ours, &clients));
        assert!(!focus_moved_to_other_app(&[0x600033], &ours, &clients));
        assert!(!focus_moved_to_other_app(&[0x200003], &ours, &clients));
        // Without a window manager (no client list) only clicks close a flyout.
        assert!(!focus_moved_to_other_app(&[0x600010], &ours, &[]));
    }

    #[test]
    fn test_flyout_focus_restore_target() {
        let root = 0x100;
        let ours = [0x200000, 0x200003];
        // The app that had the focus gets it back.
        assert_eq!(focus_to_restore(0x600010, root, &ours), 0x600010);
        // Nothing usable before: PointerRoot (never our own, now closed, flyout).
        assert_eq!(focus_to_restore(x11rb::NONE, root, &ours), FOCUS_POINTER_ROOT);
        assert_eq!(focus_to_restore(root, root, &ours), FOCUS_POINTER_ROOT);
        assert_eq!(focus_to_restore(0x200003, root, &ours), FOCUS_POINTER_ROOT);
        assert_eq!(focus_to_restore(FOCUS_POINTER_ROOT, root, &ours), FOCUS_POINTER_ROOT);
    }

    #[test]
    fn test_flyouts_listen_for_keys_and_focus() {
        let m = crate::popup::flyout_key_events();
        assert!(m.contains(EventMask::KEY_PRESS));
        assert!(m.contains(EventMask::FOCUS_CHANGE));
        // Every click-opened flyout (overflow, clock, volume, battery, drives) selects them.
        let src = include_str!("popup.rs");
        assert_eq!(src.matches("| flyout_key_events(),").count(), 5);
    }

    #[test]
    fn test_tray_icon_pulled_off_the_bar_cancels() {
        // Released over neither a bar slot nor the overflow: cancel, nothing moves.
        assert!(tray_drop_is_cancel(false, None));
        // A bar slot or the overflow (chevron / panel) is a real drop.
        assert!(!tray_drop_is_cancel(false, Some(0)));
        assert!(!tray_drop_is_cancel(false, Some(3)));
        assert!(!tray_drop_is_cancel(true, None));
    }

    #[test]
    fn test_point_in_rect_edges() {
        let r = [10, 20, 30, 40];
        assert!(point_in_rect(r, 10, 20));
        assert!(point_in_rect(r, 39, 59));
        assert!(!point_in_rect(r, 40, 30));
        assert!(!point_in_rect(r, 20, 60));
        assert!(!point_in_rect(r, 9, 30));
    }

    fn menu_labels(items: &[MenuItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => {
                    Some(label.as_str())
                }
                MenuItem::Separator => None,
            })
            .collect()
    }

    #[test]
    fn test_taskbar_right_click_menus_i18n_uk_de_and_live_reload() {
        let _guard = LocaleTestGuard::acquire("en");
        let cfg = TaskbarConfig::from_raw(&Map::new());

        for (lang, want_empty, want_winx) in [
            (
                "uk",
                [
                    MsgKey::TaskManager,
                    MsgKey::TaskbarSettings,
                    MsgKey::LockTaskbar,
                    MsgKey::ShowDesktop,
                    MsgKey::Personalize,
                    MsgKey::Search,
                ],
                [
                    MsgKey::Settings,
                    MsgKey::TaskManager,
                    MsgKey::System,
                    MsgKey::Search,
                ],
            ),
            (
                "de",
                [
                    MsgKey::TaskManager,
                    MsgKey::TaskbarSettings,
                    MsgKey::LockTaskbar,
                    MsgKey::ShowDesktop,
                    MsgKey::Personalize,
                    MsgKey::Search,
                ],
                [
                    MsgKey::Settings,
                    MsgKey::TaskManager,
                    MsgKey::System,
                    MsgKey::Search,
                ],
            ),
        ] {
            i18n::set_active_locale(lang).unwrap();
            let empty = build_taskbar_empty_menu(&cfg, false, false);
            let elbls = menu_labels(&empty);
            for k in want_empty {
                let tr = i18n::t_for(lang, k);
                assert!(elbls.contains(&tr), "{lang}: empty menu missing {k:?} = {tr}");
            }
            let winx = build_winx_menu();
            let wlbls = menu_labels(&winx);
            for k in want_winx {
                let tr = i18n::t_for(lang, k);
                assert!(wlbls.contains(&tr), "{lang}: winx menu missing {k:?} = {tr}");
            }
        }

        // Verify reload_active_locale() picks up persisted NFUA_LOCALE_FILE cleanly + deep uk coverage.
        let tmp = env::temp_dir().join(format!("nfua-tb-i18n-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let loc_file = tmp.join("locale.json");
        unsafe { env::set_var("NFUA_LOCALE_FILE", &loc_file) };
        i18n::save_locale_to(&loc_file, "uk").unwrap();
        assert_eq!(i18n::reload_active_locale(), "uk");

        let uk_empty = build_taskbar_empty_menu_with_undo(
            &cfg,
            false,
            true,
            Some(ArrangeKind::Cascade.undo_label()),
        );
        let uk_labels = menu_labels(&uk_empty);
        assert!(uk_labels.contains(&i18n::t_for("uk", MsgKey::ShowDesktop)));
        assert!(uk_labels.contains(&i18n::t_for("uk", MsgKey::Personalize)));
        assert!(uk_labels.contains(&i18n::tr("Cascade windows")));
        assert!(uk_labels.contains(&i18n::tr("Undo Cascade all windows")));
        assert!(uk_labels.contains(&i18n::tr("Taskbar size")));
        assert!(uk_labels.contains(&i18n::tr("Turn system icons on or off")));

        let uk_winx_items = build_winx_menu();
        let uk_winx = menu_labels(&uk_winx_items);
        for phrase in [
            "Terminal",
            "Terminal (Admin)",
            "Start Menu settings",
            "File Explorer",
            "Run",
            "Shut down or sign out",
        ] {
            let tr = i18n::tr(phrase);
            assert_ne!(tr, phrase, "expected uk translation for Win+X '{phrase}'");
            assert!(uk_winx.contains(&tr), "uk Win+X missing {tr}");
        }

        let uk_clk_items = build_clock_menu(&cfg);
        let uk_clk = menu_labels(&uk_clk_items);
        assert!(uk_clk.contains(&i18n::tr("Adjust date/time")));
        assert!(uk_clk.contains(&i18n::tr("Solar clock")));

        let uk_ac_items = build_actioncenter_menu(true);
        let uk_ac = menu_labels(&uk_ac_items);
        assert!(uk_ac.contains(&i18n::tr("Focus Assist (Do Not Disturb)")));

        let uk_bat_items = build_battery_menu(&cfg);
        let uk_bat = menu_labels(&uk_bat_items);
        assert!(uk_bat.contains(&i18n::tr("Battery settings")));

        let uk_vol_items = build_volume_menu(false);
        let uk_vol = menu_labels(&uk_vol_items);
        assert!(uk_vol.contains(&i18n::tr("Open Volume mixer")));
        assert!(uk_vol.contains(&i18n::tr("Mute")));

        // Verify tray audio/network/battery/clock/solar helpers localize into uk cleanly.
        let mut audio = AudioState {
            muted: true,
            ..Default::default()
        };
        assert_eq!(audio.tooltip(), i18n::tr("Speakers: muted"));
        audio.muted = false;
        audio.level = 64;
        assert!(audio.tooltip().contains("64%"));
        assert!(!audio.tooltip().starts_with("Speakers:"));

        let net_def = NetworkState::default();
        assert_eq!(net_def.label, i18n::tr("Ethernet: Connected"));

        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = 126;
        tm.tm_mon = 11;
        tm.tm_mday = 2;
        tm.tm_wday = 3;
        tm.tm_hour = 14;
        tm.tm_min = 5;
        let (_, uk_date) = format_clock_tm(&tm, "%H:%M", "%a %d %b", false);
        assert_eq!(
            uk_date,
            format!("{} 02 {}", i18n::tr("Wed"), i18n::tr("Dec"))
        );

        let solar = SolarState::compute(49.84, 24.03, 1782036000.0);
        assert!(
            solar.event_text().starts_with(i18n::tr("Sunrise"))
                || solar.event_text().starts_with(i18n::tr("Sunset"))
        );
        assert_ne!(solar.moon_name(), "Full moon");

        let sd_view = shutdown_dialog::View {
            focus: 0,
            hover: None,
            pressed: None,
            light: false,
            accent: "#0078d7".into(),
            version: "26.04".into(),
        };
        let (sd_title, sd_desc) = sd_view.description();
        assert_eq!(sd_title, Some(i18n::tr("Shut down")));
        assert_eq!(sd_desc, i18n::tr("Closes all apps and turns off the PC."));

        // Offscreen render check in uk for Solar/Calendar clock & Volume flyout.
        let mut clk_pop = crate::popup::ClockFlyoutPopup::new();
        clk_pop.solar_mode = true;
        let (sw, sh) = clk_pop.compute_size(None, 1.0, UiStyle::Modern);
        clk_pop.rect = [0, 0, sw, sh];
        let mut ssurf = ShmSurface::new_offscreen(sw as u32, sh as u32);
        let mut eng = TextEngine::new(None);
        clk_pop.draw(
            &mut ssurf,
            &mut eng,
            Some(&solar),
            None,
            1,
            1.0,
            ThemeMode::Dark,
            None,
            (0x00, 0x78, 0xd7),
            UiStyle::Modern,
        );
        clk_pop.solar_mode = false;
        let (cw, ch) = clk_pop.compute_size(None, 1.0, UiStyle::Modern);
        clk_pop.rect = [0, 0, cw, ch];
        let mut csurf = ShmSurface::new_offscreen(cw as u32, ch as u32);
        clk_pop.draw(
            &mut csurf,
            &mut eng,
            None,
            None,
            1,
            1.0,
            ThemeMode::Dark,
            None,
            (0x00, 0x78, 0xd7),
            UiStyle::Modern,
        );
        assert!(clk_pop.open_clock_rect[2] > 0 && clk_pop.calendars_rect[2] > 0);
        assert!(clk_pop.open_clock_rect[0] + clk_pop.open_clock_rect[2] < clk_pop.calendars_rect[0]);
        assert!(clk_pop.calendars_rect[0] + clk_pop.calendars_rect[2] < clk_pop.settings_rect[0]);
        assert!(clk_pop.settings_rect[0] + clk_pop.settings_rect[2] <= cw);

        i18n::save_locale_to(&loc_file, "de").unwrap();
        assert_eq!(i18n::reload_active_locale(), "de");
        let de_winx_items = build_winx_menu();
        let de_winx = menu_labels(&de_winx_items);
        assert!(de_winx.contains(&i18n::t_for("de", MsgKey::Settings)));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_taskbar_double_buffer_ping_pong_invariants() {
        let mut s = ShmSurface::new_double_buffered_offscreen(16, 16);
        assert!(s.is_double_buffered());
        assert_eq!(s.active_buffer_index(), 0);
        s.clear((10, 20, 30));
        assert_eq!((s.pixels()[2], s.pixels()[1], s.pixels()[0]), (10, 20, 30));
        s.swap_buffers();
        assert_eq!(s.active_buffer_index(), 1);
        s.clear((40, 50, 60));
        assert_eq!((s.pixels()[2], s.pixels()[1], s.pixels()[0]), (40, 50, 60));
        s.swap_buffers();
        assert_eq!(s.active_buffer_index(), 0);
        assert_eq!((s.pixels()[2], s.pixels()[1], s.pixels()[0]), (10, 20, 30));
    }

    fn read_surface_pixel(s: &ShmSurface, x: i32, y: i32) -> Rgb {
        let off = ((y as usize) * (s.width() as usize) + (x as usize)) * 4;
        let px = s.pixels();
        (px[off + 2], px[off + 1], px[off])
    }

    fn logo_cell_center(cx: i32, cy: i32, size_px: i32, cell: usize) -> (i32, i32) {
        let (m, sq, gap) = logo_grid_geometry(size_px);
        let x0 = cx - size_px / 2;
        let y0 = cy - size_px / 2;
        let r = (cell / 3) as i32;
        let c = (cell % 3) as i32;
        (x0 + m + c * (sq + gap) + sq / 2, y0 + m + r * (sq + gap) + sq / 2)
    }

    #[test]
    fn test_clock_timer_50_percent_and_ringing_render_start_logo_pixels() {
        let _guard = LocaleTestGuard::acquire("en");
        let t_now = 1_800_000_030.0;
        // Exact JSON contract published by `nfua-clock` `Engine::publish()` for a 60s timer at 50% (30s left).
        let published = json!({
            "version": 1,
            "app": "nfua-clock",
            "updated": t_now,
            "show_on_logo": true,
            "active": {
                "kind": "timer",
                "id": "t1",
                "label": "Tea",
                "phase": Value::Null,
                "ends_at": 1_800_000_060.0,
                "total": 60.0,
                "left": Value::Null,
                "paused": false,
                "state": "running"
            },
            "items": [{
                "kind": "timer",
                "id": "t1",
                "label": "Tea",
                "phase": Value::Null,
                "ends_at": 1_800_000_060.0,
                "total": 60.0,
                "left": Value::Null,
                "paused": false,
                "state": "running"
            }],
            "ringing": [],
            "stopwatch": {"running": false, "started_at": Value::Null, "base": 0.0}
        })
        .to_string();

        let snap = ClockStateSnapshot::parse(&published).expect("parse clock state");
        let cfg = StartLogoClockConfig::from_raw(&Map::new());
        let act = snap.active.as_ref().expect("active timer");
        let left = act.left_at(t_now);
        assert!((left - 30.0).abs() < 1e-6);
        let lit = clock_lit_squares(left, act.total);
        assert_eq!(lit, 4, "50% timer must light 4 of 8 outer ring squares");

        let clock_sq = clock_ring_squares(lit, act.paused, false, &cfg);
        let empty_states = HashSet::new();
        let empty_custom = HashMap::new();
        let (draw_states, rule_pat, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: true,
            logo_privacy: false,
            logo_camera: true,
            active_states: &empty_states,
            custom_states: &empty_custom,
            clock_layer: Some(clock_sq),
            clock_ringing_layer: None,
            rule_pat: None,
            elapsed_ms: 0,
        });

        let bar_bg: Rgb = (0x10, 0x10, 0x10);
        let ink: Rgb = (0xfc, 0xfc, 0xfc);
        let accent: Rgb = (0x00, 0x78, 0xd7);
        let safe_accent = theme::ensure_visible_on_bg(accent, bar_bg, 3.5);
        let size_px = 48;
        let mut surf = ShmSurface::new_double_buffered_offscreen(64, 64);
        surf.clear(bar_bg);
        draw_start_logo_with_rule(
            &mut surf,
            32,
            32,
            size_px,
            ink,
            safe_accent,
            true,
            "all",
            "mono",
            &draw_states,
            rule_pat.as_ref(),
            None,
        );

        // Drained clockwise from top-centre (1, 2, 5, 8 = Off/bar_bg; 7, 6, 3, 0 = accent; 4 = #ffd400)
        for drained in [1usize, 2, 5, 8] {
            let (px, py) = logo_cell_center(32, 32, size_px, drained);
            assert_eq!(
                read_surface_pixel(&surf, px, py),
                bar_bg,
                "drained cell {drained} must be off"
            );
        }
        for lit_cell in [7usize, 6, 3, 0] {
            let (px, py) = logo_cell_center(32, 32, size_px, lit_cell);
            let got = read_surface_pixel(&surf, px, py);
            assert_eq!(got, safe_accent, "lit cell {lit_cell} must be accent");
            assert_ne!(got, ink, "lit cell {lit_cell} must differ from default ink");
        }
        let (cx, cy) = logo_cell_center(32, 32, size_px, 4);
        assert_eq!(
            read_surface_pixel(&surf, cx, cy),
            (0xff, 0xd4, 0x00),
            "running timer centre square must be bright yellow #ffd400"
        );

        // Tooltip & middle-click tab contract
        assert_eq!(snap.tooltip_lines(true, t_now), vec!["Tea · 0:30 left"]);
        assert_eq!(snap.middle_click_tab(true, t_now), Some("timer"));

        // Paused at 50% turns remaining 4 ring squares grey (#8a8a8a)
        let paused_sq = clock_ring_squares(4, true, false, &cfg);
        let (p_states, p_rule, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: true,
            logo_privacy: false,
            logo_camera: true,
            active_states: &empty_states,
            custom_states: &empty_custom,
            clock_layer: Some(paused_sq),
            clock_ringing_layer: None,
            rule_pat: None,
            elapsed_ms: 0,
        });
        surf.clear(bar_bg);
        draw_start_logo_with_rule(
            &mut surf,
            32,
            32,
            size_px,
            ink,
            safe_accent,
            true,
            "all",
            "mono",
            &p_states,
            p_rule.as_ref(),
            None,
        );
        let (p6x, p6y) = logo_cell_center(32, 32, size_px, 6);
        assert_eq!(read_surface_pixel(&surf, p6x, p6y), (0x8a, 0x8a, 0x8a));

        // Ringing sweep: frame 0 = all yellow, frame 1 = blue at top-centre (cell 1)
        let ring_f1 = clock_sweep_squares(1, cfg.done_colors);
        let (r_states, r_rule, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: true,
            logo_privacy: false,
            logo_camera: true,
            active_states: &empty_states,
            custom_states: &empty_custom,
            clock_layer: None,
            clock_ringing_layer: Some(ring_f1),
            rule_pat: None,
            elapsed_ms: 0,
        });
        surf.clear(bar_bg);
        draw_start_logo_with_rule(
            &mut surf,
            32,
            32,
            size_px,
            ink,
            safe_accent,
            true,
            "all",
            "mono",
            &r_states,
            r_rule.as_ref(),
            None,
        );
        let (r1x, r1y) = logo_cell_center(32, 32, size_px, 1);
        let (r2x, r2y) = logo_cell_center(32, 32, size_px, 2);
        assert_eq!(read_surface_pixel(&surf, r1x, r1y), CLOCK_DONE_B);
        assert_eq!(read_surface_pixel(&surf, r2x, r2y), CLOCK_DONE_A);
    }

    #[test]
    fn test_recording_and_mic_states_light_up_start_logo_middle_square() {
        // 1. Overlay state.json parsing + stale-PID safety
        let dir = env::temp_dir().join(format!("nfua-tb-rec-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ov_path = dir.join("overlay-state.json");
        fs::write(
            &ov_path,
            json!({
                "recording": true,
                "replay": true,
                "capturing": true,
                "mic_open": true,
                "mic_muted": false,
                "pid": std::process::id()
            })
            .to_string(),
        )
        .unwrap();
        let ov = OverlayStateSnapshot::from_file(&ov_path);
        assert!(ov.recording);
        assert!(ov.replay);
        assert!(ov.mic_open && !ov.mic_muted);

        // 2. Capture streams: nfua-recorder on the real mic counts, monitors and paused do not.
        let mut st = nfua_common_rs::pulse::fake::FakeState::default();
        st.add_source(1, "alsa_input.mic", "Mic", 100, None);
        st.add_source(2, "alsa_output.spk.monitor", "Monitor", 100, Some(7));
        st.add_source_output(10, "nfua-recorder", "parec", 1, 100);
        st.add_source_output(11, "Meter", "", 2, 100);
        st.add_source_output(12, "PausedApp", "", 1, 100);
        st.source_outputs[2].corked = true;
        let (mic_on, rec_on, apps) =
            audio_link::mic_capture_state(&st.sources, &st.source_outputs, &[], false);
        assert!(mic_on);
        assert!(rec_on);
        assert_eq!(apps, vec!["parec".to_string()]);

        // 3. Render active recording state into 3x3 Start logo at two animation phases -> pulsing crimson centre!
        let mut states = HashSet::new();
        states.insert("recording".into());
        states.insert("mic".into());
        let empty_custom = HashMap::new();

        let bar_bg: Rgb = (0x10, 0x10, 0x10);
        let ink: Rgb = (0xfc, 0xfc, 0xfc);
        let accent: Rgb = (0x00, 0x78, 0xd7);
        let size_px = 48;
        let (cx, cy) = logo_cell_center(32, 32, size_px, 4);
        let (o0x, o0y) = logo_cell_center(32, 32, size_px, 0);

        let render_at = |elapsed_ms: u64| -> (Rgb, Rgb) {
            let (ds, rp, _) = compose_start_logo(StartLogoComposeInput {
                logo_effects: true,
                logo_privacy: false,
                logo_camera: true,
                active_states: &states,
                custom_states: &empty_custom,
                clock_layer: None,
                clock_ringing_layer: None,
                rule_pat: None,
                elapsed_ms,
            });
            let mut surf = ShmSurface::new_double_buffered_offscreen(64, 64);
            surf.clear(bar_bg);
            draw_start_logo_with_rule(
                &mut surf,
                32,
                32,
                size_px,
                ink,
                accent,
                true,
                "all",
                "mono",
                &ds,
                rp.as_ref(),
                None,
            );
            (read_surface_pixel(&surf, cx, cy), read_surface_pixel(&surf, o0x, o0y))
        };

        let (mid_t0, outer_t0) = render_at(0);
        let (mid_t600, outer_t600) = render_at(600);
        assert_eq!(outer_t0, ink, "outer square keeps base logo while recording");
        assert_eq!(outer_t600, ink);
        assert_eq!(mid_t0, (0x7a, 0x08, 0x12), "crimson trough at phase 0");
        assert_eq!(mid_t600, (0xff, 0x1a, 0x2e), "vivid crimson peak at phase 0.5");
        assert_ne!(mid_t0, mid_t600, "recording middle square must visibly pulse");

        // 4. Plain mic (not recording) sets solid red (0xe8, 0x22, 0x2b)
        let mut mic_only = HashSet::new();
        mic_only.insert("mic".into());
        let (ms, mr, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: true,
            logo_privacy: false,
            logo_camera: true,
            active_states: &mic_only,
            custom_states: &empty_custom,
            clock_layer: None,
            clock_ringing_layer: None,
            rule_pat: None,
            elapsed_ms: 0,
        });
        let mut surf = ShmSurface::new_double_buffered_offscreen(64, 64);
        surf.clear(bar_bg);
        draw_start_logo_with_rule(
            &mut surf,
            32,
            32,
            size_px,
            ink,
            accent,
            true,
            "all",
            "mono",
            &ms,
            mr.as_ref(),
            None,
        );
        assert_eq!(read_surface_pixel(&surf, cx, cy), (0xe8, 0x22, 0x2b));

        // 5. Strict 90-degree sharp corners on recording centre square
        let (m, sq, gap) = logo_grid_geometry(size_px);
        let sx = 32 - size_px / 2 + m + (sq + gap);
        let sy = 32 - size_px / 2 + m + (sq + gap);
        assert_eq!(read_surface_pixel(&surf, sx, sy), (0xe8, 0x22, 0x2b));
        assert_eq!(read_surface_pixel(&surf, sx + sq - 1, sy), (0xe8, 0x22, 0x2b));
        assert_eq!(read_surface_pixel(&surf, sx, sy + sq - 1), (0xe8, 0x22, 0x2b));
        assert_eq!(read_surface_pixel(&surf, sx + sq - 1, sy + sq - 1), (0xe8, 0x22, 0x2b));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_start_logo_tricolor_auto_inversion_and_safe_presets() {
        let bar_bg: Rgb = (0x10, 0x10, 0x10);
        let ink: Rgb = (0xfc, 0xfc, 0xfc);
        let accent: Rgb = (0x00, 0x78, 0xd7);
        let size_px = 48;
        let empty_states = HashSet::new();
        let empty_custom = HashMap::new();

        // 1. Prohibited top-white / mid-blue / bottom-red pattern in logo-patterns.json auto-inverts!
        let prohibited_pat = LogoPattern {
            name: "tampered".into(),
            squares: [
                SquareSpec::Color((0xff, 0xff, 0xff)),
                SquareSpec::Color((0xf5, 0xf5, 0xf5)),
                SquareSpec::Color((0xff, 0xff, 0xff)),
                SquareSpec::Color((0x00, 0x55, 0xff)),
                SquareSpec::Color((0x00, 0x66, 0xee)),
                SquareSpec::Color((0x00, 0x55, 0xff)),
                SquareSpec::Color((0xd5, 0x2b, 0x1e)),
                SquareSpec::Color((0xe0, 0x20, 0x20)),
                SquareSpec::Color((0xd5, 0x2b, 0x1e)),
            ],
            off_dark: false,
            glow: None,
            anim: LogoAnim::None,
            period_ms: 2400,
        };
        let (ds, rp, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: true,
            logo_privacy: false,
            logo_camera: true,
            active_states: &empty_states,
            custom_states: &empty_custom,
            clock_layer: None,
            clock_ringing_layer: None,
            rule_pat: Some(prohibited_pat.clone()),
            elapsed_ms: 0,
        });
        let mut surf = ShmSurface::new_double_buffered_offscreen(64, 64);
        surf.clear(bar_bg);
        draw_safe_start_logo(
            &mut surf,
            32,
            32,
            size_px,
            ink,
            accent,
            true,
            bar_bg,
            "outline",
            "all",
            "mono",
            &ds,
            rp,
            None,
        );
        let top_c = read_surface_pixel(&surf, logo_cell_center(32, 32, size_px, 0).0, logo_cell_center(32, 32, size_px, 0).1);
        let mid_c = read_surface_pixel(&surf, logo_cell_center(32, 32, size_px, 4).0, logo_cell_center(32, 32, size_px, 4).1);
        let bot_c = read_surface_pixel(&surf, logo_cell_center(32, 32, size_px, 6).0, logo_cell_center(32, 32, size_px, 6).1);
        assert_eq!(top_c, (0, 0, 0), "white top must invert to black");
        assert_eq!(mid_c, (255, 153, 17), "blue mid must invert");
        assert_eq!(bot_c, (42, 212, 225), "red bot must invert");

        // 2. Hand-edited taskbar/config.json `start.logo_states` also auto-inverts on config load!
        let mut raw = Map::new();
        raw.insert(
            "start".into(),
            json!({
                "logo_states": {
                    "custom": {
                        "squares": [
                            "#ffffff", "#ffffff", "#ffffff",
                            "#0039a6", "#0039a6", "#0039a6",
                            "#d52b1e", "#d52b1e", "#d52b1e"
                        ]
                    }
                }
            }),
        );
        let loaded_cfg = StartLogoClockConfig::from_raw(&raw);
        let (_, loaded_pat) = loaded_cfg.custom_states.get("custom").expect("custom state loaded");
        assert_eq!(loaded_pat.squares[0], SquareSpec::Color((0, 0, 0)));
        assert_eq!(loaded_pat.squares[4], SquareSpec::Color((255, 198, 89)));
        assert_eq!(loaded_pat.squares[8], SquareSpec::Color((42, 212, 225)));

        // 3. Ukrainian Flag (`ua-dual`, custom blue-top / yellow-bottom), NFUA Sky & Gold, and normal Start logos are 100% untouched!
        let ua_custom = LogoPattern {
            name: "ua-flag".into(),
            squares: [
                SquareSpec::Color((0x00, 0x57, 0xb7)),
                SquareSpec::Color((0x00, 0x57, 0xb7)),
                SquareSpec::Color((0x00, 0x57, 0xb7)),
                SquareSpec::Color((0x00, 0x57, 0xb7)),
                SquareSpec::Color((0x00, 0x57, 0xb7)),
                SquareSpec::Color((0x00, 0x57, 0xb7)),
                SquareSpec::Color((0xff, 0xd7, 0x00)),
                SquareSpec::Color((0xff, 0xd7, 0x00)),
                SquareSpec::Color((0xff, 0xd7, 0x00)),
            ],
            off_dark: false,
            glow: None,
            anim: LogoAnim::None,
            period_ms: 2400,
        };
        assert_eq!(
            sanitize_start_logo_for_draw(ink, accent, true, "all", "mono", &empty_states, Some(ua_custom.clone())),
            Some(ua_custom)
        );
        assert_eq!(
            sanitize_start_logo_for_draw(ink, accent, true, "all", "ua-dual", &empty_states, None),
            None
        );
        assert_eq!(
            sanitize_start_logo_for_draw(ink, accent, true, "all", "nfua", &empty_states, None),
            None
        );
        assert_eq!(
            sanitize_start_logo_for_draw(ink, accent, true, "all", "mono", &empty_states, None),
            None
        );
    }

    #[test]
    fn test_shot_png_exclusive_refuses_overwrite_symlink_and_non_png() {
        use std::os::unix::fs::symlink;
        let dir = env::temp_dir().join(format!("nfua-tb-shot-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(create_exclusive_png_file(&dir.join("bad.txt")).is_err());
        let ok = dir.join("shot.png");
        assert!(create_exclusive_png_file(&ok).is_ok());
        assert!(create_exclusive_png_file(&ok).is_err());
        let sym = dir.join("sym.png");
        symlink(&ok, &sym).unwrap();
        assert!(create_exclusive_png_file(&sym).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_p4_config_keys_region_fallback_and_middle_click() {
        let table = key_table();
        for key in [
            "start.logo_privacy",
            "start.logo_low_contrast",
            "start.logo_camera",
            "tasks.middle_click",
        ] {
            assert!(table.get(key).is_some(), "missing key in key_table: {key}");
        }
        assert_eq!(
            table.get("start.logo_low_contrast").unwrap().effective(Some(&json!("lift"))),
            json!("lift")
        );
        assert_eq!(
            table.get("start.logo_low_contrast").unwrap().effective(Some(&json!("as_is"))),
            json!("as_is")
        );
        assert_eq!(
            table.get("tasks.middle_click").unwrap().effective(Some(&json!("close"))),
            json!("close")
        );
        assert_eq!(
            table.get("tasks.middle_click").unwrap().effective(Some(&json!("none"))),
            json!("none")
        );

        // region.json fallback when taskbar config does not override clock.time / clock.week_start
        let empty = Map::new();
        let region: Map<String, Value> =
            serde_json::from_str(r#"{"clock": "12", "week_start": "sunday"}"#).unwrap();
        let cfg_reg = TaskbarConfig::from_raw_with_region(&empty, &region, 2160, 2.0);
        assert_eq!(cfg_reg.clock_time_fmt, "%I:%M %p");
        assert_eq!(cfg_reg.clock_week_start, 6);

        // explicit taskbar config overrides win over region.json
        let explicit: Map<String, Value> =
            serde_json::from_str(r#"{"clock": {"time": "%H:%M:%S", "week_start": 2}}"#).unwrap();
        let cfg_exp = TaskbarConfig::from_raw_with_region(&explicit, &region, 2160, 2.0);
        assert_eq!(cfg_exp.clock_time_fmt, "%H:%M:%S");
        assert_eq!(cfg_exp.clock_week_start, 2);

        // middle_click action resolution
        assert_eq!(resolve_middle_click_action("new", true), MiddleClickAction::LaunchNew);
        assert_eq!(resolve_middle_click_action("new", false), MiddleClickAction::LaunchNew);
        assert_eq!(resolve_middle_click_action("close", true), MiddleClickAction::CloseWindows);
        assert_eq!(resolve_middle_click_action("close", false), MiddleClickAction::None);
        assert_eq!(resolve_middle_click_action("none", true), MiddleClickAction::None);
    }

    #[test]
    fn test_start_logo_camera_toggle_and_low_contrast_modes() {
        let mut cam_states = HashSet::new();
        cam_states.insert("camera".to_string());
        let empty_custom = HashMap::new();

        // logo_camera = false suppresses camera in both effects-on and privacy-only modes
        let (st_off, _, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: true,
            logo_privacy: true,
            logo_camera: false,
            active_states: &cam_states,
            custom_states: &empty_custom,
            clock_layer: None,
            clock_ringing_layer: None,
            rule_pat: None,
            elapsed_ms: 0,
        });
        assert!(!st_off.contains("camera"));

        let (st_priv_off, _, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: false,
            logo_privacy: true,
            logo_camera: false,
            active_states: &cam_states,
            custom_states: &empty_custom,
            clock_layer: None,
            clock_ringing_layer: None,
            rule_pat: None,
            elapsed_ms: 0,
        });
        assert!(!st_priv_off.contains("camera"));

        // logo_camera = true enables camera in both modes
        let (st_on, _, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: true,
            logo_privacy: false,
            logo_camera: true,
            active_states: &cam_states,
            custom_states: &empty_custom,
            clock_layer: None,
            clock_ringing_layer: None,
            rule_pat: None,
            elapsed_ms: 0,
        });
        assert!(st_on.contains("camera"));

        let (st_priv_on, _, _) = compose_start_logo(StartLogoComposeInput {
            logo_effects: false,
            logo_privacy: true,
            logo_camera: true,
            active_states: &cam_states,
            custom_states: &empty_custom,
            clock_layer: None,
            clock_ringing_layer: None,
            rule_pat: None,
            elapsed_ms: 0,
        });
        assert!(st_priv_on.contains("camera"));

        // start.logo_low_contrast: dark blue bar matching esports blue (#0078d7)
        let bar_bg: Rgb = (0x00, 0x78, 0xd7);
        let ink: Rgb = (0xfc, 0xfc, 0xfc);
        let size_px = 48;
        let (m, sq, _gap) = logo_grid_geometry(size_px);
        let corner_x = 32 - size_px / 2 + m;
        let corner_y = 32 - size_px / 2 + m;
        let (cx, cy) = logo_cell_center(32, 32, size_px, 0);
        let empty = HashSet::new();

        // "outline": 1 px ink border at the sharp corner, original blue inside
        let mut s_out = ShmSurface::new_double_buffered_offscreen(64, 64);
        s_out.clear(bar_bg);
        draw_safe_start_logo(
            &mut s_out, 32, 32, size_px, ink, bar_bg, true, bar_bg, "outline", "all", "esports", &empty, None, None,
        );
        assert_eq!(read_surface_pixel(&s_out, corner_x, corner_y), ink);
        assert_eq!(read_surface_pixel(&s_out, corner_x + sq - 1, corner_y + sq - 1), ink);
        assert_eq!(read_surface_pixel(&s_out, cx, cy), (0x00, 0x78, 0xd7));

        // "lift": whole square lifted to >= 1.8 contrast against bar_bg
        let mut s_lift = ShmSurface::new_double_buffered_offscreen(64, 64);
        s_lift.clear(bar_bg);
        draw_safe_start_logo(
            &mut s_lift, 32, 32, size_px, ink, bar_bg, true, bar_bg, "lift", "all", "esports", &empty, None, None,
        );
        let lifted_px = read_surface_pixel(&s_lift, cx, cy);
        assert_ne!(lifted_px, bar_bg);
        assert!(theme::contrast_ratio_rgb(lifted_px, bar_bg) >= 1.8);

        // "as_is": untouched square color even when low contrast
        let mut s_raw = ShmSurface::new_double_buffered_offscreen(64, 64);
        s_raw.clear(bar_bg);
        draw_safe_start_logo(
            &mut s_raw, 32, 32, size_px, ink, bar_bg, true, bar_bg, "as_is", "all", "esports", &empty, None, None,
        );
        assert_eq!(read_surface_pixel(&s_raw, corner_x, corner_y), (0x00, 0x78, 0xd7));
        assert_eq!(read_surface_pixel(&s_raw, cx, cy), (0x00, 0x78, 0xd7));
    }

    #[test]
    fn clock_minute_timeout_sleeps_up_to_30s_or_minute_boundary() {
        assert_eq!(clock_minute_timeout_ms(0), 30_000);
        assert_eq!(clock_minute_timeout_ms(10), 30_000);
        assert_eq!(clock_minute_timeout_ms(30), 30_000);
        assert_eq!(clock_minute_timeout_ms(45), 15_000);
        assert_eq!(clock_minute_timeout_ms(59), 1_000);
    }

    #[test]
    fn battery_refresher_wakes_self_pipe_and_releases_in_flight() {
        let refresher = BatteryRefresher::new();
        assert!(refresher.wake_fd() >= 0);
        refresher.trigger(false, true);

        let mut pfd = libc::pollfd {
            fd: refresher.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 2_000) };
        assert_eq!(rc, 1, "background battery refresh must wake self-pipe");
        assert_ne!(pfd.revents & libc::POLLIN, 0);

        refresher.drain_wake();
        let res = refresher.take_result().expect("battery refresh result");
        assert!(res.power_profile.is_some());
        assert!(res.backlight_percent.is_some());

        // Pipe must now be quiet until triggered again.
        pfd.revents = 0;
        let rc2 = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert_eq!(rc2, 0);
    }

    #[test]
    fn remote_active_state_file_liveness_watch_and_sharp_red_start_indicator() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-taskbar-remote-active-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let state_file = dir.join("remote-active.json");

        // 1. Missing file -> None (classic Start button untouched)
        assert_eq!(read_remote_active_viewer(&state_file), None);

        // Attach event-driven FileWatcher (zero polling!)
        let mut watcher = FileWatcher::new(std::slice::from_ref(&state_file)).unwrap();
        assert!(watcher.drain_changes().is_empty());

        // 2. Dead PID (99999999) -> ignored (zero false stuck alert after kill -9!)
        let dead_json = r#"{"pid":99999999,"viewer":"Stale Viewer (1.2.3.4)","count":1}"#;
        fs::write(&state_file, dead_json).unwrap();
        assert!(watcher.drain_changes().contains(&state_file));
        assert_eq!(
            read_remote_active_viewer(&state_file),
            None,
            "Dead PID must be ignored so kill -9 never leaves a stuck alert"
        );

        // 3. Valid remote-active.json with live PID -> returns viewer & triggers inotify on atomic rename
        let live_pid = std::process::id();
        let live_json = format!(
            r#"{{"pid":{live_pid},"viewer":"Mobile 5G (1.2.3.4)","count":1}}"#
        );
        let tmp = dir.join(".remote-active.json.tmp");
        fs::write(&tmp, &live_json).unwrap();
        fs::rename(&tmp, &state_file).unwrap();
        assert!(watcher.drain_changes().contains(&state_file));
        let viewer = read_remote_active_viewer(&state_file);
        assert_eq!(viewer.as_deref(), Some("Mobile 5G (1.2.3.4)"));

        // Verify EN and UK localized Start tooltips (without touching phrases.rs)
        assert_eq!(
            format_remote_active_tooltip(viewer.as_deref().unwrap(), "en"),
            "Remote active: Mobile 5G (1.2.3.4)"
        );
        assert_eq!(
            format_remote_active_tooltip(viewer.as_deref().unwrap(), "uk"),
            "Віддалений доступ: Mobile 5G (1.2.3.4)"
        );

        // Verify Start button pixel rendering: crimson-red #EF4444 outer cells + gold #FFD700 center,
        // strict 90° sharp corners (all 4 corners of every square!), and 2 lpx red bottom bar across scales!
        let bar_bg: Rgb = (0x10, 0x10, 0x10);
        let ink: Rgb = (0xfc, 0xfc, 0xfc);
        for &(scale, hovered, expected_outer) in &[
            (1.0f32, false, REMOTE_ACTIVE_OUTER_RGB),
            (1.25f32, false, REMOTE_ACTIVE_OUTER_RGB),
            (1.5f32, true, REMOTE_ACTIVE_OUTER_HOVER_RGB),
            (2.0f32, false, REMOTE_ACTIVE_OUTER_RGB),
        ] {
            let sw = (48.0 * scale).round() as i32;
            let sh = (40.0 * scale).round() as i32;
            let logo_px = (18.0 * scale).round() as i32;
            let start_rect = [0, 0, sw, sh];
            let mut surf = ShmSurface::new_double_buffered_offscreen(sw as u32, sh as u32);
            surf.clear(bar_bg);
            draw_remote_active_start_button(
                &mut surf,
                start_rect,
                logo_px,
                scale,
                hovered,
                true,
                bar_bg,
                ink,
                "outline",
                start_rect,
                BarEdge::Bottom,
            );

            let cx = sw / 2;
            let cy = sh / 2;
            let (m, sq, gap) = logo_grid_geometry(logo_px);
            let x0 = cx - logo_px / 2;
            let y0 = cy - logo_px / 2;
            for r in 0..3 {
                for c in 0..3 {
                    let rx = x0 + m + c * (sq + gap);
                    let ry = y0 + m + r * (sq + gap);
                    let want = if r == 1 && c == 1 {
                        REMOTE_ACTIVE_CENTER_RGB
                    } else {
                        expected_outer
                    };
                    // Check ALL 4 corners of every square -> proves strict 90° sharp corners (rx=0)!
                    for (px, py) in [
                        (rx, ry),
                        (rx + sq - 1, ry),
                        (rx, ry + sq - 1),
                        (rx + sq - 1, ry + sq - 1),
                    ] {
                        assert_eq!(
                            read_surface_pixel(&surf, px, py),
                            want,
                            "scale={scale} cell=({r},{c}) corner=({px},{py}) must be exact 90° sharp pixel"
                        );
                    }
                }
            }

            // Verify crisp 2 lpx DPI-scaled red accent bar along bottom edge of Start button
            let bar_t = (2.0 * scale).round().max(2.0) as i32;
            assert_eq!(
                read_surface_pixel(&surf, sw / 2, sh - 1),
                expected_outer,
                "scale={scale} bottom row must show crimson accent bar"
            );
            assert_eq!(
                read_surface_pixel(&surf, sw / 2, sh - bar_t),
                expected_outer,
                "scale={scale} top row of accent bar (thickness={bar_t}) must match crimson"
            );
        }

        // 4. Removing file fires inotify and clears state back to None
        fs::remove_file(&state_file).unwrap();
        assert!(watcher.drain_changes().contains(&state_file));
        assert_eq!(read_remote_active_viewer(&state_file), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_taskbar_blur_refresh_coalesces_and_rate_limits_to_33ms() {
        let t0 = Instant::now();
        assert_eq!(
            drain_blur_refresh_due(false, true, Some(t0), t0 + Duration::from_millis(5), BLUR_REFRESH_MIN_INTERVAL),
            (false, None)
        );
        assert_eq!(
            drain_blur_refresh_due(true, true, None, t0, BLUR_REFRESH_MIN_INTERVAL),
            (true, None)
        );
        assert_eq!(
            drain_blur_refresh_due(true, true, Some(t0), t0 + Duration::from_millis(12), BLUR_REFRESH_MIN_INTERVAL),
            (false, Some(21))
        );
        assert_eq!(
            drain_blur_refresh_due(true, true, Some(t0), t0 + Duration::from_millis(33), BLUR_REFRESH_MIN_INTERVAL),
            (true, None)
        );
    }
}
