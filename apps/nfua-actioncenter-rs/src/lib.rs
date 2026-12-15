//! `nfua-actioncenter-rs`: 1:1 Drop-in Rust `org.freedesktop.Notifications` server,
//! interactive stacked toast popups, and right-edge `Win+A` Action Center panel.
//!
//! - Native `zbus` `org.freedesktop.Notifications` 1.2 + `io.github.nfuaos.ActionCenter1`
//!   D-Bus services (zero subprocesses), waking the X11 `poll(2)` loop via `pipe2`.
//! - Exact 1:1 `panel.py` + `toasts.py` + `look.py` Dark/Light/Accent layout at 200% HiDPI,
//!   hand-hinted Arial text, crisp vector icons + `IconLoader` app icons, clickable D-Bus
//!   action buttons (`Stop` / `Snooze 5 min` / `Restart` / `Open`), Focus Assist, Keep Awake,
//!   Volume + Per-App Mixer, Brightness slider, Quick Action tiles, and right-click menus.
//! - Zero-flicker MIT-SHM rendering, device-pixel X11 SHAPE rounded toast corners,
//!   `WheelCoalescer`, `CursorManager`, RAII `PanelGrab`, fail-closed `LockWatch`,
//!   and immediate SHM release + `trim_heap()` when hidden (`< 8 MB` idle RSS).

mod dbus;
mod icons;
mod look;
mod render;
mod store;
mod system;

use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::glass::{
    self, PopupGlassCache, WallpaperBlurReader, ATOM_FULLSCREEN_ACTIVE, ATOM_GLASS_BACKDROP_GEN,
    ATOM_WALLPAPER_BLUR_SEQ,
};
use nfua_common_rs::lockwatch;
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::monitor_scale;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN,
    XK_ESCAPE, XK_RETURN, XK_TAB, XK_UP,
};
const XK_BACKSPACE: u32 = 0xff08;
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Allow, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, EventMask, GrabMode,
    GrabStatus, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub use crate::dbus::read_image_file_bounded;
use crate::dbus::{DbusHandle, DbusToMain, IncomingNotification, MainToDbus, SharedQueue};
use crate::look::{panel_look, panel_rect_phys_styled, taskbar_geom_path, toast_look, toast_spots_phys};
#[cfg(test)]
use crate::render::render_panel;
use crate::render::{
    app_track, compute_panel_layout, compute_toast_layout, fmt_hhmm, render_panel_with_glass,
    render_toast, save_surface_png, shape_panel_window, shape_toast_window, PanelHit, PanelLayout,
    PanelRenderState, RowKind, SubPanel, ToastHit, ToastLayout, DEFAULT_PANEL_W, SL_H,
    SWIPE_DISMISS, SWIPE_START, TOAST_GAP, TOAST_MARGIN, TOAST_MAX_VISIBLE, TOAST_QUEUE_MAX,
    TOAST_WIDTH, WHEEL_STEP,
};
use crate::store::{now_unix, Entry, Store};
use crate::system::{
    activate_tile, bt_connect, bt_disconnect, bt_set_powered, make_initial_tile, media_command,
    read_brightness, read_bt_picker, read_media, read_mixer, read_tile, read_wifi_picker,
    refresh_all, set_app_mute, set_app_volume, set_brightness, set_default_sink, set_mute,
    set_volume, spawn_detached, tile_meta, tile_settings_cmd, wifi_connect, wifi_disconnect,
    wifi_set_powered, BtSnapshot, CaffeineInhibitor, DragThrottle, LoadSampler, MediaPlayer,
    MixerSnapshot, RefreshBundle, RoomGlance, SystemLoad, TileState, WifiSnapshot, DEFAULT_TILES,
    TILE_IDS,
};

const APP: &str = "nfua-actioncenter";
const ID: &str = "actioncenter";
const UNDO_MS: u64 = 8000;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Write end of the main loop's wake pipe (`-1` when no loop is running).
/// SIGTERM can be delivered to any thread (zbus, refresh); with an infinite
/// `poll` timeout the main thread would then sleep on, so the handler pokes
/// the pipe (`write(2)` is async-signal-safe) to wake it for a clean exit.
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SIGNAL_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = [1u8; 1];
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

/// Publishes the wake-pipe fd to the signal handler; disarms on every return
/// path (declared after `wake_w`, so it drops before the fd is closed).
struct SignalWakeGuard;

impl SignalWakeGuard {
    fn arm(fd: libc::c_int) -> Self {
        SIGNAL_WAKE_FD.store(fd, Ordering::SeqCst);
        SignalWakeGuard
    }
}

impl Drop for SignalWakeGuard {
    fn drop(&mut self) {
        SIGNAL_WAKE_FD.store(-1, Ordering::SeqCst);
    }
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

fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_AC_SERVER") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}.sock"))
            };
        }
    }
    ipc::socket_path(APP, false)
}

fn config_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_AC_CONFIG") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
        .join("config.json")
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "toast_ms",
        KeySpec::Int {
            default: 0,
            min: 1000,
            max: 60000,
            also: vec![0],
            clamp: false,
            help: "time a toast stays on screen in ms: 0 (= 5000) or 1000-60000".into(),
        },
    );
    t.insert(
        "keep_low_urgency",
        KeySpec::bool(true, "keep low-urgency notifications in the history"),
    );
    t.insert(
        "toasts_over_fullscreen",
        KeySpec::bool(false, "show toasts over a full-screen window"),
    );
    t.insert(
        "low_urgency_toasts",
        KeySpec::bool(false, "show toasts for low-urgency notifications"),
    );
    t.insert(
        "tray_icon",
        KeySpec::bool(false, "own tray icon (the taskbar button shows the count)"),
    );
    t.insert(
        "dnd",
        KeySpec::bool(false, "Focus assist / Do Not Disturb switch"),
    );
    t.insert(
        "panel_width",
        KeySpec::int(DEFAULT_PANEL_W as i64, 320, 640, "width of the panel in px (logical)"),
    );
    t.insert(
        "tile_columns",
        KeySpec::int(4, 3, 5, "quick action tiles per row"),
    );
    t.insert(
        "tile_height",
        KeySpec::int(58, 44, 84, "height of a quick action tile in px (logical)"),
    );
    t.insert(
        "accent_tiles",
        KeySpec::bool(true, "lit quick actions in the accent colour (off: a lighter grey)"),
    );
    t.insert(
        "toast_corner",
        KeySpec::word(
            "auto",
            &["auto", "bottom-right", "top-right", "bottom-left", "top-left"],
            "where toasts appear (auto: the corner nearest the taskbar's clock)",
        ),
    );
    t.insert(
        "retention_days",
        KeySpec::int(
            30,
            0,
            365,
            "auto-prune notifications older than this many days (0 = keep forever)",
        ),
    );
    t.insert(
        "tiles",
        KeySpec::Names {
            default: DEFAULT_TILES.iter().map(|s| (*s).to_string()).collect(),
            most: 32,
            max_len: 64,
            help: "pinned quick actions in order".into(),
        },
    );
    t.insert(
        "muted",
        KeySpec::Names {
            default: Vec::new(),
            most: 128,
            max_len: 200,
            help: "turned-off apps".into(),
        },
    );
    t.insert(
        "muted_apps",
        KeySpec::Names {
            default: Vec::new(),
            most: 128,
            max_len: 200,
            help: "apps with all notifications turned off".into(),
        },
    );
    t.insert(
        "quiet_apps",
        KeySpec::Names {
            default: Vec::new(),
            most: 128,
            max_len: 200,
            help: "apps delivered quietly (no pop-up toasts, kept in Action Center)".into(),
        },
    );
    t.insert(
        "quiet",
        KeySpec::Names {
            default: Vec::new(),
            most: 128,
            max_len: 200,
            help: "apps delivered quietly (history, no toast)".into(),
        },
    );
    t
}

fn rss_kb() -> u64 {
    let Ok(txt) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for ln in txt.lines() {
        if let Some(rest) = ln.strip_prefix("VmRSS:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
    }
    0
}

// ---------------------------------------------------------------------------
// RAII Panel Keyboard Grab Guard (compile-time leak-proof!)
// ---------------------------------------------------------------------------

struct PanelGrab<'a> {
    conn: &'a RustConnection,
    win: Window,
    kbd: bool,
    ptr: bool,
}

/// Re-check interval while both grabs are held: the server drops a grab without any event when the
/// panel window is briefly unmapped, e.g. when the window manager switches compositing.
const GRAB_VERIFY: Duration = Duration::from_millis(250);
/// Retry interval while another client still holds the pointer (the click that opened the panel).
const GRAB_RETRY: Duration = Duration::from_millis(15);
const GRAB_RETRY_KBD: Duration = Duration::from_millis(100);

impl<'a> PanelGrab<'a> {
    fn acquire(conn: &'a RustConnection, win: Window) -> Self {
        let mut g = Self {
            conn,
            win,
            kbd: false,
            ptr: false,
        };
        g.refresh();
        g
    }

    /// (Re-)take both grabs. Grabbing again while already holding them is a harmless no-op.
    fn refresh(&mut self) {
        self.kbd = self
            .conn
            .grab_keyboard(
                true,
                self.win,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        self.ptr = self
            .conn
            .grab_pointer(
                true,
                self.win,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        let _ = self.conn.flush();
    }

    fn next_check(&self) -> Duration {
        match (self.ptr, self.kbd) {
            (false, _) => GRAB_RETRY,
            (true, false) => GRAB_RETRY_KBD,
            (true, true) => GRAB_VERIFY,
        }
    }
}

impl Drop for PanelGrab<'_> {
    fn drop(&mut self) {
        // Unconditional: releasing a grab this client does not hold has no effect.
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self
            .conn
            .allow_events(Allow::ASYNC_BOTH, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

/// True when a button press lies outside the panel, all in physical pixels. `local` is the press
/// relative to the panel window, when the event was reported on that window.
fn press_is_outside_panel(
    (px, py, pw, ph): (i32, i32, u32, u32),
    (rx, ry): (i32, i32),
    local: Option<(i32, i32)>,
) -> bool {
    let (w, h) = (pw as i32, ph as i32);
    let outside = |x: i32, y: i32| x < 0 || y < 0 || x >= w || y >= h;
    outside(rx - px, ry - py) || local.is_some_and(|(x, y)| outside(x, y))
}

// ---------------------------------------------------------------------------
// Stacked Floating Toast Pool (up to 3 simultaneous rounded X11 popup windows)
// ---------------------------------------------------------------------------

struct ToastSlot {
    win: Window,
    gc: u32,
    surf: ShmSurface,
    visible: bool,
    entry: Option<Entry>,
    layout: Option<ToastLayout>,
    hover: Option<ToastHit>,
    pressed: Option<ToastHit>,
    ms: u64,
    sticky: bool,
    pinned: bool,
    menu_open: bool,
    expires_at: Option<Instant>,
    geom: (i32, i32, u32, u32),
    shaped_state: (u32, u32, bool),
}

impl ToastSlot {
    fn new(conn: &RustConnection, screen_num: usize) -> Result<Self, String> {
        let (win, gc) = create_popup_window(
            conn,
            screen_num,
            -2000,
            -2000,
            10,
            10,
            EventMask::EXPOSURE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::ENTER_WINDOW
                | EventMask::LEAVE_WINDOW,
        )
        .map_err(|e| format!("create toast window: {e}"))?;
        Ok(Self {
            win,
            gc,
            surf: ShmSurface::new(conn),
            visible: false,
            entry: None,
            layout: None,
            hover: None,
            pressed: None,
            ms: 5000,
            sticky: false,
            pinned: false,
            menu_open: false,
            expires_at: None,
            geom: (0, 0, 0, 0),
            shaped_state: (0, 0, false),
        })
    }

    fn hide(&mut self, conn: &RustConnection) {
        if self.visible {
            let _ = conn.unmap_window(self.win);
            let _ = conn.flush();
            self.visible = false;
        }
        self.entry = None;
        self.layout = None;
        self.hover = None;
        self.pressed = None;
        self.pinned = false;
        self.menu_open = false;
        self.expires_at = None;
        self.shaped_state = (0, 0, false);
        self.surf.release(conn);
    }

    fn restart_timer(&mut self) {
        if self.sticky || self.pinned || self.menu_open {
            self.expires_at = None;
        } else {
            self.expires_at = Some(Instant::now() + Duration::from_millis(self.ms));
        }
    }

    fn destroy(&mut self, conn: &RustConnection) {
        self.hide(conn);
        let _ = conn.destroy_window(self.win);
        let _ = conn.free_gc(self.gc);
    }
}

// ---------------------------------------------------------------------------
// App State & Helpers
// ---------------------------------------------------------------------------

fn parse_source_keys(val: Option<&Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return out;
    };
    for item in arr {
        if let Some(s) = item.as_str() {
            let k = s.trim();
            if !k.is_empty() && !out.iter().any(|(ek, _)| ek == k) {
                out.push((k.to_string(), k.to_string()));
            }
        } else if let Some(pair) = item.as_array() {
            if pair.len() == 2 {
                if let (Some(k), Some(n)) = (pair[0].as_str(), pair[1].as_str()) {
                    let k = k.trim();
                    let n = if n.trim().is_empty() { k } else { n.trim() };
                    if !k.is_empty() && !out.iter().any(|(ek, _)| ek == k) {
                        out.push((k.to_string(), n.to_string()));
                    }
                }
            }
        }
    }
    out
}

fn parse_string_list(val: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return out;
    };
    for item in arr {
        if let Some(s) = item.as_str() {
            let k = s.trim();
            if !k.is_empty() && !out.iter().any(|ek: &String| ek.eq_ignore_ascii_case(k)) {
                out.push(k.to_string());
            }
        }
    }
    out
}

/// Returns `true` if either `app` or `key` is present in `list` (case-insensitive).
pub fn is_app_in_list(list: &[String], app: &str, key: &str) -> bool {
    let a = app.trim().to_lowercase();
    let k = key.trim().to_lowercase();
    list.iter().any(|m| {
        let ml = m.trim().to_lowercase();
        (!a.is_empty() && ml == a) || (!k.is_empty() && ml == k)
    })
}

/// Returns `true` if either `app` or `key` is present in `muted_apps` (case-insensitive).
pub fn is_app_muted_in(muted_apps: &[String], app: &str, key: &str) -> bool {
    is_app_in_list(muted_apps, app, key)
}

fn remove_app_from_list(list: &mut Vec<String>, app: &str, key: &str) {
    let al = app.trim().to_lowercase();
    let kl = key.trim().to_lowercase();
    list.retain(|m| {
        let ml = m.trim().to_lowercase();
        (al.is_empty() || ml != al) && (kl.is_empty() || ml != kl)
    });
}

/// Add `<App>` to `quiet_apps` (no pop-ups, kept in Action Center) and remove it from `muted_apps`.
pub fn set_app_quiet(quiet_apps: &mut Vec<String>, muted_apps: &mut Vec<String>, app: &str, key: &str) {
    let a = app.trim();
    let k = key.trim();
    let target = if !a.is_empty() { a } else { k };
    if target.is_empty() {
        return;
    }
    remove_app_from_list(muted_apps, a, k);
    if !is_app_in_list(quiet_apps, a, k) {
        quiet_apps.push(target.to_string());
    }
}

/// Add `<App>` to `muted_apps` (all notifications off) and remove it from `quiet_apps`.
pub fn set_app_muted(quiet_apps: &mut Vec<String>, muted_apps: &mut Vec<String>, app: &str, key: &str) {
    let a = app.trim();
    let k = key.trim();
    let target = if !a.is_empty() { a } else { k };
    if target.is_empty() {
        return;
    }
    remove_app_from_list(quiet_apps, a, k);
    if !is_app_in_list(muted_apps, a, k) {
        muted_apps.push(target.to_string());
    }
}

/// Returns `true` iff a live toast should auto-dismiss at `now`.
/// Pinned, sticky, menu-open, or hovered toasts never auto-dismiss.
pub fn toast_should_auto_dismiss(
    pinned: bool,
    sticky: bool,
    menu_open: bool,
    hovered: bool,
    expires_at: Option<Instant>,
    now: Instant,
) -> bool {
    if pinned || sticky || menu_open || hovered {
        return false;
    }
    expires_at.is_some_and(|exp| now >= exp)
}

/// Toggle `<App>` in `muted_apps` (returns `true` if now muted, `false` if unmuted).
pub fn toggle_muted_app(muted_apps: &mut Vec<String>, app: &str, key: &str) -> bool {
    let a = app.trim();
    let k = key.trim();
    let target = if !a.is_empty() { a } else { k };
    if target.is_empty() {
        return false;
    }
    if is_app_muted_in(muted_apps, a, k) {
        remove_app_from_list(muted_apps, a, k);
        false
    } else {
        muted_apps.push(target.to_string());
        true
    }
}

fn parse_tile_order(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return DEFAULT_TILES.iter().map(|s| (*s).to_string()).collect();
    };
    let mut out = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            if TILE_IDS.contains(&s) && !out.iter().any(|x| x == s) {
                out.push(s.to_string());
            }
        }
    }
    if out.is_empty() {
        DEFAULT_TILES.iter().map(|s| (*s).to_string()).collect()
    } else {
        out
    }
}

fn keycode_to_char(conn: &RustConnection, keycode: u8, shift: bool) -> Option<char> {
    let reply = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 || reply.keysyms.is_empty() {
        return None;
    }
    let sym = if shift && per > 1 && reply.keysyms[1] != 0 {
        reply.keysyms[1]
    } else {
        reply.keysyms[0]
    };
    if (0x20..=0x7e).contains(&sym) {
        return char::from_u32(sym);
    }
    if (0x0100_0000..=0x0110_ffff).contains(&sym) {
        return char::from_u32(sym - 0x0100_0000);
    }
    None
}

fn active_window_fullscreen(conn: &RustConnection, root: Window) -> bool {
    let Some(a_act) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW").ok().and_then(|c| c.reply().ok()) else {
        return false;
    };
    let Some(a_state) = conn.intern_atom(false, b"_NET_WM_STATE").ok().and_then(|c| c.reply().ok()) else {
        return false;
    };
    let Some(a_fs) = conn
        .intern_atom(false, b"_NET_WM_STATE_FULLSCREEN")
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return false;
    };
    let Some(rep) = conn
        .get_property(false, root, a_act.atom, x11rb::protocol::xproto::AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return false;
    };
    let Some(win) = rep.value32().and_then(|mut it| it.next()) else {
        return false;
    };
    if win == 0 {
        return false;
    }
    let Some(srep) = conn
        .get_property(false, win, a_state.atom, x11rb::protocol::xproto::AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return false;
    };
    srep.value32().is_some_and(|mut it| it.any(|a| a == a_fs.atom))
}

/// `WheelCoalescer::dir_from_button` maps wheel-up (button 4) to `+1` and wheel-down
/// (button 5) to `-1`; a positive direction therefore means "up" (scroll toward older
/// notifications at the top, raise volume / brightness).
pub fn wheel_dir_is_up(dir: i32) -> bool {
    dir > 0
}

/// New panel scroll offset after one wheel notch (`up` scrolls toward the top).
pub fn wheel_scroll(scroll: i32, up: bool, max_scroll: i32) -> i32 {
    let step = if up { -WHEEL_STEP } else { WHEEL_STEP };
    (scroll.saturating_add(step)).clamp(0, max_scroll.max(0))
}

/// Whether the open panel should stay pinned to the newest (bottom) card when a new
/// notification arrives: true when the reader was already scrolled to the bottom.
pub fn follows_newest(scroll: i32, max_scroll: i32) -> bool {
    scroll >= max_scroll
}

/// Compute the scroll offset that keeps a group's `More` row at `anchor_sy` after expanding/collapsing.
pub fn scroll_for_more_anchor(lay: &PanelLayout, key: &str, anchor_sy: i32) -> Option<i32> {
    let row = lay.rows.iter().find(|r| {
        matches!(&r.kind, RowKind::More { key: k, .. } if k == key)
    })?;
    let pad = (lay.view_rect.h - lay.content_h).max(0);
    Some((lay.view_rect.y + pad + row.y - anchor_sy).clamp(0, lay.max_scroll))
}

/// Adjust `scroll` minimally so the selected notification card `uid` is fully visible inside `view_rect`.
pub fn scroll_to_reveal_card(lay: &PanelLayout, scroll: i32, uid: u64) -> i32 {
    let Some(row) = lay.rows.iter().find(|r| {
        matches!(&r.kind, RowKind::Card { entry, .. } if entry.uid == uid)
    }) else {
        return scroll;
    };
    let card_top = lay.list_top + row.y;
    let card_bot = card_top + row.h;
    let vr = lay.view_rect;
    if card_top < vr.y {
        (scroll - (vr.y - card_top)).clamp(0, lay.max_scroll)
    } else if card_bot > vr.bottom() {
        (scroll + (card_bot - vr.bottom())).clamp(0, lay.max_scroll)
    } else {
        scroll
    }
}

fn snooze_choices(now: f64) -> Vec<(&'static str, f64)> {
    let t = now as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    tm.tm_mday += 1;
    tm.tm_hour = 9;
    tm.tm_min = 0;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    let tomorrow = unsafe { libc::mktime(&mut tm) } as f64;
    vec![
        (i18n::tr("In 10 minutes"), now + 600.0),
        (i18n::tr("In 1 hour"), now + 3600.0),
        (i18n::tr("Tomorrow at 9:00"), tomorrow),
    ]
}

fn focus_choices(now: f64) -> Vec<(&'static str, f64)> {
    let t = now as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    if tm.tm_hour >= 8 {
        tm.tm_mday += 1;
    }
    tm.tm_hour = 8;
    tm.tm_min = 0;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    let morning = unsafe { libc::mktime(&mut tm) } as f64;
    vec![
        (i18n::tr("For 30 minutes"), now + 1800.0),
        (i18n::tr("For 1 hour"), now + 3600.0),
        (i18n::tr("For 2 hours"), now + 7200.0),
        (i18n::tr("Until 8:00"), morning),
    ]
}

/// Combined Do Not Disturb & Auto-Focus policy state.
///
/// Manual DND (`manual_dnd`) and Auto-Focus DND (`auto_focus_active`) are tracked
/// independently so exiting a game or creator app clears ONLY `auto_focus_active`
/// and never clobbers a user's pre-existing Manual DND state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FocusDndState {
    pub manual_dnd: bool,
    pub dnd_until: f64,
    pub auto_focus_active: bool,
    pub auto_focus_profile: String,
    pub inhibited: bool,
    pub holds: Vec<String>,
}

impl FocusDndState {
    pub fn is_dnd_active(&self) -> bool {
        self.manual_dnd || self.auto_focus_active || self.inhibited || !self.holds.is_empty()
    }

