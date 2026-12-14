//! `nfua-alttab-rs`: 100% 1:1 drop-in Rust Alt+Tab task switcher, Snap Assist, and
//! Task View (Dark + Light) for NFUA OS.
//!
//! Architecture:
//! - Dual-mode FreeType + Fontconfig + rustybuzz text (`smoothing=off` hand-hinted Arial hard
//!   pixels vs `smoothing=on` smooth hintslight AA), physical-pixel 200% HiDPI layout.
//! - X11 MIT-SHM 24-bit TrueColor backbuffer painted before map and released immediately on
//!   hide (`shm::detach` + `shmdt` + `malloc_trim(0)`) so idle RSS stays tiny (< 6 MB).
//! - Compile-time leak-proof RAII `ActiveKeyboardGrab` (`Drop`) wrapping `KeyboardGrabGuard`,
//!   making leaked X11 grabs (`R24`) impossible.
//! - Physical X11 keycodes (group-0 keysyms) so US + Ukrainian layouts navigate identically.
//! - Desktop-themed HiDPI Xcursors (`CursorManager`), discrete wheel burst coalescing
//!   (`WheelCoalescer`), `MotionNotify` coalescing for zero-flicker 160 Hz navigation.
//! - Fail-closed `LockWatch` guard with < 0.05 ms hot-path check + zero idle CPU wakeups.

mod grab;
mod keydrain;
mod layout;
mod rawkeys;
mod render;
mod windows;
mod xtext;

type SnapRect = (i32, i32, i32, i32);
type SnapTile = (u32, u32, u32, u32, u32);
type SnapTarget = (SnapRect, Option<SnapTile>);
type ActivateTarget = (WinInfo, Option<SnapTarget>);

use crate::grab::{any_key_down, ActiveKeyboardGrab, PassiveGrabs, MOD_ALT, MOD_CTRL, MOD_SHIFT};
use crate::layout::{
    center_layout_in_area, compute_layout, compute_taskview_layout, rect_contains,
    resolve_tv_drag_target, snap_free_area, step_vertical_nowrap, step_vertical_wrap, PanelLayout,
    TaskViewLayout, TilePalette, TvDragTarget, ALT_TAB_DARK, SNAP_AREAS, TASKVIEW_DARK,
    TASKVIEW_LIGHT,
};
use crate::keydrain::KeyDrain;
use crate::rawkeys::RawKeys;
use crate::render::{render_alttab_panel, render_taskview, TvDragVisual, TvFocus, TvHover};
use crate::windows::{WinInfo, WindowTracker, ALL_DESKTOPS};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch::{self, LockCheckOptions, LockState};
use nfua_common_rs::monitor_scale::{self, ScaleMap};
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END,
    XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb::{self, CoreKeymap};
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, EventMask, InputFocus,
    KeyButMask, Mapping, NotifyDetail, NotifyMode, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;
use x11rb::CURRENT_TIME;

const APP: &str = "nfua-alttab";
const CONF: &str = "alttab";

const GRAB_RETRY_ACTIVE_MS: u64 = 30;
const LAUNCH_GRACE_MS: u64 = 150;
const TV_DRAG_START: f32 = 8.0;

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_DELETE: u32 = 0xff9f;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const XK_D_LOWER: u32 = 0x0064;
const XK_D_UPPER: u32 = 0x0044;
const XK_F4: u32 = 0xffc1;

const HELP: &str = "\
nfua-alttab-rs: drop-in Rust Alt+Tab task switcher and Task View for NFUA OS.

    nfua-alttab-rs [--daemon]                    run the resident Alt+Tab switcher
    nfua-alttab-rs --start                       start the resident daemon in the background
    nfua-alttab-rs --restart                     restart the resident daemon cleanly
    nfua-alttab-rs --standalone                  run standalone daemon without single-instance lock
    nfua-alttab-rs --standalone --taskview       open one-shot Task View without touching live daemon
    nfua-alttab-rs --standalone --show|--sticky  open one-shot sticky Alt+Tab without touching live daemon
    nfua-alttab-rs --show                        open the Alt+Tab switcher immediately
    nfua-alttab-rs --next                        open or step to the next window
    nfua-alttab-rs --prev                        open or step to the previous window
    nfua-alttab-rs --sticky                      open sticky Alt+Tab panel (Ctrl+Alt+Tab mode)
    nfua-alttab-rs --taskview                    toggle Task View (Win+Tab)
    nfua-alttab-rs --desktop CMD                 virtual desktop: new | close | left | right
    nfua-alttab-rs --status                      print JSON status (read-only)
    nfua-alttab-rs --get KEY                     print effective setting as JSON
    nfua-alttab-rs --set K=V ...                 validate and apply setting(s)
    nfua-alttab-rs --keys [--json]               list settings table or JSON schema
    nfua-alttab-rs --reload                      re-read config, theme, fonts, and key grabs
    nfua-alttab-rs --quit                        stop the running daemon";

// ---------------------------------------------------------------------------
// Signal self-pipe for zero-wakeup poll(2)
// ---------------------------------------------------------------------------

static SIG_W: AtomicI32 = AtomicI32::new(-1);
static STOP_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_sig: libc::c_int) {
    STOP_FLAG.store(true, Ordering::SeqCst);
    let fd = SIG_W.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = b'Q';
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

fn setup_sig_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    STOP_FLAG.store(false, Ordering::SeqCst);
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    SIG_W.store(fds[1], Ordering::Relaxed);
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_term as *const () as libc::sighandler_t);
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

// ---------------------------------------------------------------------------
// Fast Fail-Closed Lock Monitor (< 0.05 ms on Alt+Tab open hot path)
// ---------------------------------------------------------------------------

struct LockMonitor {
    /// Cached initial/refreshed fail-closed logind state so opening Alt+Tab never blocks on busctl.
    logind_state: LockState,
}

impl LockMonitor {
    fn new() -> Self {
        let initial = lockwatch::session_lock_state(&LockCheckOptions::default());
        Self {
            logind_state: initial,
        }
    }

    fn refresh(&mut self) {
        self.logind_state = lockwatch::session_lock_state(&LockCheckOptions::default());
    }

    /// Evaluate lock state in < 0.05 ms:
    /// 1. Honours `NFUA_LOCK_STATE` in test harness immediately.
    /// 2. Checks live lockscreen marker file synchronously (no subprocess).
    /// 3. Falls back to fail-closed cached `logind_state`.
    fn is_locked(&self) -> bool {
        // Fast check without spawning busctl (handles test override + live marker)
        let fast_opts = LockCheckOptions {
            fail_closed: false,
            query_logind: false,
            ..LockCheckOptions::default()
        };
        if lockwatch::session_lock_state(&fast_opts).is_locked() {
            return true;
        }
        // If explicit falsy test override is set in test harness, honour unlocked immediately
        if env::var("NFUA_LOCK_STATE")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off" | "unlocked"))
            && env::var("NFUA_LOCKWATCH_FORCE_REAL").ok().as_deref() != Some("1")
        {
            return false;
        }
        self.logind_state.is_locked()
    }
}

// ---------------------------------------------------------------------------
// Config, keys & per-display runtime paths (matching nfua_alttab.py 1:1)
// ---------------------------------------------------------------------------

fn display_name() -> String {
    let d = env::var("DISPLAY").unwrap_or_default();
    if let Some((host, rest)) = d.rsplit_once(':') {
        let num = rest.split('.').next().unwrap_or("");
        format!("{host}:{num}")
    } else {
        ":".to_string()
    }
}

fn runtime_file(suffix: &str) -> PathBuf {
    let disp = display_name().replace('/', "_");
    paths::runtime_dir().join(format!("{APP}{disp}{suffix}"))
}

fn sock_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_ALTTAB_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    runtime_file(".sock")
}

fn lock_path() -> PathBuf {
    runtime_file(".lock")
}

fn taskview_state_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_ALTTAB_TASKVIEW_STATE_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir().join("nfua-alttab-taskview.state")
}

fn write_taskview_state(word: &str) {
    let p = taskview_state_path();
    let tmp = p.with_extension("state.tmp");
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::write(&tmp, format!("{word}\n")).is_ok() {
        let _ = fs::rename(&tmp, &p);
    }
}

fn remove_taskview_state() {
    let _ = fs::remove_file(taskview_state_path());
}

fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_ALTTAB_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::app_dir(paths::XdgKind::Config, CONF)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(CONF))
        .join("config.json")
}

fn read_desktop_bg_rgb() -> (u8, u8, u8) {
    let p = paths::xdg_base(paths::XdgKind::Config)
        .join("nfua")
        .join("desktop")
        .join("config.json");
    let map = config::read(&p);
    if let Some(hex) = map
        .get("wallpaper")
        .and_then(Value::as_object)
        .and_then(|wp| wp.get("color"))
        .and_then(Value::as_str)
    {
        if let Some(rgb) = theme::hex_to_rgb(hex) {
            return rgb;
        }
    }
    (0, 0, 0)
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "show_delay_ms",
        KeySpec::Int {
            default: 120,
            min: 0,
            max: 2000,
            also: vec![],
            clamp: true,
            help: "quick Alt+Tab tap delay before showing panel (ms)".into(),
        },
    );
    t.insert(
        "thumb_height",
        KeySpec::Int {
            default: 180,
            min: 48,
            max: 400,
            also: vec![],
            clamp: true,
            help: "picture height in logical px".into(),
        },
    );
    t.insert(
        "font",
        KeySpec::text("", 100, true, "title font; empty = shell ui role"),
    );
    t.insert(
        "font_px",
        KeySpec::Int {
            default: 12,
            min: 8,
            max: 40,
            also: vec![],
            clamp: true,
            help: "title size in logical px".into(),
        },
    );
    t.insert(
        "scale",
        KeySpec::Num {
            default: 0.0,
            min: 0.0,
            max: 4.0,
            help: "0 = desktop scale".into(),
        },
    );
    t.insert(
        "live",
        KeySpec::bool(true, "keep pictures live while panel is open"),
    );
    t.insert(
        "live_fps",
        KeySpec::Int {
            default: 15,
            min: 1,
            max: 60,
            also: vec![],
            clamp: true,
            help: "max refreshes per second per window".into(),
        },
    );
    t.insert(
        "snapshot_on_focus",
        KeySpec::bool(true, "snapshot active window on focus"),
    );
    t.insert(
        "this_workspace_only",
        KeySpec::bool(false, "only windows of current workspace"),
    );
    t.insert(
        "sticky",
        KeySpec::bool(true, "Ctrl+Alt+Tab stays open until Enter/Esc/click"),
    );
    t.insert(
        "snap_assist",
        KeySpec::bool(true, "offer remaining windows after edge snap"),
    );
    t
}

#[derive(Debug, Clone)]
struct Cfg {
    show_delay_ms: i64,
    thumb_height: i32,
    font: String,
    font_px: f32,
    scale_override: f32,
    live: bool,
    live_fps: i64,
    snapshot_on_focus: bool,
    this_workspace_only: bool,
    sticky: bool,
    snap_assist: bool,
}

impl Cfg {
    fn from_map(table: &KeyTable, raw: &Map<String, Value>) -> Self {
        let eff = table.effective(raw);
        Self {
            show_delay_ms: eff.get("show_delay_ms").and_then(Value::as_i64).unwrap_or(120),
            thumb_height: eff.get("thumb_height").and_then(Value::as_i64).unwrap_or(180) as i32,
            font: eff.get("font").and_then(Value::as_str).unwrap_or("").to_string(),
            font_px: eff.get("font_px").and_then(Value::as_i64).unwrap_or(12) as f32,
            scale_override: eff.get("scale").and_then(Value::as_f64).unwrap_or(0.0) as f32,
            live: eff.get("live").and_then(Value::as_bool).unwrap_or(true),
            live_fps: eff.get("live_fps").and_then(Value::as_i64).unwrap_or(15),
            snapshot_on_focus: eff
                .get("snapshot_on_focus")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            this_workspace_only: eff
                .get("this_workspace_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            sticky: eff.get("sticky").and_then(Value::as_bool).unwrap_or(true),
            snap_assist: eff.get("snap_assist").and_then(Value::as_bool).unwrap_or(true),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "show_delay_ms": self.show_delay_ms,
            "thumb_height": self.thumb_height,
            "font": self.font,
            "font_px": self.font_px as i64,
            "scale": self.scale_override,
            "live": self.live,
            "live_fps": self.live_fps,
            "snapshot_on_focus": self.snapshot_on_focus,
            "this_workspace_only": self.this_workspace_only,
            "sticky": self.sticky,
            "snap_assist": self.snap_assist,
        })
    }
}

// ---------------------------------------------------------------------------
// Active Session states (owning RAII ActiveKeyboardGrab!)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct SnapInfo {
    snapped_xid: Window,
    free: (i32, i32, i32, i32),
    /// Optional native `nfua-wm` fractional tile spec `(x0, y0, x1, y1, packed_layout_slot)`.
    tile: Option<(u32, u32, u32, u32, u32)>,
}

struct AltTabState {
    wins: Vec<WinInfo>,
    layout: PanelLayout,
    workarea: (i32, i32, i32, i32),
    sel: usize,
    sticky: bool,
    shown: bool,
    hover: Option<usize>,
    hover_close: bool,
    pressed: Option<(u8, Option<usize>, bool)>,
    origin_x: i32,
    origin_y: i32,
    opened_at: Instant,
    show_at: Instant,
    snap: Option<SnapInfo>,
    pending_thumbs: Vec<Window>,
}

#[derive(Debug, Clone)]
struct TvDragState {
    win_idx: usize,
    win_xid: Window,
    start_x: i32,
    start_y: i32,
    x_phys: i32,
    y_phys: i32,
    active: bool,
    target: Option<TvDragTarget>,
}

struct TaskViewState {
    all_wins: Vec<WinInfo>,
    grid_wins: Vec<WinInfo>,
    stack_wins: Vec<WinInfo>,
    layout: TaskViewLayout,
    desk_labels: Vec<String>,
    desk_count: usize,
    cur_desk: usize,
    preview_desk: Option<usize>,
    focus: TvFocus,
    sel: usize,
    dsel: isize,
    hover: Option<TvHover>,
    pressed: Option<(u8, Option<TvHover>)>,
    drag: Option<TvDragState>,
    rename: Option<(usize, String)>,
    area: (i32, i32, i32, i32),
    mode: ThemeMode,
    desk_bg: (u8, u8, u8),
    pending_thumbs: Vec<Window>,
    /// Last pointer position over the overlay (physical px), so a relayout can re-hit-test the
    /// hover instead of keeping a stale (or out-of-range) tile index.
    last_ptr: Option<(i32, i32)>,
}

/// Build the right-click context menu for any Task View window card (1:1 `taskview.py` parity):
/// `Snap left`, `Snap right`, `Move to > Desktop 1..N / New desktop`, `Show on all desktops`, `Close`.
pub fn build_tv_window_menu(win: &WinInfo, desk_labels: &[String]) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action("snap:left", i18n::tr("Snap left")),
        MenuItem::action("snap:right", i18n::tr("Snap right")),
    ];
    let mut move_items: Vec<MenuItem> = desk_labels
        .iter()
        .enumerate()
        .map(|(d, lbl)| {
            MenuItem::action(format!("move:{d}"), lbl.clone())
                .with_enabled(win.desktop != d as u32)
        })
        .collect();
    if !move_items.is_empty() {
        move_items.push(MenuItem::Separator);
    }
    move_items.push(MenuItem::action("move:new", i18n::tr("New desktop")));
    items.push(MenuItem::submenu(i18n::tr("Move to"), move_items));
    items.push(
        MenuItem::action("all_desktops", i18n::tr("Show on all desktops")).with_mark(
            if win.desktop == ALL_DESKTOPS {
                MenuMark::Check
            } else {
                MenuMark::None
            },
        ),
    );
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("close", i18n::t(MsgKey::Close)));
    items
}

pub fn build_tv_desktop_menu(desk_count: usize) -> Vec<MenuItem> {
    let mut items = vec![MenuItem::action("rename", i18n::t(MsgKey::Rename))];
    if desk_count > 1 {
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("close_desk", i18n::t(MsgKey::Close)));
    }
    items
}

/// Lazily loaded layout-aware keymap for the Task View inline rename field (shared
/// `nfua_common_rs::xkb` rules: XKB group, AltGr levels 3/4, Caps Lock on letters only).
/// Dropped on every keymap change and reloaded on the next typed character.
#[derive(Default)]
struct TvKeymap {
    map: Option<(CoreKeymap, u16)>,
}

impl TvKeymap {
    fn invalidate(&mut self) {
        self.map = None;
    }

    fn decode(&mut self, conn: &RustConnection, kc: u8, state: KeyButMask) -> Option<char> {
        let (map, l3) = self.map.get_or_insert_with(|| {
            let map = CoreKeymap::from_connection(conn);
            let l3 = xkb::level3_mask(conn, &map);
            (map, l3)
        });
        decode_tv_char(map, *l3, kc, u16::from(state))
    }
}

/// Printable character typed by `kc` under `state`, or `None` for function / control keys.
fn decode_tv_char(map: &CoreKeymap, level3_mask: u16, kc: u8, state: u16) -> Option<char> {
    xkb::keysym_to_char(map.lookup_with_level3(kc, state, level3_mask)).filter(|c| !c.is_control())
}

enum SessionKind {
    AltTab(AltTabState),
    TaskView(TaskViewState),
}

struct ActiveSession<'a> {
    kind: SessionKind,
    /// RAII keyboard grab — unconditionally releases keyboard grab on `Drop`!
    grab: ActiveKeyboardGrab<'a>,
    /// Next retry timestamp when active keyboard grab encountered transient `AlreadyGrabbed`.
    grab_retry_at: Option<Instant>,
    /// Whether Task View state file (`nfua-alttab-taskview.state`) is owned by this session.
    write_tv_state: bool,
    /// X input focus before the popup took it; handed back on close so a cancelled Task View or
    /// sticky Alt+Tab never leaves the desktop without a focused window.
    prev_focus: Window,
}

impl ActiveSession<'_> {
    fn is_shown(&self) -> bool {
        match &self.kind {
            SessionKind::AltTab(s) => s.shown,
            SessionKind::TaskView(_) => true,
        }
    }

    fn is_taskview(&self) -> bool {
        matches!(self.kind, SessionKind::TaskView(_))
    }

    fn bounds_phys(&self, scale: f32) -> (i32, i32, u32, u32) {
        match &self.kind {
            SessionKind::AltTab(s) => (
                s.origin_x,
                s.origin_y,
                ((s.layout.panel_w as f32) * scale).round().max(1.0) as u32,
                ((s.layout.panel_h as f32) * scale).round().max(1.0) as u32,
            ),
            SessionKind::TaskView(tv) => (
                tv.area.0,
                tv.area.1,
                tv.area.2.max(1) as u32,
                tv.area.3.max(1) as u32,
            ),
        }
    }
}

#[derive(Default)]
struct Metrics {
    raw_input: bool,
    /// Presses taken from raw events because another program holds the keyboard.
    raw_presses: u64,
    opens: u64,
    quick_taps: u64,
    shown: u64,
    cancelled: u64,
    snapshots: u64,
    snap_assist: u64,
    snap_assist_placed: u64,
    tv_opens: u64,
    tv_switched: u64,
    last_work_ms: f64,
    last_press_to_panel_ms: f64,
}

fn taskview_palette(mode: ThemeMode) -> TilePalette {
    let mut pal = match mode {
        ThemeMode::Light => TASKVIEW_LIGHT,
        ThemeMode::Dark => TASKVIEW_DARK,
    };
    let snap = theme::current_theme();
    if let Some(acc) = theme::hex_to_rgb(&snap.accent) {
        pal.accent = theme::ensure_visible_on_bg(acc, pal.bg, 3.5);
    }
    pal
}

fn round2(ms: f64) -> f64 {
    (ms * 100.0).round() / 100.0
}

fn tv_hit_test(tv: &TaskViewState, px: i32, py: i32, scale: f32) -> Option<TvHover> {
    let lx = ((px as f32) / scale).floor() as i32;
    let ly = ((py as f32) / scale).floor() as i32;
    if rect_contains(tv.layout.new_box, lx, ly) {
        return Some(TvHover::NewDesktop);
    }
    for (d, dt) in tv.layout.desk_tiles.iter().enumerate() {
        if dt.contains(lx, ly) {
            let on_close = tv.layout.desk_tiles.len() > 1 && rect_contains(dt.close_rect(), lx, ly);
            return Some(TvHover::Desk { idx: d, on_close });
        }
    }
    if ly < tv.layout.strip_h {
        return None;
    }
    for (i, t) in tv.layout.tiles.iter().enumerate() {
        if t.contains(lx, ly) {
            let on_close = rect_contains(t.close_rect(), lx, ly);
            return Some(TvHover::Win { idx: i, on_close });
        }
    }
    None
}

/// Re-hit-test the hover after a relayout from a pointer position in root coordinates (the
/// popup may have moved / shrunk, so window-relative event coords are stale). Returns whether
/// the hover changed.
fn alttab_rehover(s: &mut AltTabState, root_x: i32, root_y: i32, scale: f32) -> bool {
    let (nh, nhc) = alttab_hit_test(s, root_x - s.origin_x, root_y - s.origin_y, scale);
    let changed = (nh, nhc) != (s.hover, s.hover_close);
    s.hover = nh;
    s.hover_close = nhc;
    changed
}

fn alttab_hit_test(s: &AltTabState, px: i32, py: i32, scale: f32) -> (Option<usize>, bool) {
    let lx = ((px as f32) / scale).floor() as i32;
    let ly = ((py as f32) / scale).floor() as i32;
    for (i, t) in s.layout.tiles.iter().enumerate() {
        if t.contains(lx, ly) {
            return (Some(i), rect_contains(t.close_rect(), lx, ly));
        }
    }
    (None, false)
}

fn rebuild_tv_layout(
    tv: &mut TaskViewState,
    text: &mut Option<TextEngine>,
    tracker: &WindowTracker,
    scale: f32,
    font_px: f32,
) {
    let shown_d = tv.preview_desk.unwrap_or(tv.cur_desk) as u32;
    tv.grid_wins = tv
        .all_wins
        .iter()
        .filter(|w| w.desktop == shown_d || w.desktop == ALL_DESKTOPS)
        .cloned()
        .collect();
    let new_w_l = text
        .as_mut()
        .map(|eng| {
            let m = eng.layout_line(i18n::tr("New desktop"), font_px, scale, FontRole::UiRegular);
            ((m.width_phys as f32) / scale).round() as i32
        })
        .unwrap_or(72);
    let area_w_l = ((tv.area.2 as f32) / scale).floor() as i32;
    let area_h_l = ((tv.area.3 as f32) / scale).floor() as i32;
    let sizes: Vec<(i32, i32)> = tv.grid_wins.iter().map(|w| (w.w, w.h)).collect();
    tv.layout = compute_taskview_layout(
        &sizes,
        area_w_l,
        area_h_l,
        tracker.screen_w,
        tracker.screen_h,
        tv.desk_count,
        new_w_l,
    );
    if tv.grid_wins.is_empty() {
        tv.sel = 0;
    } else {
        tv.sel = tv.sel.min(tv.grid_wins.len() - 1);
    }
    if !tv.drag.as_ref().is_some_and(|d| d.active) {
        tv.hover = tv.last_ptr.and_then(|(x, y)| tv_hit_test(tv, x, y, scale));
    }
}

#[allow(clippy::too_many_arguments)]
fn present_alttab(
    s: &mut AltTabState,
    surf: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    trk: &mut WindowTracker,
    c: &RustConnection,
    pwin: Window,
    pgc: u32,
    depth: u8,
    sc: f32,
    fpx: f32,
    queue_thumbs: bool,
    live: bool,
) {
    if queue_thumbs && live {
        s.pending_thumbs = s
            .wins
            .iter()
            .filter(|w| w.mapped && !w.minimized && !trk.thumbs.contains_key(&w.xid))
            .map(|w| w.xid)
            .collect();
    }
    render_alttab_panel(
        surf,
        text,
        trk,
        c,
        &s.wins,
        &s.layout,
        &ALT_TAB_DARK,
        s.sel,
        s.hover,
        s.hover_close,
        s.pressed,
        sc,
        fpx,
    );
    let pw = surf.width();
    let ph = surf.height();
    let (wx, wy, ww, wh) = s.workarea;
    s.origin_x = if s.snap.is_some() {
        wx
    } else {
        wx + ((ww - pw as i32) / 2).max(0)
    };
    s.origin_y = if s.snap.is_some() {
        wy
    } else {
        wy + ((wh - ph as i32) / 2).max(0)
    };
    let _ = c.configure_window(
        pwin,
        &ConfigureWindowAux::new()
            .x(s.origin_x)
            .y(s.origin_y)
            .width(pw)
            .height(ph)
            .stack_mode(StackMode::ABOVE),
    );
    if !s.shown {
        let _ = c.map_window(pwin);
        s.shown = true;
    }
    let _ = surf.present(c, pwin, pgc, depth);
}

#[allow(clippy::too_many_arguments)]
fn present_taskview(
    tv: &mut TaskViewState,
    surf: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    trk: &mut WindowTracker,
    c: &RustConnection,
    pwin: Window,
    pgc: u32,
    depth: u8,
    sc: f32,
    fpx: f32,
    queue_thumbs: bool,
    live: bool,
    map_now: bool,
) {
    if queue_thumbs && live {
        tv.pending_thumbs = tv
            .grid_wins
            .iter()
            .filter(|w| w.mapped && !w.minimized && !trk.thumbs.contains_key(&w.xid))
            .map(|w| w.xid)
            .collect();
    }
    let pal = taskview_palette(tv.mode);
    let drag_vis = tv.drag.as_ref().filter(|d| d.active).map(|d| TvDragVisual {
        win_idx: d.win_idx,
        x_phys: d.x_phys,
        y_phys: d.y_phys,
        target: d.target,
    });
    let rename_ref = tv.rename.as_ref().map(|(d, s)| (*d, s.as_str()));
    render_taskview(
        surf,
        text,
        trk,
        c,
        &tv.grid_wins,
        &tv.stack_wins,
        &tv.layout,
        &tv.desk_labels,
        tv.cur_desk,
        tv.preview_desk,
        tv.focus,
        tv.sel,
        tv.dsel,
        tv.hover,
        drag_vis.as_ref(),
        rename_ref,
        &pal,
        tv.desk_bg,
        tv.area.2.max(1) as u32,
        tv.area.3.max(1) as u32,
        sc,
        fpx,
    );
    let _ = c.configure_window(
        pwin,
        &ConfigureWindowAux::new()
            .x(tv.area.0)
            .y(tv.area.1)
            .width(tv.area.2.max(1) as u32)
            .height(tv.area.3.max(1) as u32)
            .stack_mode(StackMode::ABOVE),
    );
    if map_now {
        let _ = c.map_window(pwin);
    }
    let _ = surf.present(c, pwin, pgc, depth);
}

#[allow(clippy::too_many_arguments)]
fn start_alttab<'a>(
    sess_opt: &mut Option<ActiveSession<'a>>,
    surf: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    trk: &mut WindowTracker,
    lock_mon: &LockMonitor,
    c: &'a RustConnection,
    root: Window,
    pwin: Window,
    pgc: u32,
    depth: u8,
    cfg: &Cfg,
    sc_slot: &mut f32,
    reverse: bool,
    sticky: bool,
    immediate: bool,
    force_sticky: bool,
    snap: Option<SnapInfo>,
    metrics: &mut Metrics,
) -> bool {
    if lock_mon.is_locked() {
        return false;
    }
    let t0 = Instant::now();
    let prev_focus = current_input_focus(c);
    let wins = if let Some(ref sn) = snap {
        trk.enumerate(c, true, pwin)
            .into_iter()
            .filter(|w| w.xid != sn.snapped_xid)
            .collect::<Vec<_>>()
    } else {
        trk.enumerate(c, cfg.this_workspace_only, pwin)
    };
    if wins.is_empty() {
        return false;
    }
    let wa = if let Some(ref sn) = snap {
        sn.free
    } else {
        trk.workarea_rect(c)
    };
    if cfg.scale_override <= 0.0 {
        let map = ScaleMap::read(c, root);
        let anchor = (wa.0 + wa.2 / 2, wa.1 + wa.3 / 2);
        *sc_slot = monitor_scale::resolve_surface_scale_with(map.as_ref(), anchor, *sc_slot);
    }
    let sc = *sc_slot;
    let sizes: Vec<(i32, i32)> = wins.iter().map(|w| (w.w, w.h)).collect();
    let mon_w_l = ((wa.2 as f32) / sc).floor() as i32;
    let mon_h_l = ((wa.3 as f32) / sc).floor() as i32;
    let mut lay = compute_layout(&sizes, mon_w_l, mon_h_l, cfg.thumb_height);
    if snap.is_some() {
        lay = center_layout_in_area(lay, mon_w_l, mon_h_l);
    }
    let front_active = wins[0].xid == trk.active;
    let sel = if snap.is_some() || wins.len() == 1 {
        0
    } else if reverse {
        wins.len() - 1
    } else if front_active {
        1
    } else {
        0
    };
    let want_sticky = force_sticky || (sticky && cfg.sticky) || snap.is_some();
    let delay = if immediate || want_sticky || cfg.show_delay_ms <= 0 {
        Duration::ZERO
    } else {
        Duration::from_millis(cfg.show_delay_ms as u64)
    };
    let now = Instant::now();
    trk.captures_session = 0;
    trk.capture_ms_session = 0.0;
    let mut state = AltTabState {
        wins,
        layout: lay,
        workarea: wa,
        sel,
        sticky: want_sticky,
        shown: false,
        hover: None,
        hover_close: false,
        pressed: None,
        origin_x: 0,
        origin_y: 0,
        opened_at: now,
        show_at: now + delay,
        snap,
        pending_thumbs: Vec::new(),
    };
    metrics.opens += 1;
    metrics.last_work_ms = round2(t0.elapsed().as_secs_f64() * 1000.0);
    if delay.is_zero() {
        metrics.shown += 1;
        present_alttab(
            &mut state,
            surf,
            text,
            trk,
            c,
            pwin,
            pgc,
            depth,
            sc,
            cfg.font_px,
            true,
            cfg.live,
        );
        if want_sticky {
            let _ = c.set_input_focus(InputFocus::POINTER_ROOT, pwin, CURRENT_TIME);
            let _ = c.flush();
        }
        metrics.last_press_to_panel_ms = round2(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let grab = ActiveKeyboardGrab::acquire(c, pwin, root);
    state.sticky = force_sticky || (sticky && cfg.sticky && grab.is_held()) || state.snap.is_some();
    let grab_retry_at = if grab.is_held() {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(GRAB_RETRY_ACTIVE_MS))
    };
    *sess_opt = Some(ActiveSession {
        kind: SessionKind::AltTab(state),
        grab,
        grab_retry_at,
        write_tv_state: false,
        prev_focus,
    });
    true
}

#[allow(clippy::too_many_arguments)]
fn start_taskview<'a>(
    sess_opt: &mut Option<ActiveSession<'a>>,
    surf: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    trk: &mut WindowTracker,
    lock_mon: &LockMonitor,
    c: &'a RustConnection,
    root: Window,
    pwin: Window,
    pgc: u32,
    depth: u8,
    cfg: &Cfg,
    sc_slot: &mut f32,
    write_state: bool,
    metrics: &mut Metrics,
) -> bool {
    if lock_mon.is_locked() {
        return false;
    }
    let t0 = Instant::now();
    let prev_focus = current_input_focus(c);
    let area = trk.workarea_rect(c);
    if cfg.scale_override <= 0.0 {
        let map = ScaleMap::read(c, root);
        let anchor = (area.0 + area.2 / 2, area.1 + area.3 / 2);
        *sc_slot = monitor_scale::resolve_surface_scale_with(map.as_ref(), anchor, *sc_slot);
    }
    let sc = *sc_slot;
    let desk_count = trk.desktop_count(c) as usize;
    let cur_desk = (trk.current_desktop(c) as usize).min(desk_count.saturating_sub(1));
    let desk_labels = trk.desktop_labels(c);
    let all_wins = trk.enumerate(c, false, pwin);
    let stack_wins = trk.stacking_order(c, &all_wins);
    let mode = theme::current_theme().mode(ThemeTarget::Shell);
    let desk_bg = read_desktop_bg_rgb();

    trk.captures_session = 0;
    trk.capture_ms_session = 0.0;
    let mut tv = TaskViewState {
        all_wins,
        grid_wins: Vec::new(),
        stack_wins,
        layout: TaskViewLayout {
            strip_h: 72,
            new_box: (24, 16, 128, 40),
            desk_tiles: Vec::new(),
            tiles: Vec::new(),
        },
        desk_labels,
        desk_count,
        cur_desk,
        preview_desk: None,
        focus: TvFocus::Grid,
        sel: 0,
        dsel: cur_desk as isize,
        hover: None,
        pressed: None,
        drag: None,
        rename: None,
        area,
        mode,
        desk_bg,
        pending_thumbs: Vec::new(),
        last_ptr: None,
    };
    rebuild_tv_layout(&mut tv, text, trk, sc, cfg.font_px);

    present_taskview(
        &mut tv,
        surf,
        text,
        trk,
        c,
        pwin,
        pgc,
        depth,
        sc,
        cfg.font_px,
        true,
        cfg.live,
        true,
    );
    let _ = c.set_input_focus(InputFocus::POINTER_ROOT, pwin, CURRENT_TIME);
    let _ = c.flush();
    let grab = ActiveKeyboardGrab::acquire(c, pwin, root);
    let grab_retry_at = if grab.is_held() {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(GRAB_RETRY_ACTIVE_MS))
    };
    if write_state {
        write_taskview_state("open");
    }
    metrics.tv_opens += 1;
    metrics.last_press_to_panel_ms = round2(t0.elapsed().as_secs_f64() * 1000.0);
    *sess_opt = Some(ActiveSession {
        kind: SessionKind::TaskView(tv),
        grab,
        grab_retry_at,
        write_tv_state: write_state,
        prev_focus,
    });
    true
}

/// Current X input focus window (`0` = None, `1` = PointerRoot, or on any error).
fn current_input_focus(c: &RustConnection) -> Window {
    c.get_input_focus()
        .ok()
        .and_then(|ck| ck.reply().ok())
        .map(|r| r.focus)
        .unwrap_or(0)
}

/// Whether closing a session should give the input focus back to `prev`: only when the popup
/// still holds it (an activation already moved it elsewhere otherwise) and `prev` is a real
/// window (not None / PointerRoot / the root / the popup itself).
fn should_restore_focus(prev: Window, now: Window, pwin: Window, root: Window) -> bool {
    now == pwin && prev > 1 && prev != root && prev != pwin
}

#[allow(clippy::too_many_arguments)]
fn close_session<'a>(
    sess_opt: &mut Option<ActiveSession<'a>>,
    drain: &mut KeyDrain<'a>,
    surf: &mut ShmSurface,
    trk: &mut WindowTracker,
    cursors: &mut CursorManager,
    c: &RustConnection,
    root: Window,
    pwin: Window,
    scale: f32,
) {
    let mut clear_rect = None;
    let mut was_tv = false;
    let mut write_tv_state = false;
    let mut keep_minimized = std::collections::HashSet::new();
    let mut prev_focus: Window = 0;
    if let Some(s) = sess_opt.take() {
        was_tv = s.is_taskview();
        write_tv_state = s.write_tv_state;
        if s.is_shown() {
            clear_rect = Some(s.bounds_phys(scale));
        }
        match &s.kind {
            SessionKind::AltTab(at) => {
                for w in &at.wins {
                    if w.minimized || !w.mapped {
                        keep_minimized.insert(w.xid);
                    }
                }
            }
            SessionKind::TaskView(tv) => {
                for w in &tv.all_wins {
                    if w.minimized || !w.mapped {
                        keep_minimized.insert(w.xid);
                    }
                }
            }
        }
        prev_focus = s.prev_focus;
        // Keys whose press the session took and that are still down keep the keyboard with us
        // until they come up: their repeats and releases must not reach the next window.
        drain.session_closed(c, root, s.grab);
    }
    // Hand the input focus back before unmapping: the popup took it with revert-to PointerRoot,
    // so without this a cancelled Task View / sticky Alt+Tab left no window focused.
    if should_restore_focus(prev_focus, current_input_focus(c), pwin, root)
        && c.get_window_attributes(prev_focus)
            .ok()
            .and_then(|ck| ck.reply().ok())
            .is_some_and(|a| a.map_state == x11rb::protocol::xproto::MapState::VIEWABLE)
    {
        let _ = c.set_input_focus(InputFocus::PARENT, prev_focus, CURRENT_TIME);
    }
    if was_tv && write_tv_state {
        write_taskview_state("closed");
    }
    cursors.set(c, pwin, CursorKind::Arrow);
    let _ = c.unmap_window(pwin);
    trk.unredirect_all(c);
    // Drop mapped-window thumbnails so idle RSS/PSS stays minimal while preserving minimized snapshots!
    trk.release_idle_thumbs(&keep_minimized);
    // Release MIT-SHM backbuffer immediately on hide so idle RSS stays < 6 MB!
    surf.release(c);
    if let Some((ox, oy, pw, ph)) = clear_rect {
        let _ = c.clear_area(
            true,
            root,
            ox.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            oy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            pw.min(u16::MAX as u32) as u16,
            ph.min(u16::MAX as u32) as u16,
        );
    }
    let _ = c.flush();
    // SAFETY: GNU libc `malloc_trim(0)` returns freed heap pages to the OS.
    unsafe {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        malloc_trim(0);
    }
}

// ---------------------------------------------------------------------------
// Main resident daemon & standalone one-shot runner
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneShotKind {
    TaskView,
    ShowSticky,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    Daemon,
    StandaloneDaemon,
    StandaloneOneShot(OneShotKind),
}