    pub fn tile_sub(&self) -> Option<String> {
        if self.manual_dnd && self.dnd_until > 0.0 {
            let until_word = if i18n::active_locale() == "en" {
                "until".to_string()
            } else {
                i18n::tr("Until 8:00")
                    .split("8:00")
                    .next()
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "until".to_string())
            };
            Some(format!("{until_word} {}", fmt_hhmm(self.dnd_until as i64)))
        } else if self.auto_focus_active && !self.manual_dnd {
            if self.auto_focus_profile.is_empty() {
                Some(i18n::tr("Focus Mode").into())
            } else {
                let mut ch = self.auto_focus_profile.chars();
                let titled = match ch.next() {
                    Some(c) => format!("{}{}", c.to_uppercase(), ch.as_str().to_lowercase()),
                    None => String::new(),
                };
                Some(format!("{} · {titled}", i18n::tr("Focus")))
            }
        } else if !self.manual_dnd && !self.holds.is_empty() {
            Some(format!("{} ({})", i18n::tr("On"), self.holds.join(", ")))
        } else {
            None
        }
    }

    pub fn set_manual_dnd(&mut self, on: bool, until: f64) {
        self.manual_dnd = on;
        self.dnd_until = if on { until } else { 0.0 };
    }

    pub fn toggle_manual_dnd(&mut self) -> bool {
        self.manual_dnd = !self.manual_dnd;
        self.dnd_until = 0.0;
        self.manual_dnd
    }

    /// Engage or clear Auto-Focus DND without ever touching `manual_dnd` or `dnd_until`.
    pub fn set_auto_focus(&mut self, on: bool, profile: &str) {
        self.auto_focus_active = on;
        if on {
            self.auto_focus_profile = profile.trim().chars().take(32).collect();
        } else {
            self.auto_focus_profile.clear();
        }
    }

    /// Expire timed manual DND if `now_u >= dnd_until`; returns `true` when cleared.
    pub fn expire_manual_timer(&mut self, now_u: f64) -> bool {
        if self.manual_dnd && self.dnd_until > 0.0 && now_u >= self.dnd_until {
            self.manual_dnd = false;
            self.dnd_until = 0.0;
            true
        } else {
            false
        }
    }

    /// Whether an incoming (or snoozed) notification should pop up a toast window.
    ///
    /// While Manual or Auto-Focus DND is active, non-critical notifications (`urgency < 2`)
    /// are suppressed from popping up (remaining in Action Center history), while `Critical`
    /// (`urgency >= 2`) alerts still get through even over fullscreen windows.
    #[allow(clippy::too_many_arguments)]
    pub fn should_show_toast(
        &self,
        urgency: u8,
        is_quiet: bool,
        low_toasts: bool,
        over_fs: bool,
        active_fs: bool,
        panel_open: bool,
        locked: bool,
    ) -> bool {
        if locked || panel_open {
            return false;
        }
        if urgency >= 2 {
            return true;
        }
        if self.is_dnd_active() || is_quiet {
            return false;
        }
        if urgency == 0 && !low_toasts {
            return false;
        }
        if !over_fs && active_fs {
            return false;
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Main Daemon Event Loop
// ---------------------------------------------------------------------------

fn run_daemon(show_immediately: bool) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();

    let sock = socket_path();
    let _lock = match InstanceLock::acquire_app(APP) {
        Ok(Some(l)) => l,
        Ok(None) => {
            if show_immediately {
                let _ = ipc::ask(&sock, "SHOW", Duration::from_secs(3));
            }
            return 0;
        }
        Err(e) => {
            eprintln!("{APP}: lock error: {e}");
            return 1;
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 connect failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root_win = screen.root;
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;

    // Wakeup pipe for native zbus D-Bus server thread
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        eprintln!("{APP}: pipe2 failed");
        return 1;
    }
    let wake_r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let wake_w = Arc::new(unsafe { OwnedFd::from_raw_fd(fds[1]) });
    let queue = Arc::new(SharedQueue::new(wake_w.as_raw_fd()));
    let _signal_wake = SignalWakeGuard::arm(wake_w.as_raw_fd());
    let stop_flag = Arc::new(AtomicBool::new(false));
    let lock_watch = {
        let wake_lw = Arc::clone(&wake_w);
        let lw_cfg = if env::var("NFUA_AC_NO_DBUS").as_deref() == Ok("1") {
            lockwatch::LockWatchConfig {
                system_bus_addr: None,
                session_bus_addr: None,
                session_path: None,
            }
        } else {
            lockwatch::LockWatchConfig::default()
        };
        lockwatch::LockWatchListener::spawn(lw_cfg, move |_ev| {
            let byte = [1u8; 1];
            unsafe {
                let _ = libc::write(wake_lw.as_raw_fd(), byte.as_ptr().cast(), 1);
            }
        })
    };

    let dbus_handle: Option<DbusHandle> = if env::var("NFUA_AC_NO_DBUS").as_deref() == Ok("1") {
        None
    } else {
        Some(dbus::spawn_dbus_thread(
            Arc::clone(&queue),
            Arc::clone(&stop_flag),
        ))
    };

    let base_scale = detect_scale_strict(Some(&conn), screen_num);
    let mut scale = base_scale;
    let scale_cell = std::cell::Cell::new(base_scale);
    let _ = conn.change_window_attributes(
        root_win,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    );
    let intern_atom = |name: &[u8]| -> u32 {
        conn.intern_atom(false, name)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |r| r.atom)
    };
    let atom_glass_gen = intern_atom(ATOM_GLASS_BACKDROP_GEN);
    let atom_blur_seq = intern_atom(ATOM_WALLPAPER_BLUR_SEQ);
    let atom_fs_active = intern_atom(ATOM_FULLSCREEN_ACTIVE);
    let mut fullscreen_active = glass::is_fullscreen_active(&conn, root_win);
    let mut blur_reader = WallpaperBlurReader::new();
    let mut active_locale = i18n::reload_active_locale();
    let phys_keys = PhysicalKeys::from_connection(&conn);
    let keys = key_table();
    let cfg_path = config_path();
    let raw_cfg = config::read(&cfg_path);
    let mut settings = keys.effective(&raw_cfg);

    let mut store = Store::new(None);
    store.load();
    let retention_days = settings
        .get("retention_days")
        .and_then(|v| v.as_u64())
        .unwrap_or(30) as u32;
    if store.prune_older_than(retention_days, now_unix()) > 0 {
        let _ = store.save();
    }
    if system::stub_dir().is_none() {
        let notifyrc = paths::xdg_base(XdgKind::Config).join("notifyrc");
        if notifyrc.is_file() {
            let _ = store::prune_notifyrc_file(&notifyrc);
        }
    }

    let mut seen_uid: u64 = raw_cfg
        .get("seen_uid")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let mut focus_dnd = FocusDndState {
        manual_dnd: settings
            .get("dnd")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        dnd_until: raw_cfg
            .get("dnd_until")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        ..Default::default()
    };
    let mut collapsed: bool = raw_cfg
        .get("collapsed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut tile_order: Vec<String> = parse_tile_order(settings.get("tiles"));
    let mut muted_list: Vec<(String, String)> = parse_source_keys(settings.get("muted"));
    let mut muted_apps: Vec<String> = parse_string_list(settings.get("muted_apps"));
    let mut quiet_list: Vec<(String, String)> = parse_source_keys(settings.get("quiet"));
    let mut quiet_apps: Vec<String> = parse_string_list(settings.get("quiet_apps"));

    let mut panel_w_logical = settings
        .get("panel_width")
        .and_then(|v| v.as_i64())
        .unwrap_or(DEFAULT_PANEL_W as i64) as i32;
    let mut tile_cols = settings
        .get("tile_columns")
        .and_then(|v| v.as_i64())
        .unwrap_or(4) as i32;
    let mut tile_h_logical = settings
        .get("tile_height")
        .and_then(|v| v.as_i64())
        .unwrap_or(58) as i32;
    let mut accent_tiles = settings
        .get("accent_tiles")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let mut toast_corner = settings
        .get("toast_corner")
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_string();

    let mut theme_cache = ThemeCache::new();
    let mut panel_glass = PopupGlassCache::new();
    let mut glass_coalescer = LiveGlassCoalescer::new(glass::current_config());
    let mut panel_card_surf: Option<ShmSurface> = None;

    let (init_px, init_py, mut panel_w_phys, mut panel_h_phys) = panel_rect_phys_styled(
        scr_w,
        scr_h,
        panel_w_logical,
        scale,
        theme_cache.ui_style().is_modern(),
    );

    let (panel_win, panel_gc) = match create_popup_window(
        &conn,
        screen_num,
        init_px as i16,
        init_py as i16,
        panel_w_phys as u16,
        panel_h_phys as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: create panel window: {e}");
            return 1;
        }
    };

    let mut toast_slots: Vec<ToastSlot> = Vec::with_capacity(TOAST_MAX_VISIBLE);
    for _ in 0..TOAST_MAX_VISIBLE {
        match ToastSlot::new(&conn, screen_num) {
            Ok(sl) => toast_slots.push(sl),
            Err(e) => {
                eprintln!("{APP}: {e}");
                return 1;
            }
        }
    }
    let mut toast_queue: VecDeque<Entry> = VecDeque::new();
    let mut toasts_shown_count: u64 = 0;
    let mut toasts_suppressed: u64 = 0;

    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => s,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{APP}: bind socket: {e}");
            return 1;
        }
    };

    let mut watcher = FileWatcher::new(&[
        theme::theme_file(),
        theme::fonts_file(),
        i18n::locale_file(),
        cfg_path.clone(),
        taskbar_geom_path(),
    ])
    .ok();

    let mut text_mode = match theme_cache.snapshot().font_smoothing {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    // Lazy-initialized on first paint so cold idle daemon RSS stays < 8 MB!
    let mut text_engine: Option<TextEngine> = None;
    let mut icon_loader = IconLoader::new();
    let mut cursors: Option<CursorManager> = None;
    let mut clipboard = ClipboardManager::new(&conn).ok();
    let mut wheel = WheelCoalescer::new();

    let mut panel_surf = ShmSurface::new(&conn);
    let mut panel_open = false;
    let mut panel_geom = (init_px, init_py, panel_w_phys, panel_h_phys);
    let mut panel_shaped_state: (u32, u32, i32) = (0, 0, 0);
    let mut grab_guard: Option<PanelGrab<'_>> = None;
    let mut grab_check_at = Instant::now();
    // Set once the buttons were seen up, so the click that opened the panel never closes it.
    let mut outside_armed = false;

    let mut caffeine = CaffeineInhibitor::new();
    let mut sampler = LoadSampler::new();
    let mut load = SystemLoad::default();
    let mut glance = RoomGlance::default();
    let mut volume: Option<(f32, bool)> = None;
    let mut brightness: Option<i32> = None;
    let mut mixer_open = false;
    let mut mixer = MixerSnapshot::default();
    let mut sub_panel = SubPanel::None;
    let mut wifi_snap = WifiSnapshot::default();
    let mut bt_snap = BtSnapshot::default();
    let mut media: Option<MediaPlayer> = None;

    let mut tiles: Vec<TileState> = tile_order
        .iter()
        .map(|id| make_initial_tile(id, focus_dnd.is_dnd_active(), focus_dnd.tile_sub()))
        .collect();

    struct RefreshReq {
        tile_order: Vec<String>,
        dnd_on: bool,
        dnd_sub: Option<String>,
        want_mixer: bool,
    }
    let (refresh_req_tx, refresh_req_rx) = std::sync::mpsc::channel::<RefreshReq>();
    let (refresh_res_tx, refresh_res_rx) = std::sync::mpsc::channel::<RefreshBundle>();
    {
        let wake_bg = Arc::clone(&wake_w);
        let _ = std::thread::Builder::new()
            .name("ac-refresh".into())
            .spawn(move || {
                let mut bg_sampler = LoadSampler::new();
                while let Ok(mut req) = refresh_req_rx.recv() {
                    while let Ok(newer) = refresh_req_rx.try_recv() {
                        req = newer;
                    }
                    let b = refresh_all(
                        &req.tile_order,
                        req.dnd_on,
                        req.dnd_sub,
                        &mut bg_sampler,
                        req.want_mixer,
                    );
                    if refresh_res_tx.send(b).is_err() {
                        break;
                    }
                    let byte = [1u8; 1];
                    unsafe {
                        let _ = libc::write(wake_bg.as_raw_fd(), byte.as_ptr().cast(), 1);
                    }
                }
            });
    }

    enum ActionReq {
        SetVolume(f32),
        SetMute(bool),
        SetBrightness(i32),
        SetAppVolume(i32, f32),
        SetAppMute(i32, bool),
        SetDefaultSink(String),
        ReadMixer,
        MediaRaise(String),
        MediaCmd { bus: String, what: &'static str },
        ReadWifiPicker,
        WifiPower(bool),
        WifiToggleAp { ssid: String, disconnect: bool },
        ReadBtPicker,
        BtPower(bool),
        BtToggleDev { addr: String, disconnect: bool },
        ActivateTile { tid: String, cur: Option<bool> },
    }
    enum ActionRes {
        Mixer(MixerSnapshot),
        Media(Option<MediaPlayer>),
        WifiPicker(WifiSnapshot),
        WifiAndTile {
            snap: WifiSnapshot,
            tile_id: &'static str,
            tile: TileState,
        },
        BtPicker(BtSnapshot),
        BtAndTile {
            snap: BtSnapshot,
            tile: TileState,
        },
        TileActivated {
            tid: String,
            tile: TileState,
            brightness: Option<i32>,
        },
    }
    let (action_req_tx, action_req_rx) = std::sync::mpsc::channel::<ActionReq>();
    let (action_res_tx, action_res_rx) = std::sync::mpsc::channel::<ActionRes>();
    {
        let wake_act = Arc::clone(&wake_w);
        let _ = std::thread::Builder::new()
            .name("ac-action".into())
            .spawn(move || {
                let mut pending: VecDeque<ActionReq> = VecDeque::new();
                while let Some(first) = pending.pop_front().or_else(|| action_req_rx.recv().ok()) {
                    while let Ok(more) = action_req_rx.try_recv() {
                        pending.push_back(more);
                    }
                    // Coalesce rapid slider updates without reordering non-slider actions.
                    let skip = match &first {
                        ActionReq::SetVolume(_) => pending.iter().any(|x| matches!(x, ActionReq::SetVolume(_))),
                        ActionReq::SetBrightness(_) => pending.iter().any(|x| matches!(x, ActionReq::SetBrightness(_))),
                        ActionReq::SetAppVolume(aid, _) => pending.iter().any(|x| matches!(x, ActionReq::SetAppVolume(id, _) if id == aid)),
                        _ => false,
                    };
                    if skip {
                        continue;
                    }
                    let res = match first {
                        ActionReq::SetVolume(v) => {
                            set_volume(v);
                            None
                        }
                        ActionReq::SetMute(on) => {
                            set_mute(on);
                            None
                        }
                        ActionReq::SetBrightness(pct) => {
                            let _ = set_brightness(pct);
                            None
                        }
                        ActionReq::SetAppVolume(aid, v) => {
                            set_app_volume(aid, v);
                            None
                        }
                        ActionReq::SetAppMute(aid, on) => {
                            set_app_mute(aid, on);
                            None
                        }
                        ActionReq::SetDefaultSink(name) => {
                            set_default_sink(&name);
                            None
                        }
                        ActionReq::ReadMixer => Some(ActionRes::Mixer(read_mixer())),
                        ActionReq::MediaRaise(bus) => {
                            let _ = media_command(&bus, "Raise");
                            None
                        }
                        ActionReq::MediaCmd { bus, what } => {
                            let _ = media_command(&bus, what);
                            if system::stub_dir().is_none() {
                                Some(ActionRes::Media(read_media()))
                            } else {
                                None
                            }
                        }
                        ActionReq::ReadWifiPicker => Some(ActionRes::WifiPicker(read_wifi_picker())),
                        ActionReq::WifiPower(on) => {
                            wifi_set_powered(on);
                            Some(ActionRes::WifiAndTile {
                                snap: read_wifi_picker(),
                                tile_id: "wifi",
                                tile: read_tile("wifi", false, None),
                            })
                        }
                        ActionReq::WifiToggleAp { ssid, disconnect } => {
                            if disconnect {
                                wifi_disconnect(&ssid);
                            } else {
                                wifi_connect(&ssid);
                            }
                            Some(ActionRes::WifiAndTile {
                                snap: read_wifi_picker(),
                                tile_id: "network",
                                tile: read_tile("network", false, None),
                            })
                        }
                        ActionReq::ReadBtPicker => Some(ActionRes::BtPicker(read_bt_picker())),
                        ActionReq::BtPower(on) => {
                            bt_set_powered(on);
                            Some(ActionRes::BtAndTile {
                                snap: read_bt_picker(),
                                tile: read_tile("bluetooth", false, None),
                            })
                        }
                        ActionReq::BtToggleDev { addr, disconnect } => {
                            if disconnect {
                                bt_disconnect(&addr);
                            } else {
                                bt_connect(&addr);
                            }
                            Some(ActionRes::BtAndTile {
                                snap: read_bt_picker(),
                                tile: read_tile("bluetooth", false, None),
                            })
                        }
                        ActionReq::ActivateTile { tid, cur } => {
                            activate_tile(&tid, cur).map(|tile| {
                                let bri = if tid == "brightness" {
                                    read_brightness()
                                } else {
                                    None
                                };
                                ActionRes::TileActivated {
                                    tid,
                                    tile,
                                    brightness: bri,
                                }
                            })
                        }
                    };
                    if let Some(r) = res {
                        if action_res_tx.send(r).is_err() {
                            break;
                        }
                        let byte = [1u8; 1];
                        unsafe {
                            let _ = libc::write(wake_act.as_raw_fd(), byte.as_ptr().cast(), 1);
                        }
                    }
                }
            });
    }

    let mut edit_tiles = false;
    let mut tile_order_dirty = false;
    let mut screen_off_armed_until: Option<Instant> = None;
    let mut pending_scroll_anchor: Option<(String, i32)> = None;
    let mut filter = String::new();
    let mut sel: Option<u64> = None;
    let mut open_groups: HashSet<String> = HashSet::new();
    let mut expanded: HashSet<u64> = HashSet::new();
    let mut hover: Option<PanelHit> = None;
    let mut pressed: Option<PanelHit> = None;
    let mut drag: Option<PanelHit> = None;
    let mut sb_drag: Option<i32> = None;
    let mut swipe: Option<(u64, i32, i32)> = None; // (uid, start_x_logical, dx_logical)
    let mut tile_drag: Option<(String, (i32, i32), bool)> = None;
    let mut scroll: i32 = 0;
    let mut layout = PanelLayout::default();

    let mut undo_close: Vec<Entry> = Vec::new();
    let mut undo_until: Option<Instant> = None;
    let mut save_due: Option<Instant> = None;
    let mut last_poll_open = Instant::now();
    let mut last_clock_min = render::now_hhmm();
    let mut vol_throttle = DragThrottle::new(40);
    let mut bri_throttle = DragThrottle::new(120);

    let mut open_ms: f64 = 0.0;
    let mut received_count: u64 = 0;
    let mut skipped_count: u64 = 0;
    let mut muted_hits: u64 = 0;
    let mut invoked_log: Vec<(u32, String)> = Vec::new();
    let mut closed_now_count: u64 = 0;

    let test_mode = env::var("NFUA_AC_TEST").as_deref() == Ok("1")
        || env::var("NFUA_COMMON_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

    // Helper closures for saving config fields & publishing D-Bus props
    let save_cfg_fields = |pairs: &[(&str, Value)]| {
        let mut obj = Map::new();
        for (k, v) in pairs {
            obj.insert((*k).to_string(), v.clone());
        }
        let _ = config::merge_write(&cfg_path, &obj, &[], true);
    };

    let dnd_active = |st: &FocusDndState| -> bool { st.is_dnd_active() };

    let dnd_sub = |st: &FocusDndState| -> Option<String> { st.tile_sub() };

    let publish_dbus = |store: &Store,
                        seen_uid: u64,
                        dnd_on: bool,
                        panel_open: bool,
                        dbus_handle: &Option<DbusHandle>| {
        if let Some(ref dh) = dbus_handle {
            let now = now_unix();
            let _ = dh.tx.send(MainToDbus::UpdateProps {
                unseen: store.unseen(seen_uid, now) as i32,
                total: store.visible_count(now) as i32,
                focus_assist: dnd_on,
                visible: panel_open,
            });
        }
    };

    let emit_action = |nid: u32, key: &str, dbus_handle: &Option<DbusHandle>, invoked_log: &mut Vec<(u32, String)>| {
        invoked_log.push((nid, key.to_string()));
        if invoked_log.len() > 40 {
            invoked_log.remove(0);
        }
        if let Some(ref dh) = dbus_handle {
            let _ = dh.tx.send(MainToDbus::EmitActionInvoked {
                nid,
                action_key: key.to_string(),
            });
        }
    };

    let emit_closed = |nid: u32, reason: u32, dbus_handle: &Option<DbusHandle>| {
        if let Some(ref dh) = dbus_handle {
            let _ = dh.tx.send(MainToDbus::EmitNotificationClosed { nid, reason });
        }
    };

    // Place & render all active toasts
    let place_and_render_toasts = |conn: &RustConnection,
                                   toast_slots: &mut [ToastSlot],
                                   toast_queue: &VecDeque<Entry>,
                                   store: &Store,
                                   text_engine: &mut Option<TextEngine>,
                                   icon_loader: &mut IconLoader,
                                   toast_corner: &str,
                                   theme_cache: &mut ThemeCache| {
        theme_cache.refresh();
        let scale = scale_cell.get();
        let th = theme_cache.snapshot().clone();
        let ui_style = theme_cache.ui_style();
        let modern = ui_style.is_modern();
        if text_engine.is_none() {
            if let Some(mut eng) = TextEngine::new(None) {
                let m = match th.font_smoothing {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                };
                eng.set_mode(m);
                *text_engine = Some(eng);
            }
        }
        let is_light = th.shell_mode == ThemeMode::Light;
        let tlook = toast_look(is_light, &th.accent);
        let tok = look::resolve_shell_modern_tokens(is_light, &th.accent);
        let tw_phys = ((TOAST_WIDTH as f32) * scale).round() as i32;

        let active_idxs: Vec<usize> = toast_slots
            .iter()
            .enumerate()
            .filter_map(|(i, sl)| sl.entry.as_ref().map(|_| i))
            .collect();
        if active_idxs.is_empty() {
            return;
        }
        let mut heights_phys = Vec::with_capacity(active_idxs.len());
        for &idx in &active_idxs {
            let sl = &mut toast_slots[idx];
            if sl.layout.is_none() {
                if let Some(ref e) = sl.entry {
                    sl.layout = Some(compute_toast_layout(e, text_engine, scale));
                }
            }
            let lh = sl.layout.as_ref().map(|l| l.height).unwrap_or(104);
            heights_phys.push(((lh as f32) * scale).round() as i32);
        }

        let spots = toast_spots_phys(
            scr_w,
            scr_h,
            scale,
            &heights_phys,
            tw_phys,
            TOAST_MARGIN,
            TOAST_GAP,
            toast_corner,
        );

        let last_pos = active_idxs.len().saturating_sub(1);
        for (pos, &idx) in active_idxs.iter().enumerate() {
            let sl = &mut toast_slots[idx];
            let Some(ref entry) = sl.entry else { continue };
            let Some(ref tlay) = sl.layout else { continue };
            let (tx, ty) = spots[pos];
            let th_phys = heights_phys[pos] as u32;
            let tw_u = tw_phys as u32;
            let more_q = if pos == last_pos { toast_queue.len() } else { 0 };

            sl.surf.ensure_size(conn, tw_u, th_phys);
            render_toast(
                &mut sl.surf,
                store,
                entry,
                tlay,
                more_q,
                sl.pinned,
                &sl.hover,
                text_engine,
                icon_loader,
                &tlook,
                &tok,
                ui_style,
                scale,
            );
            let _ = conn.configure_window(
                sl.win,
                &ConfigureWindowAux::new()
                    .x(tx)
                    .y(ty)
                    .width(tw_u)
                    .height(th_phys)
                    .stack_mode(StackMode::ABOVE),
            );
            sl.geom = (tx, ty, tw_u, th_phys);
            if sl.shaped_state != (tw_u, th_phys, modern) {
                shape_toast_window(conn, sl.win, tw_phys, th_phys as i32, scale, modern);
                sl.shaped_state = (tw_u, th_phys, modern);
            }
            if !sl.visible {
                let _ = conn.map_window(sl.win);
                sl.visible = true;
            }
            let _ = sl.surf.present(conn, sl.win, sl.gc, depth);
        }
        let _ = conn.flush();
    };

    let hide_all_toasts = |conn: &RustConnection,
                           toast_slots: &mut [ToastSlot],
                           toast_queue: &mut VecDeque<Entry>,
                           panel_open: bool,
                           icon_loader: &mut IconLoader| {
        toast_queue.clear();
        for sl in toast_slots.iter_mut() {
            sl.hide(conn);
        }
        if !panel_open {
            icon_loader.clear();
        }
        shm_surface::trim_heap();
    };

    let hide_non_critical_toasts = |conn: &RustConnection,
                                    toast_slots: &mut [ToastSlot],
                                    toast_queue: &mut VecDeque<Entry>,
                                    panel_open: bool,
                                    icon_loader: &mut IconLoader| {
        toast_queue.retain(|e| e.urgency >= 2);
        for sl in toast_slots.iter_mut() {
            if sl.entry.as_ref().is_some_and(|e| e.urgency < 2) {
                sl.hide(conn);
            }
        }
        if !panel_open && toast_slots.iter().all(|sl| !sl.visible) {
            icon_loader.clear();
        }
        shm_surface::trim_heap();
    };

    let fill_toast_slots = |conn: &RustConnection,
                            toast_slots: &mut [ToastSlot],
                            toast_queue: &mut VecDeque<Entry>,
                            store: &Store,
                            settings: &Map<String, Value>,
                            text_engine: &mut Option<TextEngine>,
                            icon_loader: &mut IconLoader,
                            toast_corner: &str,
                            theme_cache: &mut ThemeCache,
                            toasts_shown_count: &mut u64| {
        let cfg_ms = settings
            .get("toast_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let default_ms = if cfg_ms >= 1000 { cfg_ms } else { 5000 };
        while let Some(e) = toast_queue.front() {
            let Some(free_idx) = toast_slots.iter().position(|sl| sl.entry.is_none()) else {
                break;
            };
            let _ = e;
            let entry = toast_queue.pop_front().unwrap();
            let sticky = entry.urgency >= 2 || entry.resident;
            let sl = &mut toast_slots[free_idx];
            sl.entry = Some(entry);
            sl.layout = None; // computed inside place_and_render_toasts after lazy TextEngine init
            sl.hover = None;
            sl.pressed = None;
            sl.ms = default_ms;
            sl.sticky = sticky;
            sl.pinned = false;
            sl.menu_open = false;
            sl.restart_timer();
            *toasts_shown_count += 1;
        }
        place_and_render_toasts(
            conn,
            toast_slots,
            toast_queue,
            store,
            text_engine,
            icon_loader,
            toast_corner,
            theme_cache,
        );
    };

    let remove_toast_uid = |uid: u64,
                            conn: &RustConnection,
                            toast_slots: &mut [ToastSlot],
                            toast_queue: &mut VecDeque<Entry>,
                            store: &Store,
                            settings: &Map<String, Value>,
                            text_engine: &mut Option<TextEngine>,
                            icon_loader: &mut IconLoader,
                            toast_corner: &str,
                            theme_cache: &mut ThemeCache,
                            panel_open: bool,
                            toasts_shown_count: &mut u64| {
        let mut changed = false;
        for sl in toast_slots.iter_mut() {
            if sl.entry.as_ref().is_some_and(|e| e.uid == uid) {
                sl.hide(conn);
                changed = true;
            }
        }
        toast_queue.retain(|e| e.uid != uid);
        if changed {
            fill_toast_slots(
                conn,
                toast_slots,
                toast_queue,
                store,
                settings,
                text_engine,
                icon_loader,
                toast_corner,
                theme_cache,
                toasts_shown_count,
            );
            if !panel_open && toast_slots.iter().all(|sl| !sl.visible) {
                icon_loader.clear();
                shm_surface::trim_heap();
            }
        }
    };

    let hide_panel = |conn: &RustConnection,
                      panel_surf: &mut ShmSurface,
                      grab_guard: &mut Option<PanelGrab<'_>>,
                      panel_open: &mut bool,
                      edit_tiles: &mut bool,
                      toast_slots: &[ToastSlot],
                      icon_loader: &mut IconLoader| {
        grab_guard.take();
        *edit_tiles = false;
        if *panel_open {
            let _ = conn.unmap_window(panel_win);
            let _ = conn.flush();
            *panel_open = false;
        }
        panel_surf.release(conn);
        if toast_slots.iter().all(|sl| !sl.visible) {
            icon_loader.clear();
        }
        shm_surface::trim_heap();
    };

    let refresh_panel_data = |tile_order: &[String],
                              tiles: &mut Vec<TileState>,
                              dnd_on: bool,
                              dnd_sub_s: Option<String>,
                              sampler: &mut LoadSampler,
                              volume: &mut Option<(f32, bool)>,
                              brightness: &mut Option<i32>,
                              load: &mut SystemLoad,
                              glance: &mut RoomGlance,
                              media: &mut Option<MediaPlayer>,
                              mixer_open: bool,
                              mixer: &mut MixerSnapshot| {
        let b = refresh_all(tile_order, dnd_on, dnd_sub_s, sampler, mixer_open);
        *tiles = tile_order
            .iter()
            .map(|id| {
                b.tiles
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| make_initial_tile(id, dnd_on, None))
            })
            .collect();
        *volume = b.volume;
        *brightness = b.brightness;
        *load = b.load;
        *glance = b.glance;
        *media = b.media;
        if let Some(m) = b.mixer {
            *mixer = m;
        }
    };

    // Undo expire helper
    let expire_undo = |store: &mut Store,
                       undo_close: &mut Vec<Entry>,
                       undo_until: &mut Option<Instant>,
                       dbus_handle: &Option<DbusHandle>| {
        *undo_until = None;
        for e in undo_close.drain(..) {
            if e.nid != 0 {
                emit_closed(e.nid, 2, dbus_handle);
            }
        }
        store.purge_trash();
    };

    let handle_trashed = |gone: Vec<Entry>,
                          store: &mut Store,
                          undo_close: &mut Vec<Entry>,
                          undo_until: &mut Option<Instant>,
                          dbus_handle: &Option<DbusHandle>,
                          closed_now_count: &mut u64| {
        let mut normal = Vec::new();
        for e in gone {
            if e.urgency >= 2 {
                if e.nid != 0 {
                    emit_closed(e.nid, 2, dbus_handle);
                }
                store.trash.retain(|t| t.uid != e.uid);
                *closed_now_count += 1;
            } else {
                normal.push(e);
            }
        }
        *undo_close = normal;
        if !store.trash.is_empty() {
            *undo_until = Some(Instant::now() + Duration::from_millis(UNDO_MS));
        } else {
            *undo_until = None;
        }
    };

    let open_toast_menu = |idx: usize,
                           ent: &Entry,
                           gx: i32,
                           gy: i32,
                           conn: &RustConnection,
                           toast_slots: &mut [ToastSlot],
                           toast_queue: &mut VecDeque<Entry>,
                           store: &mut Store,
                           settings: &Map<String, Value>,
                           text_engine: &mut Option<TextEngine>,
                           icon_loader: &mut IconLoader,
                           toast_corner: &str,
                           theme_cache: &mut ThemeCache,
                           panel_open: bool,
                           toasts_shown_count: &mut u64,
                           quiet_apps: &mut Vec<String>,
                           muted_apps: &mut Vec<String>,
                           muted_list: &mut Vec<(String, String)>,
                           quiet_list: &mut Vec<(String, String)>,
                           undo_close: &mut Vec<Entry>,
                           undo_until: &mut Option<Instant>,
                           dbus_handle: &Option<DbusHandle>,
                           closed_now_count: &mut u64,
                           save_due: &mut Option<Instant>| {
        toast_slots[idx].menu_open = true;
        toast_slots[idx].expires_at = None;
        let is_pinned = toast_slots[idx].pinned;
        let pin_label = if is_pinned {
            i18n::tr("Unpin")
        } else {
            i18n::tr("Pin on screen")
        };
        let loc_en = i18n::active_locale() == "en";
        let quiet_lbl = if loc_en {
            format!("Quiet \"{}\" (no pop-ups)", ent.app)
        } else {
            format!("{} — \"{}\"", i18n::tr("Quiet (no pop-ups)"), ent.app)
        };
        let mute_lbl = if loc_en {
            format!("Turn off all notifications for \"{}\"", ent.app)
        } else {
            format!(
                "{} ({}) — \"{}\"",
                i18n::tr("Turn off"),
                i18n::tr("Notifications"),
                ent.app
            )
        };
        let items = vec![
            MenuItem::action("pin", pin_label),
            MenuItem::Separator,
            MenuItem::action("quiet", quiet_lbl),
            MenuItem::action("mute", mute_lbl),
            MenuItem::Separator,
            MenuItem::action("notif_settings", i18n::tr("Notification settings…")),
        ];
        theme_cache.refresh();
        let is_light = theme_cache.snapshot().shell_mode == ThemeMode::Light;
        let choice = if let Some(ref mut eng) = text_engine {
            show_context_menu_with_expose(
                conn,
                screen_num,
                eng,
                icon_loader,
                &items,
                gx,
                gy,
                scale_cell.get(),
                None,
                Some(is_light),
                None,
            )
        } else {
            None
        };
        toast_slots[idx].menu_open = false;
        match choice.as_deref() {
            Some("pin") => {
                toast_slots[idx].pinned = !toast_slots[idx].pinned;
                toast_slots[idx].restart_timer();
                place_and_render_toasts(
                    conn,
                    toast_slots,
                    toast_queue,
                    store,
                    text_engine,
                    icon_loader,
                    toast_corner,
                    theme_cache,
                );
            }
            Some("quiet") => {
                set_app_quiet(quiet_apps, muted_apps, &ent.app, &ent.key);
                let kl = ent.key.to_lowercase();
                muted_list.retain(|(k, _)| k.to_lowercase() != kl);
                save_cfg_fields(&[
                    ("quiet_apps", json!(quiet_apps)),
                    ("muted_apps", json!(muted_apps)),
                ]);
                remove_toast_uid(
                    ent.uid,
                    conn,
                    toast_slots,
                    toast_queue,
                    store,
                    settings,
                    text_engine,
                    icon_loader,
                    toast_corner,
                    theme_cache,
                    panel_open,
                    toasts_shown_count,
                );
            }
            Some("mute") => {
                set_app_muted(quiet_apps, muted_apps, &ent.app, &ent.key);
                let kl = ent.key.to_lowercase();
                quiet_list.retain(|(k, _)| k.to_lowercase() != kl);
                save_cfg_fields(&[
                    ("quiet_apps", json!(quiet_apps)),
                    ("muted_apps", json!(muted_apps)),
                ]);
                expire_undo(store, undo_close, undo_until, dbus_handle);
                let gone = store.remove_group(&ent.key, true);
                handle_trashed(
                    gone,
                    store,
                    undo_close,
                    undo_until,
                    dbus_handle,
                    closed_now_count,
                );
                *save_due = Some(Instant::now() + Duration::from_millis(400));
                remove_toast_uid(
                    ent.uid,
                    conn,
                    toast_slots,
                    toast_queue,
                    store,
                    settings,
                    text_engine,
                    icon_loader,
                    toast_corner,
                    theme_cache,
                    panel_open,
                    toasts_shown_count,
                );
            }
            Some("notif_settings") => {
                spawn_detached("nfua-settings", &["notifications"]);
                toast_slots[idx].restart_timer();
            }
            _ => {
                toast_slots[idx].restart_timer();
            }
        }
    };

    let hidden_tile_count = |tile_order: &[String]| -> usize {
        TILE_IDS
            .iter()
            .filter(|id| !tile_order.iter().any(|x| x == **id) && system::tile_present(id))
            .count()
    };

    // Macro to repaint the open panel atomically with zero flicker
    macro_rules! repaint_panel_now {
        () => {{
            theme_cache.refresh();
            let th = theme_cache.snapshot().clone();
            let ui_style = theme_cache.ui_style();
            let now = now_unix();
            let dnd_on = dnd_active(&focus_dnd);
            let sub = dnd_sub(&focus_dnd);
            if let Some(tl) = tiles.iter_mut().find(|t| t.id == "dnd") {
                tl.on = Some(dnd_on);
                tl.sub = sub;
            }
            let pw_logical = ((panel_w_phys as f32) / scale).round() as i32;
            let ph_logical = ((panel_h_phys as f32) / scale).round() as i32;
            let state = PanelRenderState {
                width: pw_logical,
                height: ph_logical,
                ui_style,
                tile_cols,
                tile_h: tile_h_logical,
                accent_tiles,
                collapsed,
                edit_tiles,
                awake: caffeine.active,
                awake_until: caffeine.until,
                auto_focus_active: focus_dnd.auto_focus_active,
                load: &load,
                glance: &glance,
                volume,
                brightness,
                mixer_open,
                mixer: &mixer,
                sub_panel,
                wifi: &wifi_snap,
                bt: &bt_snap,
                media: media.as_ref(),
                tiles: &tiles,
                hidden_tile_count: hidden_tile_count(&tile_order),
                filter: &filter,
                undo_n: store.trash.len(),
                sel,
                open_groups: &open_groups,
                expanded: &expanded,
                hover: &hover,
                pressed: &pressed,
                drag: &drag,
                sb_drag: sb_drag.is_some(),
                swipe: swipe.map(|(u, _, dx)| (u, dx)),
                drag_tile_id: tile_drag
                    .as_ref()
                    .and_then(|(id, _, active)| if *active { Some(id.as_str()) } else { None }),
                screen_off_armed: screen_off_armed_until.is_some_and(|t| Instant::now() < t),
                scroll,
                now,
            };
            if text_engine.is_none() {
                if let Some(mut eng) = TextEngine::new(None) {
                    eng.set_mode(text_mode);
                    text_engine = Some(eng);
                }
            }
            layout = compute_panel_layout(&store, &state, &mut text_engine, scale);
            if let Some((anchor_key, anchor_sy)) = pending_scroll_anchor.take() {
                if let Some(anchored) = scroll_for_more_anchor(&layout, &anchor_key, anchor_sy) {
                    scroll = anchored;
                    let anchored_state = PanelRenderState { scroll, ..state.clone() };
                    layout = compute_panel_layout(&store, &anchored_state, &mut text_engine, scale);
                }
            }
            VScrollbar::clamp_to_optional(&mut scroll, layout.scrollbar.as_ref());
            scroll = scroll.clamp(0, layout.max_scroll);
            let state2 = PanelRenderState { scroll, ..state };
            let is_light = th.shell_mode == ThemeMode::Light;
            let plook = panel_look(is_light, &th.accent);
            let tok = look::resolve_shell_modern_tokens(is_light, &th.accent);
            let use_glass_composite = panel_glass.is_active()
                && panel_glass.card_size() == (panel_w_phys, panel_h_phys);
            let (win_w_phys, win_h_phys) = if use_glass_composite {
                panel_glass.window_size()
            } else {
                (panel_w_phys, panel_h_phys)
            };
            panel_surf.ensure_size(&conn, win_w_phys, win_h_phys);
            if use_glass_composite {
                let need_new = panel_card_surf
                    .as_ref()
                    .is_none_or(|s| s.width() != panel_w_phys || s.height() != panel_h_phys);
                if need_new {
                    panel_card_surf = Some(ShmSurface::new_offscreen(panel_w_phys, panel_h_phys));
                }
                let card_s = panel_card_surf.as_mut().unwrap();
                render_panel_with_glass(
                    card_s,
                    &store,
                    &state2,
                    &layout,
                    &mut text_engine,
                    &mut icon_loader,
                    &plook,
                    &tok,
                    scale,
                    Some(&panel_glass),
                );
                panel_glass.composite_card_into(card_s, &mut panel_surf);
            } else {
                render_panel_with_glass(
                    &mut panel_surf,
                    &store,
                    &state2,
                    &layout,
                    &mut text_engine,
                    &mut icon_loader,
                    &plook,
                    &tok,
                    scale,
                    None,
                );
            }
            let target_r = if use_glass_composite {
                0
            } else if ui_style.is_modern() {
                ModernTokens::radius_px(tok.r_window, panel_w_phys as i32, panel_h_phys as i32, scale)
            } else {
                0
            };
            let want_shape = (win_w_phys, win_h_phys, target_r);
            if panel_shaped_state != want_shape && (target_r > 0 || panel_shaped_state.2 > 0) {
                shape_panel_window(&conn, panel_win, win_w_phys as i32, win_h_phys as i32, target_r);
                panel_shaped_state = want_shape;
            }
            let _ = panel_surf.present(&conn, panel_win, panel_gc, depth);
            let _ = conn.flush();
        }};
    }

    macro_rules! open_panel_now {
        () => {{
            if !lock_watch.is_locked_hint() && !lockwatch::is_session_locked() {
                let t0 = Instant::now();
                hide_all_toasts(&conn, &mut toast_slots, &mut toast_queue, true, &mut icon_loader);
                theme_cache.refresh();
                let new_mode = match theme_cache.snapshot().font_smoothing {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                };
                if new_mode != text_mode {
                    text_mode = new_mode;
                    if let Some(ref mut eng) = text_engine {
                        eng.set_mode(new_mode);
                    }
                }
                // Per-monitor DPI: resolve exact native scale of the monitor Action Center opens on.
                let anchor = monitor_scale::query_pointer_root(&conn, screen_num)
                    .unwrap_or((scr_w - 1, scr_h - 1));
                let next_scale =
                    monitor_scale::resolve_surface_scale(&conn, screen_num, anchor, base_scale);
                if (next_scale - scale).abs() > 0.001 {
                    scale = next_scale;
                    scale_cell.set(scale);
                    if let Some(ref mut cm) = cursors {
                        cm.release(&conn);
                        *cm = CursorManager::new(&conn, screen_num, scale);
                    }
                }
                let (px, py, pw, ph) = panel_rect_phys_styled(
                    scr_w,
                    scr_h,
                    panel_w_logical,
                    scale,
                    theme_cache.ui_style().is_modern(),
                );
                panel_w_phys = pw;
                panel_h_phys = ph;
                panel_geom = (px, py, pw, ph);

                let dnd_on = dnd_active(&focus_dnd);
                let sub = dnd_sub(&focus_dnd);
                // Keep cached state for instant (<5 ms) first paint; update in-memory DND tile immediately
                // and run blocking HA/network/tile refresh on the background worker thread!
                for t in &mut tiles {
                    if t.id == "dnd" {
                        t.on = Some(dnd_on);
                        t.sub = sub.clone();
                    }
                }
                let _ = refresh_req_tx.send(RefreshReq {
                    tile_order: tile_order.clone(),
                    dnd_on,
                    dnd_sub: sub,
                    want_mixer: mixer_open,
                });
                hover = None;
                pressed = None;
                drag = None;
                sb_drag = None;
                swipe = None;
                tile_drag = None;
                screen_off_armed_until = None;
                pending_scroll_anchor = None;
                sub_panel = SubPanel::None;
                filter.clear();
                sel = None;
                open_groups.clear();
                scroll = i32::MAX; // open at newest (bottom)
                let ret_days = settings
                    .get("retention_days")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(30) as u32;
                if store.prune_older_than(ret_days, now_unix()) > 0 {
                    save_due = Some(Instant::now() + Duration::from_millis(400));
                }

                if let Some(last) = store.entries.last() {
                    if last.uid != seen_uid {
                        seen_uid = last.uid;
                        save_cfg_fields(&[("seen_uid", json!(seen_uid))]);
                    }
                }

                let (wx, wy, ww, wh) = if !panel_open {
                    let gcfg = glass::current_config();
                    glass_coalescer.sync_config(gcfg);
                    glass_coalescer.mark_refreshed_now(Instant::now());
                    let g_light = theme_cache.snapshot().shell_mode == ThemeMode::Light;
                    let g_modern = theme_cache.ui_style().is_modern();
                    let g_r = glass::popup_corner_radius(g_modern, pw as i32, ph as i32, scale);
                    match panel_glass.capture_card_with_pad(
                        &conn,
                        screen_num,
                        px,
                        py,
                        pw,
                        ph,
                        g_modern,
                        g_r,
                        scale,
                        g_light,
                        gcfg,
                    ) {
                        Some(pr) => (pr.win_x, pr.win_y, pr.win_w, pr.win_h),
                        None => (px, py, pw, ph),
                    }
                } else if panel_glass.is_active() && panel_glass.card_size() == (pw, ph) {
                    let (gox, goy) = panel_glass.card_offset();
                    let (ww, wh) = panel_glass.window_size();
                    (px - gox, py - goy, ww, wh)
                } else {
                    panel_glass.clear();
                    (px, py, pw, ph)
                };
                let _ = conn.configure_window(
                    panel_win,
                    &ConfigureWindowAux::new()
                        .x(wx)
                        .y(wy)
                        .width(ww)
                        .height(wh)
                        .stack_mode(StackMode::ABOVE),
                );
                repaint_panel_now!();
                if !panel_open {
                    let _ = conn.map_window(panel_win);
                    panel_open = true;
                }
                let _ = panel_surf.present(&conn, panel_win, panel_gc, depth);
                let _ = conn.sync();
                grab_guard.take();
                let g = PanelGrab::acquire(&conn, panel_win);
                outside_armed = g.ptr;
                grab_check_at = Instant::now() + g.next_check();
                grab_guard = Some(g);
                open_ms = t0.elapsed().as_secs_f64() * 1000.0;
                last_poll_open = Instant::now();
                publish_dbus(
                    &store,
                    seen_uid,
                    dnd_active(&focus_dnd),
                    panel_open,
                    &dbus_handle,
                );
            }
        }};
    }

    if show_immediately {
        open_panel_now!();
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.listener_fd();
    let wfd = wake_r.as_raw_fd();
    let ifd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        let mut need_panel_repaint = false;
        if !panel_open && panel_glass.is_active() {
            glass_coalescer.reset_on_hide();
            panel_glass.clear();
            panel_card_surf = None;
        }

        // 0. Lock screen / sleep fail-closed: close panel, drop X11 grabs, and hide toasts immediately
        let session_locked_now = lock_watch.is_locked_hint() || lockwatch::is_session_locked();
        if (panel_open || toast_slots.iter().any(|s| s.visible) || grab_guard.is_some())
            && session_locked_now
        {
            hide_panel(
                &conn,
                &mut panel_surf,
                &mut grab_guard,
                &mut panel_open,
                &mut edit_tiles,
                &toast_slots,
                &mut icon_loader,
            );
            hide_all_toasts(&conn, &mut toast_slots, &mut toast_queue, false, &mut icon_loader);
            publish_dbus(
                &store,
                seen_uid,
                dnd_active(&focus_dnd),
                false,
                &dbus_handle,
            );
        }

        // 1. Drain D-Bus events & background refresh results
        let mut drain_buf = [0u8; 64];
        unsafe {
            while libc::read(wfd, drain_buf.as_mut_ptr().cast(), drain_buf.len()) > 0 {}
        }
        let mut latest_bundle: Option<RefreshBundle> = None;
        while let Ok(b) = refresh_res_rx.try_recv() {
            latest_bundle = Some(b);
        }
        if let Some(b) = latest_bundle {
            let dnd_on = dnd_active(&focus_dnd);
            let sub = dnd_sub(&focus_dnd);
            tiles = tile_order
                .iter()
                .map(|id| {
                    let mut t = b
                        .tiles
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| make_initial_tile(id, dnd_on, None));
                    if t.id == "dnd" {
                        t.on = Some(dnd_on);
                        t.sub = sub.clone();
                    }
                    t
                })
                .collect();
            volume = b.volume;
            brightness = b.brightness;
            load = b.load;
            glance = b.glance;
            media = b.media;
            if let Some(m) = b.mixer {
                mixer = m;
            }
            if panel_open {
                need_panel_repaint = true;
            }
        }
        while let Ok(res) = action_res_rx.try_recv() {
            match res {
                ActionRes::Mixer(m) => {
                    if mixer_open {
                        mixer = m;
                    }
                }
                ActionRes::Media(m) => {
                    media = m;
                }
                ActionRes::WifiPicker(s) => {
                    wifi_snap = s;
                }
                ActionRes::WifiAndTile {
                    snap,
                    tile_id,
                    tile,
                } => {
                    wifi_snap = snap;
                    if let Some(t) = tiles.iter_mut().find(|t| t.id == tile_id) {
                        *t = tile;
                    }
                }
                ActionRes::BtPicker(s) => {
                    bt_snap = s;
                }
                ActionRes::BtAndTile { snap, tile } => {
                    bt_snap = snap;
                    if let Some(t) = tiles.iter_mut().find(|t| t.id == "bluetooth") {
                        *t = tile;
                    }
                }
                ActionRes::TileActivated {
                    tid,
                    tile,
                    brightness: bri,
                } => {
                    if let Some(t) = tiles.iter_mut().find(|t| t.id == tid) {
                        *t = tile;
                    }
                    if let Some(b) = bri {
                        brightness = Some(b);
                    }
                }
            }
            if panel_open {
                need_panel_repaint = true;
            }
        }
        for ev in queue.drain() {
            match ev {
                DbusToMain::Notify(inc) => {
                    handle_incoming_notification(
                        *inc,
                        &mut store,
                        &settings,
                        &muted_list,
                        &muted_apps,
                        &quiet_list,
                        &quiet_apps,
                        &focus_dnd,
                        panel_open,
                        lock_watch.is_locked_hint(),
                        &conn,
                        root_win,
                        &mut toast_slots,
                        &mut toast_queue,
                        &mut text_engine,
                        &mut icon_loader,
                        &toast_corner,
                        &mut theme_cache,
                        &dbus_handle,
                        &mut received_count,
                        &mut skipped_count,
                        &mut muted_hits,
                        &mut toasts_shown_count,
                        &mut toasts_suppressed,
                        &mut save_due,
                        &place_and_render_toasts,
                        &fill_toast_slots,
                    );
                    if panel_open {
                        // The newest card lands at the bottom: keep following it when the
                        // reader was already at the bottom instead of hiding it below the fold.
                        if follows_newest(scroll, layout.max_scroll) {
                            scroll = i32::MAX;
                        }
                        need_panel_repaint = true;
                    }
                    publish_dbus(
                        &store,
                        seen_uid,
                        dnd_active(&focus_dnd),
                        panel_open,
                        &dbus_handle,
                    );
                }
                DbusToMain::CloseByApp { nid, caller } => {
                    if let Some(uid) = store.find_nid(&caller, nid).map(|e| e.uid) {
                        remove_toast_uid(
                            uid,
                            &conn,
                            &mut toast_slots,
                            &mut toast_queue,
                            &store,
                            &settings,
                            &mut text_engine,
                            &mut icon_loader,
                            &toast_corner,
                            &mut theme_cache,
                            panel_open,
                            &mut toasts_shown_count,
                        );
                        store.remove(uid, false);
                        save_due = Some(Instant::now() + Duration::from_millis(400));
                        if panel_open {
                            need_panel_repaint = true;
                        }
                        publish_dbus(
                            &store,
                            seen_uid,
                            dnd_active(&focus_dnd),
                            panel_open,
                            &dbus_handle,
                        );
                    }
                }
                DbusToMain::InhibitChanged(inh) => {
                    focus_dnd.inhibited = inh;
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(
                        &store,
                        seen_uid,
                        dnd_active(&focus_dnd),
                        panel_open,
                        &dbus_handle,
                    );
                }
                DbusToMain::AcToggle => {
                    if panel_open {
                        hide_panel(
                            &conn,
                            &mut panel_surf,
                            &mut grab_guard,
                            &mut panel_open,
                            &mut edit_tiles,
                            &toast_slots,
                            &mut icon_loader,
                        );
                        publish_dbus(
                            &store,
                            seen_uid,
                            dnd_active(&focus_dnd),
                            false,
                            &dbus_handle,
                        );
                    } else {
                        open_panel_now!();
                    }
                }
                DbusToMain::AcShow => {
                    open_panel_now!();
                }
                DbusToMain::AcHide => {
                    hide_panel(
                        &conn,
                        &mut panel_surf,
                        &mut grab_guard,
                        &mut panel_open,
                        &mut edit_tiles,
                        &toast_slots,
                        &mut icon_loader,
                    );
                    publish_dbus(
                        &store,
                        seen_uid,
                        dnd_active(&focus_dnd),
                        false,
                        &dbus_handle,
                    );
                }
                DbusToMain::AcToggleDnd => {
                    let on = focus_dnd.toggle_manual_dnd();
                    save_cfg_fields(&[("dnd", json!(on)), ("dnd_until", json!(0.0))]);
                    if on {
                        hide_non_critical_toasts(&conn, &mut toast_slots, &mut toast_queue, panel_open, &mut icon_loader);
                    }
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(
                        &store,
                        seen_uid,
                        dnd_active(&focus_dnd),
                        panel_open,
                        &dbus_handle,
                    );
                }
                DbusToMain::AcSetDnd(on) => {
                    focus_dnd.set_manual_dnd(on, 0.0);
                    save_cfg_fields(&[("dnd", json!(on)), ("dnd_until", json!(0.0))]);
                    if on {
                        hide_non_critical_toasts(&conn, &mut toast_slots, &mut toast_queue, panel_open, &mut icon_loader);
                    }
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(
                        &store,
                        seen_uid,
                        dnd_active(&focus_dnd),
                        panel_open,
                        &dbus_handle,
                    );
                }
                DbusToMain::AcHoldsChanged(holds) => {
                    focus_dnd.holds = holds;
                    if dnd_active(&focus_dnd) {
                        hide_non_critical_toasts(&conn, &mut toast_slots, &mut toast_queue, panel_open, &mut icon_loader);
                    }
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(
                        &store,
                        seen_uid,
                        dnd_active(&focus_dnd),
                        panel_open,
                        &dbus_handle,
                    );
                }
            }
        }

        // 2. Timers: toast expiry, undo expiry, focus/caffeine timers, snooze wake, deferred save, open clock tick
        let now_inst = Instant::now();
        let now_u = now_unix();

        let mut expired_uids = Vec::new();
        for sl in &mut toast_slots {
            if sl.pinned || sl.sticky || sl.menu_open {
                sl.expires_at = None;
                continue;
            }
            if let Some(exp) = sl.expires_at {
                if now_inst >= exp {
                    if sl.hover.is_some() {
                        sl.expires_at = Some(now_inst + Duration::from_millis(1500));
                    } else if toast_should_auto_dismiss(
                        sl.pinned,
                        sl.sticky,
                        sl.menu_open,
                        sl.hover.is_some(),
                        sl.expires_at,
                        now_inst,
                    ) {
                        if let Some(ref e) = sl.entry {
                            expired_uids.push(e.uid);
                        }
                    }
                }
            }
        }
        for uid in expired_uids {
            remove_toast_uid(
                uid,
                &conn,
                &mut toast_slots,
                &mut toast_queue,
                &store,
                &settings,
                &mut text_engine,
                &mut icon_loader,
                &toast_corner,
                &mut theme_cache,
                panel_open,
                &mut toasts_shown_count,
            );
        }

        if let Some(uu) = undo_until {
            if now_inst >= uu {
                expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                if panel_open {
                    need_panel_repaint = true;
                }
            }
        }

        if focus_dnd.expire_manual_timer(now_u) {
            save_cfg_fields(&[("dnd", json!(false)), ("dnd_until", json!(0.0))]);
            if panel_open {
                need_panel_repaint = true;
            }
            publish_dbus(
                &store,
                seen_uid,
                dnd_active(&focus_dnd),
                panel_open,
                &dbus_handle,
            );
        }

        if caffeine.active && caffeine.until > 0.0 && now_u >= caffeine.until {
            caffeine.stop();
            if panel_open {
                need_panel_repaint = true;
            }
        }

        let due_snoozed = store.wake_due(now_u);
        if !due_snoozed.is_empty() {
            save_due = Some(now_inst + Duration::from_millis(400));
            for e in due_snoozed {
                if !panel_open
                    && !lock_watch.is_locked_hint()
                    && !lockwatch::is_session_locked()
                    && (!dnd_active(&focus_dnd) || e.urgency >= 2)
                {
                    toast_queue.push_back(e);
                    while toast_queue.len() > TOAST_QUEUE_MAX {
                        toast_queue.pop_front();
                    }
                    fill_toast_slots(
                        &conn,
                        &mut toast_slots,
                        &mut toast_queue,
                        &store,
                        &settings,
                        &mut text_engine,
                        &mut icon_loader,
                        &toast_corner,
                        &mut theme_cache,
                        &mut toasts_shown_count,
                    );
                }
            }
            if panel_open {
                need_panel_repaint = true;
            }
            publish_dbus(
                &store,
                seen_uid,
                dnd_active(&focus_dnd),
                panel_open,
                &dbus_handle,
            );
        }

        if let Some(sd) = save_due {
            if now_inst >= sd {
                save_due = None;
                if store.dirty {
                    let _ = store.save();
                }
            }
        }
        if let Some(armed_until) = screen_off_armed_until {
            if now_inst >= armed_until {
                screen_off_armed_until = None;
                if panel_open {
                    need_panel_repaint = true;
                }
            }
        }

        if panel_open && last_poll_open.elapsed() >= Duration::from_secs(2) {
            last_poll_open = now_inst;
            let hm = render::now_hhmm();
            if hm != last_clock_min {
                last_clock_min = hm;
                need_panel_repaint = true;
            }
            let new_load = sampler.sample();
            if new_load != load {
                load = new_load;
                need_panel_repaint = true;
            }
        }

        // Keep the grabs alive while the panel is open. Until the pointer grab succeeds, presses go
        // to other windows, so watch the pointer state for a click outside.
        if panel_open && Instant::now() >= grab_check_at {
            let g = grab_guard.get_or_insert_with(|| PanelGrab::acquire(&conn, panel_win));
            g.refresh();
            grab_check_at = Instant::now() + g.next_check();
            if g.ptr {
                outside_armed = true;
            } else if let Some(p) = conn.query_pointer(root_win).ok().and_then(|c| c.reply().ok()) {
                let down = u16::from(p.mask) & 0x0700 != 0;
                if !down {
                    outside_armed = true;
                } else if outside_armed
                    && press_is_outside_panel(
                        panel_geom,
                        (p.root_x as i32, p.root_y as i32),
                        None,
                    )
                {
                    hide_panel(
                        &conn,
                        &mut panel_surf,
                        &mut grab_guard,
                        &mut panel_open,
                        &mut edit_tiles,
                        &toast_slots,
                        &mut icon_loader,
                    );
                    publish_dbus(
                        &store,
                        seen_uid,
                        dnd_active(&focus_dnd),
                        false,
                        &dbus_handle,
                    );
                }
            }
        }

        // 3. X11 events
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::SelectionRequest(req) => {
                    if let Some(ref mut cb) = clipboard {
                        cb.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut cb) = clipboard {
                        cb.handle_selection_clear(&ev);
                    }
                }
                Event::Expose(e) if e.count == 0 => {
                    if e.window == panel_win && panel_open {
                        let _ = panel_surf.present(&conn, panel_win, panel_gc, depth);
                        let _ = conn.flush();
                    } else if let Some(sl) = toast_slots.iter().find(|s| s.win == e.window && s.visible)
                    {
                        let _ = sl.surf.present(&conn, sl.win, sl.gc, depth);
                        let _ = conn.flush();
                    }
                }
                Event::EnterNotify(e) => {
                    if let Some(sl) = toast_slots.iter_mut().find(|s| s.win == e.event && s.visible)
                    {
                        sl.expires_at = None;
                    }
                }
                Event::LeaveNotify(e) => {
                    if e.event == panel_win && panel_open {
                        if hover.is_some() {
                            hover = None;
                            if let Some(ref mut cm) = cursors {
                                cm.set(&conn, panel_win, CursorKind::Arrow);
                            }
                            need_panel_repaint = true;
                        }
                    } else if let Some(idx) =
                        toast_slots.iter().position(|s| s.win == e.event && s.visible)
                    {
                        toast_slots[idx].hover = None;
                        toast_slots[idx].restart_timer();
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, toast_slots[idx].win, CursorKind::Arrow);
                        }
                        place_and_render_toasts(
                            &conn,
                            &mut toast_slots,
                            &toast_queue,
                            &store,
                            &mut text_engine,
                            &mut icon_loader,
                            &toast_corner,
                            &mut theme_cache,
                        );
                    }
                }
                Event::PropertyNotify(pn) if pn.window == root_win => {
                    if pn.atom == atom_fs_active && atom_fs_active != 0 {
                        fullscreen_active = glass::is_fullscreen_active(&conn, root_win);
                    } else if (pn.atom == atom_glass_gen || pn.atom == atom_blur_seq)
                        && panel_open
                        && panel_glass.is_active()
                    {
                        glass_coalescer.on_property_notify(
                            pn.atom == atom_glass_gen,
                            pn.atom == atom_blur_seq,
                        );
                    }
                }
                Event::MotionNotify(e) => {
                    let (gox, goy) = if e.event == panel_win {
                        panel_glass.card_offset()
                    } else {
                        (0, 0)
                    };
                    let lx = ((e.event_x as i32 - gox) as f32 / scale).round() as i32;
                    let ly = ((e.event_y as i32 - goy) as f32 / scale).round() as i32;
                    if e.event == panel_win && panel_open {
                        // The release can be lost with the grab: never keep dragging without button 1.
                        if u16::from(e.state) & 0x0100 == 0
                            && (drag.is_some()
                                || sb_drag.is_some()
                                || swipe.is_some()
                                || tile_drag.is_some())
                        {
                            drag = None;
                            sb_drag = None;
                            swipe = None;
                            tile_drag = None;
                            pressed = None;
                            need_panel_repaint = true;
                        }
                        if let Some(grab) = sb_drag {
                            if let Some(ref sb) = layout.scrollbar {
                                scroll = sb.drag_scroll(ly, grab);
                                need_panel_repaint = true;
                                continue;
                            }
                            sb_drag = None;
                        }
                        if let Some(ref d) = drag {
                            match d {
                                PanelHit::Vol => {
                                    let v = ((lx - layout.vol_track.x) as f32
                                        / layout.vol_track.w.max(1) as f32)
                                        .clamp(0.0, 1.0);
                                    let v = (v * 100.0).round() / 100.0;
                                    volume = Some((v, volume.is_some_and(|(_, m)| m)));
                                    if vol_throttle.ready() {
                                        let _ = action_req_tx.send(ActionReq::SetVolume(v));
                                    }
                                    need_panel_repaint = true;
                                }
                                PanelHit::Bri => {
                                    let b = (((lx - layout.bri_track.x) as f32
                                        / layout.bri_track.w.max(1) as f32)
                                        .clamp(0.0, 1.0)
                                        * 100.0)
                                        .round() as i32;
                                    if brightness != Some(b) {
                                        brightness = Some(b);
                                        if bri_throttle.ready() {
                                            let _ = action_req_tx.send(ActionReq::SetBrightness(b));
                                        }
                                        need_panel_repaint = true;
                                    }
                                }
                                PanelHit::AppVol(aid) => {
                                    if let Some((_, _, r)) = layout
                                        .mix_rows
                                        .iter()
                                        .find(|(k, id, _)| k.starts_with("app:") && *id == *aid)
                                    {
                                        let tr = app_track(*r);
                                        let v = ((lx - tr.x) as f32 / tr.w.max(1) as f32)
                                            .clamp(0.0, 1.0);
                                        let v = (v * 100.0).round() / 100.0;
                                        if let Some(a) =
                                            mixer.apps.iter_mut().find(|a| a.id == *aid)
                                        {
                                            a.volume = v;
                                        }
                                        if vol_throttle.ready() {
                                            let _ = action_req_tx.send(ActionReq::SetAppVolume(*aid, v));
                                        }
                                        need_panel_repaint = true;
                                    }
                                }
                                _ => {}
                            }
                            continue;
                        }
                        if let Some((suid, x0, ref mut dx)) = swipe {
                            let d = lx - x0;
                            if *dx != 0 || d.abs() > SWIPE_START {
                                *dx = d.max(1);
                                let _ = suid;
                                need_panel_repaint = true;
                                continue;
                            }
                        }
                        if let Some((ref tid, (x0, y0), ref mut dragging)) = tile_drag {
                            if !*dragging && ((lx - x0).abs() + (ly - y0).abs()) > 6 {
                                *dragging = true;
                            }
                            if *dragging {
                                let mut best: Option<(String, i32)> = None;
                                for (cand_id, r) in &layout.tile_rects {
                                    if let Some(cid) = cand_id {
                                        let dist =
                                            (r.cx() as i32 - lx).abs() + (r.cy() as i32 - ly).abs();
                                        if best.as_ref().is_none_or(|(_, bd)| dist < *bd) {
                                            best = Some((cid.clone(), dist));
                                        }
                                    }
                                }
                                if let Some((target_id, _)) = best {
                                    if target_id != *tid {
                                        if let (Some(from_i), Some(to_i)) = (
                                            tile_order.iter().position(|x| x == tid),
                                            tile_order.iter().position(|x| x == &target_id),
                                        ) {
                                            let moved = tile_order.remove(from_i);
                                            tile_order.insert(to_i, moved);
                                            let moved_t = tiles.remove(from_i);
                                            tiles.insert(to_i, moved_t);
                                            tile_order_dirty = true;
                                            need_panel_repaint = true;
                                        }
                                    }
                                }
                                continue;
                            }
                        }

                        let h = layout.hit_test(lx, ly);
                        if h != hover {
                            let ck = if h.as_ref().is_some_and(PanelHit::is_pointer_hand) {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            };
                            cursors
                                .get_or_insert_with(|| CursorManager::new(&conn, screen_num, scale))
                                .set(&conn, panel_win, ck);
                            hover = h;
                            need_panel_repaint = true;
                        }
                    } else if let Some(idx) =
                        toast_slots.iter().position(|s| s.win == e.event && s.visible)
                    {
                        let h = toast_slots[idx]
                            .layout
                            .as_ref()
                            .and_then(|l| l.hit_test(lx, ly));
                        if h != toast_slots[idx].hover {
                            let ck = if h.is_some() {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            };
                            cursors
                                .get_or_insert_with(|| CursorManager::new(&conn, screen_num, scale))
                                .set(&conn, toast_slots[idx].win, ck);
                            toast_slots[idx].hover = h;
                            place_and_render_toasts(
                                &conn,
                                &mut toast_slots,
                                &toast_queue,
                                &store,
                                &mut text_engine,
                                &mut icon_loader,
                                &toast_corner,
                                &mut theme_cache,
                            );
                        }
                    }
                }
                Event::ButtonPress(e) => {
                    let (gox, goy) = if e.event == panel_win {
                        panel_glass.card_offset()
                    } else {
                        (0, 0)
                    };
                    let lx = ((e.event_x as i32 - gox) as f32 / scale).round() as i32;
                    let ly = ((e.event_y as i32 - goy) as f32 / scale).round() as i32;
                    // Check toast windows first
                    if let Some(idx) =
                        toast_slots.iter().position(|s| s.win == e.event && s.visible)
                    {
                        let h = toast_slots[idx]
                            .layout
                            .as_ref()
                            .and_then(|l| l.hit_test(lx, ly));
                        toast_slots[idx].pressed = h.clone();
                        let entry_opt = toast_slots[idx].entry.clone();
                        if e.detail == 2 {
                            // Middle click hides (or dismisses if critical)
                            if let Some(ent) = entry_opt {
                                if ent.urgency >= 2 {
                                    expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                                    if let Some(rem) = store.remove(ent.uid, true) {
                                        handle_trashed(vec![rem], &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                                    }
                                    save_due = Some(Instant::now() + Duration::from_millis(400));
                                }
                                remove_toast_uid(
                                    ent.uid,
                                    &conn,
                                    &mut toast_slots,
                                    &mut toast_queue,
                                    &store,
                                    &settings,
                                    &mut text_engine,
                                    &mut icon_loader,
                                    &toast_corner,
                                    &mut theme_cache,
                                    panel_open,
                                    &mut toasts_shown_count,
                                );
                            }
                        } else if e.detail == 3 {
                            // Right click context menu on toast
                            if let Some(ent) = entry_opt {
                                open_toast_menu(
                                    idx,
                                    &ent,
                                    e.root_x as i32,
                                    e.root_y as i32,
                                    &conn,
                                    &mut toast_slots,
                                    &mut toast_queue,
                                    &mut store,
                                    &settings,
                                    &mut text_engine,
                                    &mut icon_loader,
                                    &toast_corner,
                                    &mut theme_cache,
                                    panel_open,
                                    &mut toasts_shown_count,
                                    &mut quiet_apps,
                                    &mut muted_apps,
                                    &mut muted_list,
                                    &mut quiet_list,
                                    &mut undo_close,
                                    &mut undo_until,
                                    &dbus_handle,
                                    &mut closed_now_count,
                                    &mut save_due,
                                );
                            }
                        }
                        continue;
                    }

                    if !panel_open {
                        continue;
                    }

                    // Click outside panel bounds closes the panel (just like Qt::Popup), whichever
                    // of our windows the press was reported on.
                    let local = (e.event == panel_win)
                        .then_some((e.event_x as i32 - gox, e.event_y as i32 - goy));
                    if press_is_outside_panel(
                        panel_geom,
                        (e.root_x as i32, e.root_y as i32),
                        local,
                    ) {
                        hide_panel(
                            &conn,
                            &mut panel_surf,
                            &mut grab_guard,
                            &mut panel_open,
                            &mut edit_tiles,
                            &toast_slots,
                            &mut icon_loader,
                        );
                        publish_dbus(
                            &store,
                            seen_uid,
                            dnd_active(&focus_dnd),
                            false,
                            &dbus_handle,
                        );
                        continue;
                    }
                    if e.event != panel_win {
                        continue;
                    }

                    // Wheel buttons 4/5
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        let up = wheel_dir_is_up(dir);
                        let h = layout.hit_test(lx, ly);
                        if layout.view_rect.contains(lx, ly) {
                            scroll = wheel_scroll(scroll, up, layout.max_scroll);
                            hover = layout.hit_test(lx, ly);
                            need_panel_repaint = true;
                        } else if wheel.accept(dir, e.time) {
                            let in_vol_row = volume.is_some()
                                && ly >= layout.vol_y
                                && ly < layout.vol_y + SL_H;
                            let in_bri_row = brightness.is_some()
                                && ly >= layout.bri_y
                                && ly < layout.bri_y + SL_H;
                            match h {
                                Some(PanelHit::Vol) | Some(PanelHit::Speaker) if volume.is_some() => {
                                    let (v, m) = volume.unwrap();
                                    let nv = (v.min(1.0) + if up { 0.02 } else { -0.02 }).clamp(0.0, 1.0);
                                    let nv = (nv * 100.0).round() / 100.0;
                                    volume = Some((nv, m));
                                    let _ = action_req_tx.send(ActionReq::SetVolume(nv));
                                    need_panel_repaint = true;
                                }
                                Some(PanelHit::Bri) | Some(PanelHit::Sun) if brightness.is_some() => {
                                    let nb = (brightness.unwrap() + if up { 5 } else { -5 }).clamp(0, 100);
                                    brightness = Some(nb);
                                    let _ = action_req_tx.send(ActionReq::SetBrightness(nb));
                                    need_panel_repaint = true;
                                }
                                Some(PanelHit::AppVol(aid)) | Some(PanelHit::AppName(aid)) => {
                                    if let Some(a) = mixer.apps.iter_mut().find(|a| a.id == aid) {
                                        let nv = (a.volume.min(1.0) + if up { 0.02 } else { -0.02 }).clamp(0.0, 1.0);
                                        a.volume = (nv * 100.0).round() / 100.0;
                                        let _ = action_req_tx.send(ActionReq::SetAppVolume(aid, a.volume));
                                        need_panel_repaint = true;
                                    }
                                }
                                _ if in_vol_row => {
                                    let (v, m) = volume.unwrap();
                                    let nv = (v.min(1.0) + if up { 0.02 } else { -0.02 }).clamp(0.0, 1.0);
                                    let nv = (nv * 100.0).round() / 100.0;
                                    volume = Some((nv, m));
                                    let _ = action_req_tx.send(ActionReq::SetVolume(nv));
                                    need_panel_repaint = true;
                                }
                                _ if in_bri_row => {
                                    let nb = (brightness.unwrap() + if up { 5 } else { -5 }).clamp(0, 100);
                                    brightness = Some(nb);
                                    let _ = action_req_tx.send(ActionReq::SetBrightness(nb));
                                    need_panel_repaint = true;
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }

                    let h = layout.hit_test(lx, ly);
                    hover = h.clone();

                    if e.detail == 2 {
                        // Middle-click on notification card dismisses it
                        if let Some(
                            PanelHit::Card(uid)
                            | PanelHit::CardClose(uid)
                            | PanelHit::CardBtn(uid, _)
                            | PanelHit::CardChev(uid)
                            | PanelHit::CardLink(uid, _),
                        ) = h
                        {
                            expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                            if let Some(rem) = store.remove(uid, true) {
                                handle_trashed(
                                    vec![rem],
                                    &mut store,
                                    &mut undo_close,
                                    &mut undo_until,
                                    &dbus_handle,
                                    &mut closed_now_count,
                                );
                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                need_panel_repaint = true;
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                            }
                        }
                        continue;
                    }

                    if e.detail == 3 {
                        // Right-click context menu inside panel!
                        grab_guard.take();
                        theme_cache.refresh();
                        let is_light = theme_cache.snapshot().shell_mode == ThemeMode::Light;
                        let gx = e.root_x as i32;
                        let gy = e.root_y as i32;
                        let mut repaint_host = || {
                            let _ = panel_surf.present(&conn, panel_win, panel_gc, depth);
                            let _ = conn.flush();
                        };
                        match h {
                            Some(PanelHit::Awake) | Some(PanelHit::AwakeDrop) => {
                                let now = now_unix();
                                let mut items = vec![
                                    MenuItem::action("30m", i18n::tr("For 30 minutes")),
                                    MenuItem::action("1h", i18n::tr("For 1 hour")),
                                    MenuItem::action("indef", i18n::tr("Until turned off")),
                                ];
                                if caffeine.active {
                                    items.push(MenuItem::Separator);
                                    items.push(MenuItem::action("off", i18n::tr("Turn off")));
                                }
                                if let Some(ref mut eng) = text_engine {
                                    if let Some(ch) = show_context_menu_with_expose(
                                        &conn, screen_num, eng, &mut icon_loader, &items,
                                        gx, gy, scale, None, Some(is_light), Some(&mut repaint_host),
                                    ) {
                                        match ch.as_str() {
                                            "30m" => caffeine.start(now + 1800.0),
                                            "1h" => caffeine.start(now + 3600.0),
                                            "indef" => caffeine.start(0.0),
                                            "off" => caffeine.stop(),
                                            _ => {}
                                        }
                                        need_panel_repaint = true;
                                    }
                                }
                            }
                            Some(
                                PanelHit::Group(grp_key) | PanelHit::GroupClose(grp_key),
                            ) => {
                                let app_name = store
                                    .entries
                                    .iter()
                                    .rev()
                                    .find(|e| e.key == grp_key)
                                    .map(|e| e.app.clone())
                                    .unwrap_or_else(|| grp_key.clone());
                                let is_muted_app =
                                    is_app_muted_in(&muted_apps, &app_name, &grp_key);
                                let loc_en = i18n::active_locale() == "en";
                                let mute_label = if loc_en {
                                    if is_muted_app {
                                        format!("Unmute pop-ups from {app_name}")
                                    } else {
                                        format!("Mute pop-ups from {app_name}")
                                    }
                                } else if is_muted_app {
                                    format!("{}: {app_name}", i18n::tr("Unmute"))
                                } else {
                                    format!("{}: {app_name}", i18n::tr("Quiet (no pop-ups)"))
                                };
                                let clear_grp_label = if loc_en {
                                    format!("Clear all from {app_name}")
                                } else {
                                    format!("{}: {app_name}", i18n::tr("Clear all"))
                                };
                                let items = vec![
                                    MenuItem::action("mute_popups", mute_label),
                                    MenuItem::action("clear_grp", clear_grp_label),
                                    MenuItem::Separator,
                                    MenuItem::action("notif_settings", i18n::tr("Notification settings…")),
                                ];
                                if let Some(ref mut eng) = text_engine {
                                    if let Some(ch) = show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        eng,
                                        &mut icon_loader,
                                        &items,
                                        gx,
                                        gy,
                                        scale,
                                        None,
                                        Some(is_light),
                                        Some(&mut repaint_host),
                                    ) {
                                        if ch == "mute_popups" {
                                            toggle_muted_app(&mut muted_apps, &app_name, &grp_key);
                                            save_cfg_fields(&[("muted_apps", json!(muted_apps))]);
                                            need_panel_repaint = true;
                                        } else if ch == "clear_grp" {
                                            expire_undo(
                                                &mut store,
                                                &mut undo_close,
                                                &mut undo_until,
                                                &dbus_handle,
                                            );
                                            let gone = store.remove_group(&grp_key, true);
                                            handle_trashed(
                                                gone,
                                                &mut store,
                                                &mut undo_close,
                                                &mut undo_until,
                                                &dbus_handle,
                                                &mut closed_now_count,
                                            );
                                            save_due =
                                                Some(Instant::now() + Duration::from_millis(400));
                                            need_panel_repaint = true;
                                        } else if ch == "notif_settings" {
                                            hide_panel(
                                                &conn,
                                                &mut panel_surf,
                                                &mut grab_guard,
                                                &mut panel_open,
                                                &mut edit_tiles,
                                                &toast_slots,
                                                &mut icon_loader,
                                            );
                                            spawn_detached("nfua-settings", &["notifications"]);
                                        }
                                    }
                                }
                            }
                            Some(
                                PanelHit::Card(uid)
                                | PanelHit::CardClose(uid)
                                | PanelHit::CardBtn(uid, _)
                                | PanelHit::CardChev(uid)
                                | PanelHit::CardLink(uid, _),
                            ) => {
                                if let Some(ent) = store.get(uid).cloned() {
                                    let snoozes = snooze_choices(now_unix());
                                    let is_quiet = quiet_list.iter().any(|(k, _)| k == &ent.key);
                                    let is_muted_app =
                                        is_app_muted_in(&muted_apps, &ent.app, &ent.key);
                                    let loc_en = i18n::active_locale() == "en";
                                    let mute_popup_label = if loc_en {
                                        if is_muted_app {
                                            format!("Unmute pop-ups from {}", ent.app)
                                        } else {
                                            format!("Mute pop-ups from {}", ent.app)
                                        }
                                    } else if is_muted_app {
                                        format!("{}: {}", i18n::tr("Unmute"), ent.app)
                                    } else {
                                        format!("{}: {}", i18n::tr("Quiet (no pop-ups)"), ent.app)
                                    };
                                    let clear_grp_label = if loc_en {
                                        format!("Clear all from {}", ent.app)
                                    } else {
                                        format!("{}: {}", i18n::tr("Clear all"), ent.app)
                                    };
                                    let quiet_label = if loc_en {
                                        format!("Deliver quietly from {}", ent.app)
                                    } else {
                                        format!("{}: {}", i18n::tr("Quiet"), ent.app)
                                    };
                                    let mute_all_label = if loc_en {
                                        format!("Turn off all notifications for {}", ent.app)
                                    } else {
                                        format!(
                                            "{} ({}): {}",
                                            i18n::tr("Turn off"),
                                            i18n::tr("Notifications"),
                                            ent.app
                                        )
                                    };
                                    let mut items = vec![
                                        MenuItem::action("dismiss", i18n::tr("Dismiss")),
                                        MenuItem::submenu(
                                            i18n::tr("Remind me"),
                                            snoozes
                                                .iter()
                                                .enumerate()
                                                .map(|(i, (l, _))| MenuItem::action(format!("snooze:{i}"), *l))
                                                .collect(),
                                        ),
                                        MenuItem::action("copy", i18n::tr("Copy text")),
                                    ];
                                    for (li, u) in ent.links.iter().take(5).enumerate() {
                                        let short = u.split_once("://").map(|(_, r)| r).unwrap_or(u);
                                        items.push(MenuItem::action(
                                            format!("link:{li}"),
                                            format!("{} {short}", i18n::tr("Open")),
                                        ));
                                    }
                                    items.push(MenuItem::Separator);
                                    items.push(MenuItem::action("mute_popups", mute_popup_label));
                                    items.push(MenuItem::action("clear_grp", clear_grp_label));
                                    items.push(
                                        MenuItem::action("quiet", quiet_label)
                                            .with_mark(if is_quiet { MenuMark::Check } else { MenuMark::None }),
                                    );
                                    items.push(MenuItem::action("mute", mute_all_label));
                                    items.push(MenuItem::Separator);
                                    items.push(MenuItem::action("notif_settings", i18n::tr("Notification settings…")));
                                    if let Some(ref mut eng) = text_engine {
                                        if let Some(ch) = show_context_menu_with_expose(
                                            &conn, screen_num, eng, &mut icon_loader, &items,
                                            gx, gy, scale, None, Some(is_light), Some(&mut repaint_host),
                                        ) {
                                            if ch == "dismiss" {
                                                expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                                                if let Some(rem) = store.remove(uid, true) {
                                                    handle_trashed(vec![rem], &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                                                    save_due = Some(Instant::now() + Duration::from_millis(400));
                                                    need_panel_repaint = true;
                                                }
                                            } else if ch == "copy" {
                                                let txt = if ent.body.is_empty() {
                                                    ent.summary.clone()
                                                } else if ent.summary.is_empty() {
                                                    ent.body.clone()
                                                } else {
                                                    format!("{}\n{}", ent.summary, ent.body)
                                                };
                                                if let Some(ref mut cb) = clipboard {
                                                    cb.set_text(&conn, panel_win, txt);
                                                }
                                            } else if let Some(si) = ch.strip_prefix("snooze:").and_then(|s| s.parse::<usize>().ok()) {
                                                if let Some(&(_, u)) = snoozes.get(si) {
                                                    store.snooze(uid, u);
                                                    save_due = Some(Instant::now() + Duration::from_millis(400));
                                                    need_panel_repaint = true;
                                                }
                                            } else if let Some(li) = ch.strip_prefix("link:").and_then(|s| s.parse::<usize>().ok()) {
                                                if let Some(url) = ent.links.get(li) {
                                                    hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                                    spawn_detached("xdg-open", &[url]);
                                                }
                                            } else if ch == "mute_popups" {
                                                toggle_muted_app(&mut muted_apps, &ent.app, &ent.key);
                                                save_cfg_fields(&[("muted_apps", json!(muted_apps))]);
                                                need_panel_repaint = true;
                                            } else if ch == "clear_grp" {
                                                expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                                                let gone = store.remove_group(&ent.key, true);
                                                handle_trashed(gone, &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                                need_panel_repaint = true;
                                            } else if ch == "quiet" {
                                                if is_quiet {
                                                    quiet_list.retain(|(k, _)| k != &ent.key);
                                                } else {
                                                    quiet_list.push((ent.key.clone(), ent.app.clone()));
                                                }
                                                save_cfg_fields(&[("quiet", json!(quiet_list))]);
                                            } else if ch == "mute" {
                                                if !muted_list.iter().any(|(k, _)| k == &ent.key) {
                                                    muted_list.push((ent.key.clone(), ent.app.clone()));
                                                    save_cfg_fields(&[("muted", json!(muted_list))]);
                                                }
                                                expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                                                let gone = store.remove_group(&ent.key, true);
                                                handle_trashed(gone, &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                                need_panel_repaint = true;
                                            } else if ch == "notif_settings" {
                                                hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                                spawn_detached("nfua-settings", &["notifications"]);
                                            }
                                        }
                                    }
                                }
                            }
                            Some(PanelHit::Tile(tid)) => {
                                let mut items = Vec::new();
                                let fchoices = focus_choices(now_unix());
                                if tid == "dnd" {
                                    for (i, (l, _)) in fchoices.iter().enumerate() {
                                        items.push(MenuItem::action(format!("focus:{i}"), *l));
                                    }
                                    items.push(MenuItem::Separator);
                                }
                                items.push(
                                    MenuItem::action("settings", i18n::tr("Go to Settings"))
                                        .with_enabled(tile_settings_cmd(&tid).is_some()),
                                );
                                items.push(MenuItem::action(
                                    "edit",
                                    if edit_tiles {
                                        i18n::tr("Done editing")
                                    } else {
                                        i18n::tr("Edit quick actions")
                                    },
                                ));
                                if let Some(ref mut eng) = text_engine {
                                    if let Some(ch) = show_context_menu_with_expose(
                                        &conn, screen_num, eng, &mut icon_loader, &items,
                                        gx, gy, scale, None, Some(is_light), Some(&mut repaint_host),
                                    ) {
                                        if let Some(fi) = ch.strip_prefix("focus:").and_then(|s| s.parse::<usize>().ok()) {
                                            if let Some(&(_, until)) = fchoices.get(fi) {
                                                focus_dnd.set_manual_dnd(true, until);
                                                save_cfg_fields(&[("dnd", json!(true)), ("dnd_until", json!(until))]);
                                                need_panel_repaint = true;
                                            }
                                        } else if ch == "settings" {
                                            if let Some((prog, args)) = tile_settings_cmd(&tid) {
                                                hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                                spawn_detached(prog, args);
                                            }
                                        } else if ch == "edit" {
                                            edit_tiles = !edit_tiles;
                                            if !edit_tiles {
                                                save_cfg_fields(&[("tiles", json!(tile_order))]);
                                            }
                                            need_panel_repaint = true;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                        if panel_open {
                            grab_guard = Some(PanelGrab::acquire(&conn, panel_win));
                        }
                        continue;
                    }

                    if e.detail != 1 {
                        continue;
                    }

                    // Left button press
                    if matches!(h, Some(PanelHit::Scrollbar)) {
                        if let Some(ref sb) = layout.scrollbar {
                            let sx = lx.clamp(sb.hit_x, sb.hit_x + sb.hit_w - 1);
                            if let Some((grab, jumped)) = sb.on_press(sx, ly) {
                                if let Some(new_scroll) = jumped {
                                    scroll = new_scroll;
                                }
                                sb_drag = Some(grab);
                                need_panel_repaint = true;
                                continue;
                            }
                        }
                    }
                    if matches!(h, Some(PanelHit::Vol) | Some(PanelHit::Bri) | Some(PanelHit::AppVol(_))) {
                        drag = h.clone();
                        match drag.as_ref().unwrap() {
                            PanelHit::Vol => {
                                let v = ((lx - layout.vol_track.x) as f32 / layout.vol_track.w.max(1) as f32).clamp(0.0, 1.0);
                                let v = (v * 100.0).round() / 100.0;
                                volume = Some((v, volume.is_some_and(|(_, m)| m)));
                                let _ = action_req_tx.send(ActionReq::SetVolume(v));
                            }
                            PanelHit::Bri => {
                                let b = (((lx - layout.bri_track.x) as f32 / layout.bri_track.w.max(1) as f32).clamp(0.0, 1.0) * 100.0).round() as i32;
                                brightness = Some(b);
                                let _ = action_req_tx.send(ActionReq::SetBrightness(b));
                            }
                            PanelHit::AppVol(aid) => {
                                if let Some((_, _, r)) = layout.mix_rows.iter().find(|(k, id, _)| k.starts_with("app:") && *id == *aid) {
                                    let tr = app_track(*r);
                                    let v = ((lx - tr.x) as f32 / tr.w.max(1) as f32).clamp(0.0, 1.0);
                                    let v = (v * 100.0).round() / 100.0;
                                    if let Some(a) = mixer.apps.iter_mut().find(|a| a.id == *aid) {
                                        a.volume = v;
                                    }
                                    let _ = action_req_tx.send(ActionReq::SetAppVolume(*aid, v));
                                }
                            }
                            _ => {}
                        }
                        need_panel_repaint = true;
                        continue;
                    }
                    if let Some(PanelHit::Card(uid)) = h {
                        swipe = Some((uid, lx, 0));
                    }
                    if edit_tiles {
                        if let Some(PanelHit::Tile(ref tid)) = h {
                            tile_drag = Some((tid.clone(), (lx, ly), false));
                        }
                    }
                    pressed = h;
                    need_panel_repaint = true;
                }
                Event::ButtonRelease(e) => {
                    let (gox, goy) = if e.event == panel_win {
                        panel_glass.card_offset()
                    } else {
                        (0, 0)
                    };
                    let lx = ((e.event_x as i32 - gox) as f32 / scale).round() as i32;
                    let ly = ((e.event_y as i32 - goy) as f32 / scale).round() as i32;

                    // Toast button release (interactive action buttons + close + body click!)
                    if let Some(idx) =
                        toast_slots.iter().position(|s| s.win == e.event && s.visible)
                    {
                        let pr = toast_slots[idx].pressed.take();
                        if e.detail != 1 {
                            continue;
                        }
                        let h = toast_slots[idx]
                            .layout
                            .as_ref()
                            .and_then(|l| l.hit_test(lx, ly));
                        if h.is_none() || h != pr {
                            continue;
                        }
                        let Some(ent) = toast_slots[idx].entry.clone() else {
                            continue;
                        };
                        match h.unwrap() {
                            ToastHit::Close => {
                                // Normal toast hides (stays in Action Center); CRITICAL toast dismisses + NotificationClosed(2)!
                                if ent.urgency >= 2 {
                                    expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                                    if let Some(rem) = store.remove(ent.uid, true) {
                                        handle_trashed(vec![rem], &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                                    }
                                    save_due = Some(Instant::now() + Duration::from_millis(400));
                                }
                                remove_toast_uid(
                                    ent.uid,
                                    &conn,
                                    &mut toast_slots,
                                    &mut toast_queue,
                                    &store,
                                    &settings,
                                    &mut text_engine,
                                    &mut icon_loader,
                                    &toast_corner,
                                    &mut theme_cache,
                                    panel_open,
                                    &mut toasts_shown_count,
                                );
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                            }
                            ToastHit::Options => {
                                open_toast_menu(
                                    idx,
                                    &ent,
                                    e.root_x as i32,
                                    e.root_y as i32,
                                    &conn,
                                    &mut toast_slots,
                                    &mut toast_queue,
                                    &mut store,
                                    &settings,
                                    &mut text_engine,
                                    &mut icon_loader,
                                    &toast_corner,
                                    &mut theme_cache,
                                    panel_open,
                                    &mut toasts_shown_count,
                                    &mut quiet_apps,
                                    &mut muted_apps,
                                    &mut muted_list,
                                    &mut quiet_list,
                                    &mut undo_close,
                                    &mut undo_until,
                                    &dbus_handle,
                                    &mut closed_now_count,
                                    &mut save_due,
                                );
                            }
                            ToastHit::Btn(action_key) => {
                                remove_toast_uid(
                                    ent.uid,
                                    &conn,
                                    &mut toast_slots,
                                    &mut toast_queue,
                                    &store,
                                    &settings,
                                    &mut text_engine,
                                    &mut icon_loader,
                                    &toast_corner,
                                    &mut theme_cache,
                                    panel_open,
                                    &mut toasts_shown_count,
                                );
                                if ent.nid != 0 {
                                    emit_action(ent.nid, &action_key, &dbus_handle, &mut invoked_log);
                                    if !ent.resident {
                                        emit_closed(ent.nid, 2, &dbus_handle);
                                    }
                                }
                                store.remove(ent.uid, false);
                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                            }
                            ToastHit::Body => {
                                remove_toast_uid(
                                    ent.uid,
                                    &conn,
                                    &mut toast_slots,
                                    &mut toast_queue,
                                    &store,
                                    &settings,
                                    &mut text_engine,
                                    &mut icon_loader,
                                    &toast_corner,
                                    &mut theme_cache,
                                    panel_open,
                                    &mut toasts_shown_count,
                                );
                                let has_default = ent.actions.iter().any(|(k, _)| k == "default");
                                if ent.nid != 0 {
                                    if has_default {
                                        emit_action(ent.nid, "default", &dbus_handle, &mut invoked_log);
                                        if !ent.resident {
                                            emit_closed(ent.nid, 2, &dbus_handle);
                                        }
                                    } else if !ent.resident {
                                        emit_closed(ent.nid, 2, &dbus_handle);
                                    }
                                }
                                store.remove(ent.uid, false);
                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                            }
                        }
                        continue;
                    }

                    if e.event != panel_win || !panel_open {
                        continue;
                    }
                    if e.detail != 1 {
                        continue;
                    }

                    if sb_drag.is_some() {
                        sb_drag = None;
                        need_panel_repaint = true;
                        continue;
                    }
                    if let Some(d) = drag.take() {
                        match d {
                            PanelHit::Vol => {
                                let v = ((lx - layout.vol_track.x) as f32 / layout.vol_track.w.max(1) as f32).clamp(0.0, 1.0);
                                let v = (v * 100.0).round() / 100.0;
                                volume = Some((v, volume.is_some_and(|(_, m)| m)));
                                let _ = action_req_tx.send(ActionReq::SetVolume(v));
                            }
                            PanelHit::Bri => {
                                let b = (((lx - layout.bri_track.x) as f32 / layout.bri_track.w.max(1) as f32).clamp(0.0, 1.0) * 100.0).round() as i32;
                                brightness = Some(b);
                                let _ = action_req_tx.send(ActionReq::SetBrightness(b));
                            }
                            PanelHit::AppVol(aid) => {
                                if let Some((_, _, r)) = layout.mix_rows.iter().find(|(k, id, _)| k.starts_with("app:") && *id == aid) {
                                    let tr = app_track(*r);
                                    let v = ((lx - tr.x) as f32 / tr.w.max(1) as f32).clamp(0.0, 1.0);
                                    let v = (v * 100.0).round() / 100.0;
                                    if let Some(a) = mixer.apps.iter_mut().find(|a| a.id == aid) {
                                        a.volume = v;
                                    }
                                    let _ = action_req_tx.send(ActionReq::SetAppVolume(aid, v));
                                }
                            }
                            _ => {}
                        }
                        need_panel_repaint = true;
                        continue;
                    }
                    if let Some((suid, _, sdx)) = swipe.take() {
                        if sdx > 0 {
                            pressed = None;
                            if sdx >= SWIPE_DISMISS {
                                expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                                if let Some(rem) = store.remove(suid, true) {
                                    handle_trashed(vec![rem], &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                                    save_due = Some(Instant::now() + Duration::from_millis(400));
                                    publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                                }
                            }
                            need_panel_repaint = true;
                            continue;
                        }
                    }
                    if let Some((_, _, dragged)) = tile_drag.take() {
                        if dragged {
                            if tile_order_dirty {
                                save_cfg_fields(&[("tiles", json!(tile_order))]);
                                tile_order_dirty = false;
                            }
                            pressed = None;
                            need_panel_repaint = true;
                            continue;
                        }
                    }

                    let pr = pressed.take();
                    need_panel_repaint = true;
                    let h = layout.hit_test(lx, ly);
                    if h.is_none() || h != pr {
                        continue;
                    }
                    let clicked_hit = h.unwrap();
                    if !matches!(&clicked_hit, PanelHit::Tile(id) if id == "screen_off") {
                        screen_off_armed_until = None;
                    }
                    match clicked_hit {
                        PanelHit::Card(uid) => {
                            if let Some(ent) = store.get(uid).cloned() {
                                hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                let has_default = ent.actions.iter().any(|(k, _)| k == "default");
                                if ent.nid != 0 {
                                    if has_default {
                                        emit_action(ent.nid, "default", &dbus_handle, &mut invoked_log);
                                        if !ent.resident {
                                            emit_closed(ent.nid, 2, &dbus_handle);
                                        }
                                    } else if !ent.resident {
                                        emit_closed(ent.nid, 2, &dbus_handle);
                                    }
                                }
                                store.remove(uid, false);
                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), false, &dbus_handle);
                            }
                        }
                        PanelHit::CardBtn(uid, key) => {
                            if let Some(ent) = store.get(uid).cloned() {
                                hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                if ent.nid != 0 {
                                    emit_action(ent.nid, &key, &dbus_handle, &mut invoked_log);
                                    if !ent.resident {
                                        emit_closed(ent.nid, 2, &dbus_handle);
                                    }
                                }
                                store.remove(uid, false);
                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), false, &dbus_handle);
                            }
                        }
                        PanelHit::CardClose(uid) => {
                            expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                            if let Some(rem) = store.remove(uid, true) {
                                handle_trashed(vec![rem], &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                            }
                        }
                        PanelHit::CardChev(uid) => {
                            if !expanded.remove(&uid) {
                                expanded.insert(uid);
                            }
                        }
                        PanelHit::CardLink(uid, idx) => {
                            if let Some(url) = store.get(uid).and_then(|e| e.links.get(idx)).cloned() {
                                hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                spawn_detached("xdg-open", &[&url]);
                            }
                        }
                        PanelHit::More(key) => {
                            pending_scroll_anchor = layout.rows.iter().find_map(|r| match &r.kind {
                                RowKind::More { key: k, .. } if k == &key => {
                                    Some((key.clone(), layout.list_top + r.y))
                                }
                                _ => None,
                            });
                            if !open_groups.remove(&key) {
                                open_groups.insert(key);
                            }
                            hover = None;
                        }
                        PanelHit::GroupClose(key) => {
                            expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                            let gone = store.remove_group(&key, true);
                            handle_trashed(gone, &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                            save_due = Some(Instant::now() + Duration::from_millis(400));
                            publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                        }
                        PanelHit::ClearAll => {
                            expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                            let now = now_unix();
                            let uids: Vec<u64> = store
                                .entries
                                .iter()
                                .filter(|e| e.snooze_until <= now)
                                .map(|e| e.uid)
                                .collect();
                            let mut gone = Vec::new();
                            for u in uids {
                                if let Some(e) = store.remove(u, true) {
                                    gone.push(e);
                                }
                            }
                            handle_trashed(gone, &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                            save_due = Some(Instant::now() + Duration::from_millis(400));
                            publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                        }
                        PanelHit::Undo => {
                            undo_until = None;
                            undo_close.clear();
                            store.undo();
                            save_due = Some(Instant::now() + Duration::from_millis(400));
                            publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                        }
                        PanelHit::SearchPc => {
                            let q = filter.trim().to_string();
                            hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                            if q.is_empty() {
                                spawn_detached("nfua-search", &["--show"]);
                            } else {
                                spawn_detached("nfua-search", &["--query", &q]);
                            }
                        }
                        PanelHit::Load => {
                            hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                            spawn_detached("nfua-taskmgr", &["--show", "performance"]);
                        }
                        PanelHit::Awake => {
                            if caffeine.active {
                                caffeine.stop();
                            } else {
                                caffeine.start(0.0);
                            }
                        }
                        PanelHit::AwakeDrop => {
                            grab_guard.take();
                            theme_cache.refresh();
                            let is_light = theme_cache.snapshot().shell_mode == ThemeMode::Light;
                            let ar_p = layout.awake_rect.to_phys(scale);
                            let mx = panel_geom.0 + ar_p.x;
                            let my = panel_geom.1 + ar_p.bottom() + (2.0 * scale).round() as i32;
                            let now = now_unix();
                            let mut items = vec![
                                MenuItem::action("30m", i18n::tr("For 30 minutes")),
                                MenuItem::action("1h", i18n::tr("For 1 hour")),
                                MenuItem::action("indef", i18n::tr("Until turned off")),
                            ];
                            if caffeine.active {
                                items.push(MenuItem::Separator);
                                items.push(MenuItem::action("off", i18n::tr("Turn off")));
                            }
                            let mut repaint_host = || {
                                let _ = panel_surf.present(&conn, panel_win, panel_gc, depth);
                                let _ = conn.flush();
                            };
                            if let Some(ref mut eng) = text_engine {
                                if let Some(ch) = show_context_menu_with_expose(
                                    &conn, screen_num, eng, &mut icon_loader, &items,
                                    mx, my, scale, None, Some(is_light), Some(&mut repaint_host),
                                ) {
                                    match ch.as_str() {
                                        "30m" => caffeine.start(now + 1800.0),
                                        "1h" => caffeine.start(now + 3600.0),
                                        "indef" => caffeine.start(0.0),
                                        "off" => caffeine.stop(),
                                        _ => {}
                                    }
                                }
                            }
                            if panel_open {
                                grab_guard = Some(PanelGrab::acquire(&conn, panel_win));
                            }
                        }
                        PanelHit::Speaker => {
                            if let Some((v, m)) = volume {
                                volume = Some((v, !m));
                                let _ = action_req_tx.send(ActionReq::SetMute(!m));
                            }
                        }
                        PanelHit::Sun => {
                            if let Some(b) = brightness {
                                let nb = if b > 80 { 60 } else { 100 };
                                brightness = Some(nb);
                                let _ = action_req_tx.send(ActionReq::SetBrightness(nb));
                            }
                        }
                        PanelHit::MixChev => {
                            mixer_open = !mixer_open;
                            if mixer_open {
                                let _ = action_req_tx.send(ActionReq::ReadMixer);
                            }
                            hover = None;
                        }
                        PanelHit::Sink(sname) => {
                            for s in &mut mixer.sinks {
                                s.default = s.name == sname;
                            }
                            let _ = action_req_tx.send(ActionReq::SetDefaultSink(sname));
                        }
                        PanelHit::AppName(aid) => {
                            if let Some(a) = mixer.apps.iter_mut().find(|a| a.id == aid) {
                                a.muted = !a.muted;
                                let _ = action_req_tx.send(ActionReq::SetAppMute(aid, a.muted));
                            }
                        }
                        PanelHit::Media => {
                            if let Some(bus) = media.as_ref().map(|m| m.bus.clone()) {
                                hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                let _ = action_req_tx.send(ActionReq::MediaRaise(bus));
                            }
                        }
                        PanelHit::MediaPlay => {
                            if let Some(ref mut m) = media {
                                let bus = m.bus.clone();
                                m.status = if m.status == "Playing" {
                                    "Paused".into()
                                } else {
                                    "Playing".into()
                                };
                                let _ = action_req_tx.send(ActionReq::MediaCmd { bus, what: "PlayPause" });
                            }
                        }
                        PanelHit::MediaPrev => {
                            if let Some(ref m) = media {
                                let _ = action_req_tx.send(ActionReq::MediaCmd {
                                    bus: m.bus.clone(),
                                    what: "Previous",
                                });
                            }
                        }
                        PanelHit::MediaNext => {
                            if let Some(ref m) = media {
                                let _ = action_req_tx.send(ActionReq::MediaCmd {
                                    bus: m.bus.clone(),
                                    what: "Next",
                                });
                            }
                        }
                        PanelHit::SubClose => {
                            sub_panel = SubPanel::None;
                            hover = None;
                        }
                        PanelHit::SubRefresh => {
                            match sub_panel {
                                SubPanel::Wifi => {
                                    let _ = action_req_tx.send(ActionReq::ReadWifiPicker);
                                }
                                SubPanel::Bluetooth => {
                                    let _ = action_req_tx.send(ActionReq::ReadBtPicker);
                                }
                                SubPanel::None => {}
                            }
                        }
                        PanelHit::SubPower => {
                            match sub_panel {
                                SubPanel::Wifi => {
                                    let next = !wifi_snap.powered;
                                    wifi_snap.powered = next;
                                    let _ = action_req_tx.send(ActionReq::WifiPower(next));
                                }
                                SubPanel::Bluetooth => {
                                    let next = !bt_snap.powered;
                                    bt_snap.powered = next;
                                    let _ = action_req_tx.send(ActionReq::BtPower(next));
                                }
                                SubPanel::None => {}
                            }
                        }
                        PanelHit::SubAllSettings => {
                            let page = match sub_panel {
                                SubPanel::Bluetooth => "bluetooth",
                                _ => "network",
                            };
                            sub_panel = SubPanel::None;
                            hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                            spawn_detached("nfua-settings", &["--page", page]);
                        }
                        PanelHit::WifiApRow(ssid) => {
                            let is_active = wifi_snap
                                .aps
                                .iter()
                                .find(|a| a.ssid == ssid)
                                .is_some_and(|a| a.active);
                            let _ = action_req_tx.send(ActionReq::WifiToggleAp {
                                ssid,
                                disconnect: is_active,
                            });
                        }
                        PanelHit::BtDevRow(addr) => {
                            let is_conn = bt_snap
                                .devices
                                .iter()
                                .find(|d| d.address == addr)
                                .is_some_and(|d| d.connected);
                            let _ = action_req_tx.send(ActionReq::BtToggleDev {
                                addr,
                                disconnect: is_conn,
                            });
                        }
                        PanelHit::TileChev(tid) => {
                            if tid == "wifi" {
                                if sub_panel == SubPanel::Wifi {
                                    sub_panel = SubPanel::None;
                                } else {
                                    sub_panel = SubPanel::Wifi;
                                    let _ = action_req_tx.send(ActionReq::ReadWifiPicker);
                                }
                                hover = None;
                            } else if tid == "bluetooth" {
                                if sub_panel == SubPanel::Bluetooth {
                                    sub_panel = SubPanel::None;
                                } else {
                                    sub_panel = SubPanel::Bluetooth;
                                    let _ = action_req_tx.send(ActionReq::ReadBtPicker);
                                }
                                hover = None;
                            }
                        }
                        PanelHit::Collapse => {
                            if edit_tiles {
                                edit_tiles = false;
                                save_cfg_fields(&[("tiles", json!(tile_order))]);
                                tile_order_dirty = false;
                            } else {
                                collapsed = !collapsed;
                                save_cfg_fields(&[("collapsed", json!(collapsed))]);
                            }
                            hover = None;
                        }
                        PanelHit::Edit => {
                            edit_tiles = !edit_tiles;
                            if !edit_tiles {
                                save_cfg_fields(&[("tiles", json!(tile_order))]);
                                tile_order_dirty = false;
                            }
                            hover = None;
                        }
                        PanelHit::Unpin(tid) => {
                            tile_order.retain(|x| x != &tid);
                            tiles.retain(|t| t.id != tid);
                            save_cfg_fields(&[("tiles", json!(tile_order))]);
                            tile_order_dirty = false;
                            hover = None;
                        }
                        PanelHit::AddTile => {
                            grab_guard.take();
                            theme_cache.refresh();
                            let is_light = theme_cache.snapshot().shell_mode == ThemeMode::Light;
                            let items: Vec<MenuItem> = TILE_IDS
                                .iter()
                                .filter(|id| !tile_order.iter().any(|x| x == **id) && system::tile_present(id))
                                .map(|id| MenuItem::action(*id, tile_meta(id).0))
                                .collect();
                            if !items.is_empty() {
                                let mut repaint_host = || {
                                    let _ = panel_surf.present(&conn, panel_win, panel_gc, depth);
                                    let _ = conn.flush();
                                };
                                if let Some(ref mut eng) = text_engine {
                                    if let Some(ch) = show_context_menu_with_expose(
                                        &conn, screen_num, eng, &mut icon_loader, &items,
                                        e.root_x as i32, e.root_y as i32, scale, None, Some(is_light), Some(&mut repaint_host),
                                    ) {
                                        tile_order.push(ch.clone());
                                        save_cfg_fields(&[("tiles", json!(tile_order))]);
                                        tile_order_dirty = false;
                                        let dnd_on = dnd_active(&focus_dnd);
                                        tiles.push(make_initial_tile(&ch, dnd_on, dnd_sub(&focus_dnd)));
                                        let _ = refresh_req_tx.send(RefreshReq {
                                            tile_order: tile_order.clone(),
                                            dnd_on,
                                            dnd_sub: dnd_sub(&focus_dnd),
                                            want_mixer: mixer_open,
                                        });
                                    }
                                }
                            }
                            if panel_open {
                                grab_guard = Some(PanelGrab::acquire(&conn, panel_win));
                            }
                        }
                        PanelHit::Tile(tid) => {
                            if !edit_tiles {
                                if tid == "dnd" {
                                    let on = focus_dnd.toggle_manual_dnd();
                                    save_cfg_fields(&[("dnd", json!(on)), ("dnd_until", json!(0.0))]);
                                    publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                                } else if tid == "connect" {
                                    if sub_panel == SubPanel::Bluetooth {
                                        sub_panel = SubPanel::None;
                                    } else {
                                        sub_panel = SubPanel::Bluetooth;
                                        let _ = action_req_tx.send(ActionReq::ReadBtPicker);
                                    }
                                    hover = None;
                                } else if tid == "screen_off" {
                                    // 2-click safety arm (3 s window) so misclicking next to Microphone/Clipboard
                                    // never blanks the monitor accidentally.
                                    let armed = screen_off_armed_until
                                        .is_some_and(|until| Instant::now() < until);
                                    if armed {
                                        screen_off_armed_until = None;
                                        hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                        let _ = action_req_tx.send(ActionReq::ActivateTile { tid, cur: None });
                                    } else {
                                        screen_off_armed_until =
                                            Some(Instant::now() + Duration::from_secs(3));
                                    }
                                } else if let Some(idx) = tiles.iter().position(|t| t.id == tid) {
                                    let cur = tiles[idx].on;
                                    let close_first = tiles[idx].close_first || tiles[idx].opens || !tiles[idx].toggle;
                                    if close_first {
                                        hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                        let _ = action_req_tx.send(ActionReq::ActivateTile { tid, cur });
                                    } else {
                                        if let Some(on) = cur {
                                            tiles[idx].on = Some(!on);
                                        }
                                        let _ = action_req_tx.send(ActionReq::ActivateTile { tid, cur });
                                    }
                                }
                            }
                        }
                        PanelHit::Manage => {
                            grab_guard.take();
                            theme_cache.refresh();
                            let is_light = theme_cache.snapshot().shell_mode == ThemeMode::Light;
                            let mr_p = layout.manage_rect.to_phys(scale);
                            let mx = panel_geom.0 + mr_p.right() - (220.0 * scale).round() as i32;
                            let my = panel_geom.1 + mr_p.bottom();
                            let fchoices = focus_choices(now_unix());
                            let loc_en = i18n::active_locale() == "en";
                            let off_items: Vec<MenuItem> = if muted_list.is_empty() {
                                vec![MenuItem::action("none", i18n::tr("None")).with_enabled(false)]
                            } else {
                                muted_list
                                    .iter()
                                    .map(|(k, n)| {
                                        let lbl = if loc_en {
                                            format!("Turn on {n}")
                                        } else {
                                            format!("{}: {n}", i18n::tr("Turn on"))
                                        };
                                        MenuItem::action(format!("unmute:{k}"), lbl)
                                    })
                                    .collect()
                            };
                            let quiet_items: Vec<MenuItem> = if quiet_list.is_empty() {
                                vec![MenuItem::action("none", i18n::tr("None")).with_enabled(false)]
                            } else {
                                quiet_list
                                    .iter()
                                    .map(|(k, n)| {
                                        let lbl = if loc_en {
                                            format!("Show toasts from {n} again")
                                        } else {
                                            format!("{}: {n}", i18n::tr("Turn on"))
                                        };
                                        MenuItem::action(format!("unquiet:{k}"), lbl)
                                    })
                                    .collect()
                            };
                            let mut fm_items: Vec<MenuItem> = fchoices
                                .iter()
                                .enumerate()
                                .map(|(i, (l, _))| MenuItem::action(format!("focus:{i}"), *l))
                                .collect();
                            fm_items.push(MenuItem::Separator);
                            fm_items.push(MenuItem::action("focus:on", i18n::tr("Until I turn it off")));
                            fm_items.push(MenuItem::action("focus:off", i18n::tr("Off")).with_enabled(focus_dnd.manual_dnd));

                            let mut items = vec![
                                MenuItem::submenu(i18n::tr("Turned-off apps"), off_items),
                                MenuItem::submenu(i18n::tr("Quiet apps"), quiet_items),
                                MenuItem::submenu(i18n::tr("Focus assist"), fm_items),
                            ];
                            let sn = store.snoozed_count(now_unix());
                            if sn > 0 {
                                let wake_lbl = if loc_en {
                                    format!("Show {sn} reminder{} now", if sn == 1 { "" } else { "s" })
                                } else {
                                    format!("{} ({sn})", i18n::tr("Remind me"))
                                };
                                items.push(MenuItem::action("wake_all", wake_lbl));
                            }
                            let over_fs = settings.get("toasts_over_fullscreen").and_then(|v| v.as_bool()).unwrap_or(false);
                            let low_t = settings.get("low_urgency_toasts").and_then(|v| v.as_bool()).unwrap_or(false);
                            items.push(MenuItem::Separator);
                            items.push(
                                MenuItem::action("toggle_fs", i18n::tr("Toasts over full-screen windows"))
                                    .with_mark(if over_fs { MenuMark::Check } else { MenuMark::None }),
                            );
                            items.push(
                                MenuItem::action("toggle_low", i18n::tr("Toasts for low-priority notifications"))
                                    .with_mark(if low_t { MenuMark::Check } else { MenuMark::None }),
                            );
                            items.push(MenuItem::action("edit_tiles", i18n::tr("Edit quick actions")));
                            items.push(MenuItem::action("notif_settings", i18n::tr("Notification settings")));
                            items.push(MenuItem::action("taskmgr", i18n::tr("Task Manager")));

                            let mut repaint_host = || {
                                let _ = panel_surf.present(&conn, panel_win, panel_gc, depth);
                                let _ = conn.flush();
                            };
                            if let Some(ref mut eng) = text_engine {
                                if let Some(ch) = show_context_menu_with_expose(
                                    &conn, screen_num, eng, &mut icon_loader, &items,
                                    mx, my, scale, None, Some(is_light), Some(&mut repaint_host),
                                ) {
                                    if let Some(k) = ch.strip_prefix("unmute:") {
                                        muted_list.retain(|(ek, _)| ek != k);
                                        save_cfg_fields(&[("muted", json!(muted_list))]);
                                    } else if let Some(k) = ch.strip_prefix("unquiet:") {
                                        quiet_list.retain(|(ek, _)| ek != k);
                                        save_cfg_fields(&[("quiet", json!(quiet_list))]);
                                    } else if ch == "focus:on" {
                                        focus_dnd.set_manual_dnd(true, 0.0);
                                        save_cfg_fields(&[("dnd", json!(true)), ("dnd_until", json!(0.0))]);
                                    } else if ch == "focus:off" {
                                        focus_dnd.set_manual_dnd(false, 0.0);
                                        save_cfg_fields(&[("dnd", json!(false)), ("dnd_until", json!(0.0))]);
                                    } else if let Some(fi) = ch.strip_prefix("focus:").and_then(|s| s.parse::<usize>().ok()) {
                                        if let Some(&(_, until)) = fchoices.get(fi) {
                                            focus_dnd.set_manual_dnd(true, until);
                                            save_cfg_fields(&[("dnd", json!(true)), ("dnd_until", json!(until))]);
                                        }
                                    } else if ch == "wake_all" {
                                        store.wake_all(now_unix());
                                        save_due = Some(Instant::now() + Duration::from_millis(400));
                                    } else if ch == "toggle_fs" {
                                        settings.insert("toasts_over_fullscreen".into(), json!(!over_fs));
                                        save_cfg_fields(&[("toasts_over_fullscreen", json!(!over_fs))]);
                                    } else if ch == "toggle_low" {
                                        settings.insert("low_urgency_toasts".into(), json!(!low_t));
                                        save_cfg_fields(&[("low_urgency_toasts", json!(!low_t))]);
                                    } else if ch == "edit_tiles" {
                                        edit_tiles = !edit_tiles;
                                        if !edit_tiles {
                                            save_cfg_fields(&[("tiles", json!(tile_order))]);
                                            tile_order_dirty = false;
                                        }
                                    } else if ch == "notif_settings" {
                                        hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                        spawn_detached("nfua-settings", &["--page", "notifications"]);
                                    } else if ch == "taskmgr" {
                                        hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                        spawn_detached("nfua-taskmgr", &["--show", "processes"]);
                                    }
                                }
                            }
                            if panel_open {
                                grab_guard = Some(PanelGrab::acquire(&conn, panel_win));
                            }
                        }
                        _ => {}
                    }
                }
                Event::KeyPress(e) if panel_open => {
                    let kc = e.detail;
                    let shift = (u16::from(e.state) & 1) != 0;
                    let ctrl_alt_super = (u16::from(e.state) & (4 | 8 | 64)) != 0;
                    if phys_keys.is_keycode(kc, XK_ESCAPE) {
                        if sub_panel != SubPanel::None {
                            sub_panel = SubPanel::None;
                            hover = None;
                            need_panel_repaint = true;
                        } else if edit_tiles {
                            edit_tiles = false;
                            tile_drag = None;
                            save_cfg_fields(&[("tiles", json!(tile_order))]);
                            tile_order_dirty = false;
                            hover = None;
                            need_panel_repaint = true;
                        } else if screen_off_armed_until.is_some() {
                            screen_off_armed_until = None;
                            need_panel_repaint = true;
                        } else if !filter.is_empty() {
                            filter.clear();
                            sel = None;
                            need_panel_repaint = true;
                        } else {
                            hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                            publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), false, &dbus_handle);
                        }
                    } else if phys_keys.is_keycode(kc, XK_UP) || phys_keys.is_keycode(kc, XK_DOWN) {
                        let uids = layout.card_uids();
                        if !uids.is_empty() {
                            let step = if phys_keys.is_keycode(kc, XK_UP) { -1i32 } else { 1i32 };
                            let idx = match sel.and_then(|u| uids.iter().position(|x| *x == u)) {
                                Some(i) => ((i as i32) + step).clamp(0, uids.len() as i32 - 1) as usize,
                                None => if step < 0 { uids.len() - 1 } else { 0 },
                            };
                            let target_uid = uids[idx];
                            sel = Some(target_uid);
                            scroll = scroll_to_reveal_card(&layout, scroll, target_uid);
                            need_panel_repaint = true;
                        }
                    } else if phys_keys.is_keycode(kc, XK_DELETE) {
                        let target = sel.or(match hover {
                            Some(PanelHit::Card(u) | PanelHit::CardClose(u)) => Some(u),
                            _ => None,
                        });
                        if let Some(uid) = target {
                            expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                            if let Some(rem) = store.remove(uid, true) {
                                handle_trashed(vec![rem], &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                if sel == Some(uid) {
                                    sel = None;
                                }
                                need_panel_repaint = true;
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                            }
                        }
                    } else if phys_keys.is_keycode(kc, XK_RETURN) {
                        if let Some(uid) = sel {
                            if let Some(ent) = store.get(uid).cloned() {
                                hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                                let has_def = ent.actions.iter().any(|(k, _)| k == "default");
                                if ent.nid != 0 {
                                    if has_def {
                                        emit_action(ent.nid, "default", &dbus_handle, &mut invoked_log);
                                        if !ent.resident {
                                            emit_closed(ent.nid, 2, &dbus_handle);
                                        }
                                    } else if !ent.resident {
                                        emit_closed(ent.nid, 2, &dbus_handle);
                                    }
                                }
                                store.remove(uid, false);
                                save_due = Some(Instant::now() + Duration::from_millis(400));
                                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), false, &dbus_handle);
                            }
                        } else if !filter.trim().is_empty() {
                            let q = filter.trim().to_string();
                            hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                            spawn_detached("nfua-search", &["--query", &q]);
                        }
                    } else if phys_keys.is_keycode(kc, XK_BACKSPACE) {
                        if !filter.is_empty() {
                            filter.pop();
                            sel = None;
                            need_panel_repaint = true;
                        }
                    } else if phys_keys.is_keycode(kc, XK_TAB) {
                        // Tab must not toggle tile edit mode unexpectedly.
                    } else if !ctrl_alt_super {
                        if let Some(ch) = keycode_to_char(&conn, kc, shift) {
                            if !ch.is_control() && !(filter.is_empty() && ch.is_whitespace()) && filter.chars().count() < 60 {
                                filter.push(ch);
                                sel = None;
                                need_panel_repaint = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if glass_coalescer.take_due_refresh(
            panel_open,
            panel_glass.is_active(),
            fullscreen_active,
            Instant::now(),
        ) && panel_glass.refresh_from_wallpaper_shm(
            &mut blur_reader,
            panel_geom.0,
            panel_geom.1,
            glass_coalescer.cfg,
        ) {
            need_panel_repaint = true;
        }

        // 4. Unix socket IPC commands
        let mut quit_after = false;
        let mut settings_changed = false;
        let mut theme_changed = theme_cache.refresh();
        let mut want_open = false;
        let mut want_toggle = false;
        let _ = server.poll_once(|line, _peer| {
            let trimmed = line.trim();
            if let Some(r) = cli::serve_hook(
                trimmed,
                &keys,
                || keys.effective(&config::read(&cfg_path)),
                |k, v| {
                    let mut obj = Map::new();
                    obj.insert(k.to_string(), v);
                    let res = config::merge_write(&cfg_path, &obj, &[], true)
                        .map(|_| ())
                        .map_err(|e| e.to_string());
                    settings_changed = true;
                    res
                },
                || {
                    let now = now_unix();
                    let dnd_on = dnd_active(&focus_dnd);
                    let toast_open = toast_slots.iter().any(|s| s.visible);
                    let mut st = Map::new();
                    st.insert("visible".into(), json!(panel_open));
                    st.insert("toast_open".into(), json!(toast_open));
                    st.insert("unseen".into(), json!(store.unseen(seen_uid, now)));
                    st.insert("entries".into(), json!(store.count()));
                    st.insert("dnd".into(), json!(dnd_on));
                    st.insert("dnd_own".into(), json!(focus_dnd.manual_dnd));
                    st.insert("auto_focus_active".into(), json!(focus_dnd.auto_focus_active));
                    st.insert("auto_focus_profile".into(), json!(focus_dnd.auto_focus_profile));
                    st.insert("keep_awake".into(), json!(caffeine.active));
                    st.insert("volume".into(), json!(volume.map(|(v, _)| (v * 100.0).round() as i32)));
                    st.insert("brightness".into(), json!(brightness));
                    st.insert("ram_pct".into(), json!(system::read_ram_pct().unwrap_or(0)));
                    st.insert(
                        "dbus_ready".into(),
                        json!(dbus_handle
                            .as_ref()
                            .is_some_and(|d| d.ready.load(Ordering::Relaxed))),
                    );
                    st.insert("open_ms".into(), json!(open_ms));
                    st.insert(
                        "grab_keyboard".into(),
                        json!(grab_guard.as_ref().is_some_and(|g| g.kbd)),
                    );
                    st.insert(
                        "grab_pointer".into(),
                        json!(grab_guard.as_ref().is_some_and(|g| g.ptr)),
                    );
                    let toast_shm: u32 = toast_slots
                        .iter()
                        .map(|s| s.surf.width() * s.surf.height() * 4)
                        .sum();
                    st.insert(
                        "shm_bytes".into(),
                        json!(panel_surf.width() * panel_surf.height() * 4 + toast_shm),
                    );
                    st
                },
            ) {
                return Some(r);
            }

            let mut parts = trimmed.splitn(2, ' ');
            let verb = parts.next().unwrap_or("").to_uppercase();
            let rest = parts.next().unwrap_or("").trim();
            match verb.as_str() {
                "PING" => Some("PONG".into()),
                "SHOW" => {
                    want_open = true;
                    Some("OK".into())
                }
                "TOGGLE" => {
                    want_toggle = true;
                    Some("OK".into())
                }
                "HIDE" => {
                    hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                    publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), false, &dbus_handle);
                    Some("OK".into())
                }
                "CLEAR" => {
                    expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
                    let now = now_unix();
                    let uids: Vec<u64> = store.entries.iter().filter(|e| e.snooze_until <= now).map(|e| e.uid).collect();
                    let mut gone = Vec::new();
                    for u in uids {
                        if let Some(e) = store.remove(u, true) {
                            gone.push(e);
                        }
                    }
                    handle_trashed(gone, &mut store, &mut undo_close, &mut undo_until, &dbus_handle, &mut closed_now_count);
                    hide_all_toasts(&conn, &mut toast_slots, &mut toast_queue, panel_open, &mut icon_loader);
                    save_due = Some(Instant::now() + Duration::from_millis(400));
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                    Some("OK".into())
                }
                "UNDO" => {
                    undo_until = None;
                    undo_close.clear();
                    store.undo();
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    Some("OK".into())
                }
                "WAKE" => {
                    store.wake_all(now_unix());
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    Some("OK".into())
                }
                "TOGGLE_DND" | "TOGGLE_FOCUS_ASSIST" => {
                    let on = focus_dnd.toggle_manual_dnd();
                    save_cfg_fields(&[("dnd", json!(on)), ("dnd_until", json!(0.0))]);
                    if on {
                        hide_non_critical_toasts(&conn, &mut toast_slots, &mut toast_queue, panel_open, &mut icon_loader);
                    }
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                    Some("OK".into())
                }
                "SET_DND" => {
                    let on = matches!(rest.to_lowercase().as_str(), "1" | "true" | "on" | "yes");
                    focus_dnd.set_manual_dnd(on, 0.0);
                    save_cfg_fields(&[("dnd", json!(on)), ("dnd_until", json!(0.0))]);
                    if on {
                        hide_non_critical_toasts(&conn, &mut toast_slots, &mut toast_queue, panel_open, &mut icon_loader);
                    }
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                    Some("OK".into())
                }
                "FOCUS_ON" | "DND_AUTO_ON" => {
                    focus_dnd.set_auto_focus(true, rest);
                    hide_non_critical_toasts(&conn, &mut toast_slots, &mut toast_queue, panel_open, &mut icon_loader);
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                    Some("OK".into())
                }
                "FOCUS_OFF" | "DND_AUTO_OFF" => {
                    focus_dnd.set_auto_focus(false, "");
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), panel_open, &dbus_handle);
                    Some("OK".into())
                }
                "REFRESH" => {
                    let dnd_on = dnd_active(&focus_dnd);
                    refresh_panel_data(
                        &tile_order,
                        &mut tiles,
                        dnd_on,
                        dnd_sub(&focus_dnd),
                        &mut sampler,
                        &mut volume,
                        &mut brightness,
                        &mut load,
                        &mut glance,
                        &mut media,
                        mixer_open,
                        &mut mixer,
                    );
                    if panel_open {
                        need_panel_repaint = true;
                    }
                    Some("OK".into())
                }
                "STATS" => {
                    if theme_cache.refresh() {
            glass_coalescer.sync_config(glass::current_config());
                        theme_changed = true;
                    }
                    let now = now_unix();
                    let t_uids: Vec<u64> = toast_slots
                        .iter()
                        .filter_map(|s| if s.visible { s.entry.as_ref().map(|e| e.uid) } else { None })
                        .collect();
                    let t_geoms: Vec<Value> = toast_slots
                        .iter()
                        .filter(|s| s.visible)
                        .map(|s| json!([s.geom.0, s.geom.1, s.geom.2, s.geom.3]))
                        .collect();
                    let t_btns: Vec<Value> = toast_slots
                        .iter()
                        .filter(|s| s.visible)
                        .map(|s| {
                            let mut m = Map::new();
                            if let Some(ref l) = s.layout {
                                for ((k, _), r) in l.buttons.iter().zip(l.btn_rects.iter()) {
                                    let pr = r.to_phys(scale);
                                    m.insert(
                                        k.clone(),
                                        json!([s.geom.0 + pr.x, s.geom.1 + pr.y, pr.w, pr.h]),
                                    );
                                }
                                let pc = l.close_rect.to_phys(scale);
                                m.insert(
                                    "_close".into(),
                                    json!([s.geom.0 + pc.x, s.geom.1 + pc.y, pc.w, pc.h]),
                                );
                            }
                            Value::Object(m)
                        })
                        .collect();
                    let shown_t: Vec<&str> = tiles.iter().filter(|t| t.present).map(|t| t.id.as_str()).collect();
                    let to_scr = |r: render::Rect| {
                        let pr = r.to_phys(scale);
                        json!([panel_geom.0 + pr.x, panel_geom.1 + pr.y, pr.w, pr.h])
                    };
                    let mut tile_geoms = Map::new();
                    for (tid, r) in &layout.tile_rects {
                        if let Some(id) = tid {
                            tile_geoms.insert(id.clone(), to_scr(*r));
                        }
                    }
                    let panel_geoms = json!({
                        "awake": to_scr(layout.awake_rect),
                        "collapse": to_scr(layout.collapse_rect),
                        "clear": to_scr(layout.clear_rect),
                        "undo_link": to_scr(layout.undo_rect),
                        "bri": to_scr(layout.bri_track),
                        "vol": to_scr(layout.vol_track),
                        "tiles": tile_geoms,
                    });
                    let st = json!({
                        "pid": std::process::id(),
                        "visible": panel_open,
                        "grabbed": grab_guard.as_ref().is_some_and(|g| g.kbd),
                        "geometry": [panel_geom.0, panel_geom.1, panel_geom.2, panel_geom.3],
                        "geom": panel_geoms,
                        "entries": store.count(),
                        "received": received_count,
                        "skipped": skipped_count,
                        "muted_hits": muted_hits,
                        "unseen": store.unseen(seen_uid, now),
                        "registered": dbus_handle.as_ref().is_some_and(|d| d.ready.load(Ordering::Relaxed)),
                        "dbus": dbus_handle.as_ref().is_some_and(|d| d.ac_svc_ok.load(Ordering::Relaxed)),
                        "dnd": dnd_active(&focus_dnd),
                        "dnd_own": focus_dnd.manual_dnd,
                        "auto_focus_active": focus_dnd.auto_focus_active,
                        "auto_focus_profile": focus_dnd.auto_focus_profile,
                        "awake": caffeine.active,
                        "shown_tiles": shown_t,
                        "volume": volume.map(|(v, m)| json!([v, m])),
                        "brightness": brightness,
                        "collapsed": collapsed,
                        "mixer_open": mixer_open,
                        "undo": store.trash.len(),
                        "invoked": invoked_log,
                        "closed_now": closed_now_count,
                        "toasts": t_uids,
                        "toast_geom": t_geoms,
                        "toast_btns": t_btns,
                        "toasts_shown": toasts_shown_count,
                        "toasts_suppressed": toasts_suppressed,
                        "toast_queue": toast_queue.len(),
                        "ui_style": theme_cache.ui_style().as_str(),
                        "open_ms": [open_ms],
                        "rss_kb": rss_kb(),
                    });
                    Some(st.to_string())
                }
                "QUIT" => {
                    hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                    hide_all_toasts(&conn, &mut toast_slots, &mut toast_queue, false, &mut icon_loader);
                    quit_after = true;
                    Some("OK".into())
                }
                "SHOT" if test_mode && !rest.is_empty() => {
                    match save_surface_png(&panel_surf, Path::new(rest)) {
                        Ok(()) => Some("OK".into()),
                        Err(e) => Some(format!("ERR {e}")),
                    }
                }
                "TOAST_SHOT" if test_mode && !rest.is_empty() => {
                    if let Some(sl) = toast_slots.iter().rev().find(|s| s.visible) {
                        match save_surface_png(&sl.surf, Path::new(rest)) {
                            Ok(()) => Some("OK".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    } else {
                        Some("ERR no visible toast".into())
                    }
                }
                _ => Some("ERR unknown command".into()),
            }
        });

        if quit_after {
            break;
        }
        if want_toggle {
            if panel_open {
                hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
                publish_dbus(&store, seen_uid, dnd_active(&focus_dnd), false, &dbus_handle);
            } else {
                open_panel_now!();
            }
        } else if want_open {
            open_panel_now!();
        }

        if settings_changed {
            let raw = config::read(&cfg_path);
            settings = keys.effective(&raw);
            focus_dnd.manual_dnd = settings.get("dnd").and_then(|v| v.as_bool()).unwrap_or(false);
            panel_w_logical = settings.get("panel_width").and_then(|v| v.as_i64()).unwrap_or(DEFAULT_PANEL_W as i64) as i32;
            tile_cols = settings.get("tile_columns").and_then(|v| v.as_i64()).unwrap_or(4) as i32;
            tile_h_logical = settings.get("tile_height").and_then(|v| v.as_i64()).unwrap_or(58) as i32;
            accent_tiles = settings.get("accent_tiles").and_then(|v| v.as_bool()).unwrap_or(true);
            toast_corner = settings.get("toast_corner").and_then(|v| v.as_str()).unwrap_or("auto").to_string();
            tile_order = parse_tile_order(settings.get("tiles"));
            muted_list = parse_source_keys(settings.get("muted"));
            muted_apps = parse_string_list(settings.get("muted_apps"));
            quiet_list = parse_source_keys(settings.get("quiet"));
            quiet_apps = parse_string_list(settings.get("quiet_apps"));
            if panel_open {
                // Per-monitor DPI: resolve exact native scale of the monitor Action Center opens on.
                let anchor = monitor_scale::query_pointer_root(&conn, screen_num)
                    .unwrap_or((scr_w - 1, scr_h - 1));
                let next_scale =
                    monitor_scale::resolve_surface_scale(&conn, screen_num, anchor, base_scale);
                let mut scale_changed = false;
                if (next_scale - scale).abs() > 0.001 {
                    scale_changed = true;
                    scale = next_scale;
                    scale_cell.set(scale);
                    if let Some(ref mut cm) = cursors {
                        cm.release(&conn);
                        *cm = CursorManager::new(&conn, screen_num, scale);
                    }
                }
                let (px, py, pw, ph) = panel_rect_phys_styled(
                    scr_w,
                    scr_h,
                    panel_w_logical,
                    scale,
                    theme_cache.ui_style().is_modern(),
                );
                let geometry_changed = scale_changed || (px, py, pw, ph) != panel_geom;
                panel_w_phys = pw;
                panel_h_phys = ph;
                panel_geom = (px, py, pw, ph);
                if should_reset_panel_glass(theme_changed, geometry_changed) {
                    panel_glass.clear();
                    let _ = conn.configure_window(
                        panel_win,
                        &ConfigureWindowAux::new().x(px).y(py).width(pw).height(ph),
                    );
                }
                need_panel_repaint = true;
            }
            if toast_slots.iter().any(|s| s.visible) {
                place_and_render_toasts(
                    &conn,
                    &mut toast_slots,
                    &toast_queue,
                    &store,
                    &mut text_engine,
                    &mut icon_loader,
                    &toast_corner,
                    &mut theme_cache,
                );
            }
        }

        let mut files_changed = false;
        if let Some(ref mut w) = watcher {
            if !w.drain_changes().is_empty() {
                files_changed = true;
            }
        }
        let new_locale = i18n::reload_active_locale();
        let locale_changed = new_locale != active_locale;
        if locale_changed {
            active_locale = new_locale;
            let dnd_on = dnd_active(&focus_dnd);
            let sub = dnd_sub(&focus_dnd);
            let _ = refresh_req_tx.send(RefreshReq {
                tile_order: tile_order.clone(),
                dnd_on,
                dnd_sub: sub,
                want_mixer: mixer_open,
            });
            if panel_open {
                need_panel_repaint = true;
            }
        }
        if theme_cache.refresh() {
            glass_coalescer.sync_config(glass::current_config());
            theme_changed = true;
        }
        if files_changed || theme_changed || locale_changed {
            if files_changed {
                let raw = config::read(&cfg_path);
                settings = keys.effective(&raw);
            }
            let new_mode = match theme_cache.snapshot().font_smoothing {
                FontSmoothing::Off => TextMode::HardPixel,
                FontSmoothing::On => TextMode::Smooth,
            };
            if new_mode != text_mode {
                text_mode = new_mode;
                if let Some(ref mut eng) = text_engine {
                    eng.set_mode(new_mode);
                }
            }
            if panel_open {
                // Per-monitor DPI: resolve exact native scale of the monitor Action Center opens on.
                let anchor = monitor_scale::query_pointer_root(&conn, screen_num)
                    .unwrap_or((scr_w - 1, scr_h - 1));
                let next_scale =
                    monitor_scale::resolve_surface_scale(&conn, screen_num, anchor, base_scale);
                let mut scale_changed = false;
                if (next_scale - scale).abs() > 0.001 {
                    scale_changed = true;
                    scale = next_scale;
                    scale_cell.set(scale);
                    if let Some(ref mut cm) = cursors {
                        cm.release(&conn);
                        *cm = CursorManager::new(&conn, screen_num, scale);
                    }
                }
                let (px, py, pw, ph) = panel_rect_phys_styled(
                    scr_w,
                    scr_h,
                    panel_w_logical,
                    scale,
                    theme_cache.ui_style().is_modern(),
                );
                let geometry_changed = scale_changed || (px, py, pw, ph) != panel_geom;
                panel_w_phys = pw;
                panel_h_phys = ph;
                panel_geom = (px, py, pw, ph);
                if should_reset_panel_glass(theme_changed, geometry_changed) {
                    panel_glass.clear();
                    let _ = conn.configure_window(
                        panel_win,
                        &ConfigureWindowAux::new().x(px).y(py).width(pw).height(ph),
                    );
                }
                need_panel_repaint = true;
            }
            if toast_slots.iter().any(|s| s.visible) {
                place_and_render_toasts(
                    &conn,
                    &mut toast_slots,
                    &toast_queue,
                    &store,
                    &mut text_engine,
                    &mut icon_loader,
                    &toast_corner,
                    &mut theme_cache,
                );
            }
        }

        if !panel_open {
            // Whatever closed the panel, persist any in-flight tile reorder and clear transient drags/arms.
            if tile_order_dirty {
                save_cfg_fields(&[("tiles", json!(tile_order))]);
                tile_order_dirty = false;
            }
            screen_off_armed_until = None;
            pending_scroll_anchor = None;
            drag = None;
            sb_drag = None;
            swipe = None;
            tile_drag = None;
            pressed = None;
        }
        if need_panel_repaint && panel_open {
            repaint_panel_now!();
        }

        // Compute minimal sleep timeout: -1 (ZERO idle wakeups!) when completely idle!
        let mut next_ms: Option<i32> = None;
        let mut consider = |ms: u128| {
            let clamped = ms.clamp(10, 60_000) as i32;
            next_ms = Some(next_ms.map_or(clamped, |cur| cur.min(clamped)));
        };
        if let Some(armed_until) = screen_off_armed_until {
            consider(armed_until.saturating_duration_since(Instant::now()).as_millis());
        }
        for sl in &toast_slots {
            if let Some(exp) = sl.expires_at {
                consider(exp.saturating_duration_since(Instant::now()).as_millis());
            }
        }
        if let Some(uu) = undo_until {
            consider(uu.saturating_duration_since(Instant::now()).as_millis());
        }
        if let Some(sd) = save_due {
            consider(sd.saturating_duration_since(Instant::now()).as_millis());
        }
        if let Some(nxt_sn) = store.next_snooze_time() {
            let left = ((nxt_sn - now_unix()).max(0.05) * 1000.0) as u128;
            consider(left);
        }
        if focus_dnd.manual_dnd && focus_dnd.dnd_until > 0.0 {
            let left = ((focus_dnd.dnd_until - now_unix()).max(0.05) * 1000.0) as u128;
            consider(left);
        }
        if caffeine.active && caffeine.until > 0.0 {
            let left = ((caffeine.until - now_unix()).max(0.05) * 1000.0) as u128;
            consider(left);
        }
        if panel_open {
            consider(1000);
            consider(grab_check_at.saturating_duration_since(Instant::now()).as_millis());
            if let Some(gt) = glass_coalescer.poll_timeout_ms(
                panel_open,
                panel_glass.is_active(),
                Instant::now(),
            ) {
                consider(gt as u128);
            }
        }
        let timeout_ms = next_ms.unwrap_or(-1);

        let mut pfds = Vec::with_capacity(8);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        pfds.push(libc::pollfd {
            fd: sfd,
            events: libc::POLLIN,
            revents: 0,
        });
        pfds.push(libc::pollfd {
            fd: wfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if ifd >= 0 {
            pfds.push(libc::pollfd {
                fd: ifd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        for cfd in server.client_fds() {
            pfds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    stop_flag.store(true, Ordering::SeqCst);
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    drop(lock_watch);
    caffeine.stop();
    expire_undo(&mut store, &mut undo_close, &mut undo_until, &dbus_handle);
    if store.dirty {
        let _ = store.save();
    }
    if tile_order_dirty {
        save_cfg_fields(&[("tiles", json!(tile_order))]);
    }
    hide_panel(&conn, &mut panel_surf, &mut grab_guard, &mut panel_open, &mut edit_tiles, &toast_slots, &mut icon_loader);
    for sl in &mut toast_slots {
        sl.destroy(&conn);
    }
    if let Some(ref mut cm) = cursors {
        cm.release(&conn);
    }
    let _ = conn.destroy_window(panel_win);
    let _ = conn.free_gc(panel_gc);
    let _ = conn.flush();
    0
}

fn write_private_new_file(dest: &Path, bytes: &[u8]) -> bool {
    if let Some(p) = dest.parent() {
        let _ = fs::create_dir_all(p);
    }
    let Ok(mut f) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(dest)
    else {
        return false;
    };
    f.write_all(bytes).is_ok()
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_notification<F1, F2>(
    inc: IncomingNotification,
    store: &mut Store,
    settings: &Map<String, Value>,
    muted_list: &[(String, String)],
    muted_apps: &[String],
    quiet_list: &[(String, String)],
    quiet_apps: &[String],
    focus_dnd: &FocusDndState,
    panel_open: bool,
    locked_hint: bool,
    conn: &RustConnection,
    root_win: Window,
    toast_slots: &mut [ToastSlot],
    toast_queue: &mut VecDeque<Entry>,
    text_engine: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    toast_corner: &str,
    theme_cache: &mut ThemeCache,
    dbus_handle: &Option<DbusHandle>,
    received_count: &mut u64,
    skipped_count: &mut u64,
    muted_hits: &mut u64,
    toasts_shown_count: &mut u64,
    toasts_suppressed: &mut u64,
    save_due: &mut Option<Instant>,
    place_and_render_toasts: &F1,
    fill_toast_slots: &F2,
) where
    F1: Fn(&RustConnection, &mut [ToastSlot], &VecDeque<Entry>, &Store, &mut Option<TextEngine>, &mut IconLoader, &str, &mut ThemeCache),
    F2: Fn(&RustConnection, &mut [ToastSlot], &mut VecDeque<Entry>, &Store, &Map<String, Value>, &mut Option<TextEngine>, &mut IconLoader, &str, &mut ThemeCache, &mut u64),
{
    if inc.transient {
        *skipped_count += 1;
        return;
    }
    let keep_low = settings
        .get("keep_low_urgency")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if inc.urgency == 0 && !keep_low {
        *skipped_count += 1;
        return;
    }
    let key = if !inc.desktop_entry.is_empty() {
        inc.desktop_entry.clone()
    } else if !inc.app_name.is_empty() {
        inc.app_name.clone()
    } else {
        "Notifications".to_string()
    };
    let app = if !inc.app_name.is_empty() {
        inc.app_name.clone()
    } else if !inc.desktop_entry.is_empty() {
        inc.desktop_entry.clone()
    } else {
        "Notifications".to_string()
    };
    let key_l = key.to_lowercase();
    if muted_list.iter().any(|(k, _)| k.to_lowercase() == key_l)
        || is_app_muted_in(muted_apps, &app, &key)
    {
        *skipped_count += 1;
        *muted_hits += 1;
        if let Some(ref dh) = dbus_handle {
            let _ = dh.tx.send(MainToDbus::EmitNotificationClosed {
                nid: inc.nid,
                reason: 2,
            });
        }
        return;
    }

    let uid = store.new_uid();
    let mut image_name = String::new();
    let mut image_icon = String::new();
    if let Some(ref raw) = inc.image_data {
        let fname = format!("{uid}.png");
        if dbus::save_raw_image_png(raw, &store.img_dir.join(&fname)) {
            image_name = fname;
        }
    } else if let Some(ref bytes) = inc.image_bytes {
        let fname = format!("{uid}.png");
        let dest = store.img_dir.join(&fname);
        if write_private_new_file(&dest, bytes) {
            image_name = fname;
        }
    } else if !inc.image_icon.is_empty() {
        image_icon = inc.image_icon;
    } else if !inc.image_path.is_empty() {
        let p = inc.image_path.strip_prefix("file://").unwrap_or(&inc.image_path);
        if !p.starts_with('/') {
            image_icon = p.to_string();
        }
    }

    let entry = Entry {
        uid,
        nid: inc.nid,
        owner: inc.owner,
        key: key.clone(),
        app,
        desktop: inc.desktop_entry,
        icon: inc.app_icon,
        summary: store::plain(&inc.summary, false).chars().take(500).collect(),
        body: store::plain(&inc.body, true).chars().take(4000).collect(),
        actions: inc.actions,
        time: now_unix(),
        image: image_name,
        image_icon,
        urgency: inc.urgency,
        pid: inc.sender_pid,
        resident: inc.resident,
        snooze_until: 0.0,
        reminded: false,
        value: inc.value,
        links: store::links(&inc.body),
    };

    let stored = store.add(entry, inc.replaces_id);
    *received_count += 1;
    *save_due = Some(Instant::now() + Duration::from_millis(400));

    // Decide whether to show toast
    let low_toasts = settings
        .get("low_urgency_toasts")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let over_fs = settings
        .get("toasts_over_fullscreen")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let is_quiet = quiet_list.iter().any(|(k, _)| k.to_lowercase() == key_l)
        || is_app_in_list(quiet_apps, &stored.app, &key);

    let locked = locked_hint || lockwatch::is_session_locked();
    if locked {
        *toasts_suppressed += 1;
        return;
    }
    if panel_open {
        return;
    }
    let active_fs = if stored.urgency < 2 && !over_fs {
        active_window_fullscreen(conn, root_win)
    } else {
        false
    };
    if !focus_dnd.should_show_toast(
        stored.urgency,
        is_quiet,
        low_toasts,
        over_fs,
        active_fs,
        panel_open,
        locked,
    ) {
        if stored.urgency != 0 || focus_dnd.is_dnd_active() || is_quiet || active_fs {
            *toasts_suppressed += 1;
        }
        return;
    }

    // Replace existing shown toast if replaces_id matches (same owner)
    if inc.replaces_id != 0 {
        if let Some(sl) = toast_slots.iter_mut().find(|s| {
            s.entry
                .as_ref()
                .is_some_and(|e| e.nid == inc.replaces_id && e.owner == stored.owner)
        }) {
            let cfg_ms = settings.get("toast_ms").and_then(|v| v.as_u64()).unwrap_or(0);
            sl.ms = if inc.expire_timeout > 0 {
                inc.expire_timeout as u64
            } else if cfg_ms >= 1000 {
                cfg_ms
            } else {
                5000
            };
            sl.sticky = stored.urgency >= 2 || stored.resident;
            sl.layout = Some(compute_toast_layout(&stored, text_engine, 2.0));
            sl.entry = Some(stored);
            sl.layout = None; // recomputed with exact scale in place_and_render_toasts
            sl.restart_timer();
            place_and_render_toasts(
                conn,
                toast_slots,
                toast_queue,
                store,
                text_engine,
                icon_loader,
                toast_corner,
                theme_cache,
            );
            return;
        }
    }

    toast_queue.push_back(stored);
    while toast_queue.len() > TOAST_QUEUE_MAX {
        toast_queue.pop_front();
    }
    fill_toast_slots(
        conn,
        toast_slots,
        toast_queue,
        store,
        settings,
        text_engine,
        icon_loader,
        toast_corner,
        theme_cache,
        toasts_shown_count,
    );
}

// ---------------------------------------------------------------------------
// CLI Entrypoint
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Help,
    Hook,
    Daemon,
    Standalone,
    Show,
    Hide,
    Toggle,
    Dnd(Option<String>),
    Stats,
    Quit,
    Restart,
    Unknown(String),
}

pub fn parse_cli_action(args: &[String]) -> CliAction {
    let a0 = args.first().map(|s| s.as_str()).unwrap_or("--toggle");
    match a0 {
        "-h" | "--help" => CliAction::Help,
        "--status" | "--get" | "--set" | "--keys" => CliAction::Hook,
        "--daemon" => CliAction::Daemon,
        "--standalone" => CliAction::Standalone,
        "--show" => CliAction::Show,
        "--hide" => CliAction::Hide,
        "--toggle" => CliAction::Toggle,
        "--dnd" | "--toggle-dnd" | "--toggle-focus-assist" => CliAction::Dnd(args.get(1).cloned()),
        "--stats" => CliAction::Stats,
        "--quit" => CliAction::Quit,
        "--restart" => CliAction::Restart,
        other => CliAction::Unknown(other.to_string()),
    }
}

fn spawn_detached_daemon() -> bool {
    let mut cmd = paths::self_command("nfua-actioncenter");
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    paths::spawn_reaped(&mut cmd).is_ok()
}

fn cmd_restart(sock: &Path) -> i32 {
    if (nfua_common_rs::agent_gate::current_env_is_agent()
        || !nfua_common_rs::agent_gate::agent_env_keys().is_empty())
        && env::var("NFUA_AC_SERVER").map(|v| v.is_empty()).unwrap_or(true)
    {
        eprintln!("{APP}: --restart refused inside an automation session without $NFUA_AC_SERVER");
        return 1;
    }
    let _ = ipc::ask(sock, "QUIT", Duration::from_secs(2));
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(150)),
            AskResult::NoServer
        ) {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    if !spawn_detached_daemon() {
        eprintln!("{APP}: restart failed");
        return 1;
    }
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2 {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(200)),
            AskResult::Reply(_)
        ) {
            println!("{APP}: restarted");
            return 0;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    eprintln!("{APP}: restart timed out");
    1
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let action = parse_cli_action(&args);
    let keys = key_table();
    let sock = socket_path();

    match action {
        CliAction::Help => {
            println!(
                "usage: nfua-actioncenter-rs [--daemon | --standalone | --show | --hide | --toggle | --dnd [on|off] | --toggle-dnd | --stats | --status | --get K | --set K=V | --keys [--json] | --quit | --restart]"
            );
            std::process::exit(0);
        }
        CliAction::Hook => {
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            let rc = cli::run_hooks(
                &args,
                APP,
                &keys,
                Some(&sock),
                &config_path(),
                true,
                || {
                    let mut m = Map::new();
                    m.insert("visible".into(), json!(false));
                    m.insert("unseen".into(), json!(0));
                    m.insert("entries".into(), json!(0));
                    m
                },
                || ipc::lock_pid(APP),
                &mut out,
                &mut err,
            )
            .unwrap_or(2);
            std::process::exit(rc);
        }
        CliAction::Daemon => std::process::exit(run_daemon(false)),
        CliAction::Standalone => std::process::exit(run_daemon(true)),
        CliAction::Show => {
            if matches!(ipc::ask(&sock, "SHOW", Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            std::process::exit(run_daemon(true));
        }
        CliAction::Hide => {
            let _ = ipc::ask(&sock, "HIDE", Duration::from_secs(2));
            std::process::exit(0);
        }
        CliAction::Toggle => {
            if matches!(ipc::ask(&sock, "TOGGLE", Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            std::process::exit(run_daemon(true));
        }
        CliAction::Dnd(arg_val) => {
            let cmd = if let Some(ref v) = arg_val {
                format!("SET_DND {v}")
            } else {
                "TOGGLE_DND".into()
            };
            if matches!(ipc::ask(&sock, &cmd, Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            let cp = config_path();
            let cur = config::read(&cp)
                .get("dnd")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let next = if let Some(v) = arg_val {
                matches!(v.to_lowercase().as_str(), "1" | "true" | "on" | "yes")
            } else {
                !cur
            };
            let mut obj = Map::new();
            obj.insert("dnd".into(), json!(next));
            obj.insert("dnd_until".into(), json!(0.0));
            let _ = config::merge_write(&cp, &obj, &[], true);
            std::process::exit(0);
        }
        CliAction::Stats => {
            match ipc::ask(&sock, "STATS", Duration::from_secs(3)) {
                AskResult::Reply(s) => println!("{s}"),
                _ => println!("not running"),
            }
            std::process::exit(0);
        }
        CliAction::Quit => {
            match ipc::ask(&sock, "QUIT", Duration::from_secs(3)) {
                AskResult::Reply(s) => println!("{s}"),
                _ => println!("not running"),
            }
            std::process::exit(0);
        }
        CliAction::Restart => std::process::exit(cmd_restart(&sock)),
        CliAction::Unknown(other) => {
            eprintln!("{APP}: unknown argument: {other}");
            std::process::exit(2);
        }
    }
}

const GLASS_LIVE_REFRESH_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Debug, Clone)]
struct LiveGlassCoalescer {
    cfg: glass::GlassConfig,
    backdrop_dirty: bool,
    config_dirty: bool,
    last_refresh: Option<Instant>,
}

impl LiveGlassCoalescer {
    fn new(cfg: glass::GlassConfig) -> Self {
        Self {
            cfg,
            backdrop_dirty: false,
            config_dirty: false,
            last_refresh: None,
        }
    }

    fn sync_config(&mut self, cfg: glass::GlassConfig) {
        self.cfg = cfg;
        self.config_dirty = false;
    }

    fn mark_refreshed_now(&mut self, now: Instant) {
        self.backdrop_dirty = false;
        self.last_refresh = Some(now);
    }

    fn reset_on_hide(&mut self) {
        self.backdrop_dirty = false;
        self.config_dirty = false;
        self.last_refresh = None;
    }

    /// Coalesce `_NFUA_GLASS_BACKDROP_GEN` / `_NFUA_WALLPAPER_BLUR_SEQ` with 0 I/O and 0 paints.
    fn on_property_notify(&mut self, is_glass_gen: bool, is_blur_seq: bool) {
        if is_glass_gen {
            self.config_dirty = true;
            self.backdrop_dirty = true;
        } else if is_blur_seq {
            self.backdrop_dirty = true;
        }
    }

    fn poll_timeout_ms(&self, visible: bool, active: bool, now: Instant) -> Option<libc::c_int> {
        if !visible || !active || !self.backdrop_dirty {
            return None;
        }
        let rem = match self.last_refresh {
            None => Duration::ZERO,
            Some(last) => GLASS_LIVE_REFRESH_INTERVAL.saturating_sub(now.saturating_duration_since(last)),
        };
        Some(rem.as_millis().clamp(1, 33) as libc::c_int)
    }

    fn take_due_refresh(
        &mut self,
        visible: bool,
        active: bool,
        fullscreen_active: bool,
        now: Instant,
    ) -> bool {
        if !visible || !active || !self.backdrop_dirty {
            return false;
        }
        if self.config_dirty {
            self.cfg = glass::current_config();
            self.config_dirty = false;
        }
        if !glass::should_refresh_glass(self.cfg.glass_enabled, fullscreen_active) {
            self.backdrop_dirty = false;
            return false;
        }
        if let Some(last) = self.last_refresh {
            if now.saturating_duration_since(last) < GLASS_LIVE_REFRESH_INTERVAL {
                return false;
            }
        }
        self.backdrop_dirty = false;
        self.last_refresh = Some(now);
        true
    }
}

#[inline]
fn should_reset_panel_glass(theme_changed: bool, geometry_changed: bool) -> bool {
    theme_changed || geometry_changed
}

#[cfg(test)]
mod tests {
    use super::*;

    static LOCALE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct LocaleTestGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev: String,
    }

    impl LocaleTestGuard {
        fn set(code: &str) -> Self {
            let lock = LOCALE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev = i18n::active_locale();
            let _ = i18n::set_active_locale(code);
            Self { _lock: lock, prev }
        }
    }

    impl Drop for LocaleTestGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.prev);
        }
    }

    #[test]
    fn wheel_up_scrolls_toward_older_cards_and_raises_levels() {
        // X11 button 4 = wheel up, button 5 = wheel down.
        let up = WheelCoalescer::dir_from_button(4).unwrap();
        let down = WheelCoalescer::dir_from_button(5).unwrap();
        assert!(wheel_dir_is_up(up), "button 4 must count as wheel up");
        assert!(!wheel_dir_is_up(down), "button 5 must count as wheel down");
        // From the bottom (newest), wheel up moves the view toward the top (older).
        assert_eq!(wheel_scroll(500, wheel_dir_is_up(up), 500), 500 - WHEEL_STEP);
        assert_eq!(wheel_scroll(0, wheel_dir_is_up(down), 500), WHEEL_STEP);
        // Clamped at both ends, also with an empty list.
        assert_eq!(wheel_scroll(0, true, 500), 0);
        assert_eq!(wheel_scroll(500, false, 500), 500);
        assert_eq!(wheel_scroll(0, false, 0), 0);
        assert_eq!(wheel_scroll(i32::MAX, false, 10), 10);
    }

    #[test]
    fn open_panel_follows_newest_only_when_reader_is_at_bottom() {
        assert!(follows_newest(0, 0), "short list: stay bottom-anchored");
        assert!(follows_newest(800, 800), "at the bottom: follow the new card");
        assert!(!follows_newest(200, 800), "reading older cards: keep the position");
    }

    #[test]
    fn test_palettes_match_look_py() {
        let dark = panel_look(false, "#0078d7");
        assert_eq!(dark.bg, (31, 31, 31));
        assert_eq!(dark.card, (43, 43, 43));
        assert_eq!(dark.tile, (58, 58, 58));
        assert_eq!(dark.accent, (0, 120, 215));
        assert_eq!(dark.crit, (196, 43, 28));

        let light = panel_look(true, "#0078d7");
        assert_eq!(light.bg, (228, 228, 228));
        assert_eq!(light.card, (245, 245, 245));
        assert_eq!(light.tile, (205, 205, 205));

        let td = toast_look(false, "#0078d7");
        assert_eq!(td.bg, (36, 36, 36));
        assert_eq!(td.head, (27, 27, 27));
        let tl = toast_look(true, "#0078d7");
        assert_eq!(tl.bg, (242, 242, 242));
        assert_eq!(tl.head, (224, 224, 224));
    }

    #[test]
    fn test_store_plain_links_grouping_undo_snooze() {
        assert_eq!(
            store::plain("<b>Hello</b><br/>World &amp; <a href=\"https://example.org\">link</a>", true),
            "Hello\nWorld & link"
        );
        let ls = store::links("Check <a href=\"https://nfua.org/docs\">here</a> or http://example.net/status.");
        assert_eq!(ls, vec!["https://nfua.org/docs", "http://example.net/status"]);

        let tmp = env::temp_dir().join(format!("nfua-ac-store-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut st = Store::new(Some(tmp.clone()));
        st.load();
        let u1 = st.new_uid();
        st.add(
            Entry {
                uid: u1,
                nid: 10,
                owner: ":1.1".into(),
                key: "Clock".into(),
                app: "Clock".into(),
                desktop: "".into(),
                icon: "".into(),
                summary: "Timer".into(),
                body: "Done".into(),
                actions: vec![("stop".into(), "Stop".into()), ("snooze".into(), "Snooze 5 min".into())],
                time: 1000.0,
                image: "".into(),
                image_icon: "".into(),
                urgency: 2,
                pid: 0,
                resident: true,
                snooze_until: 0.0,
                reminded: false,
                value: None,
                links: vec![],
            },
            0,
        );
        let u2 = st.new_uid();
        st.add(
            Entry {
                uid: u2,
                nid: 11,
                owner: ":1.1".into(),
                key: "System".into(),
                app: "System".into(),
                desktop: "".into(),
                icon: "".into(),
                summary: "Ready".into(),
                body: "OK".into(),
                actions: vec![],
                time: 1005.0,
                image: "".into(),
                image_icon: "".into(),
                urgency: 1,
                pid: 0,
                resident: false,
                snooze_until: 0.0,
                reminded: false,
                value: Some(60),
                links: vec![],
            },
            0,
        );
        assert_eq!(st.count(), 2);
        let grps = st.groups(2000.0);
        assert_eq!(grps.len(), 2);
        assert_eq!(grps[0].0, "System");
        assert_eq!(grps[1].0, "Clock");

        // Undo
        st.remove(u2, true);
        assert_eq!(st.count(), 1);
        assert_eq!(st.undo().len(), 1);
        assert_eq!(st.count(), 2);

        // Snooze + wake
        st.snooze(u2, 1500.0);
        assert_eq!(st.visible_count(1200.0), 1);
        assert_eq!(st.snoozed_count(1200.0), 1);
        let woke = st.wake_due(1600.0);
        assert_eq!(woke.len(), 1);
        assert!(woke[0].reminded);

        // Persist + reload
        st.save().unwrap();
        let mut st2 = Store::new(Some(tmp.clone()));
        st2.load();
        assert_eq!(st2.count(), 2);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_taskbar_toast_spots_placement() {
        let spots = toast_spots_phys(3840, 2160, 2.0, &[184, 184, 268], 744, 12, 8, "bottom-right");
        assert_eq!(spots.len(), 3);
        // Newest (index 2) is at bottom right; older ones stack upward
        assert!(spots[2].1 > spots[1].1);
        assert!(spots[1].1 > spots[0].1);
        assert_eq!(spots[0].0, 3840 - 24 - 744);
    }

    #[test]
    fn test_toast_action_buttons_layout() {
        let e = Entry {
            uid: 1,
            nid: 1,
            owner: ":1.1".into(),
            key: "Clock".into(),
            app: "Clock".into(),
            desktop: "".into(),
            icon: "".into(),
            summary: "Timer finished".into(),
            body: "Coffee timer (05:00) has ended.".into(),
            actions: vec![
                ("stop".into(), "Stop".into()),
                ("snooze".into(), "Snooze 5 min".into()),
                ("restart".into(), "Restart".into()),
            ],
            time: 1000.0,
            image: "".into(),
            image_icon: "".into(),
            urgency: 2,
            pid: 0,
            resident: true,
            snooze_until: 0.0,
            reminded: false,
            value: None,
            links: vec![],
        };
        let mut eng = None;
        let lay = compute_toast_layout(&e, &mut eng, 2.0);
        assert_eq!(lay.buttons.len(), 3);
        assert_eq!(lay.btn_rects.len(), 3);
        let b0 = lay.btn_rects[0];
        assert_eq!(lay.hit_test(b0.x + 5, b0.y + 5), Some(ToastHit::Btn("stop".into())));
        assert_eq!(lay.hit_test(lay.close_rect.x + 4, lay.close_rect.y + 4), Some(ToastHit::Close));
    }

    #[test]
    fn test_press_outside_panel_bounds_at_100_and_200_percent() {
        for (sw, sh, scale) in [(1920, 1080, 1.0f32), (3840, 2160, 2.0)] {
            for modern in [false, true] {
                let g = panel_rect_phys_styled(sw, sh, DEFAULT_PANEL_W, scale, modern);
                let (px, py, w, h) = (g.0, g.1, g.2 as i32, g.3 as i32);
                // Press reported on the panel window itself: root and local coordinates agree.
                let on_panel =
                    |x: i32, y: i32| press_is_outside_panel(g, (x, y), Some((x - px, y - py)));
                // Press reported on another window: only the root coordinates count.
                let elsewhere = |x: i32, y: i32| press_is_outside_panel(g, (x, y), None);
                for (x, y, outside) in [
                    (px, py, false),
                    (px + w / 2, py + h / 2, false),
                    (px + w - 1, py + h - 1, false),
                    (px - 1, py + 10, true),
                    (px + w, py + 10, true),
                    (px + 10, py - 1, true),
                    (px + 10, py + h, true),
                    (100, 100, true),
                ] {
                    assert_eq!(on_panel(x, y), outside, "({x},{y}) scale {scale}");
                    assert_eq!(elsewhere(x, y), outside, "({x},{y}) scale {scale}");
                }
                // Either coordinate pair alone is enough to close.
                assert!(press_is_outside_panel(g, (px + 5, py + 5), Some((-1, 5))));
                assert!(press_is_outside_panel(g, (px - 5, py + 5), Some((5, 5))));
            }
        }
    }

    #[test]
    fn test_panel_rect_classic_vs_modern_inset() {
        let classic = panel_rect_phys_styled(3840, 2160, DEFAULT_PANEL_W, 2.0, false);
        assert_eq!(classic, crate::look::panel_rect_phys(3840, 2160, DEFAULT_PANEL_W, 2.0));
        let modern = panel_rect_phys_styled(3840, 2160, DEFAULT_PANEL_W, 2.0, true);
        // 8 lpx * 2.0 scale = 16 px inset on right, top, and bottom
        assert_eq!(classic.0 - modern.0, 16);
        assert_eq!(modern.1 - classic.1, 16);
        assert_eq!(classic.2, modern.2);
        assert_eq!(classic.3 - modern.3, 32);
    }

    #[test]
    fn test_panel_layout_dual_mode_hit_targets() {
        use nfua_common_rs::theme::UiStyle;

        let tmp = env::temp_dir().join(format!("nfua-ac-layout-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut st = Store::new(Some(tmp.clone()));
        let u1 = st.new_uid();
        st.add(
            Entry {
                uid: u1,
                nid: 42,
                owner: ":1.1".into(),
                key: "Files".into(),
                app: "Files".into(),
                desktop: "".into(),
                icon: "".into(),
                summary: "USB drive ready".into(),
                body: "Mounted at /run/media/user/USB".into(),
                actions: vec![
                    ("open".into(), "Open folder".into()),
                    ("always".into(), "Always open".into()),
                    ("noop".into(), "Do nothing".into()),
                ],
                time: 1000.0,
                image: "".into(),
                image_icon: "".into(),
                urgency: 1,
                pid: 0,
                resident: false,
                snooze_until: 0.0,
                reminded: false,
                value: None,
                links: vec![],
            },
            0,
        );

        let load = SystemLoad {
            cpu: Some(18),
            ram: Some(42),
            gpu: Some(9),
        };
        let glance = RoomGlance::default();
        let mixer = MixerSnapshot::default();
        let wifi = WifiSnapshot::default();
        let bt = BtSnapshot::default();
        let tiles = vec![make_initial_tile("dnd", false, None)];
        let open_groups = HashSet::new();
        let expanded = HashSet::new();
        let mut eng = None;

        for style in [UiStyle::Classic, UiStyle::Modern] {
            let state = PanelRenderState {
                width: DEFAULT_PANEL_W,
                height: 1020,
                ui_style: style,
                tile_cols: 4,
                tile_h: 58,
                accent_tiles: true,
                collapsed: false,
                edit_tiles: false,
                awake: false,
                awake_until: 0.0,
                auto_focus_active: false,
                load: &load,
                glance: &glance,
                volume: Some((0.65, false)),
                brightness: Some(80),
                mixer_open: false,
                mixer: &mixer,
                sub_panel: SubPanel::None,
                wifi: &wifi,
                bt: &bt,
                media: None,
                tiles: &tiles,
                hidden_tile_count: 0,
                filter: "",
                undo_n: 0,
                sel: None,
                open_groups: &open_groups,
                expanded: &expanded,
                hover: &None,
                pressed: &None,
                drag: &None,
                sb_drag: false,
                swipe: None,
                drag_tile_id: None,
                screen_off_armed: false,
                scroll: 0,
                now: 1200.0,
            };
            let lay = compute_panel_layout(&st, &state, &mut eng, 2.0);
            assert_eq!(
                lay.hit_test(lay.awake_rect.x + 12, lay.awake_rect.y + lay.awake_rect.h / 2),
                Some(PanelHit::Awake)
            );
            assert_eq!(
                lay.hit_test(lay.clear_rect.x + lay.clear_rect.w / 2, lay.clear_rect.y + lay.clear_rect.h / 2),
                Some(PanelHit::ClearAll)
            );
            assert_eq!(
                lay.hit_test(lay.manage_rect.x + lay.manage_rect.w / 2, lay.manage_rect.y + lay.manage_rect.h / 2),
                Some(PanelHit::Manage)
            );
            assert_eq!(
                lay.hit_test(lay.vol_track.x + lay.vol_track.w / 2, lay.vol_track.y + lay.vol_track.h / 2),
                Some(PanelHit::Vol)
            );
            assert_eq!(
                lay.hit_test(lay.bri_track.x + lay.bri_track.w / 2, lay.bri_track.y + lay.bri_track.h / 2),
                Some(PanelHit::Bri)
            );
            assert!(lay.hits.iter().any(|(h, _)| h == &PanelHit::CardBtn(u1, "open".into())));
            assert!(lay.hits.iter().any(|(h, _)| h == &PanelHit::CardBtn(u1, "always".into())));
            assert!(lay.hits.iter().any(|(h, _)| h == &PanelHit::CardBtn(u1, "noop".into())));
            if style.is_modern() {
                assert_eq!(lay.awake_rect.h, 28);
                assert_eq!(lay.clear_rect.h, 26);
            } else {
                assert_eq!(lay.awake_rect.h, 24);
                assert_eq!(lay.clear_rect.h, render::HEAD_H);
            }
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_mpris_metadata_parsing_and_player_selection() {
        use std::collections::HashMap;
        use zbus::zvariant::{OwnedValue, Value as ZValue};

        let mut md: HashMap<String, OwnedValue> = HashMap::new();
        md.insert(
            "xesam:title".into(),
            OwnedValue::try_from(ZValue::from("Midnight City")).unwrap(),
        );
        md.insert(
            "xesam:artist".into(),
            OwnedValue::try_from(ZValue::from(vec!["M83", "Synth"])).unwrap(),
        );
        md.insert(
            "mpris:artUrl".into(),
            OwnedValue::try_from(ZValue::from("file:///tmp/my%20cover.png")).unwrap(),
        );

        let mut props_playing: HashMap<String, OwnedValue> = HashMap::new();
        props_playing.insert(
            "PlaybackStatus".into(),
            OwnedValue::try_from(ZValue::from("Playing")).unwrap(),
        );
        props_playing.insert("Metadata".into(), OwnedValue::from(md));
        props_playing.insert(
            "CanGoNext".into(),
            OwnedValue::try_from(ZValue::from(true)).unwrap(),
        );
        props_playing.insert(
            "CanGoPrevious".into(),
            OwnedValue::try_from(ZValue::from(false)).unwrap(),
        );
        props_playing.insert(
            "CanPause".into(),
            OwnedValue::try_from(ZValue::from(true)).unwrap(),
        );

        let p1 = system::parse_mpris_player_props(
            "org.mpris.MediaPlayer2.mpv.instance42",
            None,
            &props_playing,
        )
        .expect("playing mpv player should parse");
        assert_eq!(p1.name, "Mpv");
        assert_eq!(p1.title, "Midnight City");
        assert_eq!(p1.artist, "M83, Synth");
        assert_eq!(p1.art, "file:///tmp/my%20cover.png");
        assert!(p1.can_next);
        assert!(!p1.can_prev);
        assert!(p1.can_play);

        // Idle Stopped player without title must be skipped
        let mut props_idle: HashMap<String, OwnedValue> = HashMap::new();
        props_idle.insert(
            "PlaybackStatus".into(),
            OwnedValue::try_from(ZValue::from("Stopped")).unwrap(),
        );
        assert!(system::parse_mpris_player_props(
            "org.mpris.MediaPlayer2.vlc",
            Some("VLC"),
            &props_idle
        )
        .is_none());

        // Selection prefers Playing over Paused
        let paused = MediaPlayer {
            bus: "org.mpris.MediaPlayer2.audacious".into(),
            name: "Audacious".into(),
            status: "Paused".into(),
            title: "Paused Track".into(),
            artist: "Band".into(),
            art: "".into(),
            can_next: true,
            can_prev: true,
            can_play: true,
        };
        let best = system::select_best_media_player(vec![paused.clone(), p1.clone()]).unwrap();
        assert_eq!(best.bus, p1.bus);
        assert_eq!(best.status, "Playing");
        assert_eq!(system::fallback_mpris_name("org.mpris.MediaPlayer2.spotify"), "Spotify");
    }

    #[test]
    fn test_brightness_sysfs_and_ha_config_parsing() {
        let tmp = env::temp_dir().join(format!("nfua-ac-sysfs-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let bl = tmp.join("class/backlight/amdgpu_bl0");
        fs::create_dir_all(&bl).unwrap();
        fs::write(bl.join("brightness"), "150\n").unwrap();
        fs::write(bl.join("max_brightness"), "200\n").unwrap();
        assert_eq!(system::read_sysfs_backlight(&tmp), Some(75));
        let _ = fs::remove_dir_all(&tmp);

        // HA config parsing
        let cfg = system::parse_ha_config(
            r#"{"url":"http://127.0.0.1:8123/","switch":"switch.fan","title":"Room Fan","co2":"sensor.co2","temperature":"sensor.temp"}"#,
        )
        .expect("valid HA config");
        assert_eq!(cfg.urls, vec!["http://127.0.0.1:8123"]);
        assert_eq!(cfg.switch, "switch.fan");
        assert_eq!(cfg.title, "Room Fan");
        assert_eq!(cfg.co2, "sensor.co2");
        assert_eq!(cfg.temperature, "sensor.temp");
        assert!(system::parse_ha_config("{}").is_none());
    }

    #[test]
    fn test_wifi_and_bt_parsers_and_subpanel_layout() {
        let _lg = LocaleTestGuard::set("en");
        use nfua_common_rs::theme::UiStyle;

        let nm_out = "*:Home\\:5G:84:WPA2\n :Home\\:5G:42:WPA2\n :GuestNet:65:--\n :Office:91:WPA3\n";
        let aps = system::parse_nmcli_wifi_list(nm_out);
        assert_eq!(aps.len(), 3);
        assert_eq!(aps[0].ssid, "Home:5G");
        assert!(aps[0].active);
        assert!(aps[0].secure);
        assert_eq!(aps[0].signal, 84);
        assert_eq!(aps[1].ssid, "Office");
        assert_eq!(aps[2].ssid, "GuestNet");
        assert!(!aps[2].secure);

        let bt_list = "Device AA:BB:CC:DD:EE:01 Studio Headphones\nDevice 11:22:33:44:55:66 Mouse\n";
        let devs = system::parse_bluetoothctl_devices(bt_list);
        assert_eq!(devs.len(), 2);
        let info = "Device AA:BB:CC:DD:EE:01\n\tAlias: Studio Headphones\n\tIcon: audio-headphones\n\tConnected: yes\n\tBattery Percentage: 0x50 (80)\n";
        let parsed = system::parse_bluetoothctl_info(&devs[0].0, &devs[0].1, info);
        assert!(parsed.connected);
        assert_eq!(parsed.battery, Some(80));
        assert_eq!(parsed.kind, "headset");
        assert_eq!(system::bt_device_line(&parsed), "Connected · 80 %");

        // Sub-panel layout hit testing
        let tmp = env::temp_dir().join(format!("nfua-ac-sub-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let st = Store::new(Some(tmp.clone()));
        let load = SystemLoad::default();
        let glance = RoomGlance::default();
        let mixer = MixerSnapshot::default();
        let wifi = WifiSnapshot { powered: true, aps };
        let bt = BtSnapshot {
            present: true,
            powered: true,
            devices: vec![parsed],
        };
        let tiles = vec![make_initial_tile("wifi", false, None)];
        let open_groups = HashSet::new();
        let expanded = HashSet::new();
        let mut eng = None;

        let state = PanelRenderState {
            width: DEFAULT_PANEL_W,
            height: 1020,
            ui_style: UiStyle::Modern,
            tile_cols: 4,
            tile_h: 58,
            accent_tiles: true,
            collapsed: false,
            edit_tiles: false,
            awake: false,
            awake_until: 0.0,
            auto_focus_active: false,
            load: &load,
            glance: &glance,
            volume: Some((0.5, false)),
            brightness: Some(70),
            mixer_open: false,
            mixer: &mixer,
            sub_panel: SubPanel::Wifi,
            wifi: &wifi,
            bt: &bt,
            media: None,
            tiles: &tiles,
            hidden_tile_count: 0,
            filter: "",
            undo_n: 0,
            sel: None,
            open_groups: &open_groups,
            expanded: &expanded,
            hover: &None,
            pressed: &None,
            drag: &None,
            sb_drag: false,
            swipe: None,
            drag_tile_id: None,
            screen_off_armed: false,
            scroll: 0,
            now: 1200.0,
        };
        let lay = compute_panel_layout(&st, &state, &mut eng, 2.0);
        assert!(lay.sub_rect.is_some());
        assert!(lay.hits.iter().any(|(h, _)| h == &PanelHit::WifiApRow("Home:5G".into())));
        assert!(lay.hits.iter().any(|(h, _)| h == &PanelHit::SubAllSettings));
        assert!(lay.hits.iter().any(|(h, _)| h == &PanelHit::SubPower));
        let _ = fs::remove_dir_all(&tmp);
    }

    fn render_panel_px(style: nfua_common_rs::theme::UiStyle, light: bool) -> Option<(ShmSurface, look::PanelLook, ModernTokens)> {
        let tmp = env::temp_dir().join(format!("nfua-ac-neon-ut-{}-{light}-{}", std::process::id(), style.as_str()));
        let _ = fs::remove_dir_all(&tmp);
        let st = Store::new(Some(tmp.clone()));
        let load = SystemLoad::default();
        let glance = RoomGlance::default();
        let mixer = MixerSnapshot::default();
        let wifi = WifiSnapshot::default();
        let bt = BtSnapshot::default();
        let tiles = vec![
            make_initial_tile("wifi", false, None),
            make_initial_tile("bluetooth", false, None),
            make_initial_tile("night", false, None),
        ];
        let open_groups = HashSet::new();
        let expanded = HashSet::new();
        let mut eng = TextEngine::new(None);
        eng.as_ref()?;
        let state = PanelRenderState {
            width: DEFAULT_PANEL_W,
            height: 900,
            ui_style: style,
            tile_cols: 4,
            tile_h: 58,
            accent_tiles: true,
            collapsed: false,
            edit_tiles: false,
            awake: false,
            awake_until: 0.0,
            auto_focus_active: false,
            load: &load,
            glance: &glance,
            volume: Some((0.5, false)),
            brightness: Some(70),
            mixer_open: false,
            mixer: &mixer,
            sub_panel: SubPanel::None,
            wifi: &wifi,
            bt: &bt,
            media: None,
            tiles: &tiles,
            hidden_tile_count: 0,
            filter: "",
            undo_n: 0,
            sel: None,
            open_groups: &open_groups,
            expanded: &expanded,
            hover: &None,
            pressed: &None,
            drag: &None,
            sb_drag: false,
            swipe: None,
            drag_tile_id: None,
            screen_off_armed: false,
            scroll: 0,
            now: 1200.0,
        };
        let lay = compute_panel_layout(&st, &state, &mut eng, 1.0);
        let plook = look::panel_look(light, "#0078d7");
        let tok = nfua_ui::palette::tokens_for(
            nfua_common_rs::modern_ui::ModernPaletteId::TitaniumNeon,
            light,
            "#0078d7",
        );
        let mut surf = ShmSurface::new_offscreen(DEFAULT_PANEL_W as u32, 900);
        let mut icons = IconLoader::new();
        render_panel(&mut surf, &st, &state, &lay, &mut eng, &mut icons, &plook, &tok, 1.0);
        let _ = fs::remove_dir_all(&tmp);
        Some((surf, plook, tok))
    }

    fn count_rgb(surf: &ShmSurface, col: (u8, u8, u8)) -> usize {
        surf.pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| (p[2], p[1], p[0]) == col)
            .count()
    }

    #[test]
    fn test_modern_panel_is_titanium_neon_without_classic_grey() {
        for light in [false, true] {
            let Some((surf, plook, tok)) = render_panel_px(nfua_common_rs::theme::UiStyle::Modern, light) else {
                return;
            };
            assert!(count_rgb(&surf, tok.canvas) > 5_000, "Neon canvas missing (light={light})");
            for c in [plook.bg, plook.card, plook.card_hover, plook.tile, plook.btn, plook.edge, plook.more] {
                if c == tok.card || c == tok.canvas {
                    continue;
                }
                assert!(count_rgb(&surf, c) < 40, "Classic grey {c:?} in Modern panel (light={light})");
            }
        }
    }

    #[test]
    fn test_classic_panel_keeps_flat_grey() {
        let Some((surf, plook, tok)) = render_panel_px(nfua_common_rs::theme::UiStyle::Classic, false) else {
            return;
        };
        assert!(count_rgb(&surf, plook.bg) > 5_000, "Classic panel background must stay {:?}", plook.bg);
        assert_eq!(count_rgb(&surf, tok.canvas), 0, "no Titanium Neon in Classic");
    }

    #[test]
    fn test_notification_retention_pruning_and_cli_restart() {
        let tmp = env::temp_dir().join(format!("nfua-ac-prune-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut st = Store::new(Some(tmp.clone()));
        st.load();
        let now = 10_000_000.0;
        let mk = |uid: u64, time: f64, snooze: f64| Entry {
            uid,
            nid: uid as u32,
            owner: ":1.1".into(),
            key: "App".into(),
            app: "App".into(),
            desktop: "".into(),
            icon: "".into(),
            summary: format!("Item {uid}"),
            body: "".into(),
            actions: vec![],
            time,
            image: "".into(),
            image_icon: "".into(),
            urgency: 1,
            pid: 0,
            resident: false,
            snooze_until: snooze,
            reminded: false,
            value: None,
            links: vec![],
        };
        // 40 days old (pruned)
        st.add(mk(1, now - 40.0 * 86_400.0, 0.0), 0);
        // 40 days old but actively snoozed into the future (kept)
        st.add(mk(2, now - 40.0 * 86_400.0, now + 3600.0), 0);
        // 5 days old (kept)
        st.add(mk(3, now - 5.0 * 86_400.0, 0.0), 0);

        // 0 days disables pruning
        assert_eq!(st.prune_older_than(0, now), 0);
        assert_eq!(st.count(), 3);

        // 30 days prunes only entry 1
        assert_eq!(st.prune_older_than(30, now), 1);
        assert_eq!(st.count(), 2);
        assert!(st.get(1).is_none());
        assert!(st.get(2).is_some());
        assert!(st.get(3).is_some());

        // notifyrc pruning
        let rc = "[Applications][oldapp]\nSeen=true\n\n[Applications][customgone]\nShowPopups=false\n\n[Applications][alive]\nInstalled=false\nSeen=true\n";
        let (pruned_rc, rep) = store::prune_notifyrc_text(rc, |a| a == "alive");
        assert_eq!(rep.dropped, vec!["oldapp"]);
        assert_eq!(rep.marked, vec!["customgone"]);
        assert_eq!(rep.unmarked, vec!["alive"]);
        assert!(!pruned_rc.contains("[Applications][oldapp]"));
        assert!(pruned_rc.contains("Installed=false"));

        // CLI --restart parsing
        assert_eq!(parse_cli_action(&["--restart".into()]), CliAction::Restart);
        assert_eq!(parse_cli_action(&["--daemon".into()]), CliAction::Daemon);
        assert_eq!(parse_cli_action(&[]), CliAction::Toggle);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_right_click_mute_toggles_muted_apps() {
        let mut muted_apps: Vec<String> = Vec::new();
        assert!(!is_app_muted_in(&muted_apps, "Discord", "discord"));

        // Right-click "Mute pop-ups from Discord" adds to muted_apps
        assert!(toggle_muted_app(&mut muted_apps, "Discord", "discord"));
        assert_eq!(muted_apps, vec!["Discord".to_string()]);
        assert!(is_app_muted_in(&muted_apps, "Discord", "discord"));
        assert!(is_app_muted_in(&muted_apps, "discord", ""));

        // KeyTable validates and round-trips muted_apps config cleanly
        let keys = key_table();
        let mut raw = Map::new();
        raw.insert("muted_apps".into(), json!(muted_apps));
        let eff = keys.effective(&raw);
        let loaded = parse_string_list(eff.get("muted_apps"));
        assert_eq!(loaded, vec!["Discord".to_string()]);

        // Right-click "Unmute pop-ups from Discord" removes cleanly
        assert!(!toggle_muted_app(&mut muted_apps, "Discord", "discord"));
        assert!(muted_apps.is_empty());
        assert!(!is_app_muted_in(&muted_apps, "Discord", "discord"));
    }

    #[test]
    fn test_toast_pin_suppresses_autodismiss_and_quiet_mute_updates_lists() {
        let now = Instant::now();
        let expired = Some(now - Duration::from_secs(1));
        let future = Some(now + Duration::from_secs(5));

        // Normal expired toast auto-dismisses
        assert!(toast_should_auto_dismiss(false, false, false, false, expired, now));
        // Unexpired toast does not auto-dismiss
        assert!(!toast_should_auto_dismiss(false, false, false, false, future, now));
        // Pinned toast NEVER auto-dismisses even when past expiry
        assert!(!toast_should_auto_dismiss(true, false, false, false, expired, now));
        // Toast with open context menu NEVER auto-dismisses even when past expiry
        assert!(!toast_should_auto_dismiss(false, false, true, false, expired, now));
        // Hovered toast does not auto-dismiss
        assert!(!toast_should_auto_dismiss(false, false, false, true, expired, now));

        // Toast layout hit-tests Options gear button next to Close
        let mut eng = TextEngine::new(None);
        let e = Entry {
            uid: 1,
            nid: 1,
            owner: String::new(),
            key: "chat".into(),
            app: "ChatApp".into(),
            desktop: String::new(),
            icon: String::new(),
            summary: "New message".into(),
            body: "Hello from toast".into(),
            actions: vec![],
            time: 0.0,
            image: String::new(),
            image_icon: String::new(),
            urgency: 1,
            pid: 0,
            resident: false,
            snooze_until: 0.0,
            reminded: false,
            value: None,
            links: vec![],
        };
        let lay = compute_toast_layout(&e, &mut eng, 2.0);
        assert!(lay.options_rect.x + lay.options_rect.w <= lay.close_rect.x);
        assert_eq!(
            lay.hit_test(lay.options_rect.x + 4, lay.options_rect.y + 4),
            Some(ToastHit::Options)
        );
        assert_eq!(
            lay.hit_test(lay.close_rect.x + 4, lay.close_rect.y + 4),
            Some(ToastHit::Close)
        );

        // Quiet and Mute updates keep quiet_apps & muted_apps mutually exclusive and round-trip via KeyTable
        let mut quiet_apps: Vec<String> = Vec::new();
        let mut muted_apps: Vec<String> = Vec::new();
        set_app_quiet(&mut quiet_apps, &mut muted_apps, "ChatApp", "chat");
        assert!(is_app_in_list(&quiet_apps, "ChatApp", "chat"));
        assert!(!is_app_muted_in(&muted_apps, "ChatApp", "chat"));

        // Switching to muted removes from quiet_apps and adds to muted_apps
        set_app_muted(&mut quiet_apps, &mut muted_apps, "ChatApp", "chat");
        assert!(!is_app_in_list(&quiet_apps, "ChatApp", "chat"));
        assert!(is_app_muted_in(&muted_apps, "ChatApp", "chat"));

        // Switching back to quiet removes from muted_apps and adds to quiet_apps
        set_app_quiet(&mut quiet_apps, &mut muted_apps, "ChatApp", "chat");
        assert!(is_app_in_list(&quiet_apps, "ChatApp", "chat"));
        assert!(!is_app_muted_in(&muted_apps, "ChatApp", "chat"));

        let keys = key_table();
        let mut raw = Map::new();
        raw.insert("quiet_apps".into(), json!(quiet_apps));
        raw.insert("muted_apps".into(), json!(muted_apps));
        let eff = keys.effective(&raw);
        assert_eq!(parse_string_list(eff.get("quiet_apps")), vec!["ChatApp".to_string()]);
        assert!(parse_string_list(eff.get("muted_apps")).is_empty());
    }

    #[test]
    fn test_manual_dnd_vs_auto_focus_precedence_and_clean_restore() {
        let _lg = LocaleTestGuard::set("en");
        let mut fd = FocusDndState::default();
        assert!(!fd.is_dnd_active());
        assert_eq!(fd.tile_sub(), None);

        // 1. Auto-Focus turns DND on cleanly without mutating manual_dnd
        fd.set_auto_focus(true, "game");
        assert!(fd.is_dnd_active());
        assert!(!fd.manual_dnd);
        assert!(fd.auto_focus_active);
        assert_eq!(fd.tile_sub().as_deref(), Some("Focus · Game"));

        // Exiting game restores DND off when manual_dnd was false
        fd.set_auto_focus(false, "");
        assert!(!fd.is_dnd_active());
        assert!(!fd.manual_dnd);
        assert!(!fd.auto_focus_active);
        assert_eq!(fd.tile_sub(), None);

        // 2. Pre-existing Manual DND MUST NEVER be clobbered when game/creator exits
        fd.set_manual_dnd(true, 0.0);
        assert!(fd.is_dnd_active());
        fd.set_auto_focus(true, "creator");
        assert!(fd.is_dnd_active());
        assert!(fd.manual_dnd);
        assert!(fd.auto_focus_active);

        // Game/Creator exit clears ONLY auto_focus_active, keeping Manual DND active
        fd.set_auto_focus(false, "");
        assert!(!fd.auto_focus_active);
        assert!(fd.manual_dnd);
        assert!(fd.is_dnd_active());

        // 3. Manual DND toggled ON during Auto-Focus survives Auto-Focus exit
        fd.set_manual_dnd(false, 0.0);
        fd.set_auto_focus(true, "game");
        fd.set_manual_dnd(true, 2000.0);
        fd.set_auto_focus(false, "");
        assert!(fd.manual_dnd);
        assert_eq!(fd.dnd_until, 2000.0);
        assert!(fd.is_dnd_active());
        assert!(fd.expire_manual_timer(2001.0));
        assert!(!fd.is_dnd_active());
    }

    #[test]
    fn test_auto_focus_queues_non_critical_and_allows_critical_bypass() {
        let mut fd = FocusDndState::default();
        fd.set_auto_focus(true, "creator");

        // Non-critical notifications (low=0, normal=1) never pop toasts while Auto-Focus is active
        assert!(!fd.should_show_toast(0, false, true, false, false, false, false));
        assert!(!fd.should_show_toast(1, false, false, false, false, false, false));
        assert!(!fd.should_show_toast(1, false, false, true, true, false, false));

        // Critical urgency alerts (urgency=2) ALWAYS get through, even with Auto-Focus AND fullscreen!
        assert!(fd.should_show_toast(2, false, false, false, false, false, false));
        assert!(fd.should_show_toast(2, false, false, false, true, false, false));
        assert!(fd.should_show_toast(2, true, false, false, true, false, false));

        // Locked session or open Action Center panel still keeps toasts hidden
        assert!(!fd.should_show_toast(2, false, false, false, false, true, false));
        assert!(!fd.should_show_toast(2, false, false, false, false, false, true));

        // After Auto-Focus clears (with manual_dnd=false), normal toasts pop again
        fd.set_auto_focus(false, "");
        assert!(fd.should_show_toast(1, false, false, false, false, false, false));
    }

    #[test]
    fn test_focus_mode_active_status_pill_layout_and_render() {
        let _lg = LocaleTestGuard::set("en");
        let tmp = env::temp_dir().join(format!("nfua-ac-focus-pill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let st = Store::new(Some(tmp.clone()));
        let load = SystemLoad {
            cpu: Some(22),
            ram: Some(48),
            gpu: Some(71),
        };
        let glance = RoomGlance::default();
        let mixer = MixerSnapshot::default();
        let wifi = WifiSnapshot::default();
        let bt = BtSnapshot::default();
        let tiles = vec![make_initial_tile("dnd", true, Some("Focus · Game".into()))];
        let open_groups = HashSet::new();
        let expanded = HashSet::new();
        let mut eng = TextEngine::new(None);

        for style in [nfua_common_rs::theme::UiStyle::Modern, nfua_common_rs::theme::UiStyle::Classic] {
            let off_state = PanelRenderState {
                width: DEFAULT_PANEL_W,
                height: 900,
                ui_style: style,
                tile_cols: 4,
                tile_h: 58,
                accent_tiles: true,
                collapsed: false,
                edit_tiles: false,
                awake: false,
                awake_until: 0.0,
                auto_focus_active: false,
                load: &load,
                glance: &glance,
                volume: Some((0.5, false)),
                brightness: Some(70),
                mixer_open: false,
                mixer: &mixer,
                sub_panel: SubPanel::None,
                wifi: &wifi,
                bt: &bt,
                media: None,
                tiles: &tiles,
                hidden_tile_count: 0,
                filter: "",
                undo_n: 0,
                sel: None,
                open_groups: &open_groups,
                expanded: &expanded,
                hover: &None,
                pressed: &None,
                drag: &None,
                sb_drag: false,
                swipe: None,
                drag_tile_id: None,
                screen_off_armed: false,
                scroll: 0,
                now: 1200.0,
            };
            let lay_off = compute_panel_layout(&st, &off_state, &mut eng, 1.0);
            assert!(lay_off.focus_pill_rect.is_none());

            let on_state = PanelRenderState {
                auto_focus_active: true,
                ..off_state
            };
            let lay_on = compute_panel_layout(&st, &on_state, &mut eng, 1.0);
            let fr = lay_on.focus_pill_rect.expect("focus_pill_rect must be present when auto_focus_active");
            assert!(fr.y >= render::HEADER_H);
            assert!(fr.bottom() <= lay_on.vol_y);
            if let Some(lr) = lay_on.load_rect {
                assert!(lr.bottom() <= fr.y, "focus pill must not overlap system load row");
            }

            if eng.is_some() {
                let plook = look::panel_look(false, "#0078d7");
                let tok = look::resolve_modern_tokens_with(
                    nfua_common_rs::modern_ui::ModernPaletteId::TitaniumNeon,
                    false,
                    "#0078d7",
                    &Map::new(),
                );
                let mut surf = ShmSurface::new_offscreen(DEFAULT_PANEL_W as u32, 900);
                let mut icons = IconLoader::new();
                render_panel(&mut surf, &st, &on_state, &lay_on, &mut eng, &mut icons, &plook, &tok, 1.0);
                assert!(count_rgb(&surf, tok.accent_soft) > 50 || count_rgb(&surf, plook.accent) > 50);
            }
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_cozy_warm_and_soft_pastel_modern_colors_propagation() {
        use nfua_common_rs::modern_ui::ModernPaletteId;
        use nfua_common_rs::themes_gallery::find_theme;

        let warm = find_theme("warm-cream").expect("warm-cream preset");
        let sakura = find_theme("sakura-pastel").expect("sakura-pastel preset");
        let obsidian = find_theme("nfua-obsidian").expect("nfua-obsidian preset");

        // 1. Warm Cream (Cozy Warm light preset) overrides light canvas/card/text cleanly
        let warm_map = warm.modern_colors_map();
        let warm_tok = look::resolve_modern_tokens_with(
            ModernPaletteId::TitaniumNeon,
            true,
            warm.accent_hex,
            &warm_map,
        );
        let default_light = look::resolve_modern_tokens_with(
            ModernPaletteId::TitaniumNeon,
            true,
            warm.accent_hex,
            &Map::new(),
        );
        assert_ne!(warm_tok.canvas, default_light.canvas);
        assert_eq!(
            warm_tok.canvas,
            theme::hex_to_rgb(warm_map["canvas"].as_str().unwrap()).unwrap()
        );
        assert_eq!(
            warm_tok.card,
            theme::hex_to_rgb(warm_map["card"].as_str().unwrap()).unwrap()
        );
        assert!(theme::contrast_ratio_rgb(warm_tok.text, warm_tok.card) >= 4.5);

        // 2. Sakura Pastel (Soft Pastel light preset) overrides light canvas/card cleanly
        let sakura_map = sakura.modern_colors_map();
        let sakura_tok = look::resolve_modern_tokens_with(
            ModernPaletteId::TitaniumNeon,
            true,
            sakura.accent_hex,
            &sakura_map,
        );
        assert_eq!(
            sakura_tok.canvas,
            theme::hex_to_rgb(sakura_map["canvas"].as_str().unwrap()).unwrap()
        );
        assert!(theme::contrast_ratio_rgb(sakura_tok.text, sakura_tok.card) >= 4.5);

        // 3. Mismatched light/dark overrides never bleed across modes
        let bleed_dark = look::resolve_modern_tokens_with(
            ModernPaletteId::TitaniumNeon,
            false,
            "#0078d7",
            &warm_map,
        );
        assert_eq!(bleed_dark.canvas, nfua_ui::palette::DARK.base);

        let obs_map = obsidian.modern_colors_map();
        let bleed_light = look::resolve_modern_tokens_with(
            ModernPaletteId::TitaniumNeon,
            true,
            "#0078d7",
            &obs_map,
        );
        assert_eq!(bleed_light.canvas, nfua_ui::palette::LIGHT.base);

        // 4. Shell theme file loader picks up Cozy Warm overrides and renders them
        let tmp = env::temp_dir().join(format!("nfua-ac-cozy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let theme_file = tmp.join("theme.json");
        fs::write(
            &theme_file,
            json!({
                "modern_palette": "titanium_neon",
                "modern_colors": warm_map,
            })
            .to_string(),
        )
        .unwrap();
        let from_file = look::resolve_shell_modern_tokens_from(&theme_file, true, warm.accent_hex);
        assert_eq!(from_file.canvas, warm_tok.canvas);
        assert_eq!(from_file.card, warm_tok.card);

        if let Some(eng) = TextEngine::new(None) {
            let st = Store::new(Some(tmp.join("store")));
            let load = SystemLoad::default();
            let glance = RoomGlance::default();
            let mixer = MixerSnapshot::default();
            let wifi = WifiSnapshot::default();
            let bt = BtSnapshot::default();
            let tiles = vec![make_initial_tile("dnd", false, None)];
            let open_groups = HashSet::new();
            let expanded = HashSet::new();
            let state = PanelRenderState {
                width: DEFAULT_PANEL_W,
                height: 900,
                ui_style: nfua_common_rs::theme::UiStyle::Modern,
                tile_cols: 4,
                tile_h: 58,
                accent_tiles: true,
                collapsed: false,
                edit_tiles: false,
                awake: false,
                awake_until: 0.0,
                auto_focus_active: true,
                load: &load,
                glance: &glance,
                volume: Some((0.5, false)),
                brightness: Some(70),
                mixer_open: false,
                mixer: &mixer,
                sub_panel: SubPanel::None,
                wifi: &wifi,
                bt: &bt,
                media: None,
                tiles: &tiles,
                hidden_tile_count: 0,
                filter: "",
                undo_n: 0,
                sel: None,
                open_groups: &open_groups,
                expanded: &expanded,
                hover: &None,
                pressed: &None,
                drag: &None,
                sb_drag: false,
                swipe: None,
                drag_tile_id: None,
                screen_off_armed: false,
                scroll: 0,
                now: 1200.0,
            };
            let mut eng_opt = Some(eng);
            let lay = compute_panel_layout(&st, &state, &mut eng_opt, 1.0);
            let plook = look::panel_look(true, warm.accent_hex);
            let mut surf = ShmSurface::new_offscreen(DEFAULT_PANEL_W as u32, 900);
            let mut icons = IconLoader::new();
            render_panel(&mut surf, &st, &state, &lay, &mut eng_opt, &mut icons, &plook, &from_file, 1.0);
            assert!(count_rgb(&surf, from_file.canvas) > 5_000, "Warm Cream canvas pixels missing");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_uk_i18n_translations_and_panel_layout() {
        assert_eq!(i18n::tr_locale("uk", "Action Center"), "Центр підтримки");
        assert_eq!(i18n::tr_locale("uk", "Notifications"), "Сповіщення");
        assert_eq!(i18n::tr_locale("uk", "No new notifications"), "Немає нових сповіщень");
        assert_eq!(i18n::tr_locale("uk", "Clear all"), "Очистити все");
        assert_eq!(i18n::tr_locale("uk", "Focus assist"), "Фокусування уваги");
        assert_eq!(i18n::tr_locale("uk", "Do Not Disturb"), "Не турбувати");
        assert_eq!(i18n::tr_locale("uk", "Night light"), "Нічне світло");
        assert_eq!(i18n::tr_locale("uk", "Game Mode"), "Ігровий режим");
        assert_eq!(i18n::tr_locale("uk", "Bluetooth"), "Bluetooth");
        assert_eq!(i18n::tr_locale("uk", "Wi-Fi"), "Wi-Fi");
        assert_eq!(i18n::tr_locale("uk", "Network"), "Мережа");
        assert_eq!(i18n::tr_locale("uk", "All settings"), "Усі параметри");
        assert_eq!(i18n::tr_locale("uk", "Brightness"), "Яскравість");
        assert_eq!(i18n::tr_locale("uk", "Volume"), "Гучність");
        assert_eq!(i18n::tr_locale("uk", "Expand"), "Розгорнути");
        assert_eq!(i18n::tr_locale("uk", "Collapse"), "Згорнути");

        let _lg = LocaleTestGuard::set("uk");
        assert_eq!(tile_meta("dnd").0, "Фокусування уваги");
        assert_eq!(tile_meta("nightlight").0, "Нічне світло");
        assert_eq!(tile_meta("network").0, "Мережа");
        assert_eq!(tile_meta("settings").0, "Усі параметри");

        let mut fd = FocusDndState::default();
        fd.set_auto_focus(true, "");
        assert_eq!(fd.tile_sub().as_deref(), Some("Режим фокусування"));
        fd.set_auto_focus(true, "game");
        assert_eq!(fd.tile_sub().as_deref(), Some("Фокус · Game"));
        fd.set_auto_focus(false, "");
        fd.set_manual_dnd(true, 1000.0);
        assert!(fd.tile_sub().unwrap().starts_with("до "));

        let dev = system::BtDevice {
            address: "AA:BB".into(),
            name: "Headphones".into(),
            connected: true,
            battery: Some(90),
            kind: "headset".into(),
        };
        assert_eq!(system::bt_device_line(&dev), "Підключено · 90 %");

        let tmp = env::temp_dir().join(format!("nfua-ac-uk-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let st = Store::new(Some(tmp.clone()));
        let load = SystemLoad::default();
        let glance = RoomGlance::default();
        let mixer = MixerSnapshot::default();
        let wifi = WifiSnapshot::default();
        let bt = BtSnapshot::default();
        let tiles = vec![
            make_initial_tile("network", true, None),
            make_initial_tile("dnd", true, fd.tile_sub()),
            make_initial_tile("nightlight", false, None),
            make_initial_tile("settings", false, None),
        ];
        let open_groups = HashSet::new();
        let expanded = HashSet::new();
        let mut eng = TextEngine::new(None);
        for style in [nfua_common_rs::theme::UiStyle::Modern, nfua_common_rs::theme::UiStyle::Classic] {
            let state = PanelRenderState {
                width: DEFAULT_PANEL_W,
                height: 900,
                ui_style: style,
                tile_cols: 4,
                tile_h: 58,
                accent_tiles: true,
                collapsed: false,
                edit_tiles: false,
                awake: false,
                awake_until: 0.0,
                auto_focus_active: true,
                load: &load,
                glance: &glance,
                volume: Some((0.5, false)),
                brightness: Some(70),
                mixer_open: false,
                mixer: &mixer,
                sub_panel: SubPanel::None,
                wifi: &wifi,
                bt: &bt,
                media: None,
                tiles: &tiles,
                hidden_tile_count: 0,
                filter: "",
                undo_n: 0,
                sel: None,
                open_groups: &open_groups,
                expanded: &expanded,
                hover: &None,
                pressed: &None,
                drag: &None,
                sb_drag: false,
                swipe: None,
                drag_tile_id: None,
                screen_off_armed: false,
                scroll: 0,
                now: 1200.0,
            };
            let lay = compute_panel_layout(&st, &state, &mut eng, 2.0);
            assert!(lay.collapse_rect.right() <= DEFAULT_PANEL_W);
            assert!(lay.clear_rect.right() <= lay.manage_rect.x);
            if let Some(ref mut e) = Some(&mut eng) {
                let mut surf = ShmSurface::new_offscreen((DEFAULT_PANEL_W * 2) as u32, 1800);
                let mut icons = IconLoader::new();
                let plook = look::panel_look(false, "#0078d7");
                let tok = look::resolve_modern_tokens_with(
                    nfua_common_rs::modern_ui::ModernPaletteId::TitaniumNeon,
                    false,
                    "#0078d7",
                    &Map::new(),
                );
                render_panel(&mut surf, &st, &state, &lay, e, &mut icons, &plook, &tok, 2.0);
            }
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_laptop_short_workarea_and_missing_brightness_layout() {
        let _lg = LocaleTestGuard::set("en");
        let tmp = env::temp_dir().join(format!("nfua-ac-laptop-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let st = Store::new(Some(tmp.clone()));
        let load = SystemLoad::default();
        let glance = RoomGlance::default();
        let mixer = MixerSnapshot::default();
        let wifi = WifiSnapshot::default();
        let bt = BtSnapshot::default();
        let tiles: Vec<TileState> = DEFAULT_TILES
            .iter()
            .map(|id| make_initial_tile(id, false, None))
            .collect();
        let open_groups = HashSet::new();
        let expanded = HashSet::new();
        let mut eng = TextEngine::new(None);

        for style in [nfua_common_rs::theme::UiStyle::Modern, nfua_common_rs::theme::UiStyle::Classic] {
            // 1. Short 646 lpx workarea WITH brightness keeps >= 140 lpx notification viewport
            let short_bri = PanelRenderState {
                width: DEFAULT_PANEL_W,
                height: 646,
                ui_style: style,
                tile_cols: 4,
                tile_h: 58,
                accent_tiles: true,
                collapsed: false,
                edit_tiles: false,
                awake: false,
                awake_until: 0.0,
                auto_focus_active: false,
                load: &load,
                glance: &glance,
                volume: Some((0.5, false)),
                brightness: Some(70),
                mixer_open: false,
                mixer: &mixer,
                sub_panel: SubPanel::None,
                wifi: &wifi,
                bt: &bt,
                media: None,
                tiles: &tiles,
                hidden_tile_count: 0,
                filter: "",
                undo_n: 0,
                sel: None,
                open_groups: &open_groups,
                expanded: &expanded,
                hover: &None,
                pressed: &None,
                drag: &None,
                sb_drag: false,
                swipe: None,
                drag_tile_id: None,
                screen_off_armed: false,
                scroll: 0,
                now: 1200.0,
            };
            let lay_bri = compute_panel_layout(&st, &short_bri, &mut eng, 1.0);
            assert!(
                lay_bri.view_rect.h >= 140,
                "style {:?}: short 646 lpx viewport {} must be >= 140 lpx",
                style,
                lay_bri.view_rect.h
            );
            assert!(lay_bri.hits.iter().any(|(h, _)| matches!(h, PanelHit::Bri)));

            // 2. When brightness is None, SL_H + gap is omitted completely and coll_y moves down cleanly
            let no_bri = PanelRenderState {
                brightness: None,
                ..short_bri
            };
            let lay_nobri = compute_panel_layout(&st, &no_bri, &mut eng, 1.0);
            assert_eq!(lay_nobri.bri_track.h, 0);
            assert_eq!(lay_nobri.sun_rect.h, 0);
            assert!(!lay_nobri.hits.iter().any(|(h, _)| matches!(h, PanelHit::Bri | PanelHit::Sun)));
            assert_eq!(lay_nobri.coll_y, lay_nobri.bri_y - render::COLL_H);
            assert_eq!(lay_nobri.bri_y, lay_nobri.tiles_y);
            assert!(
                lay_nobri.view_rect.h >= 140 + render::SL_H,
                "omitting SL_H must reclaim notification space on 646 lpx height"
            );
        }

        // Private image destination refuses symlink clobber / pre-existing file
        let img_target = tmp.join("real.png");
        fs::create_dir_all(&tmp).unwrap();
        fs::write(&img_target, b"keep").unwrap();
        let sym_dest = tmp.join("99.png");
        std::os::unix::fs::symlink(&img_target, &sym_dest).unwrap();
        assert!(!write_private_new_file(&sym_dest, b"overwrite"));
        assert_eq!(fs::read(&img_target).unwrap(), b"keep");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_actioncenter_ux_fixes_clipping_anchor_scroll_and_screen_off_slot() {
        assert_eq!(
            DEFAULT_TILES.last(),
            Some(&"screen_off"),
            "screen_off must sit in the last default tile slot"
        );

        let tmp = env::temp_dir().join(format!("nfua-ac-ux-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut st = Store::new(Some(tmp.clone()));
        for i in 0..12 {
            let uid = st.new_uid();
            st.add(
                Entry {
                    uid,
                    nid: 100 + i,
                    owner: ":1.1".into(),
                    key: "appone".into(),
                    app: "AppOne".into(),
                    desktop: "".into(),
                    icon: "".into(),
                    summary: format!("Msg {i}"),
                    body: "Body line for testing clipped hit rects and anchor scroll".into(),
                    actions: vec![],
                    time: 1000.0 + i as f64,
                    image: "".into(),
                    image_icon: "".into(),
                    urgency: 1,
                    pid: 0,
                    resident: false,
                    snooze_until: 0.0,
                    reminded: false,
                    value: None,
                    links: vec![],
                },
                0,
            );
        }
        let load = SystemLoad::default();
        let glance = RoomGlance::default();
        let mixer = MixerSnapshot::default();
        let wifi = WifiSnapshot::default();
        let bt = BtSnapshot::default();
        let tiles: Vec<TileState> = DEFAULT_TILES
            .iter()
            .map(|id| make_initial_tile(id, false, None))
            .collect();
        let mut open_groups = HashSet::new();
        let expanded = HashSet::new();
        let mut eng = TextEngine::new(None);

        // Expand group so content overflows view_rect, then scroll partway down.
        open_groups.insert("appone".into());
        let state = PanelRenderState {
            width: DEFAULT_PANEL_W,
            height: 680,
            ui_style: nfua_common_rs::theme::UiStyle::Modern,
            tile_cols: 4,
            tile_h: 58,
            accent_tiles: true,
            collapsed: false,
            edit_tiles: false,
            awake: false,
            awake_until: 0.0,
            auto_focus_active: false,
            load: &load,
            glance: &glance,
            volume: Some((0.5, false)),
            brightness: Some(70),
            mixer_open: false,
            mixer: &mixer,
            sub_panel: SubPanel::None,
            wifi: &wifi,
            bt: &bt,
            media: None,
            tiles: &tiles,
            hidden_tile_count: 0,
            filter: "",
            undo_n: 0,
            sel: None,
            open_groups: &open_groups,
            expanded: &expanded,
            hover: &None,
            pressed: &None,
            drag: &None,
            sb_drag: false,
            swipe: None,
            drag_tile_id: None,
            screen_off_armed: true,
            scroll: 80,
            now: 1200.0,
        };
        let lay = compute_panel_layout(&st, &state, &mut eng, 2.0);
        assert!(lay.max_scroll > 100, "expanded list must scroll");
        // Every scrollable-list hit rect must be strictly contained inside lay.view_rect!
        for (h, r) in &lay.hits {
            if matches!(
                h,
                PanelHit::Group(_)
                    | PanelHit::GroupClose(_)
                    | PanelHit::More(_)
                    | PanelHit::Card(_)
                    | PanelHit::CardClose(_)
                    | PanelHit::CardChev(_)
                    | PanelHit::CardLink(_, _)
                    | PanelHit::CardBtn(_, _)
            ) {
                assert!(
                    r.y >= lay.view_rect.y && r.bottom() <= lay.view_rect.bottom(),
                    "scrollable hit {h:?} rect {r:?} escaped view_rect {:?}",
                    lay.view_rect
                );
            }
        }

        // Scroll-to-reveal brings off-screen selected card into view
        let uids = lay.card_uids();
        let first_uid = uids[0];
        let last_uid = *uids.last().unwrap();
        let s_top = scroll_to_reveal_card(&lay, state.scroll, first_uid);
        assert!(s_top <= state.scroll, "revealing top card must scroll upward");
        let s_bot = scroll_to_reveal_card(&lay, 0, last_uid);
        assert!(s_bot > 0, "revealing bottom card must scroll downward");

        // Scroll anchor keeps More row at the exact same screen Y
        let anchor_sy = lay.view_rect.y + 40;
        let anchored = scroll_for_more_anchor(&lay, "appone", anchor_sy);
        assert!(anchored.is_some());

        // Interactive VScrollbar: >= 24px min thumb, >= 16px hit strip, zero-jump thumb drag,
        // track jump, and clamp_to_optional when panel grows tall enough to remove overflow.
        let sb = lay.scrollbar.expect("overflowing list must populate VScrollbar");
        assert!(sb.thumb_h >= VScrollbar::MIN_THUMB_PX);
        assert!(sb.hit_w >= 16);
        let (grab, jumped) = sb.on_press(sb.hit_x + 1, sb.thumb_y + 2).expect("thumb hit");
        assert_eq!(jumped, None, "thumb press must not jump");
        let dragged = sb.drag_scroll(sb.thumb_y + 30, grab);
        assert!(dragged > 0 && dragged <= sb.max_scroll);
        let tall = PanelRenderState { height: 2400, scroll: dragged, ..state };
        let lay_tall = compute_panel_layout(&st, &tall, &mut eng, 2.0);
        assert!(lay_tall.scrollbar.is_none());
        let mut s = dragged;
        VScrollbar::clamp_to_optional(&mut s, lay_tall.scrollbar.as_ref());
        assert_eq!(s, 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn panel_glass_preserved_on_cfg_save_without_theme_or_geometry_change() {
        assert!(!should_reset_panel_glass(false, false));
        assert!(should_reset_panel_glass(true, false));
        assert!(should_reset_panel_glass(false, true));
        assert!(should_reset_panel_glass(true, true));
    }
}