fn run_daemon(mode: RunMode) -> i32 {
    let _ = i18n::reload_active_locale();
    let is_oneshot = matches!(mode, RunMode::StandaloneOneShot(_));
    let _lock = if mode == RunMode::Daemon {
        let lp = lock_path();
        match InstanceLock::acquire_at(&lp, Duration::from_millis(60)) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                eprintln!("{APP}: another copy is running");
                return 0;
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                return 1;
            }
        }
    } else {
        None
    };

    let (sig_r, _sig_w) = match setup_sig_pipe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: signal pipe failed: {e}");
            return 1;
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("{APP}: X11 connect failed: {e}");
            return 1;
        }
    };
    let screen = conn.setup().roots[screen_num].clone();
    let root = screen.root;
    let depth = screen.root_depth;

    // Watch root property changes for EWMH tracking
    let _ = conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    );

    let table = key_table();
    let cfg_path = config_path();
    let mut raw_cfg = config::read(&cfg_path);
    let mut cfg = Cfg::from_map(&table, &raw_cfg);

    let detect_scale = |c: &Cfg| -> f32 {
        if c.scale_override > 0.0 {
            c.scale_override.clamp(1.0, 4.0)
        } else {
            let fallback = detect_scale_strict(Some(&conn), screen_num);
            let anchor = monitor_scale::query_pointer_root(&conn, screen_num).unwrap_or((0, 0));
            monitor_scale::resolve_surface_scale(&conn, screen_num, anchor, fallback)
        }
    };
    let mut scale = detect_scale(&cfg);

    let mut text_engine = TextEngine::new(if cfg.font.is_empty() {
        None
    } else {
        Some(cfg.font.as_str())
    });

    let mut pkeys = PhysicalKeys::from_connection(&conn);
    // XKB-aware connection: the server then reports the active layout group in key states, so
    // the Task View rename field types the current layout (e.g. Ukrainian), not always group 1.
    // An XKB-aware client gets XKB NewKeyboard / Map notifies instead of core MappingNotify.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut tv_keymap = TvKeymap::default();
    let mut passive_grabs = if is_oneshot {
        PassiveGrabs::detect_only(&conn, &pkeys)
    } else {
        PassiveGrabs::register(&conn, root, &pkeys, cfg.sticky)
    };
    let mut tracker = match WindowTracker::new(&conn, screen_num) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{APP}: tracker init failed: {e}");
            return 1;
        }
    };

    let popup_mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::ENTER_WINDOW
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE;
    let (popup_win, popup_gc) =
        match create_popup_window(&conn, screen_num, 0, 0, 10, 10, popup_mask) {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("{APP}: create_popup_window failed: {e}");
                return 1;
            }
        };

    nfua_common_rs::x11::mark_shell_popup(&conn, popup_win);
    let mut raw_keys = RawKeys::default();

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();
    let mut surface = ShmSurface::new(&conn);
    let mut lock_mon = LockMonitor::new();
    if !is_oneshot {
        write_taskview_state("closed");
    }

    let mut server = if is_oneshot {
        None
    } else {
        let sp = sock_path();
        match LineServer::bind(&sp) {
            Ok(Some(s)) => Some(s),
            Ok(None) => {
                eprintln!("{APP}: socket already served");
                return 0;
            }
            Err(e) => {
                eprintln!("{APP}: socket bind failed: {e}");
                return 1;
            }
        }
    };

    // Watch config.json + shell/fonts.json + shell/theme.json + locale.json live via inotify!
    let fonts_file = theme::fonts_file();
    let theme_file = theme::theme_file();
    let locale_file = i18n::locale_file();
    let mut file_watcher = FileWatcher::new(&[
        cfg_path.clone(),
        fonts_file.clone(),
        theme_file.clone(),
        locale_file.clone(),
    ])
    .ok();

    let mut session: Option<ActiveSession<'_>> = None;
    let mut drain = KeyDrain::new();
    let mut metrics = Metrics { raw_input: !is_oneshot && RawKeys::watch(&conn, root), ..Metrics::default() };
    let mut snapshot_due: Option<Instant> = None;
    let mut last_snap_placed: Option<(Window, Instant)> = None;

    let x_fd = conn.stream().as_raw_fd();
    let mut quit = false;

    // Ignore stray clicks/releases/focus-bounce right after double-clicking a launcher
    let mut launch_grace_until: Option<Instant> = None;
    let initial_active = tracker.active;
    let mut first_oneshot_tick = false;

    if let RunMode::StandaloneOneShot(kind) = mode {
        let opened = match kind {
            OneShotKind::TaskView => start_taskview(
                &mut session,
                &mut surface,
                &mut text_engine,
                &mut tracker,
                &lock_mon,
                &conn,
                root,
                popup_win,
                popup_gc,
                depth,
                &cfg,
                &mut scale,
                false,
                &mut metrics,
            ),
            OneShotKind::ShowSticky => start_alttab(
                &mut session,
                &mut surface,
                &mut text_engine,
                &mut tracker,
                &lock_mon,
                &conn,
                root,
                popup_win,
                popup_gc,
                depth,
                &cfg,
                &mut scale,
                false,
                true,
                true,
                true,
                None,
                &mut metrics,
            ),
        };
        if opened {
            launch_grace_until = Some(Instant::now() + Duration::from_millis(LAUNCH_GRACE_MS));
            first_oneshot_tick = true;
        } else {
            quit = true;
        }
    }

    let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(8);

    while !quit && !STOP_FLAG.load(Ordering::SeqCst) {
        // Compute tightest poll timeout: -1 when fully idle (0 wakeups!)
        let now = Instant::now();
        let mut next_deadline: Option<Instant> = None;
        let mut push_deadline = |d: Instant| {
            next_deadline = Some(match next_deadline {
                Some(prev) => prev.min(d),
                None => d,
            });
        };

        if first_oneshot_tick {
            first_oneshot_tick = false;
            push_deadline(now);
        }
        if let Some(d) = drain.deadline() {
            push_deadline(d);
        }

        if let Some(ref s) = session {
            if !s.grab.is_held() {
                if let Some(at) = s.grab_retry_at {
                    push_deadline(at);
                }
            }
            match &s.kind {
                SessionKind::AltTab(at) => {
                    if !at.shown {
                        push_deadline(at.show_at);
                    } else if !at.pending_thumbs.is_empty() {
                        push_deadline(now + Duration::from_millis(8));
                    }
                    if !at.sticky {
                        // 25 ms Alt-release safety poll while non-sticky Alt+Tab is open
                        push_deadline(now + Duration::from_millis(25));
                    }
                }
                SessionKind::TaskView(tv) => {
                    if !tv.pending_thumbs.is_empty() {
                        push_deadline(now + Duration::from_millis(8));
                    }
                }
            }
            if cfg.live {
                if let Some(dmg_due) = tracker.next_damage_due() {
                    push_deadline(dmg_due);
                }
            }
        } else {
            if let Some(due) = snapshot_due {
                push_deadline(due);
            }
            if !is_oneshot {
                if let Some(retry) = passive_grabs.retry_at {
                    push_deadline(retry);
                }
            }
        }

        let mut timeout_ms: libc::c_int = match next_deadline {
            None => -1,
            Some(dl) => dl.saturating_duration_since(now).as_millis().min(30_000) as libc::c_int,
        };
        // Events already read into memory during a reply wait never make the socket readable.
        let _ = conn.flush();
        if raw_keys.has_queued(&conn) {
            timeout_ms = 0;
        }

        pfds.clear();
        pfds.push(libc::pollfd {
            fd: sig_r.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        pfds.push(libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(ref srv) = server {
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
        let ino_idx = if let Some(ref w) = file_watcher {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(pfds.len() - 1)
        } else {
            None
        };

        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        // 1. Signal wakeup
        if pfds[0].revents & libc::POLLIN != 0 {
            let mut b = [0u8; 32];
            unsafe {
                libc::read(sig_r.as_raw_fd(), b.as_mut_ptr().cast(), b.len());
            }
            if STOP_FLAG.load(Ordering::SeqCst) {
                break;
            }
        }

        // 2. Fail-closed lock guard while open
        if session.is_some() && lock_mon.is_locked() {
            close_session(
                &mut session,
                &mut drain,
                &mut surface,
                &mut tracker,
                &mut cursors,
                &conn,
                root,
                popup_win,
                scale,
            );
            metrics.cancelled += 1;
        }

        // 3. Timers: active grab retry, pending show_delay_ms, Alt-release safety poll, Damage live refresh, focus snapshot, passive grab retry
        let now = Instant::now();
        let mut commit_alt_up = false;
        if let Some(ref mut s) = session {
            if !s.grab.is_held() && s.grab_retry_at.is_none_or(|at| now >= at) {
                if s.grab.try_acquire(popup_win, root) {
                    s.grab_retry_at = None;
                    if s.is_taskview()
                        || matches!(&s.kind, SessionKind::AltTab(at) if at.sticky && at.shown)
                    {
                        let _ = conn.set_input_focus(
                            InputFocus::POINTER_ROOT,
                            popup_win,
                            CURRENT_TIME,
                        );
                        let _ = conn.flush();
                    }
                } else {
                    s.grab_retry_at = Some(now + Duration::from_millis(GRAB_RETRY_ACTIVE_MS));
                }
            }
            match &mut s.kind {
                SessionKind::AltTab(at) => {
                    if !at.sticky && !any_key_down(&conn, &passive_grabs.alt_codes) {
                        commit_alt_up = true;
                    } else if !at.shown && now >= at.show_at {
                        metrics.shown += 1;
                        present_alttab(
                            at,
                            &mut surface,
                            &mut text_engine,
                            &mut tracker,
                            &conn,
                            popup_win,
                            popup_gc,
                            depth,
                            scale,
                            cfg.font_px,
                            true,
                            cfg.live,
                        );
                        metrics.last_press_to_panel_ms =
                            round2(at.opened_at.elapsed().as_secs_f64() * 1000.0);
                    } else if at.shown && cfg.live {
                        let mut need_repaint = false;
                        // Progressive non-blocking thumbnail capture (6 ms budget per tick so 160 Hz input never stalls!)
                        if !at.pending_thumbs.is_empty() {
                            let budget_start = Instant::now();
                            while !at.pending_thumbs.is_empty()
                                && budget_start.elapsed() < Duration::from_millis(6)
                            {
                                let xid = at.pending_thumbs.remove(0);
                                if let Some(idx) = at.wins.iter().position(|w| w.xid == xid) {
                                    let (bw, bh) = at
                                        .layout
                                        .tiles
                                        .get(idx)
                                        .map(|t| {
                                            (
                                                ((t.tw as f32) * scale).round().max(1.0) as u32,
                                                ((t.th as f32) * scale).round().max(1.0) as u32,
                                            )
                                        })
                                        .unwrap_or((360, 220));
                                    if tracker.capture_one_thumbnail(
                                        &conn,
                                        &at.wins[idx],
                                        bw,
                                        bh,
                                        cfg.live,
                                    ) {
                                        need_repaint = true;
                                    }
                                }
                            }
                        }
                        let dims: Vec<(u32, u32)> = at
                            .layout
                            .tiles
                            .iter()
                            .map(|t| {
                                (
                                    ((t.tw as f32) * scale).round().max(1.0) as u32,
                                    ((t.th as f32) * scale).round().max(1.0) as u32,
                                )
                            })
                            .collect();
                        let interval = Duration::from_secs_f64(1.0 / (cfg.live_fps.max(1) as f64));
                        if tracker.refresh_due_thumbnails(
                            &conn,
                            &at.wins,
                            &dims,
                            interval,
                            Duration::from_millis(6),
                        ) {
                            need_repaint = true;
                        }
                        if need_repaint {
                            present_alttab(
                                at,
                                &mut surface,
                                &mut text_engine,
                                &mut tracker,
                                &conn,
                                popup_win,
                                popup_gc,
                                depth,
                                scale,
                                cfg.font_px,
                                false,
                                false,
                            );
                        }
                    }
                }
                SessionKind::TaskView(tv) => {
                    if cfg.live {
                        let mut need_repaint = false;
                        if !tv.pending_thumbs.is_empty() {
                            let budget_start = Instant::now();
                            while !tv.pending_thumbs.is_empty()
                                && budget_start.elapsed() < Duration::from_millis(6)
                            {
                                let xid = tv.pending_thumbs.remove(0);
                                if let Some(idx) = tv.grid_wins.iter().position(|w| w.xid == xid) {
                                    let (bw, bh) = tv
                                        .layout
                                        .tiles
                                        .get(idx)
                                        .map(|t| {
                                            (
                                                ((t.tw as f32) * scale).round().max(1.0) as u32,
                                                ((t.th as f32) * scale).round().max(1.0) as u32,
                                            )
                                        })
                                        .unwrap_or((640, 360));
                                    if tracker.capture_one_thumbnail(
                                        &conn,
                                        &tv.grid_wins[idx],
                                        bw,
                                        bh,
                                        cfg.live,
                                    ) {
                                        need_repaint = true;
                                    }
                                }
                            }
                        }
                        let dims: Vec<(u32, u32)> = tv
                            .layout
                            .tiles
                            .iter()
                            .map(|t| {
                                (
                                    ((t.tw as f32) * scale).round().max(1.0) as u32,
                                    ((t.th as f32) * scale).round().max(1.0) as u32,
                                )
                            })
                            .collect();
                        let interval = Duration::from_secs_f64(1.0 / (cfg.live_fps.max(1) as f64));
                        if tracker.refresh_due_thumbnails(
                            &conn,
                            &tv.grid_wins,
                            &dims,
                            interval,
                            Duration::from_millis(6),
                        ) {
                            need_repaint = true;
                        }
                        if need_repaint {
                            present_taskview(
                                tv,
                                &mut surface,
                                &mut text_engine,
                                &mut tracker,
                                &conn,
                                popup_win,
                                popup_gc,
                                depth,
                                scale,
                                cfg.font_px,
                                false,
                                false,
                                false,
                            );
                        }
                    }
                }
            }
        } else {
            // Focus snapshot when idle (for minimized windows later)
            if let Some(due) = snapshot_due {
                if now >= due {
                    snapshot_due = None;
                    if cfg.snapshot_on_focus && tracker.active != 0 {
                        tracker.refresh_monitors(&conn);
                        if let Some(w) = tracker.win_info(&conn, tracker.active, popup_win) {
                            if w.mapped && !w.fullscreen && !w.bypass {
                                let max_h = ((cfg.thumb_height as f32) * scale).round().max(1.0) as u32;
                                let max_w = ((cfg.thumb_height as f32 * 1.9) * scale)
                                    .round()
                                    .max(1.0) as u32;
                                if tracker.snapshot_window(&conn, &w, max_w, max_h) {
                                    metrics.snapshots += 1;
                                }
                            }
                        }
                    }
                }
            }
            if !is_oneshot {
                passive_grabs.retry_if_due(&conn, root, &pkeys, cfg.sticky);
            }
        }

        if commit_alt_up {
            let chosen = session.as_ref().and_then(|s| match &s.kind {
                SessionKind::AltTab(at) => {
                    if !at.shown {
                        metrics.quick_taps += 1;
                    }
                    at.wins.get(at.sel).cloned()
                }
                _ => None,
            });
            close_session(
                &mut session,
                &mut drain,
                &mut surface,
                &mut tracker,
                &mut cursors,
                &conn,
                root,
                popup_win,
                scale,
            );
            if let Some(w) = chosen {
                if w.xid != tracker.active || w.minimized {
                    tracker.activate(&conn, &w, 0);
                }
            }
        }

        // 4. inotify reload (fonts.json / theme.json / config.json)
        if let Some(ii) = ino_idx {
            if pfds[ii].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = file_watcher {
                    let changed = w.drain_changes();
                    let mut need_repaint = false;
                    if changed.iter().any(|p| p == &locale_file) {
                        let _ = i18n::reload_active_locale();
                        if let Some(ref mut s) = session {
                            if let SessionKind::TaskView(ref mut tv) = s.kind {
                                tv.desk_labels = tracker.desktop_labels(&conn);
                                rebuild_tv_layout(
                                    tv,
                                    &mut text_engine,
                                    &tracker,
                                    scale,
                                    cfg.font_px,
                                );
                                need_repaint = true;
                            }
                        }
                    }
                    if changed.iter().any(|p| p == &fonts_file) {
                        if let Some(ref mut eng) = text_engine {
                            eng.reload_smoothing();
                        }
                        need_repaint = true;
                    }
                    if changed.iter().any(|p| p == &theme_file) {
                        if let Some(ref mut s) = session {
                            if let SessionKind::TaskView(ref mut tv) = s.kind {
                                tv.mode = theme::current_theme().mode(ThemeTarget::Shell);
                                need_repaint = true;
                            }
                        }
                    }
                    if changed.iter().any(|p| p == &cfg_path) {
                        raw_cfg = config::read(&cfg_path);
                        cfg = Cfg::from_map(&table, &raw_cfg);
                        scale = detect_scale(&cfg);
                        if let Some(ref mut eng) = text_engine {
                            eng.flush_cache();
                        }
                        need_repaint = true;
                    }
                    if need_repaint {
                        if let Some(ref mut s) = session {
                            match &mut s.kind {
                                SessionKind::AltTab(at) if at.shown => {
                                    present_alttab(
                                        at,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut tracker,
                                        &conn,
                                        popup_win,
                                        popup_gc,
                                        depth,
                                        scale,
                                        cfg.font_px,
                                        false,
                                        false,
                                    );
                                }
                                SessionKind::TaskView(tv) => {
                                    present_taskview(
                                        tv,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut tracker,
                                        &conn,
                                        popup_win,
                                        popup_gc,
                                        depth,
                                        scale,
                                        cfg.font_px,
                                        false,
                                        false,
                                        false,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        // 5. Drain all X11 events (with MotionNotify coalescing for 160 Hz zero-flicker!)
        let mut latest_motion: Option<(i16, i16)> = None;
        let mut pointer_left = false;
        let mut keymap_changed = false;

        loop {
            match raw_keys.next_event(&conn) {
                Ok(Some(ev)) => match ev {
                    Event::KeyPress(kp) => {
                        if raw_keys.is_from_raw() {
                            // Only over a fullscreen window: a windowed program may have a reason to
                            // hold the keyboard.
                            if session.is_none()
                                && (!tracker.active_is_fullscreen(&conn, popup_win)
                                    || lock_mon.is_locked())
                            {
                                continue;
                            }
                            metrics.raw_presses += 1;
                        } else {
                            drain.held.press(kp.detail);
                        }
                        let code = kp.detail;
                        let st: u16 = kp.state.into();
                        let shift = st & MOD_SHIFT != 0;
                        let ctrl = st & MOD_CTRL != 0;
                        let alt = st & MOD_ALT != 0;
                        let super_m = passive_grabs.super_mask != 0
                            && (st & passive_grabs.super_mask) != 0;

                        if session.is_none() {
                            if !is_oneshot && code == passive_grabs.tab_keycode && super_m && !alt {
                                start_taskview(
                                    &mut session,
                                    &mut surface,
                                    &mut text_engine,
                                    &mut tracker,
                                    &lock_mon,
                                    &conn,
                                    root,
                                    popup_win,
                                    popup_gc,
                                    depth,
                                    &cfg,
                                    &mut scale,
                                    true,
                                    &mut metrics,
                                );
                            } else if !is_oneshot && code == passive_grabs.tab_keycode && alt {
                                let is_sticky = ctrl && cfg.sticky;
                                start_alttab(
                                    &mut session,
                                    &mut surface,
                                    &mut text_engine,
                                    &mut tracker,
                                    &lock_mon,
                                    &conn,
                                    root,
                                    popup_win,
                                    popup_gc,
                                    depth,
                                    &cfg,
                                    &mut scale,
                                    shift,
                                    is_sticky,
                                    false,
                                    false,
                                    None,
                                    &mut metrics,
                                );
                            }
                        } else {
                            let sym = pkeys.group0_keysym(code);
                            let mut action_close = false;
                            let mut action_activate: Option<ActivateTarget> = None;
                            let mut action_switch_desk: Option<u32> = None;
                            let mut action_new_desk = false;
                            let mut action_new_desk_switch = false;
                            let mut action_close_desk: Option<u32> = None;

                            if let Some(ref mut s) = session {
                                match &mut s.kind {
                                    SessionKind::AltTab(at) => {
                                        if sym == XK_ESCAPE {
                                            action_close = true;
                                            metrics.cancelled += 1;
                                        } else if sym == XK_RETURN
                                            || sym == XK_KP_ENTER
                                            || sym == XK_SPACE
                                        {
                                            if let Some(w) = at.wins.get(at.sel).cloned() {
                                                let snap_dest = at.snap.map(|sn| (sn.free, sn.tile));
                                                action_activate = Some((w, snap_dest));
                                            }
                                            action_close = true;
                                        } else if (sym == XK_DELETE || sym == XK_KP_DELETE)
                                            && at.shown
                                        {
                                            if let Some(w) = at.wins.get(at.sel).cloned() {
                                                tracker.close_window(&conn, &w, kp.time);
                                                tracker.forget_window(&conn, w.xid);
                                                at.wins.remove(at.sel);
                                                if at.wins.is_empty() {
                                                    action_close = true;
                                                } else {
                                                    at.sel = at.sel.min(at.wins.len() - 1);
                                                    let wa = at
                                                        .snap
                                                        .as_ref()
                                                        .map(|sn| sn.free)
                                                        .unwrap_or_else(|| {
                                                            tracker.workarea_rect(&conn)
                                                        });
                                                    let sizes: Vec<(i32, i32)> = at
                                                        .wins
                                                        .iter()
                                                        .map(|wi| (wi.w, wi.h))
                                                        .collect();
                                                    let mw = ((wa.2 as f32) / scale).floor() as i32;
                                                    let mh = ((wa.3 as f32) / scale).floor() as i32;
                                                    let mut lay = compute_layout(
                                                        &sizes,
                                                        mw,
                                                        mh,
                                                        cfg.thumb_height,
                                                    );
                                                    if at.snap.is_some() {
                                                        lay = center_layout_in_area(lay, mw, mh);
                                                    }
                                                    at.layout = lay;
                                                    if at.shown {
                                                        present_alttab(
                                                            at,
                                                            &mut surface,
                                                            &mut text_engine,
                                                            &mut tracker,
                                                            &conn,
                                                            popup_win,
                                                            popup_gc,
                                                            depth,
                                                            scale,
                                                            cfg.font_px,
                                                            false,
                                                            false,
                                                        );
                                                    }
                                                }
                                            }
                                        } else {
                                            let n = at.wins.len();
                                            let prev_sel = at.sel;
                                            if code == passive_grabs.tab_keycode
                                                || sym == XK_ISO_LEFT_TAB
                                            {
                                                at.sel = if shift || sym == XK_ISO_LEFT_TAB {
                                                    (at.sel + n - 1) % n
                                                } else {
                                                    (at.sel + 1) % n
                                                };
                                            } else if sym == XK_RIGHT {
                                                at.sel = (at.sel + 1) % n;
                                            } else if sym == XK_LEFT {
                                                at.sel = (at.sel + n - 1) % n;
                                            } else if sym == XK_DOWN {
                                                at.sel = step_vertical_wrap(&at.layout.tiles, at.sel, 1);
                                            } else if sym == XK_UP {
                                                at.sel =
                                                    step_vertical_wrap(&at.layout.tiles, at.sel, -1);
                                            } else if sym == XK_HOME {
                                                at.sel = 0;
                                            } else if sym == XK_END {
                                                at.sel = n.saturating_sub(1);
                                            }
                                            if at.sel != prev_sel && at.shown {
                                                present_alttab(
                                                    at,
                                                    &mut surface,
                                                    &mut text_engine,
                                                    &mut tracker,
                                                    &conn,
                                                    popup_win,
                                                    popup_gc,
                                                    depth,
                                                    scale,
                                                    cfg.font_px,
                                                    false,
                                                    false,
                                                );
                                            }
                                        }
                                    }
                                    SessionKind::TaskView(tv) => {
                                        let mut tv_dirty = false;
                                        if let Some((r_idx, mut buf)) = tv.rename.take() {
                                            if sym == XK_ESCAPE {
                                                // Cancel inline rename without closing Task View
                                                tv_dirty = true;
                                            } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                                                let _ = tracker.rename_desktop(&conn, r_idx, &buf);
                                                tv.desk_labels = tracker.desktop_labels(&conn);
                                                tv_dirty = true;
                                            } else if sym == XK_BACKSPACE {
                                                buf.pop();
                                                tv.rename = Some((r_idx, buf));
                                                tv_dirty = true;
                                            } else if !ctrl && !alt && !super_m {
                                                if let Some(ch) = tv_keymap.decode(&conn, kp.detail, kp.state) {
                                                    if !ch.is_control() && buf.chars().count() < 100 {
                                                        buf.push(ch);
                                                    }
                                                }
                                                tv.rename = Some((r_idx, buf));
                                                tv_dirty = true;
                                            } else {
                                                tv.rename = Some((r_idx, buf));
                                            }
                                            if tv_dirty {
                                                present_taskview(
                                                    tv,
                                                    &mut surface,
                                                    &mut text_engine,
                                                    &mut tracker,
                                                    &conn,
                                                    popup_win,
                                                    popup_gc,
                                                    depth,
                                                    scale,
                                                    cfg.font_px,
                                                    false,
                                                    false,
                                                    false,
                                                );
                                            }
                                        } else if sym == XK_ESCAPE
                                            || ((code == passive_grabs.tab_keycode
                                                || sym == XK_ISO_LEFT_TAB)
                                                && super_m)
                                        {
                                            action_close = true;
                                        } else if ctrl && super_m {
                                            if sym == XK_D_LOWER || sym == XK_D_UPPER {
                                                action_new_desk_switch = true;
                                                action_close = true;
                                            } else if sym == XK_LEFT && tv.cur_desk > 0 {
                                                action_switch_desk = Some((tv.cur_desk - 1) as u32);
                                                action_close = true;
                                            } else if sym == XK_RIGHT
                                                && tv.cur_desk + 1 < tv.desk_count
                                            {
                                                action_switch_desk = Some((tv.cur_desk + 1) as u32);
                                                action_close = true;
                                            } else if sym == XK_F4 && tv.desk_count > 1 {
                                                action_close_desk = Some(tv.cur_desk as u32);
                                                action_close = true;
                                            }
                                        } else if code == passive_grabs.tab_keycode
                                            || sym == XK_ISO_LEFT_TAB
                                        {
                                            tv.focus = match tv.focus {
                                                TvFocus::Grid => {
                                                    tv.dsel = if tv.layout.desk_tiles.is_empty() {
                                                        -1
                                                    } else {
                                                        tv.cur_desk as isize
                                                    };
                                                    tv.preview_desk = if tv.dsel >= 0
                                                        && tv.dsel as usize != tv.cur_desk
                                                    {
                                                        Some(tv.dsel as usize)
                                                    } else {
                                                        None
                                                    };
                                                    TvFocus::Strip
                                                }
                                                TvFocus::Strip => {
                                                    tv.preview_desk = None;
                                                    TvFocus::Grid
                                                }
                                            };
                                            rebuild_tv_layout(
                                                tv,
                                                &mut text_engine,
                                                &tracker,
                                                scale,
                                                cfg.font_px,
                                            );
                                            tv_dirty = true;
                                        } else if tv.focus == TvFocus::Strip {
                                            let mut items: Vec<isize> = vec![-1];
                                            items.extend(0..tv.layout.desk_tiles.len() as isize);
                                            let pos = items
                                                .iter()
                                                .position(|&v| v == tv.dsel)
                                                .unwrap_or(0);
                                            if sym == XK_RIGHT || sym == XK_LEFT {
                                                let next_pos = if sym == XK_RIGHT {
                                                    (pos + 1) % items.len()
                                                } else {
                                                    (pos + items.len() - 1) % items.len()
                                                };
                                                tv.dsel = items[next_pos];
                                                tv.preview_desk = if tv.dsel >= 0
                                                    && tv.dsel as usize != tv.cur_desk
                                                {
                                                    Some(tv.dsel as usize)
                                                } else {
                                                    None
                                                };
                                                rebuild_tv_layout(
                                                    tv,
                                                    &mut text_engine,
                                                    &tracker,
                                                    scale,
                                                    cfg.font_px,
                                                );
                                                tv_dirty = true;
                                            } else if sym == XK_DOWN {
                                                tv.focus = TvFocus::Grid;
                                                tv.preview_desk = None;
                                                rebuild_tv_layout(
                                                    tv,
                                                    &mut text_engine,
                                                    &tracker,
                                                    scale,
                                                    cfg.font_px,
                                                );
                                                tv_dirty = true;
                                            } else if sym == XK_RETURN
                                                || sym == XK_KP_ENTER
                                                || sym == XK_SPACE
                                            {
                                                if tv.dsel == -1 {
                                                    action_new_desk = true;
                                                } else {
                                                    action_switch_desk = Some(tv.dsel as u32);
                                                    action_close = true;
                                                }
                                            } else if (sym == XK_DELETE || sym == XK_KP_DELETE)
                                                && tv.dsel >= 0
                                                && tv.desk_count > 1
                                            {
                                                action_close_desk = Some(tv.dsel as u32);
                                            }
                                        } else {
                                            let n = tv.grid_wins.len();
                                            if n > 0 {
                                                if sym == XK_RIGHT {
                                                    tv.sel = (tv.sel + 1) % n;
                                                    tv_dirty = true;
                                                } else if sym == XK_LEFT {
                                                    tv.sel = (tv.sel + n - 1) % n;
                                                    tv_dirty = true;
                                                } else if sym == XK_DOWN {
                                                    if let Some(nxt) = step_vertical_nowrap(
                                                        &tv.layout.tiles,
                                                        tv.sel,
                                                        1,
                                                    ) {
                                                        tv.sel = nxt;
                                                        tv_dirty = true;
                                                    }
                                                } else if sym == XK_UP {
                                                    if let Some(nxt) = step_vertical_nowrap(
                                                        &tv.layout.tiles,
                                                        tv.sel,
                                                        -1,
                                                    ) {
                                                        tv.sel = nxt;
                                                    } else {
                                                        tv.focus = TvFocus::Strip;
                                                        tv.dsel =
                                                            if tv.layout.desk_tiles.is_empty() {
                                                                -1
                                                            } else {
                                                                tv.cur_desk as isize
                                                            };
                                                    }
                                                    tv_dirty = true;
                                                } else if sym == XK_HOME {
                                                    tv.sel = 0;
                                                    tv_dirty = true;
                                                } else if sym == XK_END {
                                                    tv.sel = n - 1;
                                                    tv_dirty = true;
                                                } else if sym == XK_RETURN
                                                    || sym == XK_KP_ENTER
                                                    || sym == XK_SPACE
                                                {
                                                    if let Some(w) = tv.grid_wins.get(tv.sel).cloned()
                                                    {
                                                        action_activate = Some((w, None));
                                                        metrics.tv_switched += 1;
                                                    }
                                                    action_close = true;
                                                } else if sym == XK_DELETE || sym == XK_KP_DELETE {
                                                    if let Some(w) = tv.grid_wins.get(tv.sel).cloned()
                                                    {
                                                        tracker.close_window(&conn, &w, kp.time);
                                                        tracker.forget_window(&conn, w.xid);
                                                        tv.all_wins.retain(|x| x.xid != w.xid);
                                                        tv.stack_wins.retain(|x| x.xid != w.xid);
                                                        rebuild_tv_layout(
                                                            tv,
                                                            &mut text_engine,
                                                            &tracker,
                                                            scale,
                                                            cfg.font_px,
                                                        );
                                                        tv_dirty = true;
                                                    }
                                                }
                                            }
                                        }
                                        if tv_dirty && !action_close {
                                            present_taskview(
                                                tv,
                                                &mut surface,
                                                &mut text_engine,
                                                &mut tracker,
                                                &conn,
                                                popup_win,
                                                popup_gc,
                                                depth,
                                                scale,
                                                cfg.font_px,
                                                false,
                                                false,
                                                false,
                                            );
                                        }
                                    }
                                }
                            }

                            if action_close {
                                close_session(
                                    &mut session,
                                    &mut drain,
                                    &mut surface,
                                    &mut tracker,
                                    &mut cursors,
                                    &conn,
                                    root,
                                    popup_win,
                                    scale,
                                );
                            }
                            if let Some((w, dest_opt)) = action_activate {
                                if let Some((free, tile)) = dest_opt {
                                    last_snap_placed = Some((w.xid, Instant::now()));
                                    tracker.snap_place(&conn, &w, free, tile, kp.time);
                                    metrics.snap_assist_placed += 1;
                                } else {
                                    tracker.activate(&conn, &w, kp.time);
                                }
                            }
                            if action_new_desk_switch {
                                let idx = tracker.add_desktop(&conn);
                                tracker.switch_desktop(&conn, idx, kp.time);
                            } else if action_new_desk {
                                tracker.add_desktop(&conn);
                            }
                            if let Some(d) = action_switch_desk {
                                tracker.switch_desktop(&conn, d, kp.time);
                            }
                            if let Some(d) = action_close_desk {
                                tracker.remove_desktop(&conn, d, kp.time);
                            }
                        }
                    }
                    Event::KeyRelease(kr) => {
                        drain.held.release(kr.detail);
                        let non_sticky_alttab = session.as_ref().is_some_and(|s| match &s.kind {
                            SessionKind::AltTab(at) => !at.sticky,
                            _ => false,
                        });
                        if non_sticky_alttab
                            && passive_grabs.alt_codes.contains(&kr.detail)
                            && !any_key_down(&conn, &passive_grabs.alt_codes)
                        {
                            let chosen = session.as_ref().and_then(|s| match &s.kind {
                                SessionKind::AltTab(at) => {
                                    if !at.shown {
                                        metrics.quick_taps += 1;
                                    }
                                    at.wins.get(at.sel).cloned()
                                }
                                _ => None,
                            });
                            close_session(
                                &mut session,
                                &mut drain,
                                &mut surface,
                                &mut tracker,
                                &mut cursors,
                                &conn,
                                root,
                                popup_win,
                                scale,
                            );
                            if let Some(w) = chosen {
                                if w.xid != tracker.active || w.minimized {
                                    tracker.activate(&conn, &w, kr.time);
                                }
                            }
                        }
                    }
                    Event::MotionNotify(mn) => {
                        latest_motion = Some((mn.event_x, mn.event_y));
                        pointer_left = false;
                    }
                    Event::EnterNotify(en) => {
                        latest_motion = Some((en.event_x, en.event_y));
                        pointer_left = false;
                    }
                    Event::LeaveNotify(_) => {
                        latest_motion = None;
                        pointer_left = true;
                    }
                    Event::ButtonPress(bp) => {
                        // Discrete wheel burst coalescing (step selection 1 tile per physical notch!)
                        if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                            if wheel.accept(dir, bp.time) {
                                // dir > 0 = scroll up -> previous tile (-1); dir < 0 = scroll down -> next tile (+1)
                                let delta: isize = if dir > 0 { -1 } else { 1 };
                                if let Some(ref mut s) = session {
                                    match &mut s.kind {
                                        SessionKind::AltTab(at) if at.shown && !at.wins.is_empty() => {
                                            let n = at.wins.len() as isize;
                                            at.sel = (at.sel as isize + delta).rem_euclid(n) as usize;
                                            present_alttab(
                                                at,
                                                &mut surface,
                                                &mut text_engine,
                                                &mut tracker,
                                                &conn,
                                                popup_win,
                                                popup_gc,
                                                depth,
                                                scale,
                                                cfg.font_px,
                                                false,
                                                false,
                                            );
                                        }
                                        SessionKind::TaskView(tv) if !tv.grid_wins.is_empty() => {
                                            let n = tv.grid_wins.len() as isize;
                                            tv.sel = (tv.sel as isize + delta).rem_euclid(n) as usize;
                                            present_taskview(
                                                tv,
                                                &mut surface,
                                                &mut text_engine,
                                                &mut tracker,
                                                &conn,
                                                popup_win,
                                                popup_gc,
                                                depth,
                                                scale,
                                                cfg.font_px,
                                                false,
                                                false,
                                                false,
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            continue;
                        }
                        if launch_grace_until.is_some_and(|u| Instant::now() < u) {
                            continue;
                        }
                        if let Some(ref mut s) = session {
                            match &mut s.kind {
                                SessionKind::AltTab(at) if at.shown => {
                                    let (hit, hc) = alttab_hit_test(
                                        at,
                                        bp.event_x as i32,
                                        bp.event_y as i32,
                                        scale,
                                    );
                                    at.pressed = Some((bp.detail, hit, hc));
                                    if hit.is_some() {
                                        at.hover = hit;
                                        at.hover_close = hc;
                                        present_alttab(
                                            at,
                                            &mut surface,
                                            &mut text_engine,
                                            &mut tracker,
                                            &conn,
                                            popup_win,
                                            popup_gc,
                                            depth,
                                            scale,
                                            cfg.font_px,
                                            false,
                                            false,
                                        );
                                    }
                                }
                                SessionKind::TaskView(tv) => {
                                    let ex = bp.event_x as i32;
                                    let ey = bp.event_y as i32;
                                    let hit = tv_hit_test(tv, ex, ey, scale);
                                    // Commit active inline rename if clicking outside its name box
                                    if let Some((r_idx, buf)) = tv.rename.take() {
                                        let lx = ((ex as f32) / scale).floor() as i32;
                                        let ly = ((ey as f32) / scale).floor() as i32;
                                        let in_box = tv
                                            .layout
                                            .desk_tiles
                                            .get(r_idx)
                                            .is_some_and(|dt| rect_contains(dt.name_box, lx, ly));
                                        if in_box {
                                            tv.rename = Some((r_idx, buf));
                                        } else {
                                            let _ = tracker.rename_desktop(&conn, r_idx, &buf);
                                            tv.desk_labels = tracker.desktop_labels(&conn);
                                            present_taskview(
                                                tv,
                                                &mut surface,
                                                &mut text_engine,
                                                &mut tracker,
                                                &conn,
                                                popup_win,
                                                popup_gc,
                                                depth,
                                                scale,
                                                cfg.font_px,
                                                false,
                                                false,
                                                false,
                                            );
                                        }
                                    }
                                    tv.pressed = Some((bp.detail, hit));
                                    if bp.detail == 1 {
                                        if let Some(TvHover::Win { idx, on_close: false }) = hit {
                                            if let Some(w) = tv.grid_wins.get(idx) {
                                                tv.drag = Some(TvDragState {
                                                    win_idx: idx,
                                                    win_xid: w.xid,
                                                    start_x: ex,
                                                    start_y: ey,
                                                    x_phys: ex,
                                                    y_phys: ey,
                                                    active: false,
                                                    target: None,
                                                });
                                            }
                                        } else {
                                            tv.drag = None;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Event::ButtonRelease(br) => {
                        if WheelCoalescer::dir_from_button(br.detail).is_some() {
                            continue;
                        }
                        if launch_grace_until.is_some_and(|u| Instant::now() < u) {
                            continue;
                        }
                        let mut do_close = false;
                        let mut do_activate: Option<ActivateTarget> = None;
                        let mut do_switch_desk: Option<u32> = None;
                        let mut do_new_desk = false;
                        let mut do_remove_desk: Option<u32> = None;

                        if let Some(ref mut s) = session {
                            match &mut s.kind {
                                SessionKind::AltTab(at) if at.shown => {
                                    let (hit, hc) = alttab_hit_test(
                                        at,
                                        br.event_x as i32,
                                        br.event_y as i32,
                                        scale,
                                    );
                                    let pressed = at.pressed.take();
                                    if hit.is_none()
                                        && pressed.is_some_and(|p| p.1.is_none())
                                        && (at.snap.is_some() || at.sticky || is_oneshot)
                                    {
                                        do_close = true;
                                    } else if pressed == Some((br.detail, hit, hc)) {
                                        if let Some(idx) = hit {
                                            if br.detail == 2 || (br.detail == 1 && hc) {
                                                if let Some(w) = at.wins.get(idx).cloned() {
                                                    tracker.close_window(&conn, &w, br.time);
                                                    tracker.forget_window(&conn, w.xid);
                                                    at.wins.remove(idx);
                                                    if at.wins.is_empty() {
                                                        do_close = true;
                                                    } else {
                                                        at.sel = at.sel.min(at.wins.len() - 1);
                                                        let wa = at
                                                            .snap
                                                            .as_ref()
                                                            .map(|sn| sn.free)
                                                            .unwrap_or_else(|| {
                                                                tracker.workarea_rect(&conn)
                                                            });
                                                        let sizes: Vec<(i32, i32)> = at
                                                            .wins
                                                            .iter()
                                                            .map(|wi| (wi.w, wi.h))
                                                            .collect();
                                                        let mw =
                                                            ((wa.2 as f32) / scale).floor() as i32;
                                                        let mh =
                                                            ((wa.3 as f32) / scale).floor() as i32;
                                                        let mut lay = compute_layout(
                                                            &sizes,
                                                            mw,
                                                            mh,
                                                            cfg.thumb_height,
                                                        );
                                                        if at.snap.is_some() {
                                                            lay =
                                                                center_layout_in_area(lay, mw, mh);
                                                        }
                                                        at.layout = lay;
                                                        at.hover = None;
                                                        at.hover_close = false;
                                                        present_alttab(
                                                            at,
                                                            &mut surface,
                                                            &mut text_engine,
                                                            &mut tracker,
                                                            &conn,
                                                            popup_win,
                                                            popup_gc,
                                                            depth,
                                                            scale,
                                                            cfg.font_px,
                                                            false,
                                                            false,
                                                        );
                                                        // The pointer did not move but the panel shrank
                                                        // and re-centred: hover whatever card is now
                                                        // under it.
                                                        if alttab_rehover(
                                                            at,
                                                            br.root_x as i32,
                                                            br.root_y as i32,
                                                            scale,
                                                        ) {
                                                            present_alttab(
                                                                at,
                                                                &mut surface,
                                                                &mut text_engine,
                                                                &mut tracker,
                                                                &conn,
                                                                popup_win,
                                                                popup_gc,
                                                                depth,
                                                                scale,
                                                                cfg.font_px,
                                                                false,
                                                                false,
                                                            );
                                                        }
                                                    }
                                                }
                                            } else if br.detail == 1 {
                                                if let Some(w) = at.wins.get(idx).cloned() {
                                                    let snap_dest = at.snap.map(|sn| (sn.free, sn.tile));
                                                    do_activate = Some((w, snap_dest));
                                                }
                                                do_close = true;
                                            }
                                        }
                                    } else if pressed.is_some_and(|p| p.1.is_some()) {
                                        present_alttab(
                                            at,
                                            &mut surface,
                                            &mut text_engine,
                                            &mut tracker,
                                            &conn,
                                            popup_win,
                                            popup_gc,
                                            depth,
                                            scale,
                                            cfg.font_px,
                                            false,
                                            false,
                                        );
                                    }
                                }
                                SessionKind::TaskView(tv) => {
                                    let ex = br.event_x as i32;
                                    let ey = br.event_y as i32;
                                    tv.last_ptr = Some((ex, ey));
                                    let hit = tv_hit_test(tv, ex, ey, scale);
                                    let pressed = tv.pressed.take();

                                    // 1. Handle completing a window drag-to-desktop drop!
                                    if br.detail == 1 {
                                        if let Some(dg) = tv.drag.take() {
                                            if dg.active {
                                                let lx = ((ex as f32) / scale).floor() as i32;
                                                let ly = ((ey as f32) / scale).floor() as i32;
                                                let tgt = dg
                                                    .target
                                                    .or_else(|| resolve_tv_drag_target(&tv.layout, lx, ly));
                                                match tgt {
                                                    Some(TvDragTarget::Desktop(d)) => {
                                                        tracker.move_window_to_desktop(&conn, dg.win_xid, d as u32);
                                                        for w in &mut tv.all_wins {
                                                            if w.xid == dg.win_xid {
                                                                w.desktop = d as u32;
                                                            }
                                                        }
                                                        for w in &mut tv.stack_wins {
                                                            if w.xid == dg.win_xid {
                                                                w.desktop = d as u32;
                                                            }
                                                        }
                                                        rebuild_tv_layout(
                                                            tv,
                                                            &mut text_engine,
                                                            &tracker,
                                                            scale,
                                                            cfg.font_px,
                                                        );
                                                    }
                                                    Some(TvDragTarget::NewDesktop) => {
                                                        let new_d = tracker.add_desktop(&conn);
                                                        tracker.move_window_to_desktop(&conn, dg.win_xid, new_d);
                                                        tv.desk_count = (new_d as usize + 1).max(tv.desk_count + 1);
                                                        tv.desk_labels = tracker.desktop_labels(&conn);
                                                        while tv.desk_labels.len() < tv.desk_count {
                                                            tv.desk_labels.push(format!("Desktop {}", tv.desk_labels.len() + 1));
                                                        }
                                                        for w in &mut tv.all_wins {
                                                            if w.xid == dg.win_xid {
                                                                w.desktop = new_d;
                                                            }
                                                        }
                                                        for w in &mut tv.stack_wins {
                                                            if w.xid == dg.win_xid {
                                                                w.desktop = new_d;
                                                            }
                                                        }
                                                        rebuild_tv_layout(
                                                            tv,
                                                            &mut text_engine,
                                                            &tracker,
                                                            scale,
                                                            cfg.font_px,
                                                        );
                                                    }
                                                    None => {}
                                                }
                                                cursors.set(&conn, popup_win, CursorKind::Arrow);
                                                present_taskview(
                                                    tv,
                                                    &mut surface,
                                                    &mut text_engine,
                                                    &mut tracker,
                                                    &conn,
                                                    popup_win,
                                                    popup_gc,
                                                    depth,
                                                    scale,
                                                    cfg.font_px,
                                                    false,
                                                    false,
                                                    false,
                                                );
                                                continue;
                                            }
                                        }
                                    }

                                    // 2. Middle-click anywhere on a window card closes it immediately
                                    if br.detail == 2 {
                                        if let (
                                            Some((2, Some(TvHover::Win { idx: p_idx, .. }))),
                                            Some(TvHover::Win { idx: r_idx, .. }),
                                        ) = (pressed, hit)
                                        {
                                            if p_idx == r_idx {
                                                if let Some(w) = tv.grid_wins.get(r_idx).cloned() {
                                                    tracker.close_window(&conn, &w, br.time);
                                                    tracker.forget_window(&conn, w.xid);
                                                    tv.all_wins.retain(|x| x.xid != w.xid);
                                                    tv.stack_wins.retain(|x| x.xid != w.xid);
                                                    rebuild_tv_layout(
                                                        tv,
                                                        &mut text_engine,
                                                        &tracker,
                                                        scale,
                                                        cfg.font_px,
                                                    );
                                                    present_taskview(
                                                        tv,
                                                        &mut surface,
                                                        &mut text_engine,
                                                        &mut tracker,
                                                        &conn,
                                                        popup_win,
                                                        popup_gc,
                                                        depth,
                                                        scale,
                                                        cfg.font_px,
                                                        false,
                                                        false,
                                                        false,
                                                    );
                                                }
                                            }
                                            continue;
                                        }
                                    }

                                    // 3. Right-click context menu on a window card or desktop tile
                                    if br.detail == 3 {
                                        if let (
                                            Some((3, Some(TvHover::Win { idx: p_idx, .. }))),
                                            Some(TvHover::Win { idx: r_idx, .. }),
                                        ) = (pressed, hit)
                                        {
                                            if p_idx == r_idx {
                                                if let Some(w) = tv.grid_wins.get(r_idx).cloned() {
                                                    let menu_items = build_tv_window_menu(&w, &tv.desk_labels);
                                                    let is_light = tv.mode == ThemeMode::Light;
                                                    s.grab.release();
                                                    let mut menu_icons = IconLoader::new();
                                                    let mut repaint_cb = || {
                                                        let _ = surface.present(&conn, popup_win, popup_gc, depth);
                                                        let _ = conn.flush();
                                                    };
                                                    let choice = text_engine.as_mut().and_then(|eng| {
                                                        show_context_menu_with_expose(
                                                            &conn,
                                                            screen_num,
                                                            eng,
                                                            &mut menu_icons,
                                                            &menu_items,
                                                            br.root_x as i32,
                                                            br.root_y as i32,
                                                            scale,
                                                            None,
                                                            Some(is_light),
                                                            Some(&mut repaint_cb),
                                                        )
                                                    });
                                                    let _ = s.grab.try_acquire(popup_win, root);
                                                    match choice.as_deref() {
                                                        Some("snap:left") => {
                                                            let wa = tracker.workarea_rect(&conn);
                                                            let half = (wa.0, wa.1, wa.2 / 2, wa.3);
                                                            do_activate = Some((w, Some((half, Some((0, 0, 5000, 10000, 1 << 8))))));
                                                            do_close = true;
                                                        }
                                                        Some("snap:right") => {
                                                            let wa = tracker.workarea_rect(&conn);
                                                            let lw = wa.2 / 2;
                                                            let half = (wa.0 + lw, wa.1, wa.2 - lw, wa.3);
                                                            do_activate = Some((w, Some((half, Some((5000, 0, 10000, 10000, (1 << 8) | 1))))));
                                                            do_close = true;
                                                        }
                                                        Some("all_desktops") => {
                                                            let next_d = if w.desktop == ALL_DESKTOPS {
                                                                tv.cur_desk as u32
                                                            } else {
                                                                ALL_DESKTOPS
                                                            };
                                                            tracker.move_window_to_desktop(&conn, w.xid, next_d);
                                                            for x in &mut tv.all_wins {
                                                                if x.xid == w.xid {
                                                                    x.desktop = next_d;
                                                                }
                                                            }
                                                            for x in &mut tv.stack_wins {
                                                                if x.xid == w.xid {
                                                                    x.desktop = next_d;
                                                                }
                                                            }
                                                            rebuild_tv_layout(
                                                                tv,
                                                                &mut text_engine,
                                                                &tracker,
                                                                scale,
                                                                cfg.font_px,
                                                            );
                                                        }
                                                        Some("move:new") => {
                                                            let nd = tracker.add_desktop(&conn);
                                                            tracker.move_window_to_desktop(&conn, w.xid, nd);
                                                            tv.desk_count = (nd as usize + 1).max(tv.desk_count + 1);
                                                            tv.desk_labels = tracker.desktop_labels(&conn);
                                                            for x in &mut tv.all_wins {
                                                                if x.xid == w.xid {
                                                                    x.desktop = nd;
                                                                }
                                                            }
                                                            for x in &mut tv.stack_wins {
                                                                if x.xid == w.xid {
                                                                    x.desktop = nd;
                                                                }
                                                            }
                                                            rebuild_tv_layout(
                                                                tv,
                                                                &mut text_engine,
                                                                &tracker,
                                                                scale,
                                                                cfg.font_px,
                                                            );
                                                        }
                                                        Some(m) if m.starts_with("move:") => {
                                                            if let Ok(d) = m[5..].parse::<u32>() {
                                                                tracker.move_window_to_desktop(&conn, w.xid, d);
                                                                for x in &mut tv.all_wins {
                                                                    if x.xid == w.xid {
                                                                        x.desktop = d;
                                                                    }
                                                                }
                                                                for x in &mut tv.stack_wins {
                                                                    if x.xid == w.xid {
                                                                        x.desktop = d;
                                                                    }
                                                                }
                                                                rebuild_tv_layout(
                                                                    tv,
                                                                    &mut text_engine,
                                                                    &tracker,
                                                                    scale,
                                                                    cfg.font_px,
                                                                );
                                                            }
                                                        }
                                                        Some("close") => {
                                                            tracker.close_window(&conn, &w, br.time);
                                                            tracker.forget_window(&conn, w.xid);
                                                            tv.all_wins.retain(|x| x.xid != w.xid);
                                                            tv.stack_wins.retain(|x| x.xid != w.xid);
                                                            rebuild_tv_layout(
                                                                tv,
                                                                &mut text_engine,
                                                                &tracker,
                                                                scale,
                                                                cfg.font_px,
                                                            );
                                                        }
                                                        _ => {}
                                                    }
                                                    if !do_close {
                                                        present_taskview(
                                                            tv,
                                                            &mut surface,
                                                            &mut text_engine,
                                                            &mut tracker,
                                                            &conn,
                                                            popup_win,
                                                            popup_gc,
                                                            depth,
                                                            scale,
                                                            cfg.font_px,
                                                            false,
                                                            false,
                                                            false,
                                                        );
                                                    }
                                                }
                                            }
                                        } else if let (
                                            Some((3, Some(TvHover::Desk { idx: p_idx, .. }))),
                                            Some(TvHover::Desk { idx: r_idx, .. }),
                                        ) = (pressed, hit)
                                        {
                                            if p_idx == r_idx {
                                                let menu_items = build_tv_desktop_menu(tv.desk_count);
                                                let is_light = tv.mode == ThemeMode::Light;
                                                s.grab.release();
                                                let mut menu_icons = IconLoader::new();
                                                let mut repaint_cb = || {
                                                    let _ = surface.present(&conn, popup_win, popup_gc, depth);
                                                    let _ = conn.flush();
                                                };
                                                let choice = text_engine.as_mut().and_then(|eng| {
                                                    show_context_menu_with_expose(
                                                        &conn,
                                                        screen_num,
                                                        eng,
                                                        &mut menu_icons,
                                                        &menu_items,
                                                        br.root_x as i32,
                                                        br.root_y as i32,
                                                        scale,
                                                        None,
                                                        Some(is_light),
                                                        Some(&mut repaint_cb),
                                                    )
                                                });
                                                let _ = s.grab.try_acquire(popup_win, root);
                                                match choice.as_deref() {
                                                    Some("rename") => {
                                                        let cur_lbl = tv
                                                            .desk_labels
                                                            .get(r_idx)
                                                            .cloned()
                                                            .unwrap_or_else(|| {
                                                                format!(
                                                                    "{} {}",
                                                                    i18n::t(MsgKey::Desktop),
                                                                    r_idx + 1
                                                                )
                                                            });
                                                        tv.rename = Some((r_idx, cur_lbl));
                                                        present_taskview(
                                                            tv,
                                                            &mut surface,
                                                            &mut text_engine,
                                                            &mut tracker,
                                                            &conn,
                                                            popup_win,
                                                            popup_gc,
                                                            depth,
                                                            scale,
                                                            cfg.font_px,
                                                            false,
                                                            false,
                                                            false,
                                                        );
                                                    }
                                                    Some("close_desk") if tv.desk_count > 1 => {
                                                        do_remove_desk = Some(r_idx as u32);
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        }
                                    } else if pressed == Some((br.detail, hit)) {
                                        match hit {
                                            None if br.detail == 1 => {
                                                do_close = true;
                                            }
                                            Some(TvHover::NewDesktop) if br.detail == 1 => {
                                                do_new_desk = true;
                                            }
                                            Some(TvHover::Desk { idx, on_close }) => {
                                                let lx = ((ex as f32) / scale).floor() as i32;
                                                let ly = ((ey as f32) / scale).floor() as i32;
                                                let on_name = tv
                                                    .layout
                                                    .desk_tiles
                                                    .get(idx)
                                                    .is_some_and(|dt| rect_contains(dt.name_box, lx, ly));
                                                if (br.detail == 1 && on_close)
                                                    || (br.detail == 2 && tv.desk_count > 1)
                                                {
                                                    do_remove_desk = Some(idx as u32);
                                                } else if br.detail == 1 && on_name {
                                                    // Click on desktop label starts inline rename (`taskview.py:329`)
                                                    let cur_lbl = tv
                                                        .desk_labels
                                                        .get(idx)
                                                        .cloned()
                                                        .unwrap_or_else(|| {
                                                            format!(
                                                                "{} {}",
                                                                i18n::t(MsgKey::Desktop),
                                                                idx + 1
                                                            )
                                                        });
                                                    tv.rename = Some((idx, cur_lbl));
                                                    present_taskview(
                                                        tv,
                                                        &mut surface,
                                                        &mut text_engine,
                                                        &mut tracker,
                                                        &conn,
                                                        popup_win,
                                                        popup_gc,
                                                        depth,
                                                        scale,
                                                        cfg.font_px,
                                                        false,
                                                        false,
                                                        false,
                                                    );
                                                } else if br.detail == 1 {
                                                    do_switch_desk = Some(idx as u32);
                                                    do_close = true;
                                                }
                                            }
                                            Some(TvHover::Win { idx, on_close }) => {
                                                if br.detail == 2 || (br.detail == 1 && on_close) {
                                                    if let Some(w) = tv.grid_wins.get(idx).cloned()
                                                    {
                                                        tracker.close_window(&conn, &w, br.time);
                                                        tracker.forget_window(&conn, w.xid);
                                                        tv.all_wins.retain(|x| x.xid != w.xid);
                                                        tv.stack_wins.retain(|x| x.xid != w.xid);
                                                        rebuild_tv_layout(
                                                            tv,
                                                            &mut text_engine,
                                                            &tracker,
                                                            scale,
                                                            cfg.font_px,
                                                        );
                                                        present_taskview(
                                                            tv,
                                                            &mut surface,
                                                            &mut text_engine,
                                                            &mut tracker,
                                                            &conn,
                                                            popup_win,
                                                            popup_gc,
                                                            depth,
                                                            scale,
                                                            cfg.font_px,
                                                            false,
                                                            false,
                                                            false,
                                                        );
                                                    }
                                                } else if br.detail == 1 {
                                                    if let Some(w) = tv.grid_wins.get(idx).cloned()
                                                    {
                                                        do_activate = Some((w, None));
                                                        metrics.tv_switched += 1;
                                                    }
                                                    do_close = true;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }

                        if do_close {
                            close_session(
                                &mut session,
                                &mut drain,
                                &mut surface,
                                &mut tracker,
                                &mut cursors,
                                &conn,
                                root,
                                popup_win,
                                scale,
                            );
                        }
                        if let Some((w, dest_opt)) = do_activate {
                            if let Some((free, tile)) = dest_opt {
                                last_snap_placed = Some((w.xid, Instant::now()));
                                tracker.snap_place(&conn, &w, free, tile, br.time);
                                metrics.snap_assist_placed += 1;
                            } else {
                                tracker.activate(&conn, &w, br.time);
                            }
                        }
                        if do_new_desk {
                            tracker.add_desktop(&conn);
                        }
                        if let Some(d) = do_switch_desk {
                            tracker.switch_desktop(&conn, d, br.time);
                        }
                        if let Some(d) = do_remove_desk {
                            tracker.remove_desktop(&conn, d, br.time);
                        }
                    }
                    Event::Expose(_) => {
                        if let Some(ref s) = session {
                            if s.is_shown() {
                                let _ = surface.present(&conn, popup_win, popup_gc, depth);
                            }
                        }
                    }
                    Event::FocusOut(fo) => {
                        let real_focus_loss = fo.mode == NotifyMode::NORMAL
                            && !matches!(fo.detail, NotifyDetail::POINTER | NotifyDetail::INFERIOR);
                        let in_grace = launch_grace_until.is_some_and(|u| Instant::now() < u);
                        if real_focus_loss
                            && !in_grace
                            && session.as_ref().is_some_and(|s| match &s.kind {
                                SessionKind::AltTab(at) => at.sticky && at.shown,
                                SessionKind::TaskView(_) => false,
                            })
                        {
                            close_session(
                                &mut session,
                                &mut drain,
                                &mut surface,
                                &mut tracker,
                                &mut cursors,
                                &conn,
                                root,
                                popup_win,
                                scale,
                            );
                        }
                    }
                    Event::DamageNotify(dn) => {
                        tracker.on_damage(dn.drawable);
                    }
                    Event::XinputRawKeyPress(rk) => {
                        match &session {
                            // Nobody but us gets these, or they come as ordinary events.
                            Some(s) if s.grab.is_held() => {}
                            Some(_) => raw_keys.press(&conn, root, rk.detail, rk.time, |_| true),
                            None if rk.detail == u32::from(passive_grabs.tab_keycode) => {
                                let ours = |m| passive_grabs.claims(m);
                                raw_keys.press(&conn, root, rk.detail, rk.time, ours);
                            }
                            None => {}
                        }
                    }
                    Event::MappingNotify(m) => keymap_changed |= m.request != Mapping::POINTER,
                    ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                        keymap_changed = true;
                    }
                    Event::PropertyNotify(pn) => {
                        if pn.window == root {
                            if pn.atom == tracker.atoms.net_active_window {
                                let act = tracker.note_active(&conn);
                                if act != 0 && cfg.snapshot_on_focus && session.is_none() {
                                    snapshot_due = Some(Instant::now() + Duration::from_millis(500));
                                }
                                let in_grace =
                                    launch_grace_until.is_some_and(|u| Instant::now() < u);
                                // Dismiss Snap Assist (or standalone sticky Alt+Tab after launch grace)
                                // if another window became active
                                if session.as_ref().is_some_and(|s| match &s.kind {
                                    SessionKind::AltTab(at) => {
                                        at.snap
                                            .as_ref()
                                            .is_some_and(|sn| act != 0 && act != sn.snapped_xid)
                                            || (is_oneshot
                                                && !in_grace
                                                && at.shown
                                                && act != 0
                                                && act != initial_active
                                                && act != popup_win)
                                    }
                                    _ => false,
                                }) {
                                    close_session(
                                        &mut session,
                                        &mut drain,
                                        &mut surface,
                                        &mut tracker,
                                        &mut cursors,
                                        &conn,
                                        root,
                                        popup_win,
                                        scale,
                                    );
                                }
                            } else if pn.atom == tracker.atoms.net_client_list {
                                tracker.prune(&conn);
                                // Reflow open Alt+Tab or Task View cleanly if windows changed
                                if let Some(ref mut s) = session {
                                    match &mut s.kind {
                                        SessionKind::AltTab(at) if at.shown => {
                                            let sel_xid = at.wins.get(at.sel).map(|w| w.xid);
                                            let fresh = if let Some(ref sn) = at.snap {
                                                tracker
                                                    .enumerate(&conn, true, popup_win)
                                                    .into_iter()
                                                    .filter(|w| w.xid != sn.snapped_xid)
                                                    .collect::<Vec<_>>()
                                            } else {
                                                tracker.enumerate(
                                                    &conn,
                                                    cfg.this_workspace_only,
                                                    popup_win,
                                                )
                                            };
                                            if fresh.is_empty() {
                                                close_session(
                                                    &mut session,
                                                    &mut drain,
                                                    &mut surface,
                                                    &mut tracker,
                                                    &mut cursors,
                                                    &conn,
                                                    root,
                                                    popup_win,
                                                    scale,
                                                );
                                            } else {
                                                at.wins = fresh;
                                                at.sel = sel_xid
                                                    .and_then(|id| {
                                                        at.wins.iter().position(|w| w.xid == id)
                                                    })
                                                    .unwrap_or_else(|| {
                                                        at.sel.min(at.wins.len() - 1)
                                                    });
                                                let wa = at
                                                    .snap
                                                    .as_ref()
                                                    .map(|sn| sn.free)
                                                    .unwrap_or_else(|| {
                                                        tracker.workarea_rect(&conn)
                                                    });
                                                let sizes: Vec<(i32, i32)> = at
                                                    .wins
                                                    .iter()
                                                    .map(|w| (w.w, w.h))
                                                    .collect();
                                                let mw = ((wa.2 as f32) / scale).floor() as i32;
                                                let mh = ((wa.3 as f32) / scale).floor() as i32;
                                                let mut lay = compute_layout(
                                                    &sizes,
                                                    mw,
                                                    mh,
                                                    cfg.thumb_height,
                                                );
                                                if at.snap.is_some() {
                                                    lay = center_layout_in_area(lay, mw, mh);
                                                }
                                                at.layout = lay;
                                                // Tile indices shifted: never keep a stale hover.
                                                at.hover = None;
                                                at.hover_close = false;
                                                present_alttab(
                                                    at,
                                                    &mut surface,
                                                    &mut text_engine,
                                                    &mut tracker,
                                                    &conn,
                                                    popup_win,
                                                    popup_gc,
                                                    depth,
                                                    scale,
                                                    cfg.font_px,
                                                    false,
                                                    false,
                                                );
                                                let ptr = conn
                                                    .query_pointer(root)
                                                    .ok()
                                                    .and_then(|ck| ck.reply().ok());
                                                if at.shown
                                                    && ptr.is_some_and(|p| {
                                                        alttab_rehover(
                                                            at,
                                                            p.root_x as i32,
                                                            p.root_y as i32,
                                                            scale,
                                                        )
                                                    })
                                                {
                                                    present_alttab(
                                                        at,
                                                        &mut surface,
                                                        &mut text_engine,
                                                        &mut tracker,
                                                        &conn,
                                                        popup_win,
                                                        popup_gc,
                                                        depth,
                                                        scale,
                                                        cfg.font_px,
                                                        false,
                                                        false,
                                                    );
                                                }
                                            }
                                        }
                                        SessionKind::TaskView(tv) => {
                                            tv.all_wins = tracker.enumerate(&conn, false, popup_win);
                                            tv.stack_wins =
                                                tracker.stacking_order(&conn, &tv.all_wins);
                                            rebuild_tv_layout(
                                                tv,
                                                &mut text_engine,
                                                &tracker,
                                                scale,
                                                cfg.font_px,
                                            );
                                            present_taskview(
                                                tv,
                                                &mut surface,
                                                &mut text_engine,
                                                &mut tracker,
                                                &conn,
                                                popup_win,
                                                popup_gc,
                                                depth,
                                                scale,
                                                cfg.font_px,
                                                false,
                                                false,
                                                false,
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            } else if pn.atom == tracker.atoms.net_number_of_desktops
                                || pn.atom == tracker.atoms.net_current_desktop
                                || pn.atom == tracker.atoms.net_desktop_names
                                || pn.atom == tracker.atoms.net_workarea
                            {
                                if pn.atom == tracker.atoms.net_workarea {
                                    tracker.refresh_monitors(&conn);
                                }
                                if let Some(ref mut s) = session {
                                    if let SessionKind::TaskView(ref mut tv) = s.kind {
                                        tv.desk_count = tracker.desktop_count(&conn) as usize;
                                        tv.cur_desk = (tracker.current_desktop(&conn) as usize)
                                            .min(tv.desk_count.saturating_sub(1));
                                        tv.desk_labels = tracker.desktop_labels(&conn);
                                        tv.area = tracker.workarea_rect(&conn);
                                        if tv
                                            .preview_desk
                                            .is_some_and(|p| p >= tv.desk_count || p == tv.cur_desk)
                                        {
                                            tv.preview_desk = None;
                                        }
                                        rebuild_tv_layout(
                                            tv,
                                            &mut text_engine,
                                            &tracker,
                                            scale,
                                            cfg.font_px,
                                        );
                                        present_taskview(
                                            tv,
                                            &mut surface,
                                            &mut text_engine,
                                            &mut tracker,
                                            &conn,
                                            popup_win,
                                            popup_gc,
                                            depth,
                                            scale,
                                            cfg.font_px,
                                            false,
                                            false,
                                            false,
                                        );
                                    }
                                }
                            } else if !is_oneshot
                                && pn.atom == tracker.atoms.net_supporting_wm_check
                                && !passive_grabs.alt_ok
                            {
                                passive_grabs.regrab(&conn, root, &pkeys, cfg.sticky);
                            }
                        }
                    }
                    Event::Error(_) => {
                        // X11 error mid-session (e.g. tracked window vanished): keep safe, never leak grab!
                        if let Some(ref mut s) = session {
                            if let SessionKind::AltTab(ref mut at) = s.kind {
                                let alive = tracker.client_list(&conn, false);
                                at.wins.retain(|w| alive.contains(&w.xid));
                                if at.wins.is_empty() {
                                    close_session(
                                        &mut session,
                                        &mut drain,
                                        &mut surface,
                                        &mut tracker,
                                        &mut cursors,
                                        &conn,
                                        root,
                                        popup_win,
                                        scale,
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(_) => {
                    quit = true;
                    break;
                }
            }
        }

        // Keys the switcher consumed keep the keyboard grabbed until they are up; a session that
        // opened meanwhile owns that same grab now.
        // A screen locker needs the keyboard at once: never hold it for keys then.
        if session.is_some() {
            drain.hand_over();
        } else if drain.is_active() && lock_mon.is_locked() {
            drain.end();
        } else {
            drain.tick(&conn, Instant::now());
        }

        if keymap_changed {
            tv_keymap.invalidate();
            pkeys = PhysicalKeys::from_connection(&conn);
            if is_oneshot {
                passive_grabs.refresh_keys_only(&conn, &pkeys);
            } else {
                passive_grabs.keymap_changed(&conn, root, &pkeys, cfg.sticky);
            }
        }

        // Apply coalesced MotionNotify / LeaveNotify ONCE per poll batch (zero flicker at 160 Hz!)
        if pointer_left || latest_motion.is_some() {
            if let Some(ref mut s) = session {
                match &mut s.kind {
                    SessionKind::AltTab(at) if at.shown => {
                        let (nh, nhc) = if pointer_left {
                            (None, false)
                        } else if let Some((mx, my)) = latest_motion {
                            alttab_hit_test(at, mx as i32, my as i32, scale)
                        } else {
                            (at.hover, at.hover_close)
                        };
                        cursors.set(
                            &conn,
                            popup_win,
                            if nh.is_some() {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            },
                        );
                        if nh != at.hover || nhc != at.hover_close {
                            at.hover = nh;
                            at.hover_close = nhc;
                            present_alttab(
                                at,
                                &mut surface,
                                &mut text_engine,
                                &mut tracker,
                                &conn,
                                popup_win,
                                popup_gc,
                                depth,
                                scale,
                                cfg.font_px,
                                false,
                                false,
                            );
                        }
                    }
                    SessionKind::TaskView(tv) => {
                        tv.last_ptr = if pointer_left {
                            None
                        } else {
                            latest_motion.map(|(mx, my)| (mx as i32, my as i32)).or(tv.last_ptr)
                        };
                        if let Some((mx, my)) = latest_motion {
                            let mx_i = mx as i32;
                            let my_i = my as i32;
                            if let Some(ref mut dg) = tv.drag {
                                let dist = (mx_i - dg.start_x).abs() + (my_i - dg.start_y).abs();
                                if !dg.active && dist as f32 > TV_DRAG_START * scale {
                                    dg.active = true;
                                    tv.hover = None;
                                }
                                if dg.active {
                                    dg.x_phys = mx_i;
                                    dg.y_phys = my_i;
                                    let lx = ((mx_i as f32) / scale).floor() as i32;
                                    let ly = ((my_i as f32) / scale).floor() as i32;
                                    dg.target = resolve_tv_drag_target(&tv.layout, lx, ly);
                                    cursors.set(&conn, popup_win, CursorKind::Grabbing);
                                    present_taskview(
                                        tv,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut tracker,
                                        &conn,
                                        popup_win,
                                        popup_gc,
                                        depth,
                                        scale,
                                        cfg.font_px,
                                        false,
                                        false,
                                        false,
                                    );
                                    continue;
                                }
                            }
                        }
                        let nh = if pointer_left {
                            None
                        } else if let Some((mx, my)) = latest_motion {
                            tv_hit_test(tv, mx as i32, my as i32, scale)
                        } else {
                            tv.hover
                        };
                        cursors.set(
                            &conn,
                            popup_win,
                            if nh.is_some() {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            },
                        );
                        let mut changed = nh != tv.hover;
                        tv.hover = nh;
                        if let Some(TvHover::Desk { idx, .. }) = nh {
                            let np = if idx == tv.cur_desk { None } else { Some(idx) };
                            if np != tv.preview_desk {
                                tv.preview_desk = np;
                                tv.sel = 0;
                                rebuild_tv_layout(tv, &mut text_engine, &tracker, scale, cfg.font_px);
                                changed = true;
                            }
                        } else if let Some((_, my)) = latest_motion {
                            if (my as f32) / scale >= tv.layout.strip_h as f32
                                && tv.preview_desk.is_some()
                            {
                                tv.preview_desk = None;
                                tv.sel = 0;
                                rebuild_tv_layout(tv, &mut text_engine, &tracker, scale, cfg.font_px);
                                changed = true;
                            }
                        }
                        if changed {
                            present_taskview(
                                tv,
                                &mut surface,
                                &mut text_engine,
                                &mut tracker,
                                &conn,
                                popup_win,
                                popup_gc,
                                depth,
                                scale,
                                cfg.font_px,
                                false,
                                false,
                                false,
                            );
                        }
                    }
                    _ => {}
                }
            }
        }

        // 6. Handle control socket requests (matching nfua_alttab.py + CLI hooks 1:1)
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, _pid| {
            if line == "PING" {
                return None; // LineServer answers PONG
            }
            let mut parts = line.splitn(2, ' ');
            let cmd = parts.next().unwrap_or("");
            let arg = parts.next().unwrap_or("").trim();

            match cmd {
                "ping" => Some(json!({"pid": std::process::id()}).to_string()),
                "quit" | "QUIT" => {
                    quit = true;
                    Some(json!({"ok": true}).to_string())
                }
                "reload" => {
                    let _ = i18n::reload_active_locale();
                    close_session(
                        &mut session,
                        &mut drain,
                        &mut surface,
                        &mut tracker,
                        &mut cursors,
                        &conn,
                        root,
                        popup_win,
                        scale,
                    );
                    raw_cfg = config::read(&cfg_path);
                    cfg = Cfg::from_map(&table, &raw_cfg);
                    scale = detect_scale(&cfg);
                    lock_mon.refresh();
                    if let Some(ref mut eng) = text_engine {
                        eng.reload_smoothing();
                        eng.flush_cache();
                    }
                    pkeys = PhysicalKeys::from_connection(&conn);
                    passive_grabs.regrab(&conn, root, &pkeys, cfg.sticky);
                    Some(json!({"ok": true, "config": cfg.to_json()}).to_string())
                }
                "open" | "show" => {
                    let sticky = arg.contains("sticky");
                    let rev = arg.contains("reverse") || arg.contains("prev");
                    if session.is_some() {
                        close_session(
                            &mut session,
                            &mut drain,
                            &mut surface,
                            &mut tracker,
                            &mut cursors,
                            &conn,
                            root,
                            popup_win,
                            scale,
                        );
                    }
                    let ok = start_alttab(
                        &mut session,
                        &mut surface,
                        &mut text_engine,
                        &mut tracker,
                        &lock_mon,
                        &conn,
                        root,
                        popup_win,
                        popup_gc,
                        depth,
                        &cfg,
                        &mut scale,
                        rev,
                        sticky,
                        true,
                        false,
                        None,
                        &mut metrics,
                    );
                    Some(json!({"ok": ok}).to_string())
                }
                "sticky" => {
                    if session.is_some() {
                        close_session(
                            &mut session,
                            &mut drain,
                            &mut surface,
                            &mut tracker,
                            &mut cursors,
                            &conn,
                            root,
                            popup_win,
                            scale,
                        );
                    }
                    let ok = start_alttab(
                        &mut session,
                        &mut surface,
                        &mut text_engine,
                        &mut tracker,
                        &lock_mon,
                        &conn,
                        root,
                        popup_win,
                        popup_gc,
                        depth,
                        &cfg,
                        &mut scale,
                        false,
                        true,
                        true,
                        false,
                        None,
                        &mut metrics,
                    );
                    Some(json!({"ok": ok}).to_string())
                }
                "next" | "prev" => {
                    let rev = cmd == "prev";
                    let stepped = if let Some(ref mut s) = session {
                        if let SessionKind::AltTab(ref mut at) = s.kind {
                            if !at.wins.is_empty() {
                                let n = at.wins.len();
                                at.sel = if rev {
                                    (at.sel + n - 1) % n
                                } else {
                                    (at.sel + 1) % n
                                };
                                if at.shown {
                                    present_alttab(
                                        at,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut tracker,
                                        &conn,
                                        popup_win,
                                        popup_gc,
                                        depth,
                                        scale,
                                        cfg.font_px,
                                        false,
                                        false,
                                    );
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if stepped {
                        Some(json!({"ok": true}).to_string())
                    } else {
                        let ok = start_alttab(
                            &mut session,
                            &mut surface,
                            &mut text_engine,
                            &mut tracker,
                            &lock_mon,
                            &conn,
                            root,
                            popup_win,
                            popup_gc,
                            depth,
                            &cfg,
                            &mut scale,
                            rev,
                            true,
                            true,
                            false,
                            None,
                            &mut metrics,
                        );
                        Some(json!({"ok": ok}).to_string())
                    }
                }
                "commit" => {
                    let chosen = session.as_ref().and_then(|s| match &s.kind {
                        SessionKind::AltTab(at) => at.wins.get(at.sel).cloned(),
                        SessionKind::TaskView(tv) => tv.grid_wins.get(tv.sel).cloned(),
                    });
                    close_session(
                        &mut session,
                        &mut drain,
                        &mut surface,
                        &mut tracker,
                        &mut cursors,
                        &conn,
                        root,
                        popup_win,
                        scale,
                    );
                    if let Some(w) = chosen {
                        tracker.activate(&conn, &w, 0);
                    }
                    Some(json!({"ok": true}).to_string())
                }
                "close" | "hide" | "cancel" => {
                    close_session(
                        &mut session,
                        &mut drain,
                        &mut surface,
                        &mut tracker,
                        &mut cursors,
                        &conn,
                        root,
                        popup_win,
                        scale,
                    );
                    metrics.cancelled += 1;
                    Some(json!({"ok": true}).to_string())
                }
                "taskview" => {
                    if session.as_ref().is_some_and(ActiveSession::is_taskview) {
                        close_session(
                            &mut session,
                            &mut drain,
                            &mut surface,
                            &mut tracker,
                            &mut cursors,
                            &conn,
                            root,
                            popup_win,
                            scale,
                        );
                        Some(json!({"ok": true, "open": false}).to_string())
                    } else {
                        if session.is_some() {
                            close_session(
                                &mut session,
                                &mut drain,
                                &mut surface,
                                &mut tracker,
                                &mut cursors,
                                &conn,
                                root,
                                popup_win,
                                scale,
                            );
                        }
                        let ok = start_taskview(
                            &mut session,
                            &mut surface,
                            &mut text_engine,
                            &mut tracker,
                            &lock_mon,
                            &conn,
                            root,
                            popup_win,
                            popup_gc,
                            depth,
                            &cfg,
                            &mut scale,
                            true,
                            &mut metrics,
                        );
                        Some(json!({"ok": ok, "open": ok}).to_string())
                    }
                }
                "desktop" => {
                    let n = tracker.desktop_count(&conn);
                    let cur = tracker.current_desktop(&conn);
                    let reply = match arg {
                        "new" => {
                            if session.as_ref().is_some_and(ActiveSession::is_taskview) {
                                close_session(
                                    &mut session,
                                    &mut drain,
                                    &mut surface,
                                    &mut tracker,
                                    &mut cursors,
                                    &conn,
                                    root,
                                    popup_win,
                                    scale,
                                );
                            }
                            let idx = tracker.add_desktop(&conn);
                            tracker.switch_desktop(&conn, idx, 0);
                            json!({"ok": true, "desktop": idx + 1, "count": n + 1})
                        }
                        "close" => {
                            if session.as_ref().is_some_and(ActiveSession::is_taskview) {
                                close_session(
                                    &mut session,
                                    &mut drain,
                                    &mut surface,
                                    &mut tracker,
                                    &mut cursors,
                                    &conn,
                                    root,
                                    popup_win,
                                    scale,
                                );
                            }
                            let ok = tracker.remove_desktop(&conn, cur, 0);
                            json!({"ok": ok, "count": if ok { n - 1 } else { n }})
                        }
                        "left" | "right" => {
                            let to = if arg == "right" {
                                cur.checked_add(1).filter(|&d| d < n)
                            } else {
                                cur.checked_sub(1)
                            };
                            if let Some(target) = to {
                                if session.as_ref().is_some_and(ActiveSession::is_taskview) {
                                    close_session(
                                        &mut session,
                                        &mut drain,
                                        &mut surface,
                                        &mut tracker,
                                        &mut cursors,
                                        &conn,
                                        root,
                                        popup_win,
                                        scale,
                                    );
                                }
                                tracker.switch_desktop(&conn, target, 0);
                                json!({"ok": true, "desktop": target + 1})
                            } else {
                                json!({"ok": false, "desktop": cur + 1})
                            }
                        }
                        _ => json!({"error": "usage: desktop new|close|left|right"}),
                    };
                    Some(reply.to_string())
                }
                "snap" => {
                    let words: Vec<&str> = arg.split_whitespace().collect();
                    let parsed = (|| -> Option<(Window, &str, SnapRect)> {
                        if words.len() < 6 {
                            return None;
                        }
                        let xid: Window = words[0].parse().ok()?;
                        let area = words[1];
                        if !SNAP_AREAS.contains(&area) {
                            return None;
                        }
                        let wa = (
                            words[2].parse().ok()?,
                            words[3].parse().ok()?,
                            words[4].parse().ok()?,
                            words[5].parse().ok()?,
                        );
                        if wa.2 <= 0 || wa.3 <= 0 {
                            return None;
                        }
                        Some((xid, area, wa))
                    })();
                    let reply = match parsed {
                        None => json!({"error": "usage: snap WINDOW AREA X Y W H"}),
                        Some((xid, area, wa)) => {
                            if !cfg.snap_assist {
                                json!({"shown": false, "why": "off"})
                            } else if lock_mon.is_locked() {
                                json!({"shown": false, "why": "locked"})
                            } else if session.is_some() {
                                json!({"shown": false, "why": "busy"})
                            } else if last_snap_placed.is_some_and(|(id, t)| {
                                id == xid && t.elapsed() < Duration::from_secs(2)
                            }) {
                                json!({"shown": false, "why": "ours"})
                            } else {
                                let others: Vec<(i32, i32, i32, i32)> = tracker
                                    .enumerate(&conn, true, popup_win)
                                    .into_iter()
                                    .filter(|w| w.xid != xid && w.mapped && !w.minimized)
                                    .map(|w| (w.geom_x, w.geom_y, w.w, w.h))
                                    .collect();
                                if let Some(free) = snap_free_area(area, wa, &others) {
                                    metrics.snap_assist += 1;
                                    let ok = start_alttab(
                                        &mut session,
                                        &mut surface,
                                        &mut text_engine,
                                        &mut tracker,
                                        &lock_mon,
                                        &conn,
                                        root,
                                        popup_win,
                                        popup_gc,
                                        depth,
                                        &cfg,
                                        &mut scale,
                                        false,
                                        true,
                                        true,
                                        false,
                                        Some(SnapInfo {
                                            snapped_xid: xid,
                                            free,
                                            tile: None,
                                        }),
                                        &mut metrics,
                                    );
                                    if ok {
                                        let count = session
                                            .as_ref()
                                            .and_then(|s| match &s.kind {
                                                SessionKind::AltTab(at) => Some(at.wins.len()),
                                                _ => None,
                                            })
                                            .unwrap_or(0);
                                        json!({"shown": true, "free": [free.0, free.1, free.2, free.3], "windows": count})
                                    } else {
                                        json!({"shown": false, "why": "alone"})
                                    }
                                } else {
                                    json!({"shown": false, "why": "taken"})
                                }
                            }
                        }
                    };
                    Some(reply.to_string())
                }
                "snap_rect" => {
                    let parsed: Option<(Window, SnapRect, Option<SnapTile>)> = (|| {
                        let words: Vec<&str> = arg.split_whitespace().collect();
                        if words.len() < 5 {
                            return None;
                        }
                        let xid: Window = words[0].parse().ok()?;
                        let free = (
                            words[1].parse().ok()?,
                            words[2].parse().ok()?,
                            words[3].parse().ok()?,
                            words[4].parse().ok()?,
                        );
                        if free.2 <= 0 || free.3 <= 0 {
                            return None;
                        }
                        let tile = if words.len() >= 11 {
                            let x0: u32 = words[5].parse().ok()?;
                            let y0: u32 = words[6].parse().ok()?;
                            let x1: u32 = words[7].parse().ok()?;
                            let y1: u32 = words[8].parse().ok()?;
                            let lcode: u32 = words[9].parse().ok()?;
                            let scode: u32 = words[10].parse().ok()?;
                            let packed = ((lcode & 0xff) << 8) | (scode & 0xff);
                            Some((x0, y0, x1, y1, packed))
                        } else {
                            None
                        };
                        Some((xid, free, tile))
                    })();
                    let reply = match parsed {
                        None => json!({"error": "usage: snap_rect WINDOW X Y W H [X0 Y0 X1 Y1 LAYOUT SLOT]"}),
                        Some((xid, free, tile)) => {
                            if !cfg.snap_assist {
                                json!({"shown": false, "why": "off"})
                            } else if lock_mon.is_locked() {
                                json!({"shown": false, "why": "locked"})
                            } else if session.is_some() {
                                json!({"shown": false, "why": "busy"})
                            } else if last_snap_placed.is_some_and(|(id, t)| {
                                id == xid && tile.is_none() && t.elapsed() < Duration::from_secs(2)
                            }) {
                                json!({"shown": false, "why": "ours"})
                            } else {
                                metrics.snap_assist += 1;
                                let ok = start_alttab(
                                    &mut session,
                                    &mut surface,
                                    &mut text_engine,
                                    &mut tracker,
                                    &lock_mon,
                                    &conn,
                                    root,
                                    popup_win,
                                    popup_gc,
                                    depth,
                                    &cfg,
                                    &mut scale,
                                    false,
                                    true,
                                    true,
                                    false,
                                    Some(SnapInfo {
                                        snapped_xid: xid,
                                        free,
                                        tile,
                                    }),
                                    &mut metrics,
                                );
                                if ok {
                                    let count = session
                                        .as_ref()
                                        .and_then(|s| match &s.kind {
                                            SessionKind::AltTab(at) => Some(at.wins.len()),
                                            _ => None,
                                        })
                                        .unwrap_or(0);
                                    json!({"shown": true, "free": [free.0, free.1, free.2, free.3], "windows": count})
                                } else {
                                    json!({"shown": false, "why": "alone"})
                                }
                            }
                        }
                    };
                    Some(reply.to_string())
                }
                "shot" | "tvshot" if !arg.is_empty() => {
                    // Flush any still-pending live thumbnails before saving PNG so screenshots are complete!
                    if let Some(ref mut s) = session {
                        match &mut s.kind {
                            SessionKind::AltTab(at) if at.shown && !at.pending_thumbs.is_empty() => {
                                let pending = std::mem::take(&mut at.pending_thumbs);
                                for xid in pending {
                                    if let Some(idx) = at.wins.iter().position(|w| w.xid == xid) {
                                        let (bw, bh) = at
                                            .layout
                                            .tiles
                                            .get(idx)
                                            .map(|t| {
                                                (
                                                    ((t.tw as f32) * scale).round().max(1.0) as u32,
                                                    ((t.th as f32) * scale).round().max(1.0) as u32,
                                                )
                                            })
                                            .unwrap_or((360, 220));
                                        tracker.capture_one_thumbnail(
                                            &conn,
                                            &at.wins[idx],
                                            bw,
                                            bh,
                                            cfg.live,
                                        );
                                    }
                                }
                                present_alttab(
                                    at,
                                    &mut surface,
                                    &mut text_engine,
                                    &mut tracker,
                                    &conn,
                                    popup_win,
                                    popup_gc,
                                    depth,
                                    scale,
                                    cfg.font_px,
                                    false,
                                    false,
                                );
                            }
                            SessionKind::TaskView(tv) if !tv.pending_thumbs.is_empty() => {
                                let pending = std::mem::take(&mut tv.pending_thumbs);
                                for xid in pending {
                                    if let Some(idx) = tv.grid_wins.iter().position(|w| w.xid == xid) {
                                        let (bw, bh) = tv
                                            .layout
                                            .tiles
                                            .get(idx)
                                            .map(|t| {
                                                (
                                                    ((t.tw as f32) * scale).round().max(1.0) as u32,
                                                    ((t.th as f32) * scale).round().max(1.0) as u32,
                                                )
                                            })
                                            .unwrap_or((640, 360));
                                        tracker.capture_one_thumbnail(
                                            &conn,
                                            &tv.grid_wins[idx],
                                            bw,
                                            bh,
                                            cfg.live,
                                        );
                                    }
                                }
                                present_taskview(
                                    tv,
                                    &mut surface,
                                    &mut text_engine,
                                    &mut tracker,
                                    &conn,
                                    popup_win,
                                    popup_gc,
                                    depth,
                                    scale,
                                    cfg.font_px,
                                    false,
                                    false,
                                    false,
                                );
                            }
                            _ => {}
                        }
                    }
                    let path = Path::new(arg);
                    if let Some(parent) = path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    match surface.save_png(path) {
                        Ok(()) => Some(json!({"ok": true}).to_string()),
                        Err(e) => Some(json!({"ok": false, "error": e}).to_string()),
                    }
                }
                "state" => {
                    let mut st = json!({
                        "open": session.as_ref().is_some_and(|s| !s.is_taskview()),
                        "shown": session.as_ref().is_some_and(|s| !s.is_taskview() && s.is_shown()),
                        "key_drain": drain.is_active(),
                        "active": tracker.active,
                        "mru": tracker.mru,
                        "shm_allocated": surface.is_allocated(),
                        "uses_shm": surface.uses_shm(),
                        "text_mode": format!("{:?}", text_engine.as_ref().map(|e| e.mode())),
                        "font_path": text_engine.as_ref().map(|e| e.primary_font_path().to_string_lossy().into_owned()),
                    });
                    let mut tv_obj = json!({
                        "open": false,
                        "count": tracker.desktop_count(&conn),
                        "current": tracker.current_desktop(&conn),
                        "mode": theme::current_theme().mode(ThemeTarget::Shell).as_str(),
                    });
                    if let Some(ref s) = session {
                        let spx = |v: i32| ((v as f32) * scale).round() as i32;
                        match &s.kind {
                            SessionKind::AltTab(at) => {
                                st["sel"] = json!(at.sel);
                                st["sticky"] = json!(at.sticky);
                                st["grabbed"] = json!(s.grab.is_held());
                                st["thumb_h"] = json!(spx(at.layout.thumb_h));
                                st["panel"] = json!([
                                    at.origin_x,
                                    at.origin_y,
                                    surface.width(),
                                    surface.height()
                                ]);
                                st["hover"] = json!([
                                    at.hover.map(|i| i as i64).unwrap_or(-1),
                                    at.hover_close
                                ]);
                                st["wins"] = json!(at
                                    .wins
                                    .iter()
                                    .map(|w| json!({"xid": w.xid, "title": w.title, "minimized": w.minimized}))
                                    .collect::<Vec<_>>());
                                st["tiles"] = json!(at
                                    .layout
                                    .tiles
                                    .iter()
                                    .map(|t| {
                                        let c = t.close_rect();
                                        json!({
                                            "box": [at.origin_x + spx(t.x), at.origin_y + spx(t.y), spx(t.w), spx(t.h)],
                                            "row": t.row,
                                            "close": [at.origin_x + spx(c.0), at.origin_y + spx(c.1), spx(c.2), spx(c.3)],
                                        })
                                    })
                                    .collect::<Vec<_>>());
                            }
                            SessionKind::TaskView(tv) => {
                                let (ox, oy) = (tv.area.0, tv.area.1);
                                tv_obj = json!({
                                    "open": true,
                                    "count": tv.desk_count,
                                    "current": tv.cur_desk,
                                    "labels": tv.desk_labels,
                                    "preview": tv.preview_desk,
                                    "focus": match tv.focus { TvFocus::Grid => "grid", TvFocus::Strip => "strip" },
                                    "sel": tv.sel,
                                    "dsel": tv.dsel,
                                    "mode": tv.mode.as_str(),
                                    "grabbed": s.grab.is_held(),
                                    "area": [tv.area.0, tv.area.1, tv.area.2, tv.area.3],
                                    "strip_h": spx(tv.layout.strip_h),
                                    "new": [ox + spx(tv.layout.new_box.0), oy + spx(tv.layout.new_box.1), spx(tv.layout.new_box.2), spx(tv.layout.new_box.3)],
                                    "desks": tv.layout.desk_tiles.iter().map(|d| {
                                        let c = d.close_rect();
                                        json!({
                                            "box": [ox + spx(d.x), oy + spx(d.y), spx(d.w), spx(d.h)],
                                            "close": [ox + spx(c.0), oy + spx(c.1), spx(c.2), spx(c.3)],
                                        })
                                    }).collect::<Vec<_>>(),
                                    "tiles": tv.grid_wins.iter().zip(tv.layout.tiles.iter()).map(|(w, t)| {
                                        let c = t.close_rect();
                                        json!({
                                            "xid": w.xid,
                                            "title": w.title,
                                            "desktop": w.desktop,
                                            "box": [ox + spx(t.x), oy + spx(t.y), spx(t.w), spx(t.h)],
                                            "close": [ox + spx(c.0), oy + spx(c.1), spx(c.2), spx(c.3)],
                                        })
                                    }).collect::<Vec<_>>(),
                                });
                            }
                        }
                    }
                    st["tv"] = tv_obj;
                    Some(st.to_string())
                }
                "status" => {
                    let st = build_status_json(
                        &cfg,
                        scale,
                        &passive_grabs,
                        &session,
                        &tracker,
                        &lock_mon,
                        &conn,
                        &surface,
                        &metrics,
                    );
                    Some(st.to_string())
                }
                _ => {
                    let raw_snap = raw_cfg.clone();
                    let status_snap = build_status_json(
                        &cfg,
                        scale,
                        &passive_grabs,
                        &session,
                        &tracker,
                        &lock_mon,
                        &conn,
                        &surface,
                        &metrics,
                    )
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                    let mut applied = Vec::new();
                    let reply = cli::serve_hook(
                        line,
                        &table,
                        || raw_snap.clone(),
                        |k, v| {
                            let mut delta = Map::new();
                            delta.insert(k.to_string(), v.clone());
                            config::merge_write(&cfg_path, &delta, &[], true)
                                .map_err(|e| format!("write failed: {e}"))?;
                            applied.push((k.to_string(), v));
                            Ok(())
                        },
                        || status_snap.clone(),
                    );
                    if !applied.is_empty() {
                        for (k, v) in applied {
                            raw_cfg.insert(k, v);
                        }
                        cfg = Cfg::from_map(&table, &raw_cfg);
                        scale = detect_scale(&cfg);
                    }
                    reply.or_else(|| Some(json!({"error": "unknown command"}).to_string()))
                }
            }
            });
        }

        if is_oneshot && session.is_none() {
            quit = true;
        }
    }

    // Clean teardown: drop active session (releases RAII grab!), release SHM & Xcursors, ungrab passive keys
    close_session(
        &mut session,
        &mut drain,
        &mut surface,
        &mut tracker,
        &mut cursors,
        &conn,
        root,
        popup_win,
        scale,
    );
    if !is_oneshot {
        remove_taskview_state();
        passive_grabs.ungrab_all(&conn, root);
    }
    cursors.release(&conn);
    let _ = conn.destroy_window(popup_win);
    let _ = conn.free_gc(popup_gc);
    let _ = conn.sync();
    drop(server);
    0
}

#[allow(clippy::too_many_arguments)]
fn build_status_json(
    cfg: &Cfg,
    scale: f32,
    pg: &PassiveGrabs,
    session: &Option<ActiveSession<'_>>,
    tracker: &WindowTracker,
    lock_mon: &LockMonitor,
    conn: &RustConnection,
    surface: &ShmSurface,
    metrics: &Metrics,
) -> Value {
    let lw_locked = lock_mon.is_locked();
    let mut tv = Map::new();
    tv.insert("grab".into(), json!(pg.taskview_ok));
    tv.insert(
        "open".into(),
        json!(session.as_ref().is_some_and(ActiveSession::is_taskview)),
    );
    tv.insert("desktops".into(), json!(tracker.desktop_count(conn)));
    tv.insert(
        "current_desktop".into(),
        json!(tracker.current_desktop(conn) + 1),
    );
    tv.insert(
        "stats".into(),
        json!({"opens": metrics.tv_opens, "switched": metrics.tv_switched}),
    );
    for (k, v) in theme::status_fields(ThemeTarget::Shell) {
        tv.insert(k, v);
    }

    json!({
        "pid": std::process::id(),
        "display": display_name(),
        "grab": pg.alt_ok,
        "grab_retry": {
            "tries": pg.retry_tries,
            "next_ms": pg.retry_next_ms,
        },
        "sticky_grab": pg.sticky_ok,
        "raw_input": {"on": metrics.raw_input, "presses": metrics.raw_presses},
        "open": session.as_ref().is_some_and(|s| !s.is_taskview()),
        "shown": session.as_ref().is_some_and(|s| !s.is_taskview() && s.is_shown()),
        "keyboard_grabbed": session.as_ref().is_some_and(|s| s.grab.is_held()),
        "live_thumbnails": cfg.live && tracker.composite_ok,
        "scale": scale,
        "shm_allocated": surface.is_allocated(),
        "uses_shm": surface.uses_shm(),
        "redirected_now": tracker.redirected.len(),
        "cached_pictures": tracker.thumbs.len(),
        "last": {
            "work_ms": metrics.last_work_ms,
            "press_to_panel_ms": metrics.last_press_to_panel_ms,
            "captures": tracker.captures_session,
            "capture_ms_total": round2(tracker.capture_ms_session),
        },
        "stats": {
            "opens": metrics.opens,
            "quick_taps": metrics.quick_taps,
            "shown": metrics.shown,
            "cancelled": metrics.cancelled,
            "snapshots": metrics.snapshots,
            "snap_assist": metrics.snap_assist,
            "snap_assist_placed": metrics.snap_assist_placed,
        },
        "theme": "dark",
        "theme_note": "always dark (the classic look)",
        "lockwatch": {
            "locked": lw_locked,
        },
        "taskview": Value::Object(tv),
        "config": cfg.to_json(),
    })
}

fn send_cli_cmd(sp: &Path, cmd: &str) -> i32 {
    match ipc::ask(sp, cmd, Duration::from_secs(2)) {
        AskResult::Reply(s) => {
            println!("{s}");
            0
        }
        _ => {
            eprintln!("{APP}: not running");
            1
        }
    }
}

/// Parse `--standalone` combined with `--taskview` / `--show` / `--sticky` (in any order).
/// Returns:
/// - `None` if `--standalone` is absent OR if `--standalone` is the sole argument (preserving
///   legacy standalone daemon mode).
/// - `Some(Ok(OneShotKind))` for valid one-shot standalone invocations.
/// - `Some(Err(arg))` if an unknown flag was combined with `--standalone`.
fn parse_standalone_oneshot(args: &[String]) -> Option<Result<OneShotKind, String>> {
    if !args.iter().any(|a| a == "--standalone") || args.len() == 1 {
        return None;
    }
    let mut want_tv = false;
    let mut want_show = false;
    for a in args {
        match a.as_str() {
            "--standalone" => {}
            "--taskview" => want_tv = true,
            "--show" | "--sticky" => want_show = true,
            other => return Some(Err(other.to_string())),
        }
    }
    if want_tv {
        Some(Ok(OneShotKind::TaskView))
    } else if want_show {
        Some(Ok(OneShotKind::ShowSticky))
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AltTabCliAction {
    StandaloneOneShot(OneShotKind),
    Daemon,
    StandaloneDaemon,
    Start,
    Restart,
    Help,
    Quit,
    Reload,
    Show,
    Next,
    Prev,
    Sticky,
    TaskView,
    Desktop(String),
    Hook,
    Unknown(String),
}

pub fn parse_cli_action(args: &[String]) -> AltTabCliAction {
    if let Some(oneshot) = parse_standalone_oneshot(args) {
        return match oneshot {
            Ok(kind) => AltTabCliAction::StandaloneOneShot(kind),
            Err(other) => AltTabCliAction::Unknown(other),
        };
    }
    match args.first().map(String::as_str) {
        None | Some("--daemon") => AltTabCliAction::Daemon,
        Some("--standalone") => AltTabCliAction::StandaloneDaemon,
        Some("--start") => AltTabCliAction::Start,
        Some("--restart") => AltTabCliAction::Restart,
        Some("--help" | "-h") => AltTabCliAction::Help,
        Some("--quit") => AltTabCliAction::Quit,
        Some("--reload") => AltTabCliAction::Reload,
        Some("--show") => AltTabCliAction::Show,
        Some("--next") => AltTabCliAction::Next,
        Some("--prev") => AltTabCliAction::Prev,
        Some("--sticky") => AltTabCliAction::Sticky,
        Some("--taskview") => AltTabCliAction::TaskView,
        Some("--desktop") => AltTabCliAction::Desktop(args.get(1).cloned().unwrap_or_default()),
        Some(a) if cli::HOOKS.contains(&a) => AltTabCliAction::Hook,
        Some(other) => AltTabCliAction::Unknown(other.to_string()),
    }
}

fn spawn_detached_daemon() -> bool {
    let mut cmd = paths::self_command(APP);
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    paths::spawn_reaped(&mut cmd).is_ok()
}

fn cmd_start(sp: &Path) -> i32 {
    if matches!(
        ipc::ask(sp, "ping", Duration::from_millis(250)),
        AskResult::Reply(_)
    ) {
        println!("{APP}: already running");
        return 0;
    }
    if (nfua_common_rs::agent_gate::current_env_is_agent()
        || !nfua_common_rs::agent_gate::agent_env_keys().is_empty())
        && env::var("NFUA_ALTTAB_SOCK")
            .map(|v| v.is_empty())
            .unwrap_or(true)
    {
        eprintln!("{APP}: --start refused inside an automation session without $NFUA_ALTTAB_SOCK");
        return 1;
    }
    if !spawn_detached_daemon() {
        eprintln!("{APP}: start failed");
        return 1;
    }
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if matches!(
            ipc::ask(sp, "ping", Duration::from_millis(200)),
            AskResult::Reply(_)
        ) {
            println!("{APP}: started");
            return 0;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    eprintln!("{APP}: start timed out");
    1
}

fn cmd_restart(sp: &Path) -> i32 {
    if (nfua_common_rs::agent_gate::current_env_is_agent()
        || !nfua_common_rs::agent_gate::agent_env_keys().is_empty())
        && env::var("NFUA_ALTTAB_SOCK")
            .map(|v| v.is_empty())
            .unwrap_or(true)
    {
        eprintln!("{APP}: --restart refused inside an automation session without $NFUA_ALTTAB_SOCK");
        return 1;
    }
    let _ = ipc::ask(sp, "quit", Duration::from_secs(2));
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if matches!(
            ipc::ask(sp, "ping", Duration::from_millis(150)),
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
            ipc::ask(sp, "ping", Duration::from_millis(200)),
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
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    let table = key_table();
    let cfg_p = config_path();
    let sp = sock_path();

    let rc = match parse_cli_action(&args) {
        AltTabCliAction::StandaloneOneShot(kind) => run_daemon(RunMode::StandaloneOneShot(kind)),
        AltTabCliAction::Daemon => run_daemon(RunMode::Daemon),
        AltTabCliAction::StandaloneDaemon => run_daemon(RunMode::StandaloneDaemon),
        AltTabCliAction::Start => cmd_start(&sp),
        AltTabCliAction::Restart => cmd_restart(&sp),
        AltTabCliAction::Help => {
            println!("{HELP}");
            0
        }
        AltTabCliAction::Quit => {
            match ipc::ask(&sp, "quit", Duration::from_secs(2)) {
                AskResult::Reply(_) => println!("stopped"),
                _ => println!("was not running"),
            }
            0
        }
        AltTabCliAction::Reload => send_cli_cmd(&sp, "reload"),
        AltTabCliAction::Show => send_cli_cmd(&sp, "show"),
        AltTabCliAction::Next => send_cli_cmd(&sp, "next"),
        AltTabCliAction::Prev => send_cli_cmd(&sp, "prev"),
        AltTabCliAction::Sticky => send_cli_cmd(&sp, "sticky"),
        AltTabCliAction::TaskView => send_cli_cmd(&sp, "taskview"),
        AltTabCliAction::Desktop(sub) => {
            match ipc::ask(&sp, &format!("desktop {sub}"), Duration::from_secs(2)) {
                AskResult::Reply(s) => {
                    println!("{s}");
                    serde_json::from_str::<Value>(&s)
                        .ok()
                        .and_then(|v| v.get("ok").and_then(Value::as_bool))
                        .map(|ok| if ok { 0 } else { 1 })
                        .unwrap_or(1)
                }
                _ => {
                    println!("not running");
                    1
                }
            }
        }
        AltTabCliAction::Hook => {
            let mut stdout = io::stdout();
            let mut stderr = io::stderr();
            cli::run_hooks(
                &args,
                APP,
                &table,
                Some(&sp),
                &cfg_p,
                true,
                || {
                    let mut m = Map::new();
                    m.insert("display".into(), json!(display_name()));
                    m.insert("grab".into(), json!(false));
                    m.insert("theme".into(), json!("dark"));
                    m
                },
                || ipc::lock_pid_at(&lock_path()),
                &mut stdout,
                &mut stderr,
            )
            .unwrap_or(2)
        }
        AltTabCliAction::Unknown(other) => {
            eprintln!("{APP}: unknown argument {other} (see --help)");
            2
        }
    };
    std::process::exit(rc);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Core keymap `us,ua` (8 columns: G1L1 G1L2 G2L1 G2L2 G1L3 G1L4 G2L3 G2L4), keycodes 8..:
    /// 10 = `1 ! 1 !`, 38 = `a A ф Ф`, 42 = `g G п П` + AltGr `ґ Ґ` in group 2, 23 = Tab,
    /// 50 = `ы` / `э` legacy keysyms (must never type), 65 = space.
    fn us_ua_keymap() -> CoreKeymap {
        let per = 8usize;
        let mut syms = vec![0u32; per * 70];
        let mut set = |kc: usize, cols: &[u32]| {
            let base = (kc - 8) * per;
            syms[base..base + cols.len()].copy_from_slice(cols);
        };
        set(10, &[0x31, 0x21, 0x31, 0x21]);
        set(38, &[0x61, 0x41, 0x06c6, 0x06e6]);
        set(42, &[0x67, 0x47, 0x06d0, 0x06f0, 0, 0, 0x06ad, 0x06bd]);
        set(23, &[0xff09, 0xfe20]);
        set(50, &[0x06d9, 0x06f9, 0x06dc, 0x06fc]);
        set(65, &[0x20, 0x20]);
        CoreKeymap::from_parts(8, per, syms)
    }

    #[test]
    fn task_view_rename_types_the_active_layout_with_altgr_and_caps() {
        const SHIFT: u16 = 1;
        const LOCK: u16 = 2;
        const MOD5: u16 = 0x80;
        const G2: u16 = 1 << 13;
        let map = us_ua_keymap();
        let d = |kc, st| decode_tv_char(&map, MOD5, kc, st);
        assert_eq!(d(38, 0), Some('a'));
        assert_eq!(d(38, SHIFT), Some('A'));
        // Ukrainian group (bits 13-14, only reported to an XKB-aware client).
        assert_eq!(d(38, G2), Some('ф'));
        assert_eq!(d(38, G2 | SHIFT), Some('Ф'));
        assert_eq!(d(38, G2 | LOCK), Some('Ф'));
        assert_eq!(d(38, G2 | LOCK | SHIFT), Some('ф'));
        assert_eq!(d(42, G2), Some('п'));
        // AltGr + г → ґ, Shift + AltGr + г → Ґ (the old decoder ignored AltGr).
        assert_eq!(d(42, G2 | MOD5), Some('ґ'));
        assert_eq!(d(42, G2 | MOD5 | SHIFT), Some('Ґ'));
        // Caps Lock leaves digits / punctuation alone.
        assert_eq!(d(10, LOCK), Some('1'));
        assert_eq!(d(10, SHIFT), Some('!'));
        assert_eq!(d(65, 0), Some(' '));
    }

    #[test]
    fn task_view_rename_ignores_function_keys_unknown_codes_and_non_ukrainian_letters() {
        let map = us_ua_keymap();
        assert_eq!(decode_tv_char(&map, 0x80, 23, 0), None, "Tab");
        assert_eq!(decode_tv_char(&map, 0x80, 23, 1), None, "ISO_Left_Tab");
        assert_eq!(decode_tv_char(&map, 0x80, 0, 0), None, "below min keycode");
        assert_eq!(decode_tv_char(&map, 0x80, 255, 0), None, "past the table");
        assert_eq!(decode_tv_char(&map, 0x80, 69, 0), None, "unmapped key");
        // Legacy Cyrillic keysyms outside the Ukrainian alphabet never type.
        assert_eq!(decode_tv_char(&map, 0x80, 50, 0), None);
        assert_eq!(decode_tv_char(&map, 0x80, 50, 1), None);
        assert_eq!(decode_tv_char(&map, 0x80, 50, 1 << 13), None);
        // An empty keymap (server refused GetKeyboardMapping) types nothing and never panics.
        let empty = CoreKeymap::default();
        assert_eq!(decode_tv_char(&empty, 0, 38, 0), None);
    }

    #[test]
    fn hot_close_glyph_stays_readable_on_red_in_every_palette() {
        fn lum((r, g, b): (u8, u8, u8)) -> f64 {
            let ch = |c: u8| {
                let c = f64::from(c) / 255.0;
                if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
        }
        fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
            let (x, y) = (lum(a), lum(b));
            (x.max(y) + 0.05) / (x.min(y) + 0.05)
        }
        for pal in [&crate::layout::ALT_TAB_DARK, &crate::layout::TASKVIEW_DARK, &crate::layout::TASKVIEW_LIGHT] {
            assert!(contrast(pal.close_x_hot, pal.close_hot) >= 4.5);
            assert!(contrast(pal.close_x_hot, pal.close_hot) >= contrast(pal.close_x, pal.close_hot) - 0.01);
            assert!(contrast(pal.text, pal.bg) >= 7.0);
            assert!(contrast(pal.dim, pal.bg) >= 4.5);
        }
    }

    #[test]
    fn closing_a_focused_popup_hands_focus_back_to_the_previous_window() {
        let (root, pwin, prev) = (0x100, 0x2000001, 0x400012);
        // QA repro: Task View / sticky Alt+Tab took focus; Esc left the desktop unfocused.
        assert!(should_restore_focus(prev, pwin, pwin, root));
        // An activation already moved focus elsewhere: leave it alone.
        assert!(!should_restore_focus(prev, 0x600012, pwin, root));
        // Nothing real to go back to.
        for bad in [0, 1, root, pwin] {
            assert!(!should_restore_focus(bad, pwin, pwin, root), "prev={bad:#x}");
        }
    }

    #[test]
    fn hover_follows_the_card_that_slides_under_the_pointer_after_a_close() {
        let sizes = [(1200, 800), (400, 300), (1200, 800)];
        let layout = compute_layout(&sizes, 1920, 1080, 180);
        let now = Instant::now();
        let mut at = AltTabState {
            wins: Vec::new(),
            layout,
            workarea: (0, 0, 3840, 2160),
            sel: 0,
            sticky: false,
            shown: true,
            hover: Some(1),
            hover_close: true,
            pressed: None,
            origin_x: 500,
            origin_y: 700,
            opened_at: now,
            show_at: now,
            snap: None,
            pending_thumbs: Vec::new(),
        };
        let scale = 2.0;
        // Pointer (root coords) over the middle of tile 0's picture, not on its close button.
        let t0 = at.layout.tiles[0].clone();
        let rx = at.origin_x + (t0.tx + t0.tw / 2) * 2;
        let ry = at.origin_y + (t0.ty + t0.th / 2) * 2;
        assert!(alttab_rehover(&mut at, rx, ry, scale));
        assert_eq!((at.hover, at.hover_close), (Some(0), false));
        // Same position again: no change reported.
        assert!(!alttab_rehover(&mut at, rx, ry, scale));
        // The popup re-centred (origin moved): window-relative coords would be stale, root
        // coords minus the new origin are not. Pointer now outside every card.
        at.origin_x += 4000;
        assert!(alttab_rehover(&mut at, rx, ry, scale));
        assert_eq!((at.hover, at.hover_close), (None, false));
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn test_parse_standalone_oneshot_variants() {
        assert_eq!(parse_standalone_oneshot(&s(&[])), None);
        assert_eq!(parse_standalone_oneshot(&s(&["--standalone"])), None);
        assert_eq!(parse_standalone_oneshot(&s(&["--taskview"])), None);
        assert_eq!(
            parse_standalone_oneshot(&s(&["--standalone", "--taskview"])),
            Some(Ok(OneShotKind::TaskView))
        );
        assert_eq!(
            parse_standalone_oneshot(&s(&["--taskview", "--standalone"])),
            Some(Ok(OneShotKind::TaskView))
        );
        assert_eq!(
            parse_standalone_oneshot(&s(&["--standalone", "--show"])),
            Some(Ok(OneShotKind::ShowSticky))
        );
        assert_eq!(
            parse_standalone_oneshot(&s(&["--standalone", "--sticky"])),
            Some(Ok(OneShotKind::ShowSticky))
        );
        assert_eq!(
            parse_standalone_oneshot(&s(&["--sticky", "--standalone"])),
            Some(Ok(OneShotKind::ShowSticky))
        );
        assert_eq!(
            parse_standalone_oneshot(&s(&["--standalone", "--unknown"])),
            Some(Err("--unknown".to_string()))
        );
    }

    #[test]
    fn test_taskview_window_context_menu_builder() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_loc = i18n::active_locale();
        i18n::set_active_locale("en").unwrap();

        let win = WinInfo {
            xid: 100,
            frame: 101,
            title: "Editor".into(),
            wm_class: "editor".into(),
            wm_instance: "editor".into(),
            app_hint: "".into(),
            desktop: 0,
            minimized: false,
            fullscreen: false,
            bypass: false,
            mapped: true,
            w: 800,
            h: 600,
            geom_x: 0,
            geom_y: 0,
        };
        let labels = vec!["Desktop 1".to_string(), "Work".to_string()];
        let menu = build_tv_window_menu(&win, &labels);
        let ids: Vec<&str> = menu
            .iter()
            .filter_map(|m| match m {
                MenuItem::Action { id, .. } => Some(id.as_str()),
                MenuItem::Submenu { label, .. } => Some(label.as_str()),
                MenuItem::Separator => None,
            })
            .collect();
        assert_eq!(
            ids,
            vec!["snap:left", "snap:right", "Move to", "all_desktops", "close"]
        );
        // Verify Move to submenu contains Desktop 1 (disabled), Work (enabled), and New desktop
        let Some(MenuItem::Submenu { items: sub, .. }) = menu.get(2) else {
            panic!("expected Move to submenu");
        };
        let sub_ids: Vec<(&str, bool)> = sub
            .iter()
            .filter_map(|m| match m {
                MenuItem::Action { id, enabled, .. } => Some((id.as_str(), *enabled)),
                _ => None,
            })
            .collect();
        assert_eq!(
            sub_ids,
            vec![("move:0", false), ("move:1", true), ("move:new", true)]
        );

        // Verify ALL_DESKTOPS sets Check mark
        let mut sticky_win = win.clone();
        sticky_win.desktop = ALL_DESKTOPS;
        let menu2 = build_tv_window_menu(&sticky_win, &labels);
        let all_mark = menu2
            .iter()
            .find_map(|m| match m {
                MenuItem::Action { id, mark, .. } if id == "all_desktops" => Some(mark.clone()),
                _ => None,
            })
            .expect("all_desktops item");
        assert_eq!(all_mark, MenuMark::Check);

        // Verify Ukrainian translations for menu labels while preserving IDs
        i18n::set_active_locale("uk").unwrap();
        let uk_menu = build_tv_window_menu(&win, &labels);
        let uk_labels: Vec<&str> = uk_menu
            .iter()
            .filter_map(|m| match m {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => {
                    Some(label.as_str())
                }
                MenuItem::Separator => None,
            })
            .collect();
        assert_eq!(
            uk_labels,
            vec![
                "Прикріпити ліворуч",
                "Прикріпити праворуч",
                "Перемістити в",
                "Показувати на всіх стільницях",
                "Закрити",
            ]
        );
        let uk_desk_menu = build_tv_desktop_menu(2);
        let uk_desk_labels: Vec<&str> = uk_desk_menu
            .iter()
            .filter_map(|m| match m {
                MenuItem::Action { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(uk_desk_labels, vec!["Перейменувати", "Закрити"]);

        let _ = i18n::set_active_locale(&prev_loc);
    }

    #[test]
    fn test_desktop_names_ewmh_encoding_and_drag_target_resolution() {
        let encoded = windows::encode_desktop_names(&[
            "Desktop 1".into(),
            "Робота".into(),
            "Media".into(),
        ]);
        assert_eq!(encoded, b"Desktop 1\0\xD0\xA0\xD0\xBE\xD0\xB1\xD0\xBE\xD1\x82\xD0\xB0\0Media\0");

        let lay = compute_taskview_layout(&[(1200, 800)], 1920, 1040, 1920, 1080, 2, 72);
        // Pointer over "+ New desktop"
        assert_eq!(
            resolve_tv_drag_target(&lay, lay.new_box.0 + 10, lay.new_box.1 + 10),
            Some(TvDragTarget::NewDesktop)
        );
        // Pointer over Desktop 2 thumbnail
        let d1 = &lay.desk_tiles[1];
        assert_eq!(
            resolve_tv_drag_target(&lay, d1.x + 20, d1.y + 20),
            Some(TvDragTarget::Desktop(1))
        );
        // Pointer in open grid area -> None
        assert_eq!(resolve_tv_drag_target(&lay, 960, lay.strip_h + 200), None);
    }

    #[test]
    fn test_cli_start_and_restart_parsing() {
        assert_eq!(parse_cli_action(&s(&["--start"])), AltTabCliAction::Start);
        assert_eq!(
            parse_cli_action(&s(&["--restart"])),
            AltTabCliAction::Restart
        );
        assert_eq!(
            parse_cli_action(&s(&["--taskview"])),
            AltTabCliAction::TaskView
        );
        assert_eq!(
            parse_cli_action(&s(&["--standalone", "--taskview"])),
            AltTabCliAction::StandaloneOneShot(OneShotKind::TaskView)
        );
    }
}
