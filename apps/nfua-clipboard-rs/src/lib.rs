//! `nfua-clipboard-rs`: 1:1 Drop-in Rust XFixes Clipboard History Manager & Searchable Flyout.
//!
//! - Zero-polling X11 `XFixesSelectSelectionInput` clipboard monitor + clipboard survival
//!   (reclaims `CLIPBOARD` with the newest non-secret item when the original owner exits: text +
//!   HTML, pictures up to 64 MB and file lists, byte for byte, with `INCR` in both directions).
//! - 100% disk-format compatible with `nfua-clipboard/store.py` (`~/.local/share/nfua/clipboard/`
//!   `index.json`, `.bak`, `data/<id>/f<n>`, `data/<id>/thumb.png`, restorable `cleared/`).
//! - 1:1 `popup.py` Dark/Light geometry (`360x520` max logical px, dynamic height, rounded cards,
//!   keyboard focus ring, image thumbnails, file lists, pin/more/search glyphs, `1..9` quick-paste
//!   hints, thin/wide draggable scrollbar, live Latin + Ukrainian Cyrillic filter).
//! - Zero-flicker MIT-SHM (`BackPixmap::NONE` + `ShmSurface::present`), immediate SHM & cache
//!   release + `malloc_trim(0)` on hide (`< 6 MB` RSS when hidden).
//! - Shared `nfua_common_rs` toolkit: `window_geom`, `xcursor`, `wheel`, `dialogs`,
//!   `context_menu`, `x11` RAII `KeyboardGrabGuard` + `PointerGrabGuard`, fail-closed `lockwatch`.

mod capture;
mod emoji;
mod emoji_data;
mod hidpi;
mod placement;
mod render;
mod selection;
mod store;
mod tray;
mod worker;

use std::env;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::xkb;
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, create_popup_window, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN,
    XK_END, XK_ESCAPE, XK_HOME, XK_RETURN, XK_SPACE, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, WindowGeomStore};
use nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xfixes::{self, SelectionEventMask};
use x11rb::protocol::xinput::{self, XIEventMask};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ClipOrdering, ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask,
    Rectangle, StackMode, Window,
};
use x11rb::protocol::xtest;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::emoji::{render_emoji_picker, EmojiHit, EmojiPickerState, EMOJI_H, EMOJI_W};
use crate::placement::{
    compute_flyout_pos, effective_workarea, keep_inside_workarea, save_flyout_geom,
};
use crate::render::{
    render_popup, sc, FilterEditState, FilterTab, HitTarget, PopupLayout, RenderState, ThumbCache,
    DRAG_START, HEAD_H, POPUP_W,
};
use crate::selection::Selection;
use crate::store::{ClipStore, ItemKind};
use crate::tray::{ClipboardBusSnapshot, ClipboardTray, TrayAction};

const APP: &str = "nfua-clipboard";
const ID: &str = "clipboard";

const XK_BACKSPACE: u32 = 0xff08;
const XK_TAB: u32 = 0xff09;
const XK_LEFT: u32 = 0xff51;
const XK_RIGHT: u32 = 0xff53;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_MENU: u32 = 0xff67;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F1: u32 = 0xffbe;
const XK_F10: u32 = 0xffc7;
const XK_INSERT: u32 = 0xff63;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_SHIFT_L: u32 = 0xffe1;
const XK_SHIFT_R: u32 = 0xffe2;
const XK_ALT_L: u32 = 0xffe9;
const XK_ALT_R: u32 = 0xffea;
const XK_SUPER_L: u32 = 0xffeb;
const XK_SUPER_R: u32 = 0xffec;
const XK_ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const XK_A: u32 = 0x0061;
const XK_C: u32 = 0x0063;
const XK_T: u32 = 0x0074;
const XK_V: u32 = 0x0076;
const XK_X: u32 = 0x0078;

const RELEASE_BEFORE_PASTE: &[u32] = &[
    XK_SUPER_L,
    XK_SUPER_R,
    XK_ALT_L,
    XK_ALT_R,
    XK_ISO_LEVEL3_SHIFT,
    XK_SHIFT_L,
    XK_SHIFT_R,
    XK_RETURN,
    XK_KP_ENTER,
    XK_V,
    XK_INSERT,
];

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

fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_CLIPBOARD_SERVER") {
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
    if let Ok(s) = env::var("NFUA_CLIPBOARD_CONFIG") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
        .join("clipboard.json")
}

fn data_dir() -> PathBuf {
    paths::app_dir(XdgKind::Data, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join(ID))
}

const DEFAULT_EXCLUDED_APPS: &[&str] = &[
    "keepassxc",
    "bitwarden",
    "1password",
    "enpass",
    "seahorse",
    "gnupg",
];

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "history_size",
        KeySpec::int(25, 1, 500, "unpinned items kept"),
    );
    t.insert(
        "pinned_limit",
        KeySpec::int(100, 1, 500, "most items that can be pinned"),
    );
    t.insert(
        "size_budget_mb",
        KeySpec::int(256, 16, 4096, "disk budget of all unpinned items, in MB"),
    );
    t.insert(
        "persistence",
        KeySpec::bool(true, "keep unpinned history across daemon restarts"),
    );
    t.insert(
        "excluded_apps",
        KeySpec::Names {
            default: DEFAULT_EXCLUDED_APPS.iter().map(|s| (*s).into()).collect(),
            most: 64,
            max_len: 128,
            help: "window classes whose copies are not recorded".into(),
        },
    );
    t.insert(
        "position",
        KeySpec::word(
            "tray",
            &["tray", "screen", "window", "mouse"],
            "where the flyout opens",
        ),
    );
    t.insert(
        "emoji_position",
        KeySpec::word(
            "mouse",
            &["tray", "screen", "window", "mouse"],
            "where the emoji and symbol picker opens",
        ),
    );
    t
}

fn rss_kb() -> u64 {
    let Ok(txt) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(val) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
                return val;
            }
        }
    }
    0
}

// ---------------------------------------------------------------------------
// X11 atoms for window lookups
// ---------------------------------------------------------------------------

struct ExtraAtoms {
    net_active_window: Atom,
    net_wm_window_type: Atom,
    net_wm_window_type_desktop: Atom,
}

impl ExtraAtoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("{e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("{e}"))
        };
        Ok(Self {
            net_active_window: intern(b"_NET_ACTIVE_WINDOW")?,
            net_wm_window_type: intern(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_desktop: intern(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
        })
    }
}

fn active_window(conn: &RustConnection, root: Window, active_atom: Atom) -> Window {
    conn.get_property(false, root, active_atom, AtomEnum::ANY, 0, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .unwrap_or(0)
}

fn any_release_key_held(conn: &RustConnection, phys: &PhysicalKeys) -> bool {
    let Ok(Ok(km)) = conn.query_keymap().map(|c| c.reply()) else {
        return false;
    };
    for &ks in RELEASE_BEFORE_PASTE {
        if let Some(kc) = phys.code_for_keysym(ks) {
            let byte = km.keys[(kc / 8) as usize];
            if (byte & (1 << (kc % 8))) != 0 {
                return true;
            }
        }
    }
    false
}

/// Convert an X11 KeyPress `(keycode, state)` to a printable Unicode character through the
/// shared `nfua_common_rs::xkb` rules (active XKB group, AltGr levels 3/4, Caps Lock on letters
/// only, Latin / Unicode / Ukrainian Cyrillic keysyms). The key's row is read fresh on every
/// press so a live layout change is picked up without caching a stale keymap.
fn decode_keysym_char(conn: &RustConnection, kc: u8, state: KeyButMask, level3_mask: u16) -> Option<char> {
    if kc < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(kc, 1).ok()?.reply().ok()?;
    decode_key_row(kc, rep.keysyms_per_keycode as usize, rep.keysyms, u16::from(state), level3_mask)
}

/// Pure part of [`decode_keysym_char`]: one keycode's keysym row → printable char.
fn decode_key_row(kc: u8, per: usize, row: Vec<u32>, state: u16, level3_mask: u16) -> Option<char> {
    let map = xkb::CoreKeymap::from_parts(kc, per, row);
    if map.is_empty() {
        return None;
    }
    xkb::keysym_to_char(map.lookup_with_level3(kc, state, level3_mask)).filter(|c| !c.is_control())
}

// ---------------------------------------------------------------------------
// RAII Flyout Grabs (Keyboard + Pointer — compile-time leak-proof!)
// ---------------------------------------------------------------------------

struct FlyoutGrabs<'a> {
    kbd: Option<KeyboardGrabGuard<'a, RustConnection>>,
    ptr: Option<PointerGrabGuard<'a, RustConnection>>,
}

impl<'a> FlyoutGrabs<'a> {
    fn ptr_mask() -> EventMask {
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION
    }

    fn acquire(conn: &'a RustConnection, win: Window) -> Self {
        let mut kbd = None;
        // Retry briefly if hotkey daemon still holds keyboard grab while shortcut releases
        for attempt in 0..8 {
            if let Ok(Some(g)) = KeyboardGrabGuard::acquire(conn, win, true) {
                kbd = Some(g);
                break;
            }
            if attempt < 7 {
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        let mut ptr = None;
        let ptr_mask = Self::ptr_mask();
        // Retry briefly if another client or window manager still holds a transient pointer grab
        for attempt in 0..8 {
            if let Ok(Some(g)) = PointerGrabGuard::acquire(conn, win, true, ptr_mask) {
                ptr = Some(g);
                break;
            }
            if attempt < 7 {
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        Self { kbd, ptr }
    }

    fn try_acquire_ptr(&mut self, conn: &'a RustConnection, win: Window) -> bool {
        if self.ptr.is_some() {
            return true;
        }
        if let Ok(Some(g)) = PointerGrabGuard::acquire(conn, win, true, Self::ptr_mask()) {
            self.ptr = Some(g);
            return true;
        }
        false
    }

    fn has_kbd(&self) -> bool {
        self.kbd.is_some()
    }

    fn has_ptr(&self) -> bool {
        self.ptr.is_some()
    }
}

// ---------------------------------------------------------------------------
// Unified Flyout Runtime (shared by --daemon and --standalone)
// ---------------------------------------------------------------------------

#[inline]
fn smoothing_to_text_mode(s: FontSmoothing) -> nfua_common_rs::text::TextMode {
    match s {
        FontSmoothing::Off => nfua_common_rs::text::TextMode::HardPixel,
        FontSmoothing::On => nfua_common_rs::text::TextMode::Smooth,
    }
}

/// Apply an X11 `SHAPE` rounded-rect bounding mask (or full rect when `radius == 0`)
/// so Modern floating popups have crisp rounded corners even on uncomposited X11.
fn apply_rounded_shape(conn: &RustConnection, win: Window, w: i32, h: i32, radius: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 {
        let rect = Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        };
        let _ = conn.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::YX_BANDED,
            win,
            0,
            0,
            &[rect],
        );
        return;
    }
    let mut rects = Vec::with_capacity((r as usize) * 2 + 1);
    let rf = r as f32;
    for y in 0..r {
        let dy = rf - (y as f32 + 0.5);
        let inset = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).ceil() as i32;
        let x0 = inset.clamp(0, w / 2);
        let rw = (w - 2 * x0).max(1);
        rects.push(Rectangle {
            x: x0 as i16,
            y: y as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let mid_h = h - 2 * r;
    if mid_h > 0 {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: mid_h as u16,
        });
    }
    for y in (h - r).max(r)..h {
        let dy = (y as f32 + 0.5) - (h as f32 - rf);
        let inset = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).ceil() as i32;
        let x0 = inset.clamp(0, w / 2);
        let rw = (w - 2 * x0).max(1);
        rects.push(Rectangle {
            x: x0 as i16,
            y: y as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

struct FlyoutState {
    shown: bool,
    emoji_mode: bool,
    filter: String,
    filter_edit: FilterEditState,
    tab: FilterTab,
    selected: usize,
    kb_focus: bool,
    scroll: i32,
    hover: Option<HitTarget>,
    pressed: Option<HitTarget>,
    emoji_pressed: Option<EmojiHit>,
    sb_hover: bool,
    /// `(press_y, scroll_at_press, scroll_px_per_thumb_px)`
    sb_drag: Option<(i32, i32, f64)>,
    /// `(press_y, scroll_at_press)` for drag-to-scroll
    content_press: Option<(i32, i32)>,
    content_drag: bool,
    win_x: i32,
    win_y: i32,
    win_w: i32,
    win_h: i32,
    last_shape: Option<(i32, i32, i32)>,
    prev_window: Window,
    open_ms: f64,
    captures: u64,
    pastes: u64,
    restores: u64,
    no_restore: bool,
    /// Item id whose card the selection follows at the next layout rebuild (pin / unpin
    /// moves a card between the pinned and unpinned groups).
    follow_id: Option<String>,
    layout: PopupLayout,
    /// Times the flyout took over a new scale on open.
    rescales: u64,
}

/// Take over a newly resolved scale. Everything sized for the old one goes: cached glyphs,
/// the cursors (their size follows the scale) and the window shape. The layout is rebuilt by the
/// caller. Returns whether the scale changed.
fn rescale(
    conn: &RustConnection,
    new_scale: f32,
    scale_cell: &std::cell::Cell<f32>,
    text_engine: &mut Option<TextEngine>,
    cursors: &mut Option<CursorManager>,
    st: &mut FlyoutState,
) -> bool {
    if (new_scale - scale_cell.get()).abs() < 1e-3 {
        return false;
    }
    scale_cell.set(new_scale);
    if let Some(eng) = text_engine.as_mut() {
        eng.flush_cache();
    }
    if let Some(mut cm) = cursors.take() {
        cm.release(conn);
    }
    st.last_shape = None;
    st.rescales += 1;
    true
}

fn send_xtest_paste(
    conn: &RustConnection,
    root: Window,
    phys: &PhysicalKeys,
    target: Window,
    active_atom: Atom,
    test_mode: bool,
) -> bool {
    if paths::in_automation() || test_mode {
        return false;
    }
    // Wait briefly until trigger/modifier keys are physically released
    let dl = Instant::now() + Duration::from_millis(900);
    while any_release_key_held(conn, phys) && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(5));
    }
    if target != 0 && active_window(conn, root, active_atom) != target {
        window_geom::raise_and_activate(conn, root, target);
        let fdl = Instant::now() + Duration::from_millis(300);
        while active_window(conn, root, active_atom) != target && Instant::now() < fdl {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if let (Some(ctrl), Some(v)) = (
        phys.code_for_keysym(XK_CONTROL_L),
        phys.code_for_keysym(XK_V),
    ) {
        let _ = xtest::fake_input(conn, xproto::KEY_PRESS_EVENT, ctrl, 0, root, 0, 0, 0);
        let _ = xtest::fake_input(conn, xproto::KEY_PRESS_EVENT, v, 0, root, 0, 0, 0);
        let _ = xtest::fake_input(conn, xproto::KEY_RELEASE_EVENT, v, 0, root, 0, 0, 0);
        let _ = xtest::fake_input(conn, xproto::KEY_RELEASE_EVENT, ctrl, 0, root, 0, 0, 0);
        let _ = conn.sync();
        return true;
    }
    false
}

/// `excluded_apps` as lowercase names.
fn excluded_apps(settings: &Map<String, Value>) -> Vec<String> {
    settings
        .get("excluded_apps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_lowercase))
                .collect()
        })
        .unwrap_or_default()
}

fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    pop_win: Window,
    text_engine: &mut Option<TextEngine>,
    scale: f32,
    light: bool,
    repaint_host: &mut dyn FnMut(),
) {
    let Some(eng) = text_engine.as_mut() else {
        return;
    };
    let info = AboutInfo {
        app_name: i18n::tr("Clipboard"),
        version: env!("CARGO_PKG_VERSION"),
        summary: i18n::tr("Instant XFixes clipboard history manager with live search, pinning, image previews, and file paste."),
        bullets: &[
            i18n::tr("Records text, PNG pictures, and copied files atomically to disk"),
            i18n::tr("Skips password-manager secret hints and excluded window classes"),
            i18n::tr("Survives source-app exit by keeping the newest item on CLIPBOARD"),
            i18n::tr("Zero-flicker 200% HiDPI rendering and < 6 MB idle memory when hidden"),
        ],
        shortcuts: &[
            (i18n::tr("Win+V / Insert"), i18n::tr("Open clipboard history")),
            (i18n::tr("Up / Down / PgUp / PgDn"), i18n::tr("Select history card")),
            (i18n::tr("Enter / Space / Click"), i18n::tr("Paste selected item")),
            (i18n::tr("Shift+Enter / Shift+Click"), i18n::tr("Paste as plain text")),
            (i18n::tr("Ctrl+1..9 / Alt+1..9"), i18n::tr("Quick-paste visible card")),
            (i18n::tr("Type / Backspace"), i18n::tr("Live search filter")),
            (i18n::tr("Delete"), i18n::tr("Delete selected card")),
            (i18n::tr("Menu / Shift+F10 / Right-click"), i18n::tr("Card options menu")),
            (i18n::tr("F1"), i18n::tr("About Clipboard")),
            (i18n::tr("Esc"), i18n::tr("Close flyout")),
        ],
        footer: i18n::tr("NFUA OS Desktop"),
    };
    dialogs::show_about_dialog(conn, screen_num, pop_win, eng, scale, light, &info, repaint_host);
}

#[allow(clippy::too_many_arguments)]
fn open_card_menu(
    conn: &RustConnection,
    screen_num: usize,
    text_engine: &mut Option<TextEngine>,
    icons: &mut IconLoader,
    store: &mut ClipStore,
    item_idx: usize,
    root_x: i32,
    root_y: i32,
    scale: f32,
    light: bool,
    repaint_host: &mut dyn FnMut(),
) -> Option<String> {
    let eng = text_engine.as_mut()?;
    let it = store.items.get(item_idx)?.clone();
    let mut items = Vec::new();
    items.push(MenuItem::action("delete", i18n::tr("Delete")));
    items.push(
        MenuItem::action("pin", i18n::tr(if it.pinned { "Unpin" } else { "Pin" }))
            .with_enabled(it.pinned || store.can_pin()),
    );
    if it.kind == ItemKind::Image {
        let found = store.find_screenshot_file(item_idx);
        let label = if found.is_some() {
            i18n::tr("Copy file location")
        } else {
            i18n::tr("Copy file location (not in Screenshots)")
        };
        items.push(MenuItem::action("copy_path", label).with_enabled(found.is_some()));
    }
    items.push(MenuItem::action("clear", i18n::tr("Clear all")).with_enabled(store.has_unpinned()));
    if matches!(it.kind, ItemKind::Text | ItemKind::Files) {
        items.push(MenuItem::action("paste_plain", i18n::tr("Paste as plain text")));
    }
    context_menu::show_context_menu_with_expose(
        conn,
        screen_num,
        eng,
        icons,
        &items,
        root_x,
        root_y,
        scale,
        None,
        Some(light),
        Some(repaint_host),
    )
}

fn stats_previews(store: &ClipStore, test_mode: bool) -> Option<Vec<Value>> {
    if !test_mode {
        return None;
    }
    Some(
        store
            .ordered_indices("")
            .into_iter()
            .filter_map(|i| store.items.get(i))
            .map(|i| {
                let p: String = i.preview.chars().take(60).collect();
                json!([i.kind.as_str(), i.pinned, p])
            })
            .collect(),
    )
}

fn build_bus_snapshot(store: &ClipStore, current_text: String) -> ClipboardBusSnapshot {
    let ordered = store.ordered_indices("");
    let mut previews = Vec::with_capacity(ordered.len());
    let mut full_texts = Vec::with_capacity(ordered.len());
    for i in ordered {
        if let Some(it) = store.items.get(i) {
            let short: String = it.preview.chars().take(120).collect();
            previews.push(short);
            full_texts.push(
                store
                    .read_plain_text(it)
                    .unwrap_or_else(|| it.preview.clone()),
            );
        }
    }
    let cur = if !current_text.is_empty() {
        current_text
    } else {
        full_texts.first().cloned().unwrap_or_default()
    };
    ClipboardBusSnapshot {
        current_text: cur,
        previews,
        full_texts,
    }
}

/// Raw button events are wanted only to block middle-click paste, and never during a game:
/// they would wake the daemon on every click and wheel notch.
fn raw_buttons_wanted(xi2: bool, block_primary_paste: bool, game_active: bool) -> bool {
    xi2 && block_primary_paste && !game_active
}

/// Game Mode as `nfua-gamemode` publishes it under `<runtime>/nfua/gamemode`: `sched.json`
/// (`{"on": …}`) wins, `state.json` is the fallback. Symlinks and oversized files count as off.
fn game_mode_active(dir: &Path) -> bool {
    let read = |name: &str, max: u64| -> Option<Option<bool>> {
        let path = dir.join(name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(_) => return Some(Some(false)),
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max {
            return Some(Some(false));
        }
        let on = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.get("on").and_then(Value::as_bool));
        Some(on)
    };
    match read("sched.json", 4 << 10) {
        Some(on) => on.unwrap_or(false),
        None => read("state.json", 64 << 10).flatten().unwrap_or(false),
    }
}

fn session_conf_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("nfua/session/config.json")
}

fn gtk3_ini_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("gtk-3.0/settings.ini")
}

/// Mirrors `nfua-settings` ("Middle-click paste"): check session XSETTINGS first, then GTK3 ini.
fn primary_paste_enabled_from(session_conf: &Path, gtk3_ini: &Path) -> bool {
    let published = config::read(session_conf)
        .get("xsettings_extra")
        .and_then(|x| x.get("Gtk/EnablePrimaryPaste"))
        .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)));
    if let Some(v) = published {
        return v;
    }
    if let Ok(text) = fs::read_to_string(gtk3_ini) {
        if let Some(val) = text.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == "gtk-enable-primary-paste").then(|| v.trim().to_ascii_lowercase())
        }) {
            return val == "1" || val == "true";
        }
    }
    true
}

fn run_runtime(
    start_shown: bool,
    start_emoji: bool,
    standalone: bool,
    shot_path: Option<PathBuf>,
) -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();
    let mut locale_sig = i18n::reload_active_locale();

    let sock = socket_path();
    let _lock = if standalone {
        None
    } else {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                if start_shown {
                    let _ = ipc::ask(&sock, "SHOW", Duration::from_secs(3));
                }
                return 0;
            }
            Err(e) => {
                eprintln!("nfua-clipboard: lock error: {e}");
                return 1;
            }
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-clipboard: X11 connect failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;

    let extra = match ExtraAtoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nfua-clipboard: extra atoms: {e}");
            return 1;
        }
    };

    // Resolved again on every open (see `hidpi`): the flyout may open on another monitor, or
    // the desktop scale may have changed since the daemon started.
    let scale_cell = std::cell::Cell::new(hidpi::popup_scale(&conn, screen_num, None));
    let phys_keys = PhysicalKeys::from_connection(&conn);
    // XKB-aware connection: the server then reports the active layout group in key states, so
    // the filter types Ukrainian when that layout is active (AltGr mask refreshed on keymap change).
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut level3_mask = xkb::level3_mask(&conn, &xkb::CoreKeymap::from_connection(&conn));
    let keys = key_table();
    let cfg_path = config_path();
    let mut settings = keys.effective(&config::read(&cfg_path));
    let data_root = data_dir();
    let geom_store = WindowGeomStore::for_app(APP).ok();

    let mut store = ClipStore::open(
        data_root.clone(),
        settings
            .get("history_size")
            .and_then(Value::as_u64)
            .unwrap_or(25) as usize,
        settings
            .get("pinned_limit")
            .and_then(Value::as_u64)
            .unwrap_or(100) as usize,
        settings
            .get("size_budget_mb")
            .and_then(Value::as_u64)
            .unwrap_or(256) as usize,
    );

    let initial_persist = standalone || settings.get("persistence").and_then(Value::as_bool) != Some(false);
    store.set_persist_unpinned(initial_persist);
    if !standalone && !initial_persist {
        store.delete_unpinned_outright();
    }
    // Copies are read, decoded and written on a worker thread, index writes included, so this
    // thread stays free for Win+V, IPC and paste requests.
    let mut work = if standalone || shot_path.is_some() {
        None
    } else {
        match worker::Worker::start() {
            Ok(w) => {
                store.set_index_sink(Some(w.index_sink()));
                Some(w)
            }
            Err(e) => {
                eprintln!("nfua-clipboard: worker thread: {e}");
                return 1;
            }
        }
    };
    let mut clip_gen: u64 = 0;
    let mut pending_takeover: Option<(bool, u32)> = None;

    let init_w = sc(POPUP_W, scale_cell.get()).max(1) as u16;
    let init_h = sc(HEAD_H + 110, scale_cell.get()).max(1) as u16;
    let pop_mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::STRUCTURE_NOTIFY;
    let (pop_win, pop_gc) = match create_popup_window(&conn, screen_num, 0, 0, init_w, init_h, pop_mask)
    {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-clipboard: create popup: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, pop_win, i18n::tr("Clipboard"));
    window_geom::set_wm_class(&conn, pop_win, APP, "Clipboard");
    let mut win_scale = WindowScale::attach(&conn, root, pop_win, scale_cell.get());

    let (owner_win, _) = match create_popup_window(
        &conn,
        screen_num,
        -10,
        -10,
        1,
        1,
        EventMask::PROPERTY_CHANGE,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-clipboard: create owner win: {e}");
            return 1;
        }
    };

    let mut clip = match Selection::new(&conn, owner_win) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-clipboard: clipboard atoms: {e}");
            return 1;
        }
    };
    let session_cfg_path = session_conf_path();
    let gtk3_cfg_path = gtk3_ini_path();
    let mut block_primary_paste = !primary_paste_enabled_from(&session_cfg_path, &gtk3_cfg_path);
    let mut xi2_available = false;
    let mut xi2_raw_buttons_selected = false;
    // Game Mode state as `nfua-gamemode` publishes it; watched through inotify, never polled.
    let gm_dir = paths::xdg_base(XdgKind::Runtime).join("nfua").join("gamemode");
    let gm_files = [gm_dir.join("sched.json"), gm_dir.join("state.json")];
    let mut game_active = !standalone && game_mode_active(&gm_dir);

    let set_xi2_raw_buttons = |conn: &RustConnection, enabled: bool| {
        let mask = if enabled {
            XIEventMask::RAW_BUTTON_PRESS | XIEventMask::RAW_BUTTON_RELEASE
        } else {
            XIEventMask::default()
        };
        let xi_mask = xinput::EventMask {
            deviceid: u16::from(xinput::Device::ALL_MASTER),
            mask: vec![mask],
        };
        let _ = xinput::xi_select_events(conn, root, &[xi_mask]);
    };

    if !standalone {
        let _ = xfixes::query_version(&conn, 5, 0)
            .ok()
            .and_then(|c| c.reply().ok());
        let _ = xfixes::select_selection_input(
            &conn,
            root,
            clip.clipboard,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        );
        // XInput2 raw middle-button monitor: clears X11 PRIMARY on button 2 when Middle-click
        // paste is disabled, blocking middle-click paste in Chrome/Electron/Qt/X11 apps without
        // un-highlighting text selections or interfering with middle-click tabs/links/autoscroll.
        // Only selected while `block_primary_paste` is enabled and Game Mode is off, so no click
        // or wheel notch wakes the daemon when middle-click paste is allowed or a game runs.
        xi2_available = xinput::xi_query_version(&conn, 2, 2)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        if raw_buttons_wanted(xi2_available, block_primary_paste, game_active) {
            set_xi2_raw_buttons(&conn, true);
            xi2_raw_buttons_selected = true;
        }
        let _ = conn.flush();
    }

    let mut server = if standalone {
        None
    } else {
        match LineServer::bind(&sock) {
            Ok(Some(s)) => Some(s),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("nfua-clipboard: bind socket: {e}");
                return 1;
            }
        }
    };

    let has_shape = shape::query_version(&conn)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();

    let mut watched = vec![
        theme::theme_file(),
        theme::fonts_file(),
        i18n::locale_file(),
        cfg_path.clone(),
        session_cfg_path.clone(),
        gtk3_cfg_path.clone(),
        crate::tray::taskbar_config_path(),
    ];
    if !standalone {
        // Private like `nfua-gamemode` makes it; the watch needs the folder to exist.
        let _ = paths::create_dir_0700(&gm_dir);
        watched.extend(gm_files.iter().cloned());
    }
    let mut watcher = FileWatcher::new(&watched).ok();

    let mut theme_cache = ThemeCache::new();
    // Lazy UI resources: keep background XFixes monitor ultra-lean (< 5 MB RSS when hidden!)
    let mut text_engine: Option<TextEngine> = None;
    let mut surface = ShmSurface::new(&conn);
    let mut thumbs = ThumbCache::new();
    let mut icons = IconLoader::new();
    let mut cursors: Option<CursorManager> = None;
    let mut wheel = WheelCoalescer::new();
    let mut grabs: Option<FlyoutGrabs<'_>> = None;

    let wa = effective_workarea(&conn, screen_num);
    let init_layout = PopupLayout::build(
        &store,
        "",
        FilterTab::All,
        &mut text_engine,
        scale_cell.get(),
        wa.height,
        theme_cache.ui_style().is_modern(),
    );
    let emoji_cfg_dir = cfg_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Config).join("nfua").join(ID));
    let mut emoji_st = EmojiPickerState::open(emoji_cfg_dir);

    let mut st = FlyoutState {
        shown: false,
        emoji_mode: false,
        filter: String::new(),
        filter_edit: FilterEditState::default(),
        tab: FilterTab::All,
        selected: 0,
        kb_focus: true,
        scroll: 0,
        hover: None,
        pressed: None,
        emoji_pressed: None,
        sb_hover: false,
        sb_drag: None,
        content_press: None,
        content_drag: false,
        win_x: 0,
        win_y: 0,
        win_w: init_layout.width,
        win_h: init_layout.height,
        last_shape: None,
        prev_window: 0,
        open_ms: 0.0,
        captures: 0,
        pastes: 0,
        restores: 0,
        no_restore: false,
        follow_id: None,
        layout: init_layout,
        rescales: 0,
    };

    let test_mode = standalone
        || env::var("NFUA_CLIPBOARD_TEST").as_deref() == Ok("1")
        || env::var("NFUA_COMMON_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

    // Helper: hide popup and drop SHM + caches immediately (< 6 MB idle RSS!)
    let hide_popup = |conn: &RustConnection,
                      surface: &mut ShmSurface,
                      thumbs: &mut ThumbCache,
                      icons: &mut IconLoader,
                      cursors: &mut Option<CursorManager>,
                      grabs: &mut Option<FlyoutGrabs<'_>>,
                      st: &mut FlyoutState| {
        let scale = scale_cell.get();
        grabs.take();
        if let Some(ref mut cm) = cursors {
            cm.set(conn, pop_win, CursorKind::Arrow);
        }
        if st.shown {
            if !st.emoji_mode {
                if let Some(ref gs) = geom_store {
                    save_flyout_geom(gs, st.win_x, st.win_y, st.win_w as u32, st.win_h as u32, scale);
                }
            }
            let _ = conn.unmap_window(pop_win);
            let _ = conn.flush();
            st.shown = false;
        }
        st.emoji_mode = false;
        st.filter.clear();
        st.filter_edit.reset();
        st.tab = FilterTab::All;
        st.hover = None;
        st.pressed = None;
        st.emoji_pressed = None;
        st.sb_hover = false;
        st.sb_drag = None;
        st.content_press = None;
        st.content_drag = false;
        st.follow_id = None;
        thumbs.clear();
        icons.clear();
        surface.release(conn);
        shm_surface::trim_heap();
    };

    // Helper: rebuild layout, resize surface & window if height changed, render, and present
    let paint_now = |conn: &RustConnection,
                     surface: &mut ShmSurface,
                     text_engine: &mut Option<TextEngine>,
                     thumbs: &mut ThumbCache,
                     icons: &mut IconLoader,
                     theme_cache: &mut ThemeCache,
                     store: &ClipStore,
                     emoji_st: &EmojiPickerState,
                     st: &mut FlyoutState,
                     rebuild_layout: bool,
                     keep_top: bool| {
        let scale = scale_cell.get();
        let theme_changed = theme_cache.refresh();
        let snap = theme_cache.snapshot();
        let light = snap.apps_mode == ThemeMode::Light;
        let ui_style = theme_cache.ui_style();
        let modern = ui_style.is_modern();
        let accent = snap.accent.clone();
        let want_mode = smoothing_to_text_mode(snap.font_smoothing);
        if theme_changed {
            if let Some(ref mut eng) = text_engine {
                eng.set_mode(want_mode);
            }
            if !modern {
                st.tab = FilterTab::All;
            }
        }
        if st.emoji_mode {
            let ew = sc(EMOJI_W, scale);
            let eh = sc(EMOJI_H, scale);
            if st.win_w != ew || st.win_h != eh {
                st.win_w = ew;
                st.win_h = eh;
                let _ = conn.configure_window(
                    pop_win,
                    &ConfigureWindowAux::new().width(ew as u32).height(eh as u32),
                );
            }
            let win_r = if modern {
                ModernTokens::radius_px(14, st.win_w, st.win_h, scale)
            } else {
                0
            };
            if has_shape && st.last_shape != Some((st.win_w, st.win_h, win_r)) {
                apply_rounded_shape(conn, pop_win, st.win_w, st.win_h, win_r);
                st.last_shape = Some((st.win_w, st.win_h, win_r));
            }
            surface.ensure_size(conn, st.win_w as u32, st.win_h as u32);
            render_emoji_picker(surface, text_engine, emoji_st, scale, light, ui_style, &accent);
            let _ = surface.present(conn, pop_win, pop_gc, depth);
            let _ = conn.flush();
            return;
        }
        let rebuild_layout = rebuild_layout || theme_changed || st.layout.modern != modern;
        if rebuild_layout {
            let wa = effective_workarea(conn, screen_num);
            thumbs.prune(store);
            st.layout = PopupLayout::build(
                store,
                &st.filter,
                st.tab,
                text_engine,
                scale,
                wa.height,
                modern,
            );
            let max_sel = st.layout.cards.len().saturating_sub(1);
            st.selected = st.selected.min(max_sel);
            st.scroll = st.scroll.clamp(0, st.layout.max_scroll());
            if let Some(id) = st.follow_id.take() {
                // Keep the focus on the card that was just pinned / unpinned, so Enter never
                // pastes the neighbour that slid into its old slot.
                if let Some(ci) = st.layout.card_for_item_id(store, &id) {
                    st.selected = ci;
                    st.hover = None;
                    if st.kb_focus {
                        st.scroll = st.layout.ensure_visible_scroll(ci, st.scroll);
                    }
                }
            }
            if st.layout.width != st.win_w || st.layout.height != st.win_h {
                st.win_w = st.layout.width;
                st.win_h = st.layout.height;
                // A flyout that grows (Restore, a capture while open, a shorter filter) keeps
                // its top edge, but never runs past the bottom of the work area: a small
                // tray flyout sits flush on the taskbar, so growing down would hide the cards.
                let fit_y = keep_inside_workarea(st.win_y, st.win_h, wa);
                let mut aux = ConfigureWindowAux::new()
                    .width(st.win_w as u32)
                    .height(st.win_h as u32);
                if keep_top || fit_y != st.win_y {
                    st.win_y = fit_y;
                    aux = aux.x(st.win_x).y(st.win_y);
                }
                let _ = conn.configure_window(pop_win, &aux);
            }
        }
        let win_r = if modern {
            ModernTokens::radius_px(14, st.win_w, st.win_h, scale)
        } else {
            0
        };
        if has_shape && st.last_shape != Some((st.win_w, st.win_h, win_r)) {
            apply_rounded_shape(conn, pop_win, st.win_w, st.win_h, win_r);
            st.last_shape = Some((st.win_w, st.win_h, win_r));
        }
        surface.ensure_size(conn, st.win_w as u32, st.win_h as u32);
        let rs = RenderState {
            store,
            layout: &st.layout,
            filter: &st.filter,
            filter_cursor: st.filter_edit.cursor,
            filter_sel: st.filter_edit.sel_range(&st.filter),
            tab: st.tab,
            selected: st.selected,
            kb_focus: st.kb_focus,
            scroll: st.scroll,
            hover: st.hover,
            pressed: st.pressed,
            sb_hover: st.sb_hover,
            sb_drag: st.sb_drag.is_some(),
            light,
            modern,
            accent: &accent,
            now_secs: store::now_secs_f64(),
        };
        render_popup(surface, text_engine, thumbs, icons, &rs);
        let _ = surface.present(conn, pop_win, pop_gc, depth);
        let _ = conn.flush();
    };

    // Helper: open flyout at configured placement (paint BEFORE map_window -> zero flash!)
    let show_popup = |surface: &mut ShmSurface,
                      text_engine: &mut Option<TextEngine>,
                      thumbs: &mut ThumbCache,
                      icons: &mut IconLoader,
                      cursors: &mut Option<CursorManager>,
                      wheel: &mut WheelCoalescer,
                      theme_cache: &mut ThemeCache,
                      store: &ClipStore,
                      settings: &Map<String, Value>,
                      st: &mut FlyoutState,
                      take_grabs: bool|
     -> Option<FlyoutGrabs<'_>> {
        if !standalone && lockwatch::is_session_locked() {
            return None;
        }
        let t0 = Instant::now();
        rescale(
            &conn,
            hidpi::popup_scale(&conn, screen_num, None),
            &scale_cell,
            text_engine,
            cursors,
            st,
        );
        let mut scale = scale_cell.get();
        theme_cache.refresh();
        let snap = theme_cache.snapshot();
        let light = snap.apps_mode == ThemeMode::Light;
        let modern = theme_cache.ui_style().is_modern();
        let accent = snap.accent.clone();
        let want_mode = smoothing_to_text_mode(snap.font_smoothing);
        if text_engine.is_none() {
            *text_engine = TextEngine::new(None);
        }
        if let Some(ref mut eng) = text_engine {
            eng.set_mode(want_mode);
        }
        st.prev_window = active_window(&conn, root, extra.net_active_window);
        st.emoji_mode = false;
        st.filter.clear();
        st.filter_edit.reset();
        st.tab = FilterTab::All;
        st.selected = 0;
        st.kb_focus = true;
        st.scroll = 0;
        st.hover = None;
        st.pressed = None;
        st.emoji_pressed = None;
        st.sb_hover = false;
        st.sb_drag = None;
        st.content_press = None;
        st.content_drag = false;
        wheel.reset();

        let wa = effective_workarea(&conn, screen_num);
        let pos_mode = settings
            .get("position")
            .and_then(Value::as_str)
            .unwrap_or("tray");
        // Placed at the pointer's scale first; when the flyout lands on a monitor with another
        // scale, it is laid out once more at that one.
        for _ in 0..2 {
            st.layout = PopupLayout::build(
                store,
                &st.filter,
                st.tab,
                text_engine,
                scale,
                wa.height,
                modern,
            );
            st.win_w = st.layout.width;
            st.win_h = st.layout.height;
            let (x, y) = compute_flyout_pos(
                &conn,
                screen_num,
                root,
                wa,
                pos_mode,
                st.prev_window,
                extra.net_wm_window_type,
                extra.net_wm_window_type_desktop,
                &data_root,
                geom_store.as_ref(),
                st.win_w,
                st.win_h,
                scale,
            );
            st.win_x = x;
            st.win_y = y;
            let centre = (x + st.win_w / 2, y + st.win_h / 2);
            let there = hidpi::popup_scale(&conn, screen_num, Some(centre));
            if !rescale(&conn, there, &scale_cell, text_engine, cursors, st) {
                break;
            }
            scale = scale_cell.get();
        }
        if cursors.is_none() {
            *cursors = Some(CursorManager::new(&conn, screen_num, scale));
        }

        let _ = conn.configure_window(
            pop_win,
            &ConfigureWindowAux::new()
                .x(st.win_x)
                .y(st.win_y)
                .width(st.win_w as u32)
                .height(st.win_h as u32)
                .stack_mode(StackMode::ABOVE),
        );

        let win_r = if modern {
            ModernTokens::radius_px(14, st.win_w, st.win_h, scale)
        } else {
            0
        };
        if has_shape && st.last_shape != Some((st.win_w, st.win_h, win_r)) {
            apply_rounded_shape(&conn, pop_win, st.win_w, st.win_h, win_r);
            st.last_shape = Some((st.win_w, st.win_h, win_r));
        }

        surface.ensure_size(&conn, st.win_w as u32, st.win_h as u32);
        let rs = RenderState {
            store,
            layout: &st.layout,
            filter: &st.filter,
            filter_cursor: st.filter_edit.cursor,
            filter_sel: st.filter_edit.sel_range(&st.filter),
            tab: st.tab,
            selected: st.selected,
            kb_focus: st.kb_focus,
            scroll: st.scroll,
            hover: st.hover,
            pressed: st.pressed,
            sb_hover: st.sb_hover,
            sb_drag: false,
            light,
            modern,
            accent: &accent,
            now_secs: store::now_secs_f64(),
        };
        render_popup(surface, text_engine, thumbs, icons, &rs);
        if !st.shown {
            let _ = conn.map_window(pop_win);
            st.shown = true;
        }
        let _ = surface.present(&conn, pop_win, pop_gc, depth);
        st.open_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if take_grabs {
            Some(FlyoutGrabs::acquire(&conn, pop_win))
        } else {
            None
        }
    };

    let show_emoji_popup = |surface: &mut ShmSurface,
                            text_engine: &mut Option<TextEngine>,
                            cursors: &mut Option<CursorManager>,
                            wheel: &mut WheelCoalescer,
                            theme_cache: &mut ThemeCache,
                            settings: &Map<String, Value>,
                            emoji_st: &mut EmojiPickerState,
                            st: &mut FlyoutState,
                            take_grabs: bool|
     -> Option<FlyoutGrabs<'_>> {
        if !standalone && lockwatch::is_session_locked() {
            return None;
        }
        let t0 = Instant::now();
        rescale(
            &conn,
            hidpi::popup_scale(&conn, screen_num, None),
            &scale_cell,
            text_engine,
            cursors,
            st,
        );
        let mut scale = scale_cell.get();
        theme_cache.refresh();
        let snap = theme_cache.snapshot();
        let light = snap.apps_mode == ThemeMode::Light;
        let ui_style = theme_cache.ui_style();
        let modern = ui_style.is_modern();
        let accent = snap.accent.clone();
        let want_mode = smoothing_to_text_mode(snap.font_smoothing);
        if text_engine.is_none() {
            *text_engine = TextEngine::new(None);
        }
        if let Some(ref mut eng) = text_engine {
            eng.set_mode(want_mode);
        }
        st.prev_window = active_window(&conn, root, extra.net_active_window);
        st.emoji_mode = true;
        st.hover = None;
        st.pressed = None;
        st.emoji_pressed = None;
        st.sb_hover = false;
        st.sb_drag = None;
        st.content_press = None;
        st.content_drag = false;
        wheel.reset();
        emoji_st.reset_on_open();

        let wa = effective_workarea(&conn, screen_num);
        let pos_mode = settings
            .get("emoji_position")
            .and_then(Value::as_str)
            .unwrap_or("mouse");
        for _ in 0..2 {
            st.win_w = sc(EMOJI_W, scale);
            st.win_h = sc(EMOJI_H, scale);
            let (x, y) = compute_flyout_pos(
                &conn,
                screen_num,
                root,
                wa,
                pos_mode,
                st.prev_window,
                extra.net_wm_window_type,
                extra.net_wm_window_type_desktop,
                &data_root,
                None,
                st.win_w,
                st.win_h,
                scale,
            );
            st.win_x = x;
            st.win_y = y;
            let centre = (x + st.win_w / 2, y + st.win_h / 2);
            let there = hidpi::popup_scale(&conn, screen_num, Some(centre));
            if !rescale(&conn, there, &scale_cell, text_engine, cursors, st) {
                break;
            }
            scale = scale_cell.get();
        }
        if cursors.is_none() {
            *cursors = Some(CursorManager::new(&conn, screen_num, scale));
        }

        let _ = conn.configure_window(
            pop_win,
            &ConfigureWindowAux::new()
                .x(st.win_x)
                .y(st.win_y)
                .width(st.win_w as u32)
                .height(st.win_h as u32)
                .stack_mode(StackMode::ABOVE),
        );
        let win_r = if modern {
            ModernTokens::radius_px(14, st.win_w, st.win_h, scale)
        } else {
            0
        };
        if has_shape && st.last_shape != Some((st.win_w, st.win_h, win_r)) {
            apply_rounded_shape(&conn, pop_win, st.win_w, st.win_h, win_r);
            st.last_shape = Some((st.win_w, st.win_h, win_r));
        }
        surface.ensure_size(&conn, st.win_w as u32, st.win_h as u32);
        render_emoji_picker(surface, text_engine, emoji_st, scale, light, ui_style, &accent);
        if !st.shown {
            let _ = conn.map_window(pop_win);
            st.shown = true;
        }
        let _ = surface.present(&conn, pop_win, pop_gc, depth);
        let _ = conn.flush();
        st.open_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if take_grabs {
            Some(FlyoutGrabs::acquire(&conn, pop_win))
        } else {
            None
        }
    };

    // Standalone `--shot <path>` fast path (renders 200% HiDPI frame, saves PNG, prints JSON, exits)
    if let Some(shot) = shot_path {
        let _ = show_popup(
            &mut surface,
            &mut text_engine,
            &mut thumbs,
            &mut icons,
            &mut cursors,
            &mut wheel,
            &mut theme_cache,
            &store,
            &settings,
            &mut st,
            false,
        );
        if let Some(parent) = shot.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let rc = match surface.save_png(&shot) {
            Ok(()) => {
                let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "open_ms": (st.open_ms * 100.0).round() / 100.0,
                        "width": st.win_w,
                        "height": st.win_h,
                        "items": store.items.len(),
                        "pinned": store.items.iter().filter(|i| i.pinned).count(),
                        "light": light,
                        "ui_style": theme_cache.ui_style().as_str(),
                        "shot": shot.to_string_lossy(),
                    })
                );
                0
            }
            Err(e) => {
                eprintln!("nfua-clipboard: shot failed: {e}");
                1
            }
        };
        hide_popup(
            &conn,
            &mut surface,
            &mut thumbs,
            &mut icons,
            &mut cursors,
            &mut grabs,
            &mut st,
        );
        if let Some(ref mut cm) = cursors {
            cm.release(&conn);
        }
        let _ = conn.destroy_window(pop_win);
        let _ = conn.destroy_window(owner_win);
        let _ = conn.free_gc(pop_gc);
        let _ = conn.flush();
        return rc;
    }

    if start_emoji {
        grabs = show_emoji_popup(
            &mut surface,
            &mut text_engine,
            &mut cursors,
            &mut wheel,
            &mut theme_cache,
            &settings,
            &mut emoji_st,
            &mut st,
            true,
        );
    } else if start_shown || standalone {
        grabs = show_popup(
            &mut surface,
            &mut text_engine,
            &mut thumbs,
            &mut icons,
            &mut cursors,
            &mut wheel,
            &mut theme_cache,
            &store,
            &settings,
            &mut st,
            true,
        );
    }

    let tray = if !standalone && !test_mode && !paths::in_test() {
        ClipboardTray::start(build_bus_snapshot(&store, String::new()))
    } else {
        None
    };
    if let Some(ref tr) = tray {
        tr.refresh_theme_icon();
    }

    let persistence_on = |settings: &Map<String, Value>| -> bool {
        standalone || settings.get("persistence").and_then(Value::as_bool) != Some(false)
    };
    let clear_history = |store: &mut ClipStore, settings: &Map<String, Value>| {
        if persistence_on(settings) {
            store.clear_unpinned();
        } else {
            store.delete_unpinned_outright();
        }
    };

    let sync_dbus_snap = |store: &ClipStore, tray: &Option<ClipboardTray>, cur_txt: String| {
        if let Some(ref tr) = tray {
            tr.update_snapshot(build_bus_snapshot(store, cur_txt));
        }
    };

    let activate_emoji_item = |idx: usize,
                               conn: &RustConnection,
                               clip: &mut Selection,
                               emoji_st: &mut EmojiPickerState,
                               surface: &mut ShmSurface,
                               thumbs: &mut ThumbCache,
                               icons: &mut IconLoader,
                               cursors: &mut Option<CursorManager>,
                               grabs: &mut Option<FlyoutGrabs<'_>>,
                               st: &mut FlyoutState| {
        if !standalone && lockwatch::is_session_locked() {
            hide_popup(conn, surface, thumbs, icons, cursors, grabs, st);
            return;
        }
        let Some(chosen) = emoji_st.shown_text(idx) else {
            return;
        };
        emoji_st.remember(&chosen);
        let target = st.prev_window;
        clip.own_text(conn, chosen);
        hide_popup(conn, surface, thumbs, icons, cursors, grabs, st);
        if send_xtest_paste(
            conn,
            root,
            &phys_keys,
            target,
            extra.net_active_window,
            test_mode,
        ) {
            st.pastes += 1;
        }
    };

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let ifd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let tfd = tray.as_ref().map(ClipboardTray::wake_fd).unwrap_or(-1);

    // Event-driven LockWatchListener: wakes poll(2) immediately on LockScreen.Locking /
    // ScreenSaver.ActiveChanged / login1.Session.Lock / PrepareForSleep so active X11 grabs
    // are dropped before xsecurelock tries to grab keyboard/pointer (prevents 10s lock deadlock).
    let (lw_rd, lw_wr) = if !standalone && !test_mode && !paths::in_test() {
        let mut fds = [-1 as libc::c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } == 0 {
            (fds[0], fds[1])
        } else {
            (-1, -1)
        }
    } else {
        (-1, -1)
    };
    let lock_drop_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lock_watch = if !standalone && !test_mode && !paths::in_test() {
        let flag_cb = std::sync::Arc::clone(&lock_drop_flag);
        Some(lockwatch::LockWatchListener::spawn(
            lockwatch::LockWatchConfig::default(),
            move |_ev| {
                flag_cb.store(true, Ordering::Release);
                if lw_wr >= 0 {
                    let b = 1u8;
                    unsafe {
                        let _ = libc::write(lw_wr, (&b as *const u8).cast(), 1);
                    }
                }
            },
        ))
    } else {
        None
    };

    // Helper: delete an item, prompting for confirmation first if it is pinned.
    #[allow(clippy::too_many_arguments)]
    fn delete_item_maybe_confirm<'a>(
        item_idx: usize,
        store: &mut ClipStore,
        conn: &'a RustConnection,
        screen_num: usize,
        pop_win: Window,
        pop_gc: u32,
        depth: u8,
        scale: f32,
        text_engine: &mut Option<TextEngine>,
        surface: &mut ShmSurface,
        theme_cache: &mut ThemeCache,
        grabs: &mut Option<FlyoutGrabs<'a>>,
    ) -> bool {
        let Some(item) = store.items.get(item_idx) else {
            return false;
        };
        if !item.pinned {
            return store.delete_index(item_idx);
        }
        let is_uk = i18n::active_locale() == "uk";
        let confirmed = if let Some(eng) = text_engine.as_mut() {
            theme_cache.refresh();
            let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
            grabs.take();
            let mut repaint_cb = || {
                let _ = surface.present(conn, pop_win, pop_gc, depth);
                let _ = conn.flush();
            };
            let opts = dialogs::ConfirmOpts {
                title: i18n::tr("Clipboard"),
                heading: if is_uk {
                    "Видалити закріплений елемент?"
                } else {
                    "Delete pinned item?"
                },
                body: if is_uk {
                    "Цей елемент закріплено в історії буфера обміну. Видалити його назавжди?"
                } else {
                    "This item is pinned to keep it in your clipboard history. Delete it permanently?"
                },
                confirm_label: i18n::tr("Delete"),
                cancel_label: i18n::tr("Cancel"),
                danger: true,
            };
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                pop_win,
                eng,
                scale,
                light,
                &opts,
                &mut repaint_cb,
            );
            *grabs = Some(FlyoutGrabs::acquire(conn, pop_win));
            ok
        } else {
            false
        };
        if confirmed {
            store.delete_index_confirmed(item_idx)
        } else {
            false
        }
    }

    // Helper closure for activating (pasting) a card by layout index
    let activate_card = |card_idx: usize,
                         plain: bool,
                         conn: &RustConnection,
                         clip: &mut Selection,
                         store: &mut ClipStore,
                         tray: &Option<ClipboardTray>,
                         surface: &mut ShmSurface,
                         thumbs: &mut ThumbCache,
                         icons: &mut IconLoader,
                         cursors: &mut Option<CursorManager>,
                         grabs: &mut Option<FlyoutGrabs<'_>>,
                         st: &mut FlyoutState| {
        if !standalone && lockwatch::is_session_locked() {
            hide_popup(conn, surface, thumbs, icons, cursors, grabs, st);
            return;
        }
        let Some(card) = st.layout.cards.get(card_idx) else {
            return;
        };
        let item_idx = card.item_idx;
        let ok = capture::offer_item(
            conn,
            clip,
            store,
            item_idx,
            plain,
            false,
            x11rb::CURRENT_TIME,
        );
        let target = st.prev_window;
        hide_popup(conn, surface, thumbs, icons, cursors, grabs, st);
        if !ok {
            store.delete_index(item_idx);
            sync_dbus_snap(store, tray, String::new());
            return;
        }
        store.touch(item_idx);
        sync_dbus_snap(store, tray, String::new());
        if send_xtest_paste(
            conn,
            root,
            &phys_keys,
            target,
            extra.net_active_window,
            test_mode,
        ) {
            st.pastes += 1;
        }
    };

    let mut standalone_serving = false;
    let mut lock_check_at = Instant::now() + Duration::from_millis(500);
    let mut pfds = Vec::with_capacity(12);
    let mut lw_ready = lw_rd >= 0;
    let mut ifd_ready = ifd >= 0;
    let mut done_ready = false;

    let check_locked_fast = || -> bool {
        if standalone {
            return false;
        }
        match lock_watch.as_ref() {
            Some(lw) => lw.is_locked_hint(),
            None => lockwatch::is_session_locked_fast(),
        }
    };

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        let mut need_repaint = false;
        let mut need_rebuild = false;
        let mut keep_top_on_rebuild = false;
        let mut quit_after = false;

        if lw_ready && lw_rd >= 0 {
            let mut drain = [0u8; 32];
            unsafe {
                let _ = libc::read(lw_rd, drain.as_mut_ptr().cast(), drain.len());
            }
        }
        let mut locked_cached: Option<bool> = None;
        let lock_dropped = lock_drop_flag.swap(false, Ordering::AcqRel);
        if lock_dropped {
            locked_cached = Some(true);
            if st.shown || grabs.is_some() {
                hide_popup(
                    &conn,
                    &mut surface,
                    &mut thumbs,
                    &mut icons,
                    &mut cursors,
                    &mut grabs,
                    &mut st,
                );
            }
        } else if st.shown || lw_ready {
            let is_locked_now = *locked_cached.get_or_insert_with(&check_locked_fast);
            if st.shown && is_locked_now {
                hide_popup(
                    &conn,
                    &mut surface,
                    &mut thumbs,
                    &mut icons,
                    &mut cursors,
                    &mut grabs,
                    &mut st,
                );
            } else if st.shown && !standalone && Instant::now() >= lock_check_at {
                lock_check_at = Instant::now() + Duration::from_millis(500);
                if lockwatch::is_session_locked() {
                    locked_cached = Some(true);
                    hide_popup(
                        &conn,
                        &mut surface,
                        &mut thumbs,
                        &mut icons,
                        &mut cursors,
                        &mut grabs,
                        &mut st,
                    );
                }
            }
        }

        if st.shown
            && !*locked_cached.get_or_insert_with(&check_locked_fast)
            && grabs.as_ref().is_some_and(|g| !g.has_ptr())
        {
            if let Some(ref mut g) = grabs {
                g.try_acquire_ptr(&conn, pop_win);
            }
        }

        while let Some(ev) = clip.next_event(&conn) {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let old_scale = scale_cell.get().max(0.5);
                if rescale(&conn, ch.new, &scale_cell, &mut text_engine, &mut cursors, &mut st) {
                    st.scroll =
                        ((st.scroll as f32) * (ch.new / old_scale)).round().max(0.0) as i32;
                    st.hover = None;
                    st.pressed = None;
                    st.emoji_pressed = None;
                    st.sb_hover = false;
                    st.sb_drag = None;
                    st.content_press = None;
                    st.content_drag = false;
                    st.filter_edit.mouse_release();
                    emoji_st.hover = None;
                    emoji_st.sb_drag = None;
                    emoji_st.filter_edit.mouse_release();
                    if st.shown {
                        cursors = Some(CursorManager::new(&conn, screen_num, ch.new));
                        need_repaint = true;
                    }
                }
            }
            let scale = scale_cell.get();
            match ev {
                // Only button 2 does anything; other buttons and wheel notches end at the read.
                // Known limit: the target app gets its own press at the same moment and may ask
                // for PRIMARY before the clear below lands. Clearing PRIMARY whenever it is set
                // would close that gap, but losing PRIMARY makes terminals and editors drop their
                // highlighted selection, so copying it with the keyboard would break.
                Event::XinputRawButtonPress(re) if block_primary_paste && re.detail == 2 => {
                    if !*locked_cached.get_or_insert_with(&check_locked_fast) {
                        let _ = conn.set_selection_owner(
                            x11rb::NONE,
                            Atom::from(AtomEnum::PRIMARY),
                            x11rb::CURRENT_TIME,
                        );
                        let _ = conn.flush();
                    }
                }
                Event::XinputRawButtonRelease(re) if block_primary_paste && re.detail == 2 => {
                    if !*locked_cached.get_or_insert_with(&check_locked_fast) {
                        let _ = conn.set_selection_owner(
                            x11rb::NONE,
                            Atom::from(AtomEnum::PRIMARY),
                            x11rb::CURRENT_TIME,
                        );
                        let _ = conn.flush();
                    }
                }
                Event::XfixesSelectionNotify(sn) if sn.selection == clip.clipboard => {
                    if sn.owner == owner_win {
                        clip.note_owned_since(sn.selection_timestamp);
                        continue;
                    }
                    // Any read still running for an older owner is pointless now.
                    clip_gen += 1;
                    if let Some(ref w) = work {
                        w.note_change(clip_gen);
                    }
                    // An explicit "clear clipboard" suppresses exactly one takeover.
                    let no_restore =
                        sn.owner == x11rb::NONE && std::mem::take(&mut st.no_restore);
                    if clip.change_pending(&conn) {
                        continue; // already history: only the current state counts
                    }
                    if sn.owner == x11rb::NONE {
                        // The source is gone: keep its data alive. A copy of it still being
                        // read goes first, so the takeover offers that one.
                        let emptied = sn.subtype == xfixes::SelectionEvent::SET_SELECTION_OWNER;
                        pending_takeover = (!no_restore).then_some((emptied, sn.timestamp));
                        continue;
                    }
                    pending_takeover = None;
                    if let Some(ref w) = work {
                        // Read, checked, decoded and written on the worker thread.
                        w.capture(worker::CaptureJob {
                            gen: clip_gen,
                            owner: sn.owner,
                            selection_time: sn.selection_timestamp,
                            excluded: excluded_apps(&settings),
                            persist: store.persist_unpinned,
                            data_path: store.data_path(),
                        });
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_clear(&conn, &ev);
                    if standalone_serving && ev.selection == clip.clipboard {
                        quit_after = true;
                    }
                }
                Event::MappingNotify(_) => {
                    level3_mask = xkb::level3_mask(&conn, &xkb::CoreKeymap::from_connection(&conn));
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    level3_mask = xkb::level3_mask(&conn, &xkb::CoreKeymap::from_connection(&conn));
                }
                Event::Expose(e) if e.count == 0 && st.shown => {
                    need_repaint = true;
                }
                Event::LeaveNotify(_) if st.shown => {
                    if st.emoji_mode {
                        if emoji_st.hover.is_some() {
                            emoji_st.hover = None;
                            if let Some(ref mut cm) = cursors {
                                cm.set(&conn, pop_win, CursorKind::Arrow);
                            }
                            need_repaint = true;
                        }
                    } else if st.hover.is_some() || st.sb_hover {
                        st.hover = None;
                        st.sb_hover = false;
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Arrow);
                        }
                        need_repaint = true;
                    }
                }
                Event::MotionNotify(e) if st.shown => {
                    let ex = i32::from(e.event_x);
                    let ey = i32::from(e.event_y);
                    if st.emoji_mode {
                        if let Some((sb, grab)) = emoji_st.sb_drag {
                            if e.state.contains(KeyButMask::BUTTON1) {
                                let ly = (ey as f32 / scale).round() as i32;
                                let ns = sb.drag_scroll(ly, grab);
                                if ns != emoji_st.scroll {
                                    emoji_st.scroll = ns;
                                    need_repaint = true;
                                }
                                continue;
                            } else {
                                emoji_st.sb_drag = None;
                                need_repaint = true;
                            }
                        }
                        if emoji_st.filter_edit.dragging && e.state.contains(KeyButMask::BUTTON1) {
                            if let Some(ref mut eng) = text_engine {
                                let sr = emoji_st.search_rect();
                                let sp = emoji::rect_phys(sr, scale);
                                let tx = sp.x + sc(10, scale);
                                let max_w = (sp.w - sc(20, scale)).max(8);
                                if emoji_st.filter_edit.mouse_drag_x(
                                    &emoji_st.filter,
                                    ex - tx,
                                    max_w,
                                    eng,
                                    13.5,
                                    scale,
                                ) {
                                    need_repaint = true;
                                }
                            }
                            if let Some(ref mut cm) = cursors {
                                cm.set(&conn, pop_win, CursorKind::Text);
                            }
                            continue;
                        }
                        let h = if ex >= 0 && ex < st.win_w && ey >= 0 && ey < st.win_h {
                            emoji_st.hit_test(ex, ey, scale)
                        } else {
                            None
                        };
                        if h != emoji_st.hover {
                            emoji_st.hover = h;
                            if let Some(ref mut cm) = cursors {
                                cm.set(
                                    &conn,
                                    pop_win,
                                    match h {
                                        Some(EmojiHit::SearchBox) => CursorKind::Text,
                                        Some(_) => CursorKind::Pointer,
                                        None => CursorKind::Arrow,
                                    },
                                );
                            }
                            need_repaint = true;
                        }
                        continue;
                    }
                    let btn_down =
                        e.state.contains(KeyButMask::BUTTON1) || e.state.contains(KeyButMask::BUTTON2);
                    if st.filter_edit.dragging && e.state.contains(KeyButMask::BUTTON1) {
                        if let Some(ref mut eng) = text_engine {
                            let (tx, right_x, lpx) = if st.layout.modern {
                                let sr = st.layout.search_rect;
                                let right = st
                                    .layout
                                    .search_clear_rect
                                    .map(|r| r.x - sc(6, scale))
                                    .unwrap_or_else(|| sr.right() - sc(10, scale));
                                (sr.x + sc(28, scale), right, 12.5)
                            } else {
                                (sc(render::PAD + 22, scale), st.layout.clear_rect.x - sc(6, scale), 15.0)
                            };
                            let max_w = (right_x - tx).max(sc(12, scale));
                            if st.filter_edit.mouse_drag_x(
                                &st.filter,
                                ex - tx,
                                max_w,
                                eng,
                                lpx,
                                scale,
                            ) {
                                need_repaint = true;
                            }
                        }
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Text);
                        }
                        continue;
                    }
                    if let Some((y0, s0, k)) = st.sb_drag {
                        if btn_down {
                            let next = (s0 as f64 + (ey - y0) as f64 * k).round() as i32;
                            let clamped = next.clamp(0, st.layout.max_scroll());
                            if clamped != st.scroll {
                                st.scroll = clamped;
                                need_repaint = true;
                            }
                            continue;
                        }
                    }
                    if let Some((y0, s0)) = st.content_press {
                        if btn_down {
                            let drag_px = sc(DRAG_START, scale);
                            if st.content_drag || (ey - y0).abs() > drag_px {
                                if !st.content_drag {
                                    st.content_drag = true;
                                    st.pressed = None;
                                    if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Grabbing);
                        }
                                }
                                let clamped = (s0 - (ey - y0)).clamp(0, st.layout.max_scroll());
                                if clamped != st.scroll {
                                    st.scroll = clamped;
                                    need_repaint = true;
                                }
                                continue;
                            }
                        }
                    }
                    let h = if ex >= 0 && ex < st.win_w && ey >= 0 && ey < st.win_h {
                        st.layout.hit_test(ex, ey, st.scroll)
                    } else {
                        None
                    };
                    let sbh = h == Some(HitTarget::Scrollbar);
                    if h != st.hover || sbh != st.sb_hover {
                        st.hover = h;
                        st.sb_hover = sbh;
                        if let Some(
                            HitTarget::Card(i)
                            | HitTarget::Pin(i)
                            | HitTarget::Delete(i)
                            | HitTarget::More(i),
                        ) = h
                        {
                            st.selected = i;
                            st.kb_focus = false;
                        }
                        let cur_kind = match h {
                            Some(HitTarget::Clear) if st.layout.header_enabled => CursorKind::Pointer,
                            Some(HitTarget::SearchBox) => CursorKind::Text,
                            Some(HitTarget::SearchClear)
                            | Some(HitTarget::Tab(_))
                            | Some(HitTarget::Pin(_))
                            | Some(HitTarget::Delete(_))
                            | Some(HitTarget::More(_))
                            | Some(HitTarget::Card(_)) => CursorKind::Pointer,
                            _ => CursorKind::Arrow,
                        };
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, cur_kind);
                        }
                        need_repaint = true;
                    }
                }
                Event::ButtonPress(e) if st.shown => {
                    let ex = i32::from(e.event_x);
                    let ey = i32::from(e.event_y);

                    // Wheel scroll (Button4/5)
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        if st.emoji_mode {
                            let prev = emoji_st.scroll;
                            emoji_st.scroll_by(-dir * 42);
                            if emoji_st.scroll != prev {
                                emoji_st.hover = emoji_st.hit_test(ex, ey, scale);
                                need_repaint = true;
                            }
                        } else {
                            let step = sc(72, scale);
                            let next = (st.scroll - dir * step).clamp(0, st.layout.max_scroll());
                            if next != st.scroll {
                                st.scroll = next;
                                st.hover = st.layout.hit_test(ex, ey, st.scroll);
                                need_repaint = true;
                            }
                        }
                        continue;
                    }

                    // Click outside popup window -> dismiss immediately (1:1 with Qt.Popup)
                    let inside = e.event == pop_win
                        && ex >= 0
                        && ex < st.win_w
                        && ey >= 0
                        && ey < st.win_h;
                    if !inside {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                        if standalone && !standalone_serving {
                            quit_after = true;
                        }
                        continue;
                    }

                    if st.emoji_mode {
                        if e.detail == 1 {
                            let shift = e.state.contains(KeyButMask::SHIFT);
                            match emoji_st.hit_test(ex, ey, scale) {
                                Some(EmojiHit::Tab(i)) => {
                                    emoji_st.set_tab(i);
                                    st.emoji_pressed = None;
                                    need_repaint = true;
                                }
                                Some(EmojiHit::SearchBox) => {
                                    emoji_st.filter_focus = true;
                                    st.emoji_pressed = None;
                                    if let Some(ref mut eng) = text_engine {
                                        let sr = emoji_st.search_rect();
                                        let sp = emoji::rect_phys(sr, scale);
                                        let tx = sp.x + sc(10, scale);
                                        let max_w = (sp.w - sc(20, scale)).max(8);
                                        emoji_st.filter_edit.mouse_press_x(
                                            &emoji_st.filter,
                                            ex - tx,
                                            max_w,
                                            eng,
                                            13.5,
                                            scale,
                                            shift,
                                            Instant::now(),
                                        );
                                    }
                                    need_repaint = true;
                                }
                                Some(EmojiHit::Tone) => {
                                    emoji_st.cycle_tone();
                                    st.emoji_pressed = None;
                                    need_repaint = true;
                                }
                                Some(EmojiHit::Cat(i)) => {
                                    emoji_st.set_cat(i);
                                    st.emoji_pressed = None;
                                    need_repaint = true;
                                }
                                Some(EmojiHit::Cell(i)) => {
                                    emoji_st.filter_focus = false;
                                    emoji_st.sel = i;
                                    st.emoji_pressed = Some(EmojiHit::Cell(i));
                                    need_repaint = true;
                                }
                                Some(EmojiHit::Scrollbar) => {
                                    let lx = (ex as f32 / scale).round() as i32;
                                    let ly = (ey as f32 / scale).round() as i32;
                                    if let Some((sb, (grab, jumped))) = emoji_st
                                        .scrollbar()
                                        .and_then(|sb| sb.on_press(lx, ly).map(|r| (sb, r)))
                                    {
                                        emoji_st.sb_drag = Some((sb, grab));
                                        if let Some(ns) = jumped {
                                            emoji_st.scroll = ns;
                                        }
                                        st.emoji_pressed = None;
                                        need_repaint = true;
                                    }
                                }
                                None => {
                                    st.emoji_pressed = None;
                                }
                            }
                        }
                        continue;
                    }

                    let h = st.layout.hit_test(ex, ey, st.scroll);
                    st.hover = h;

                    // Right-click on card or action buttons -> native context menu
                    if e.detail == 3 {
                        if let Some(
                            HitTarget::Card(ci)
                            | HitTarget::Pin(ci)
                            | HitTarget::Delete(ci)
                            | HitTarget::More(ci),
                        ) = h
                        {
                            st.selected = ci;
                            let item_idx = st.layout.cards[ci].item_idx;
                            theme_cache.refresh();
                            let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                            let rx = i32::from(e.root_x);
                            let ry = i32::from(e.root_y);
                            grabs.take();
                            let mut repaint_cb = || {
                                let _ = surface.present(&conn, pop_win, pop_gc, depth);
                                let _ = conn.flush();
                            };
                            let action = open_card_menu(
                                &conn,
                                screen_num,
                                &mut text_engine,
                                &mut icons,
                                &mut store,
                                item_idx,
                                rx,
                                ry,
                                scale,
                                light,
                                &mut repaint_cb,
                            );
                            grabs = Some(FlyoutGrabs::acquire(&conn, pop_win));
                            match action.as_deref() {
                                Some("delete") => {
                                    if delete_item_maybe_confirm(
                                        item_idx,
                                        &mut store,
                                        &conn,
                                        screen_num,
                                        pop_win,
                                        pop_gc,
                                        depth,
                                        scale,
                                        &mut text_engine,
                                        &mut surface,
                                        &mut theme_cache,
                                        &mut grabs,
                                    ) {
                                        sync_dbus_snap(&store, &tray, String::new());
                                        need_rebuild = true;
                                    }
                                    need_repaint = true;
                                }
                                Some("pin") => {
                                    let cur = store.items.get(item_idx).is_some_and(|i| i.pinned);
                                    st.follow_id = store.items.get(item_idx).map(|i| i.id.clone());
                                    let _ = store.pin_index(item_idx, !cur);
                                    sync_dbus_snap(&store, &tray, String::new());
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("clear") => {
                                    clear_history(&mut store, &settings);
                                    sync_dbus_snap(&store, &tray, String::new());
                                    st.selected = 0;
                                    st.scroll = 0;
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("paste_plain") => {
                                    activate_card(
                                        ci,
                                        true,
                                        &conn,
                                        &mut clip,
                                        &mut store,
                                        &tray,
                                        &mut surface,
                                        &mut thumbs,
                                        &mut icons,
                                        &mut cursors,
                                        &mut grabs,
                                        &mut st,
                                    );
                                    if standalone {
                                        if store.dirty {
                                            store.save();
                                        }
                                        standalone_serving = true;
                                    }
                                }
                                Some("copy_path") => {
                                    if let Some(p) = store.find_screenshot_file(item_idx) {
                                        clip.own_text(&conn, p.clone());
                                        store.add_text(&p);
                                        sync_dbus_snap(&store, &tray, p);
                                        if standalone {
                                            standalone_serving = true;
                                        }
                                        need_rebuild = true;
                                        need_repaint = true;
                                    }
                                }
                                _ => {
                                    need_repaint = true;
                                }
                            }
                        }
                        continue;
                    }

                    // Middle-click -> drag-to-scroll anywhere
                    if e.detail == 2 {
                        st.content_press = Some((ey, st.scroll));
                        st.content_drag = true;
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Grabbing);
                        }
                        continue;
                    }

                    // Left-click
                    if e.detail == 1 {
                        if h == Some(HitTarget::SearchBox) {
                            let shift = e.state.contains(KeyButMask::SHIFT);
                            if let Some(ref mut eng) = text_engine {
                                let (tx, right_x, lpx) = if st.layout.modern {
                                    let sr = st.layout.search_rect;
                                    let right = st
                                        .layout
                                        .search_clear_rect
                                        .map(|r| r.x - sc(6, scale))
                                        .unwrap_or_else(|| sr.right() - sc(10, scale));
                                    (sr.x + sc(28, scale), right, 12.5)
                                } else {
                                    (sc(render::PAD + 22, scale), st.layout.clear_rect.x - sc(6, scale), 15.0)
                                };
                                let max_w = (right_x - tx).max(sc(12, scale));
                                st.filter_edit.mouse_press_x(
                                    &st.filter,
                                    ex - tx,
                                    max_w,
                                    eng,
                                    lpx,
                                    scale,
                                    shift,
                                    Instant::now(),
                                );
                            }
                            st.pressed = None;
                            st.content_press = None;
                            st.content_drag = false;
                            need_repaint = true;
                            continue;
                        }
                        if h == Some(HitTarget::Scrollbar) {
                            if let Some((mut track, mut thumb)) =
                                st.layout.scrollbar_rects(st.scroll, true)
                            {
                                if !thumb.contains(ex, ey) {
                                    let denom = (track.h - thumb.h).max(1) as f64;
                                    let frac = ((ey - track.y - thumb.h / 2) as f64 / denom)
                                        .clamp(0.0, 1.0);
                                    st.scroll = (frac * st.layout.max_scroll() as f64).round() as i32;
                                    if let Some((t2, th2)) =
                                        st.layout.scrollbar_rects(st.scroll, true)
                                    {
                                        track = t2;
                                        thumb = th2;
                                    }
                                }
                                let k = st.layout.max_scroll() as f64 / (track.h - thumb.h).max(1) as f64;
                                st.sb_drag = Some((ey, st.scroll, k));
                                st.sb_hover = true;
                                if let Some(ref mut cm) = cursors {
                                    cm.set(&conn, pop_win, CursorKind::Grabbing);
                                }
                                need_repaint = true;
                            }
                            continue;
                        }
                        st.pressed = h;
                        let is_btn = matches!(
                            h,
                            Some(
                                HitTarget::Clear
                                    | HitTarget::SearchClear
                                    | HitTarget::Tab(_)
                                    | HitTarget::Pin(_)
                                    | HitTarget::Delete(_)
                                    | HitTarget::More(_)
                            )
                        );
                        st.content_press = if is_btn { None } else { Some((ey, st.scroll)) };
                        st.content_drag = false;

                        if let Some(HitTarget::More(ci)) = h {
                            st.selected = ci;
                            let item_idx = st.layout.cards[ci].item_idx;
                            theme_cache.refresh();
                            let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                            let anchor = st
                                .layout
                                .card_rect(ci, st.scroll)
                                .map(|rc| {
                                    let mr = st.layout.more_rect(rc);
                                    (st.win_x + mr.x, st.win_y + mr.bottom())
                                })
                                .unwrap_or((i32::from(e.root_x), i32::from(e.root_y)));
                            paint_now(
                                &conn,
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut theme_cache,
                                &store,
                                &emoji_st,
                                &mut st,
                                false,
                                false,
                            );
                            grabs.take();
                            let mut repaint_cb = || {
                                let _ = surface.present(&conn, pop_win, pop_gc, depth);
                                let _ = conn.flush();
                            };
                            let action = open_card_menu(
                                &conn,
                                screen_num,
                                &mut text_engine,
                                &mut icons,
                                &mut store,
                                item_idx,
                                anchor.0,
                                anchor.1,
                                scale,
                                light,
                                &mut repaint_cb,
                            );
                            st.pressed = None;
                            st.content_press = None;
                            grabs = Some(FlyoutGrabs::acquire(&conn, pop_win));
                            match action.as_deref() {
                                Some("delete") => {
                                    if delete_item_maybe_confirm(
                                        item_idx,
                                        &mut store,
                                        &conn,
                                        screen_num,
                                        pop_win,
                                        pop_gc,
                                        depth,
                                        scale,
                                        &mut text_engine,
                                        &mut surface,
                                        &mut theme_cache,
                                        &mut grabs,
                                    ) {
                                        sync_dbus_snap(&store, &tray, String::new());
                                        need_rebuild = true;
                                    }
                                    need_repaint = true;
                                }
                                Some("pin") => {
                                    let cur = store.items.get(item_idx).is_some_and(|i| i.pinned);
                                    st.follow_id = store.items.get(item_idx).map(|i| i.id.clone());
                                    let _ = store.pin_index(item_idx, !cur);
                                    sync_dbus_snap(&store, &tray, String::new());
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("clear") => {
                                    clear_history(&mut store, &settings);
                                    sync_dbus_snap(&store, &tray, String::new());
                                    st.selected = 0;
                                    st.scroll = 0;
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("paste_plain") => {
                                    activate_card(
                                        ci,
                                        true,
                                        &conn,
                                        &mut clip,
                                        &mut store,
                                        &tray,
                                        &mut surface,
                                        &mut thumbs,
                                        &mut icons,
                                        &mut cursors,
                                        &mut grabs,
                                        &mut st,
                                    );
                                    if standalone {
                                        if store.dirty {
                                            store.save();
                                        }
                                        standalone_serving = true;
                                    }
                                }
                                Some("copy_path") => {
                                    if let Some(p) = store.find_screenshot_file(item_idx) {
                                        clip.own_text(&conn, p.clone());
                                        store.add_text(&p);
                                        sync_dbus_snap(&store, &tray, p);
                                        if standalone {
                                            standalone_serving = true;
                                        }
                                        need_rebuild = true;
                                        need_repaint = true;
                                    }
                                }
                                _ => {
                                    need_repaint = true;
                                }
                            }
                            continue;
                        }
                        need_repaint = true;
                    }
                }
                Event::ButtonRelease(e) if st.shown => {
                    if st.emoji_mode {
                        if e.detail == 1 {
                            if emoji_st.sb_drag.take().is_some() {
                                need_repaint = true;
                                continue;
                            }
                            if emoji_st.filter_edit.dragging {
                                emoji_st.filter_edit.mouse_release();
                                need_repaint = true;
                                continue;
                            }
                            let pressed = st.emoji_pressed.take();
                            if let Some(EmojiHit::Cell(pi)) = pressed {
                                let ex = i32::from(e.event_x);
                                let ey = i32::from(e.event_y);
                                if emoji_st.hit_test(ex, ey, scale) == Some(EmojiHit::Cell(pi)) {
                                    emoji_st.sel = pi;
                                    activate_emoji_item(
                                        pi,
                                        &conn,
                                        &mut clip,
                                        &mut emoji_st,
                                        &mut surface,
                                        &mut thumbs,
                                        &mut icons,
                                        &mut cursors,
                                        &mut grabs,
                                        &mut st,
                                    );
                                    if standalone {
                                        standalone_serving = true;
                                    }
                                } else {
                                    need_repaint = true;
                                }
                            }
                        }
                        continue;
                    }
                    if e.detail == 2 {
                        st.content_press = None;
                        st.content_drag = false;
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Arrow);
                        }
                        continue;
                    }
                    if e.detail != 1 {
                        continue;
                    }
                    if st.filter_edit.dragging {
                        st.filter_edit.mouse_release();
                        need_repaint = true;
                        continue;
                    }
                    let ex = i32::from(e.event_x);
                    let ey = i32::from(e.event_y);
                    let was_drag = st.content_drag || st.sb_drag.is_some();
                    st.content_press = None;
                    st.content_drag = false;
                    if st.sb_drag.is_some() {
                        st.sb_drag = None;
                        st.sb_hover =
                            st.layout.hit_test(ex, ey, st.scroll) == Some(HitTarget::Scrollbar);
                        if let Some(ref mut cm) = cursors {
                            cm.set(&conn, pop_win, CursorKind::Arrow);
                        }
                        need_repaint = true;
                        continue;
                    }
                    let h = st.layout.hit_test(ex, ey, st.scroll);
                    let pressed = st.pressed.take();
                    if !was_drag && h.is_some() && h == pressed {
                        match h {
                            Some(HitTarget::Card(ci)) => {
                                let plain = e.state.contains(KeyButMask::SHIFT);
                                activate_card(
                                    ci,
                                    plain,
                                    &conn,
                                    &mut clip,
                                    &mut store,
                                    &tray,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone {
                                    if store.dirty {
                                        store.save();
                                    }
                                    standalone_serving = true;
                                }
                                continue;
                            }
                            Some(HitTarget::Pin(ci)) => {
                                if let Some(card) = st.layout.cards.get(ci) {
                                    let item_idx = card.item_idx;
                                    let cur = store.items.get(item_idx).is_some_and(|i| i.pinned);
                                    st.follow_id = store.items.get(item_idx).map(|i| i.id.clone());
                                    if store.pin_index(item_idx, !cur).is_ok() {
                                        sync_dbus_snap(&store, &tray, String::new());
                                    }
                                    need_rebuild = true;
                                    keep_top_on_rebuild = true;
                                }
                            }
                            Some(HitTarget::Delete(ci)) => {
                                if let Some(card) = st.layout.cards.get(ci) {
                                    let item_idx = card.item_idx;
                                    if delete_item_maybe_confirm(
                                        item_idx,
                                        &mut store,
                                        &conn,
                                        screen_num,
                                        pop_win,
                                        pop_gc,
                                        depth,
                                        scale,
                                        &mut text_engine,
                                        &mut surface,
                                        &mut theme_cache,
                                        &mut grabs,
                                    ) {
                                        sync_dbus_snap(&store, &tray, String::new());
                                        need_rebuild = true;
                                        keep_top_on_rebuild = true;
                                    }
                                }
                            }
                            Some(HitTarget::Tab(tab)) => {
                                if st.tab != tab {
                                    st.tab = tab;
                                    st.selected = 0;
                                    st.scroll = 0;
                                    st.kb_focus = true;
                                    need_rebuild = true;
                                    keep_top_on_rebuild = true;
                                }
                            }
                            Some(HitTarget::SearchClear) => {
                                if !st.filter.is_empty() {
                                    st.filter.clear();
                                    st.filter_edit.reset();
                                    st.selected = 0;
                                    st.scroll = 0;
                                    st.kb_focus = true;
                                    need_rebuild = true;
                                    keep_top_on_rebuild = true;
                                }
                            }
                            Some(HitTarget::Clear) if st.layout.header_enabled => {
                                if st.layout.header_is_restore {
                                    store.restore_cleared();
                                } else {
                                    clear_history(&mut store, &settings);
                                }
                                sync_dbus_snap(&store, &tray, String::new());
                                st.selected = 0;
                                st.scroll = 0;
                                need_rebuild = true;
                            }
                            _ => {}
                        }
                    }
                    need_repaint = true;
                }
                Event::KeyPress(e) if st.shown => {
                    let kc = e.detail;
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    let meta = e.state.contains(KeyButMask::MOD4);
                    if st.emoji_mode {
                        if phys_keys.is_keycode(kc, XK_ESCAPE) {
                            if !emoji_st.filter.is_empty() {
                                emoji_st.filter.clear();
                                emoji_st.filter_edit.reset();
                                emoji_st.filter_focus = false;
                                emoji_st.sel = 0;
                                emoji_st.scroll = 0;
                                emoji_st.rebuild();
                                need_repaint = true;
                            } else {
                                hide_popup(
                                    &conn,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone && !standalone_serving {
                                    quit_after = true;
                                }
                            }
                        } else if ctrl && phys_keys.is_keycode(kc, XK_A) {
                            if !emoji_st.filter.is_empty() {
                                emoji_st.filter_focus = true;
                                emoji_st.filter_edit.select_all(&emoji_st.filter);
                                need_repaint = true;
                            }
                        } else if ctrl && phys_keys.is_keycode(kc, XK_C) {
                            if let Some(txt) = emoji_st.filter_edit.selected_text(&emoji_st.filter) {
                                clip.own_text(&conn, txt);
                            }
                        } else if ctrl && phys_keys.is_keycode(kc, XK_X) {
                            if let Some(txt) = emoji_st.filter_edit.selected_text(&emoji_st.filter) {
                                clip.own_text(&conn, txt);
                                emoji_st.filter_edit.delete_selection(&mut emoji_st.filter);
                                emoji_st.filter_focus = true;
                                emoji_st.sel = 0;
                                emoji_st.scroll = 0;
                                emoji_st.rebuild();
                                need_repaint = true;
                            }
                        } else if ctrl && phys_keys.is_keycode(kc, XK_V) {
                            if let Some(txt) = clip.read_text_sync(&conn) {
                                if emoji_st.filter_edit.insert_str(&mut emoji_st.filter, &txt) {
                                    emoji_st.filter_focus = true;
                                    emoji_st.sel = 0;
                                    emoji_st.scroll = 0;
                                    emoji_st.rebuild();
                                    need_repaint = true;
                                }
                            }
                        } else if phys_keys.is_keycode(kc, XK_TAB) {
                            let next = if shift {
                                (emoji_st.tab + 2) % 3
                            } else {
                                (emoji_st.tab + 1) % 3
                            };
                            emoji_st.set_tab(next);
                            need_repaint = true;
                        } else if ctrl && phys_keys.is_keycode(kc, XK_T) && emoji_st.tab == 0 {
                            emoji_st.cycle_tone();
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_RETURN)
                            || phys_keys.is_keycode(kc, XK_KP_ENTER)
                        {
                            if !emoji_st.items.is_empty() {
                                activate_emoji_item(
                                    emoji_st.sel,
                                    &conn,
                                    &mut clip,
                                    &mut emoji_st,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone {
                                    standalone_serving = true;
                                }
                            }
                        } else if phys_keys.is_keycode(kc, XK_LEFT) {
                            if emoji_st.filter_focus
                                || shift
                                || (!emoji_st.filter.is_empty()
                                    && emoji_st.filter_edit.sel_range(&emoji_st.filter).is_some())
                            {
                                emoji_st.filter_focus = true;
                                emoji_st.filter_edit.move_left(&emoji_st.filter, shift);
                            } else {
                                emoji_st.move_selection(-1, 0);
                            }
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_RIGHT) {
                            if emoji_st.filter_focus
                                || shift
                                || (!emoji_st.filter.is_empty()
                                    && emoji_st.filter_edit.sel_range(&emoji_st.filter).is_some())
                            {
                                emoji_st.filter_focus = true;
                                emoji_st.filter_edit.move_right(&emoji_st.filter, shift);
                            } else {
                                emoji_st.move_selection(1, 0);
                            }
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_UP) {
                            emoji_st.filter_focus = false;
                            emoji_st.move_selection(0, -1);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_DOWN) {
                            emoji_st.filter_focus = false;
                            emoji_st.move_selection(0, 1);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_PAGE_UP) {
                            emoji_st.filter_focus = false;
                            emoji_st.move_selection(0, -5);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_PAGE_DOWN) {
                            emoji_st.filter_focus = false;
                            emoji_st.move_selection(0, 5);
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_HOME) {
                            if emoji_st.filter_focus || shift {
                                emoji_st.filter_focus = true;
                                emoji_st.filter_edit.move_home(&emoji_st.filter, shift);
                            } else {
                                emoji_st.sel = 0;
                                emoji_st.ensure_selected_visible();
                            }
                            need_repaint = true;
                        } else if phys_keys.is_keycode(kc, XK_END) {
                            if emoji_st.filter_focus || shift {
                                emoji_st.filter_focus = true;
                                emoji_st.filter_edit.move_end(&emoji_st.filter, shift);
                                need_repaint = true;
                            } else if !emoji_st.items.is_empty() {
                                emoji_st.sel = emoji_st.items.len() - 1;
                                emoji_st.ensure_selected_visible();
                                need_repaint = true;
                            }
                        } else if phys_keys.is_keycode(kc, XK_BACKSPACE) {
                            if emoji_st.filter_edit.backspace(&mut emoji_st.filter) {
                                emoji_st.filter_focus = !emoji_st.filter.is_empty();
                                emoji_st.sel = 0;
                                emoji_st.scroll = 0;
                                emoji_st.rebuild();
                                need_repaint = true;
                            }
                        } else if phys_keys.is_keycode(kc, XK_DELETE) {
                            if emoji_st.filter_edit.delete_forward(&mut emoji_st.filter) {
                                emoji_st.filter_focus = !emoji_st.filter.is_empty();
                                emoji_st.sel = 0;
                                emoji_st.scroll = 0;
                                emoji_st.rebuild();
                                need_repaint = true;
                            }
                        } else if !ctrl && !alt && !meta {
                            if let Some(ch) = decode_keysym_char(&conn, kc, e.state, level3_mask) {
                                let mut buf = [0u8; 4];
                                if emoji_st
                                    .filter_edit
                                    .insert_str(&mut emoji_st.filter, ch.encode_utf8(&mut buf))
                                {
                                    emoji_st.filter_focus = true;
                                    emoji_st.sel = 0;
                                    emoji_st.scroll = 0;
                                    emoji_st.rebuild();
                                    need_repaint = true;
                                }
                            }
                        }
                        continue;
                    }
                    let n = st.layout.cards.len();

                    if phys_keys.is_keycode(kc, XK_ESCAPE) {
                        if !st.filter.is_empty() {
                            st.filter.clear();
                            st.filter_edit.reset();
                            st.selected = 0;
                            st.scroll = 0;
                            st.kb_focus = true;
                            need_rebuild = true;
                            keep_top_on_rebuild = true;
                            need_repaint = true;
                            continue;
                        }
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                        if standalone && !standalone_serving {
                            quit_after = true;
                        }
                        continue;
                    }
                    if ctrl && !alt && !meta {
                        if phys_keys.is_keycode(kc, XK_A) {
                            if !st.filter.is_empty() {
                                st.filter_edit.select_all(&st.filter);
                                need_repaint = true;
                            }
                            continue;
                        }
                        if phys_keys.is_keycode(kc, XK_C) {
                            if let Some(txt) = st.filter_edit.selected_text(&st.filter) {
                                clip.own_text(&conn, txt);
                            }
                            continue;
                        }
                        if phys_keys.is_keycode(kc, XK_X) {
                            if let Some(txt) = st.filter_edit.selected_text(&st.filter) {
                                clip.own_text(&conn, txt);
                                st.filter_edit.delete_selection(&mut st.filter);
                                st.selected = 0;
                                st.scroll = 0;
                                st.kb_focus = true;
                                need_rebuild = true;
                                keep_top_on_rebuild = true;
                                need_repaint = true;
                            }
                            continue;
                        }
                        if phys_keys.is_keycode(kc, XK_V) {
                            if let Some(txt) = clip.read_text_sync(&conn) {
                                if st.filter_edit.insert_str(&mut st.filter, &txt) {
                                    st.selected = 0;
                                    st.scroll = 0;
                                    st.kb_focus = true;
                                    need_rebuild = true;
                                    keep_top_on_rebuild = true;
                                    need_repaint = true;
                                }
                            }
                            continue;
                        }
                    }
                    if phys_keys.is_keycode(kc, XK_TAB)
                        && st.layout.modern
                        && !st.layout.tab_rects.is_empty()
                    {
                        let tabs = &st.layout.tab_rects;
                        let cur_i = tabs.iter().position(|(t, _)| *t == st.tab).unwrap_or(0);
                        let next_i = if shift {
                            (cur_i + tabs.len() - 1) % tabs.len()
                        } else {
                            (cur_i + 1) % tabs.len()
                        };
                        st.tab = tabs[next_i].0;
                        st.selected = 0;
                        st.scroll = 0;
                        st.kb_focus = true;
                        need_rebuild = true;
                        keep_top_on_rebuild = true;
                        need_repaint = true;
                        continue;
                    }
                    if phys_keys.is_keycode(kc, XK_F1) {
                        theme_cache.refresh();
                        let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                        grabs.take();
                        let mut repaint_cb = || {
                            let _ = surface.present(&conn, pop_win, pop_gc, depth);
                            let _ = conn.flush();
                        };
                        show_about(
                            &conn,
                            screen_num,
                            pop_win,
                            &mut text_engine,
                            scale,
                            light,
                            &mut repaint_cb,
                        );
                        grabs = Some(FlyoutGrabs::acquire(&conn, pop_win));
                        need_repaint = true;
                        continue;
                    }
                    if phys_keys.is_keycode(kc, XK_RETURN)
                        || phys_keys.is_keycode(kc, XK_KP_ENTER)
                        || (phys_keys.is_keycode(kc, XK_SPACE) && st.filter.is_empty())
                    {
                        if n > 0 {
                            activate_card(
                                st.selected,
                                shift,
                                &conn,
                                &mut clip,
                                &mut store,
                                &tray,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                            if standalone {
                                if store.dirty {
                                    store.save();
                                }
                                standalone_serving = true;
                            }
                        }
                        continue;
                    }
                    // Quick-paste 1..9 requires Ctrl or Alt so typing digits into an empty search
                    // box filters normally instead of hijacking input.
                    let g0 = phys_keys.group0_keysym(kc);
                    if (0x0031..=0x0039).contains(&g0) && n > 0 && (ctrl || alt) && !meta {
                        let slot = (g0 - 0x0031) as usize;
                        let vis = st.layout.visible_indices(st.scroll);
                        if let Some(&card_idx) = vis.get(slot) {
                            activate_card(
                                card_idx,
                                shift,
                                &conn,
                                &mut clip,
                                &mut store,
                                &tray,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                            if standalone {
                                if store.dirty {
                                    store.save();
                                }
                                standalone_serving = true;
                            }
                        }
                        continue;
                    }

                    if phys_keys.is_keycode(kc, XK_UP) && n > 0 {
                        st.selected = st.selected.saturating_sub(1);
                        st.kb_focus = true;
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        need_repaint = true;
                    } else if phys_keys.is_keycode(kc, XK_DOWN) && n > 0 {
                        st.selected = (st.selected + 1).min(n - 1);
                        st.kb_focus = true;
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        need_repaint = true;
                    } else if (phys_keys.is_keycode(kc, XK_PAGE_UP)
                        || phys_keys.is_keycode(kc, XK_PAGE_DOWN))
                        && n > 0
                    {
                        let down = phys_keys.is_keycode(kc, XK_PAGE_DOWN);
                        let page = st.win_h - (st.layout.head_h + sc(render::PAD, scale));
                        let cur_y = st.layout.cards[st.selected].y;
                        let target = if down { cur_y + page } else { cur_y - page };
                        let mut best = st
                            .layout
                            .cards
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, c)| (c.y - target).abs())
                            .map(|(i, _)| i)
                            .unwrap_or(st.selected);
                        if best == st.selected {
                            best = if down {
                                (st.selected + 1).min(n - 1)
                            } else {
                                st.selected.saturating_sub(1)
                            };
                        }
                        st.selected = best;
                        st.kb_focus = true;
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        need_repaint = true;
                    } else if phys_keys.is_keycode(kc, XK_LEFT) {
                        if !st.filter.is_empty() {
                            st.filter_edit.move_left(&st.filter, shift);
                            need_repaint = true;
                        }
                    } else if phys_keys.is_keycode(kc, XK_RIGHT) {
                        if !st.filter.is_empty() {
                            st.filter_edit.move_right(&st.filter, shift);
                            need_repaint = true;
                        }
                    } else if phys_keys.is_keycode(kc, XK_HOME) {
                        if !st.filter.is_empty() || shift {
                            st.filter_edit.move_home(&st.filter, shift);
                            need_repaint = true;
                        } else if n > 0 {
                            st.selected = 0;
                            st.kb_focus = true;
                            st.scroll = st.layout.ensure_visible_scroll(0, st.scroll);
                            need_repaint = true;
                        }
                    } else if phys_keys.is_keycode(kc, XK_END) {
                        if !st.filter.is_empty() || shift {
                            st.filter_edit.move_end(&st.filter, shift);
                            need_repaint = true;
                        } else if n > 0 {
                            st.selected = n - 1;
                            st.kb_focus = true;
                            st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                            need_repaint = true;
                        }
                    } else if phys_keys.is_keycode(kc, XK_DELETE) {
                        if !st.filter.is_empty()
                            && (st.filter_edit.sel_range(&st.filter).is_some()
                                || st.filter_edit.cursor < st.filter.chars().count())
                        {
                            if st.filter_edit.delete_forward(&mut st.filter) {
                                st.selected = 0;
                                st.scroll = 0;
                                st.kb_focus = true;
                                need_rebuild = true;
                                keep_top_on_rebuild = true;
                                need_repaint = true;
                            }
                        } else if n > 0 {
                            let item_idx = st.layout.cards[st.selected].item_idx;
                            if delete_item_maybe_confirm(
                                item_idx,
                                &mut store,
                                &conn,
                                screen_num,
                                pop_win,
                                pop_gc,
                                depth,
                                scale,
                                &mut text_engine,
                                &mut surface,
                                &mut theme_cache,
                                &mut grabs,
                            ) {
                                sync_dbus_snap(&store, &tray, String::new());
                                need_rebuild = true;
                            }
                            need_repaint = true;
                        }
                    } else if (phys_keys.is_keycode(kc, XK_MENU)
                        || (phys_keys.is_keycode(kc, XK_F10) && shift))
                        && n > 0
                    {
                        st.scroll = st.layout.ensure_visible_scroll(st.selected, st.scroll);
                        paint_now(
                            &conn,
                            &mut surface,
                            &mut text_engine,
                            &mut thumbs,
                            &mut icons,
                            &mut theme_cache,
                            &store,
                            &emoji_st,
                            &mut st,
                            false,
                            false,
                        );
                        let item_idx = st.layout.cards[st.selected].item_idx;
                        theme_cache.refresh();
                        let light = theme_cache.snapshot().apps_mode == ThemeMode::Light;
                        let anchor = st
                            .layout
                            .card_rect(st.selected, st.scroll)
                            .map(|rc| {
                                let mr = st.layout.more_rect(rc);
                                (st.win_x + mr.x, st.win_y + mr.bottom())
                            })
                            .unwrap_or((st.win_x + st.win_w - sc(40, scale), st.win_y + sc(60, scale)));
                        grabs.take();
                        let mut repaint_cb = || {
                            let _ = surface.present(&conn, pop_win, pop_gc, depth);
                            let _ = conn.flush();
                        };
                        let action = open_card_menu(
                            &conn,
                            screen_num,
                            &mut text_engine,
                            &mut icons,
                            &mut store,
                            item_idx,
                            anchor.0,
                            anchor.1,
                            scale,
                            light,
                            &mut repaint_cb,
                        );
                        grabs = Some(FlyoutGrabs::acquire(&conn, pop_win));
                        match action.as_deref() {
                            Some("delete") => {
                                if delete_item_maybe_confirm(
                                    item_idx,
                                    &mut store,
                                    &conn,
                                    screen_num,
                                    pop_win,
                                    pop_gc,
                                    depth,
                                    scale,
                                    &mut text_engine,
                                    &mut surface,
                                    &mut theme_cache,
                                    &mut grabs,
                                ) {
                                    sync_dbus_snap(&store, &tray, String::new());
                                    need_rebuild = true;
                                }
                                need_repaint = true;
                            }
                            Some("pin") => {
                                let cur = store.items.get(item_idx).is_some_and(|i| i.pinned);
                                st.follow_id = store.items.get(item_idx).map(|i| i.id.clone());
                                let _ = store.pin_index(item_idx, !cur);
                                sync_dbus_snap(&store, &tray, String::new());
                                need_rebuild = true;
                                need_repaint = true;
                            }
                            Some("clear") => {
                                clear_history(&mut store, &settings);
                                sync_dbus_snap(&store, &tray, String::new());
                                st.selected = 0;
                                st.scroll = 0;
                                need_rebuild = true;
                                need_repaint = true;
                            }
                            Some("paste_plain") => {
                                activate_card(
                                    st.selected,
                                    true,
                                    &conn,
                                    &mut clip,
                                    &mut store,
                                    &tray,
                                    &mut surface,
                                    &mut thumbs,
                                    &mut icons,
                                    &mut cursors,
                                    &mut grabs,
                                    &mut st,
                                );
                                if standalone {
                                    if store.dirty {
                                        store.save();
                                    }
                                    standalone_serving = true;
                                }
                            }
                            Some("copy_path") => {
                                if let Some(p) = store.find_screenshot_file(item_idx) {
                                    clip.own_text(&conn, p.clone());
                                    store.add_text(&p);
                                    sync_dbus_snap(&store, &tray, p);
                                    if standalone {
                                        standalone_serving = true;
                                    }
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                            }
                            _ => {
                                need_repaint = true;
                            }
                        }
                    } else if phys_keys.is_keycode(kc, XK_BACKSPACE) {
                        if st.filter_edit.backspace(&mut st.filter) {
                            st.selected = 0;
                            st.scroll = 0;
                            st.kb_focus = true;
                            need_rebuild = true;
                            keep_top_on_rebuild = true;
                            need_repaint = true;
                        }
                    } else if !ctrl && !alt && !meta {
                        if let Some(ch) = decode_keysym_char(&conn, kc, e.state, level3_mask) {
                            let mut buf = [0u8; 4];
                            if st.filter_edit.insert_str(&mut st.filter, ch.encode_utf8(&mut buf)) {
                                st.selected = 0;
                                st.scroll = 0;
                                st.kb_focus = true;
                                need_rebuild = true;
                                keep_top_on_rebuild = true;
                                need_repaint = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Socket commands (daemon mode)
        let mut settings_changed = false;
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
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
                        let th = theme::current_theme();
                        let mut m = Map::new();
                        m.insert("visible".into(), json!(st.shown));
                        m.insert("items".into(), json!(store.items.len()));
                        m.insert(
                            "pinned".into(),
                            json!(store.items.iter().filter(|i| i.pinned).count()),
                        );
                        m.insert("config_file".into(), json!(cfg_path.to_string_lossy()));
                        m.insert("open_ms".into(), json!((st.open_ms * 100.0).round() / 100.0));
                        m.insert(
                            "grab_keyboard".into(),
                            json!(grabs.as_ref().is_some_and(FlyoutGrabs::has_kbd)),
                        );
                        m.insert(
                            "grab_pointer".into(),
                            json!(grabs.as_ref().is_some_and(FlyoutGrabs::has_ptr)),
                        );
                        m.insert(
                            "shm_bytes".into(),
                            json!(surface.width() * surface.height() * 4),
                        );
                        m.insert(
                            "apps_theme".into(),
                            json!(if th.apps_mode == ThemeMode::Light { "light" } else { "dark" }),
                        );
                        m.insert("ui_style".into(), json!(theme::ui_style().as_str()));
                        m
                    },
                ) {
                    return Some(r);
                }

                let mut parts = trimmed.split('\t');
                let cmd = parts.next().unwrap_or("").to_uppercase();
                match cmd.as_str() {
                    "PING" => Some("OK".into()),
                    "SHOW" => {
                        grabs.take();
                        grabs = show_popup(
                            &mut surface,
                            &mut text_engine,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut wheel,
                            &mut theme_cache,
                            &store,
                            &settings,
                            &mut st,
                            true,
                        );
                        Some("OK".into())
                    }
                    "TOGGLE" => {
                        if st.shown && !st.emoji_mode {
                            hide_popup(
                                &conn,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                        } else {
                            grabs.take();
                            grabs = show_popup(
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut wheel,
                                &mut theme_cache,
                                &store,
                                &settings,
                                &mut st,
                                true,
                            );
                        }
                        Some("OK".into())
                    }
                    "EMOJI" => {
                        grabs.take();
                        grabs = show_emoji_popup(
                            &mut surface,
                            &mut text_engine,
                            &mut cursors,
                            &mut wheel,
                            &mut theme_cache,
                            &settings,
                            &mut emoji_st,
                            &mut st,
                            true,
                        );
                        Some("OK".into())
                    }
                    "EMOJI_TOGGLE" => {
                        if st.shown && st.emoji_mode {
                            hide_popup(
                                &conn,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                        } else {
                            grabs.take();
                            grabs = show_emoji_popup(
                                &mut surface,
                                &mut text_engine,
                                &mut cursors,
                                &mut wheel,
                                &mut theme_cache,
                                &settings,
                                &mut emoji_st,
                                &mut st,
                                true,
                            );
                        }
                        Some("OK".into())
                    }
                    "HIDE" => {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                        Some("OK".into())
                    }
                    "QUIT" => {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                        quit_after = true;
                        Some("OK".into())
                    }
                    "STATS" => {
                        let cards: Vec<Value> = st
                            .layout
                            .cards
                            .iter()
                            .map(|c| json!([c.y - st.scroll, c.h]))
                            .collect();
                        let mut stats = json!({
                            "items": store.items.len(),
                            "pinned": store.items.iter().filter(|i| i.pinned).count(),
                            "visible": st.shown,
                            "grabbed": grabs.as_ref().is_some_and(FlyoutGrabs::has_kbd),
                            "open_ms": [(st.open_ms * 100.0).round() / 100.0],
                            "pid": std::process::id(),
                            "rss_kb": rss_kb(),
                            "shm_bytes": surface.width() * surface.height() * 4,
                            "captures": st.captures,
                            "pastes": st.pastes,
                            "restores": st.restores,
                            "block_primary_paste": block_primary_paste,
                            "raw_buttons": xi2_raw_buttons_selected,
                            "game_mode": game_active,
                            "scale": scale_cell.get(),
                            "rescales": st.rescales,
                            "filter": st.filter,
                            "selected": st.selected,
                            "geometry": [st.win_x, st.win_y, st.win_w, st.win_h],
                            "cards": cards,
                            "scroll": st.scroll,
                            "max_scroll": st.layout.max_scroll(),
                            "ui_style": theme_cache.ui_style().as_str(),
                        });
                        if let Some(previews) = stats_previews(&store, test_mode) {
                            if let Some(obj) = stats.as_object_mut() {
                                obj.insert("previews".into(), Value::Array(previews));
                            }
                        }
                        Some(stats.to_string())
                    }
                    "CLEAR" => {
                        clear_history(&mut store, &settings);
                        sync_dbus_snap(&store, &tray, String::new());
                        st.selected = 0;
                        st.scroll = 0;
                        if st.shown {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                        Some("OK".into())
                    }
                    "RESTORE" => {
                        let n = store.restore_cleared();
                        if n > 0 {
                            sync_dbus_snap(&store, &tray, String::new());
                        }
                        if st.shown {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                        Some(format!("OK {n}"))
                    }
                    "PIN" | "UNPIN" => {
                        let want = cmd == "PIN";
                        let ordered = store.ordered_indices("");
                        let res = parts
                            .next()
                            .ok_or_else(|| "missing argument".to_string())
                            .and_then(|s| s.parse::<usize>().map_err(|_| "bad index".to_string()))
                            .and_then(|disp_i| {
                                let real_i = *ordered
                                    .get(disp_i)
                                    .ok_or_else(|| "no such item".to_string())?;
                                store.pin_index(real_i, want)
                            });
                        match res {
                            Ok(()) => {
                                sync_dbus_snap(&store, &tray, String::new());
                                if st.shown {
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("OK".into())
                            }
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    "FILTER" if test_mode => {
                        st.filter = parts.next().unwrap_or("").to_string();
                        st.selected = 0;
                        st.scroll = 0;
                        st.kb_focus = true;
                        if st.shown {
                            need_rebuild = true;
                            keep_top_on_rebuild = true;
                            need_repaint = true;
                        }
                        Some(format!("OK {}", store.ordered_indices(&st.filter).len()))
                    }
                    "ADD" if test_mode => {
                        let txt = parts.next().unwrap_or("");
                        if store.add_text(txt) {
                            sync_dbus_snap(&store, &tray, String::new());
                        }
                        if st.shown {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                        Some("OK".into())
                    }
                    "ADD_IMG" if test_mode => {
                        let p = parts.next().unwrap_or("");
                        match fs::read(p) {
                            Ok(bytes) if store.add_image_png(&bytes) => {
                                sync_dbus_snap(&store, &tray, String::new());
                                if st.shown {
                                    need_rebuild = true;
                                    need_repaint = true;
                                }
                                Some("OK".into())
                            }
                            _ => Some("ERR invalid png".into()),
                        }
                    }
                    "SHOT" if test_mode => {
                        let p = parts.next().unwrap_or("");
                        if st.shown && (need_rebuild || need_repaint) {
                            paint_now(
                                &conn,
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut theme_cache,
                                &store,
                                &emoji_st,
                                &mut st,
                                need_rebuild,
                                keep_top_on_rebuild,
                            );
                            need_rebuild = false;
                            need_repaint = false;
                        }
                        match surface.save_png(Path::new(p)) {
                            Ok(()) => Some("OK".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    _ => Some("ERR unknown command".into()),
                }
            });
        }

        if quit_after {
            break;
        }

        if let Some(ref tr) = tray {
            for act in tr.drain_actions() {
                let scale = scale_cell.get();
                match act {
                    TrayAction::Toggle(x, y) => {
                        if x > 0 || y > 0 {
                            let s = scale.max(0.5);
                            let lx = (x as f32 / s).round() as i32;
                            let ly = (y as f32 / s).round() as i32;
                            let _ = fs::create_dir_all(&data_root);
                            let _ = store::write_private_bytes(
                                &data_root.join("tray.json"),
                                json!({"x": lx, "y": ly}).to_string().as_bytes(),
                            );
                        }
                        if st.shown && !st.emoji_mode {
                            hide_popup(
                                &conn,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                        } else {
                            grabs.take();
                            grabs = show_popup(
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut wheel,
                                &mut theme_cache,
                                &store,
                                &settings,
                                &mut st,
                                true,
                            );
                        }
                    }
                    TrayAction::DbusSetText(txt, ack) => {
                        if !txt.is_empty() {
                            clip.own_text(&conn, txt.clone());
                            store.add_text(&txt);
                            sync_dbus_snap(&store, &tray, txt);
                            if st.shown && !st.emoji_mode {
                                need_rebuild = true;
                                need_repaint = true;
                            }
                        }
                        if let Some(tx) = ack {
                            let _ = tx.send(());
                        }
                    }
                    TrayAction::DbusShow => {
                        grabs.take();
                        grabs = show_popup(
                            &mut surface,
                            &mut text_engine,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut wheel,
                            &mut theme_cache,
                            &store,
                            &settings,
                            &mut st,
                            true,
                        );
                    }
                    TrayAction::DbusHide => {
                        hide_popup(
                            &conn,
                            &mut surface,
                            &mut thumbs,
                            &mut icons,
                            &mut cursors,
                            &mut grabs,
                            &mut st,
                        );
                    }
                    TrayAction::DbusToggle => {
                        if st.shown && !st.emoji_mode {
                            hide_popup(
                                &conn,
                                &mut surface,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut grabs,
                                &mut st,
                            );
                        } else {
                            grabs.take();
                            grabs = show_popup(
                                &mut surface,
                                &mut text_engine,
                                &mut thumbs,
                                &mut icons,
                                &mut cursors,
                                &mut wheel,
                                &mut theme_cache,
                                &store,
                                &settings,
                                &mut st,
                                true,
                            );
                        }
                    }
                    TrayAction::DbusShowEmoji => {
                        grabs.take();
                        grabs = show_emoji_popup(
                            &mut surface,
                            &mut text_engine,
                            &mut cursors,
                            &mut wheel,
                            &mut theme_cache,
                            &settings,
                            &mut emoji_st,
                            &mut st,
                            true,
                        );
                    }
                    TrayAction::DbusClear => {
                        clear_history(&mut store, &settings);
                        sync_dbus_snap(&store, &tray, String::new());
                        st.selected = 0;
                        st.scroll = 0;
                        if st.shown && !st.emoji_mode {
                            need_rebuild = true;
                            need_repaint = true;
                        }
                    }
                    TrayAction::DbusClearClipboard => {
                        st.no_restore = true;
                        let _ = conn.set_selection_owner(x11rb::NONE, clip.clipboard, x11rb::CURRENT_TIME);
                        let _ = conn.flush();
                        sync_dbus_snap(&store, &tray, String::new());
                    }
                    TrayAction::DbusPin(disp_i, want, ack) => {
                        let ordered = store.ordered_indices("");
                        let ok = ordered
                            .get(disp_i)
                            .and_then(|&real_i| store.pin_index(real_i, want).ok())
                            .is_some();
                        if ok {
                            sync_dbus_snap(&store, &tray, String::new());
                            if st.shown && !st.emoji_mode {
                                need_rebuild = true;
                                need_repaint = true;
                            }
                        }
                        let _ = ack.send(ok);
                    }
                }
            }
        }

        if settings_changed {
            settings = keys.effective(&config::read(&cfg_path));
            store.max_recent = settings
                .get("history_size")
                .and_then(Value::as_u64)
                .unwrap_or(25) as usize;
            store.max_pinned = settings
                .get("pinned_limit")
                .and_then(Value::as_u64)
                .unwrap_or(100) as usize;
            store.budget_bytes = (settings
                .get("size_budget_mb")
                .and_then(Value::as_u64)
                .unwrap_or(256) as usize)
                .saturating_mul(1024 * 1024);
            let persist = persistence_on(&settings);
            store.set_persist_unpinned(persist);
            if !persist {
                store.delete_unpinned_outright();
            }
            store.trim();
            store.save();
            sync_dbus_snap(&store, &tray, String::new());
            if st.shown {
                need_rebuild = true;
                need_repaint = true;
            }
        }

        if ifd_ready {
            if let Some(ref mut w) = watcher {
                let changes = w.drain_changes();
                if changes.iter().any(|c| gm_files.contains(c)) {
                    game_active = game_mode_active(&gm_dir);
                    let want = raw_buttons_wanted(xi2_available, block_primary_paste, game_active);
                    if !standalone && want != xi2_raw_buttons_selected {
                        set_xi2_raw_buttons(&conn, want);
                        xi2_raw_buttons_selected = want;
                        let _ = conn.flush();
                    }
                }
                if changes.iter().any(|c| !gm_files.contains(c)) {
                    settings = keys.effective(&config::read(&cfg_path));
                    let persist = persistence_on(&settings);
                    store.set_persist_unpinned(persist);
                    if !persist {
                        store.delete_unpinned_outright();
                        sync_dbus_snap(&store, &tray, String::new());
                    }
                    let next_block =
                        !primary_paste_enabled_from(&session_cfg_path, &gtk3_cfg_path);
                    if next_block != block_primary_paste {
                        block_primary_paste = next_block;
                        let want =
                            raw_buttons_wanted(xi2_available, block_primary_paste, game_active);
                        if !standalone && want != xi2_raw_buttons_selected {
                            set_xi2_raw_buttons(&conn, want);
                            xi2_raw_buttons_selected = want;
                            let _ = conn.flush();
                        }
                    }
                    let next_locale = i18n::reload_active_locale();
                    let locale_changed = next_locale != locale_sig;
                    if locale_changed {
                        locale_sig = next_locale;
                        window_geom::set_window_title(&conn, pop_win, i18n::tr("Clipboard"));
                        if let Some(ref tr) = tray {
                            tr.refresh_locale();
                        }
                        let _ = conn.flush();
                    }
                    if theme_cache.refresh() {
                        let want_mode =
                            smoothing_to_text_mode(theme_cache.snapshot().font_smoothing);
                        if let Some(ref mut eng) = text_engine {
                            eng.set_mode(want_mode);
                        }
                    }
                    if let Some(ref tr) = tray {
                        tr.refresh_theme_icon();
                    }
                    if st.shown || locale_changed {
                        need_rebuild = true;
                        need_repaint = st.shown;
                    }
                }
            }
        }

        if done_ready || pending_takeover.is_some() {
            done_ready = false;
            // Asked before the results are taken: a capture that ends in between leaves its
            // result for the next round instead of being overtaken by the takeover.
            let busy = work.as_ref().is_some_and(worker::Worker::capturing);
            let done = work.as_ref().map(worker::Worker::take_done).unwrap_or_default();
            let any = !done.is_empty();
            for d in done {
                let worker::Done::Captured(item) = d;
                if item.is_some_and(|p| store.commit(p)) {
                    st.captures += 1;
                    sync_dbus_snap(&store, &tray, String::new());
                    if st.shown && !st.emoji_mode {
                        need_rebuild = true;
                        need_repaint = true;
                    }
                }
            }
            if any {
                shm_surface::trim_heap();
            }
            if !busy {
                if let Some((emptied, time)) = pending_takeover.take() {
                    if capture::take_over(&conn, &mut clip, &store, emptied, time) {
                        st.restores += 1;
                    }
                }
            }
        }

        if (need_repaint || need_rebuild) && st.shown {
            paint_now(
                &conn,
                &mut surface,
                &mut text_engine,
                &mut thumbs,
                &mut icons,
                &mut theme_cache,
                &store,
                &emoji_st,
                &mut st,
                need_rebuild,
                keep_top_on_rebuild,
            );
        }

        clip.expire(&conn);
        let _ = conn.flush();
        if clip.stash_pending(&conn) {
            lw_ready = false;
            ifd_ready = false;
            continue;
        }

        // ZERO idle wakeups (unless a large paste is being served): wait indefinitely on X11 + Unix socket listener + active clients + inotify + tray wake pipe!
        pfds.clear();
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if sfd >= 0 {
            pfds.push(libc::pollfd {
                fd: sfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let ifd_idx = if ifd >= 0 {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: ifd,
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        if tfd >= 0 {
            pfds.push(libc::pollfd {
                fd: tfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let lw_idx = if lw_rd >= 0 {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: lw_rd,
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        let done_idx = work.as_ref().map(|w| {
            pfds.push(libc::pollfd {
                fd: w.done_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            pfds.len() - 1
        });
        let mut poll_ms = clip.poll_timeout_ms();
        if st.shown && grabs.as_ref().is_some_and(|g| !g.has_ptr()) {
            poll_ms = if poll_ms < 0 { 50 } else { poll_ms.min(50) };
        }
        if st.shown && !standalone {
            let lock_ms = lock_check_at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(10, 500) as i32;
            poll_ms = if poll_ms < 0 {
                lock_ms
            } else {
                poll_ms.min(lock_ms)
            };
        }
        let rc = unsafe {
            libc::poll(
                pfds.as_mut_ptr(),
                pfds.len() as libc::nfds_t,
                poll_ms,
            )
        };
        if rc > 0 {
            ifd_ready = ifd_idx.is_some_and(|i| pfds[i].revents != 0);
            lw_ready = lw_idx.is_some_and(|i| pfds[i].revents != 0);
            done_ready = done_idx.is_some_and(|i| pfds[i].revents != 0);
        } else {
            ifd_ready = false;
            lw_ready = false;
        }
    }

    drop(lock_watch);
    if lw_rd >= 0 {
        unsafe {
            libc::close(lw_rd);
        }
    }
    if lw_wr >= 0 {
        unsafe {
            libc::close(lw_wr);
        }
    }
    // Writes go back to this thread; what the worker finished still joins the history.
    store.set_index_sink(None);
    if let Some(w) = work.take() {
        for worker::Done::Captured(item) in w.finish() {
            if let Some(p) = item {
                store.commit(p);
            }
        }
    }
    if !standalone && settings.get("persistence").and_then(Value::as_bool) == Some(false) {
        store.delete_unpinned_outright();
    }
    if store.dirty {
        store.save();
    }
    hide_popup(
        &conn,
        &mut surface,
        &mut thumbs,
        &mut icons,
        &mut cursors,
        &mut grabs,
        &mut st,
    );
    if let Some(ref mut cm) = cursors {
        cm.release(&conn);
    }
    let _ = conn.destroy_window(pop_win);
    let _ = conn.destroy_window(owner_win);
    let _ = conn.free_gc(pop_gc);
    let _ = conn.flush();
    0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipCliAction {
    Help,
    Hook,
    Daemon,
    Standalone(Option<PathBuf>, bool),
    Show,
    Toggle,
    Emoji { toggle: bool },
    Hide,
    Quit,
    Restart,
    Stats,
    Clear,
    Restore,
    Pin(Option<String>),
    Unpin(Option<String>),
    Unknown(String),
}

pub fn parse_cli_action(args: &[String]) -> ClipCliAction {
    if args.iter().any(|s| s == "-h" || s == "--help") {
        return ClipCliAction::Help;
    }
    let a0 = args.first().map(String::as_str).unwrap_or("--show");
    if matches!(a0, "--status" | "--get" | "--set" | "--keys") {
        return ClipCliAction::Hook;
    }
    if args.iter().any(|a| a == "--emoji") {
        if a0 == "--standalone" {
            let shot = args
                .windows(2)
                .find(|w| w[0] == "--shot")
                .map(|w| PathBuf::from(&w[1]));
            return ClipCliAction::Standalone(shot, true);
        }
        let toggle = args.iter().any(|a| a == "--toggle");
        return ClipCliAction::Emoji { toggle };
    }
    match a0 {
        "--daemon" => ClipCliAction::Daemon,
        "--standalone" => {
            let shot = args
                .windows(2)
                .find(|w| w[0] == "--shot")
                .map(|w| PathBuf::from(&w[1]));
            ClipCliAction::Standalone(shot, false)
        }
        "--show" => ClipCliAction::Show,
        "--toggle" => ClipCliAction::Toggle,
        "--hide" => ClipCliAction::Hide,
        "--quit" => ClipCliAction::Quit,
        "--restart" => ClipCliAction::Restart,
        "--stats" => ClipCliAction::Stats,
        "--clear" => ClipCliAction::Clear,
        "--restore" => ClipCliAction::Restore,
        "--pin" => ClipCliAction::Pin(args.get(1).cloned()),
        "--unpin" => ClipCliAction::Unpin(args.get(1).cloned()),
        other => ClipCliAction::Unknown(other.to_string()),
    }
}

fn spawn_detached_daemon() -> bool {
    let mut cmd = paths::self_command("nfua-clipboard");
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    paths::spawn_reaped(&mut cmd).is_ok()
}

fn cmd_restart(sock: &Path) -> i32 {
    if (nfua_common_rs::agent_gate::current_env_is_agent()
        || !nfua_common_rs::agent_gate::agent_env_keys().is_empty())
        && env::var("NFUA_CLIPBOARD_SERVER")
            .map(|v| v.is_empty())
            .unwrap_or(true)
    {
        eprintln!(
            "nfua-clipboard: --restart refused inside an automation session without $NFUA_CLIPBOARD_SERVER"
        );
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
        eprintln!("nfua-clipboard: restart failed");
        return 1;
    }
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2 {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(200)),
            AskResult::Reply(_)
        ) {
            println!("nfua-clipboard: restarted");
            return 0;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    eprintln!("nfua-clipboard: restart timed out");
    1
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    let action = parse_cli_action(&args);
    let keys = key_table();
    let sock = socket_path();

    match action {
        ClipCliAction::Help => {
            println!(
                "usage: nfua-clipboard-rs [--daemon | --show | --toggle | --emoji [--toggle] | --hide | --standalone [--emoji] [--shot FILE] | --status | --stats | --get K | --set K=V | --keys [--json] | --pin N | --unpin N | --clear | --restore | --quit | --restart]"
            );
            std::process::exit(0);
        }
        ClipCliAction::Hook => {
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
                    let st = ClipStore::open(data_dir(), 25, 100, 256);
                    let th = theme::current_theme();
                    let mut m = Map::new();
                    m.insert("visible".into(), json!(false));
                    m.insert("items".into(), json!(st.items.len()));
                    m.insert(
                        "pinned".into(),
                        json!(st.items.iter().filter(|i| i.pinned).count()),
                    );
                    m.insert("config_file".into(), json!(config_path().to_string_lossy()));
                    m.insert(
                        "apps_theme".into(),
                        json!(if th.apps_mode == ThemeMode::Light { "light" } else { "dark" }),
                    );
                    m.insert("ui_style".into(), json!(theme::ui_style().as_str()));
                    m
                },
                || ipc::lock_pid(APP),
                &mut out,
                &mut err,
            )
            .unwrap_or(2);
            std::process::exit(rc);
        }
        ClipCliAction::Daemon => std::process::exit(run_runtime(false, false, false, None)),
        ClipCliAction::Standalone(shot, emoji) => {
            std::process::exit(run_runtime(true, emoji, true, shot));
        }
        ClipCliAction::Show => {
            if matches!(ipc::ask(&sock, "SHOW", Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            std::process::exit(run_runtime(true, false, false, None));
        }
        ClipCliAction::Toggle => {
            if matches!(ipc::ask(&sock, "TOGGLE", Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            std::process::exit(run_runtime(true, false, false, None));
        }
        ClipCliAction::Emoji { toggle } => {
            let cmd = if toggle { "EMOJI_TOGGLE" } else { "EMOJI" };
            if matches!(ipc::ask(&sock, cmd, Duration::from_secs(3)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            std::process::exit(run_runtime(true, true, false, None));
        }
        ClipCliAction::Hide => {
            let _ = ipc::ask(&sock, "HIDE", Duration::from_secs(2));
            std::process::exit(0);
        }
        ClipCliAction::Quit => {
            let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
            std::process::exit(0);
        }
        ClipCliAction::Restart => std::process::exit(cmd_restart(&sock)),
        ClipCliAction::Stats => {
            if let AskResult::Reply(r) = ipc::ask(&sock, "STATS", Duration::from_secs(2)) {
                println!("{r}");
                std::process::exit(0);
            }
            eprintln!("nfua-clipboard: daemon not running");
            std::process::exit(1);
        }
        ClipCliAction::Clear => {
            if matches!(ipc::ask(&sock, "CLEAR", Duration::from_secs(2)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            eprintln!("nfua-clipboard: daemon not running");
            std::process::exit(1);
        }
        ClipCliAction::Restore => {
            if matches!(ipc::ask(&sock, "RESTORE", Duration::from_secs(2)), AskResult::Reply(_)) {
                std::process::exit(0);
            }
            eprintln!("nfua-clipboard: daemon not running");
            std::process::exit(1);
        }
        ClipCliAction::Pin(ref n_opt) | ClipCliAction::Unpin(ref n_opt) => {
            let is_pin = matches!(action, ClipCliAction::Pin(_));
            let flag = if is_pin { "--pin" } else { "--unpin" };
            let Some(n) = n_opt.as_ref() else {
                eprintln!("nfua-clipboard: {flag} requires index N");
                std::process::exit(2);
            };
            let cmd = if is_pin { "PIN" } else { "UNPIN" };
            match ipc::ask(&sock, &format!("{cmd}\t{n}"), Duration::from_secs(2)) {
                AskResult::Reply(r) if r == "OK" => std::process::exit(0),
                AskResult::Reply(r) => {
                    eprintln!("nfua-clipboard: {r}");
                    std::process::exit(1);
                }
                _ => {
                    eprintln!("nfua-clipboard: daemon not running");
                    std::process::exit(1);
                }
            }
        }
        ClipCliAction::Unknown(other) => {
            eprintln!("nfua-clipboard: unknown argument: {other}");
            std::process::exit(2);
        }
    }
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

    #[test]
    fn test_decode_key_row_groups_caps_altgr_and_malformed() {
        const G2: u16 = 1 << 13;
        const SHIFT: u16 = 1;
        const LOCK: u16 = 2;
        const MOD5: u16 = 1 << 7;
        // us,ua row for the key `g`: [g G г Г] + AltGr level 3/4 of group 2 packed in cols 4/5.
        let row = || vec![0x0067, 0x0047, 0x06c7, 0x06e7, 0x06ad, 0x06bd];
        assert_eq!(decode_key_row(42, 6, row(), 0, MOD5), Some('g'));
        assert_eq!(decode_key_row(42, 6, row(), SHIFT, MOD5), Some('G'));
        assert_eq!(decode_key_row(42, 6, row(), G2, MOD5), Some('г'));
        assert_eq!(decode_key_row(42, 6, row(), G2 | LOCK, MOD5), Some('Г'));
        assert_eq!(decode_key_row(42, 6, row(), G2 | SHIFT | LOCK, MOD5), Some('г'));
        assert_eq!(decode_key_row(42, 6, row(), G2 | MOD5, MOD5), Some('ґ'));
        assert_eq!(decode_key_row(42, 6, row(), G2 | MOD5 | SHIFT, MOD5), Some('Ґ'));
        // Unicode keysym, function key, control code point, empty / truncated rows.
        assert_eq!(decode_key_row(42, 2, vec![0x0100_0404, 0], 0, MOD5), Some('Є'));
        assert_eq!(decode_key_row(9, 2, vec![0xff1b, 0], 0, MOD5), None);
        assert_eq!(decode_key_row(9, 2, vec![0x0100_0007, 0], 0, MOD5), None);
        assert_eq!(decode_key_row(42, 0, vec![], 0, MOD5), None);
        assert_eq!(decode_key_row(42, 4, vec![], G2 | SHIFT, MOD5), None);
        assert_eq!(decode_key_row(42, 4, vec![0x0061], G2 | SHIFT, 0), Some('A'));
        // Legacy keysyms outside the Ukrainian alphabet (0x06d9, 0x06dc, 0x06df, 0x06a3) decode to
        // nothing: the shared table carries the Ukrainian letters only.
        for ks in [0x06d9u32, 0x06dc, 0x06df, 0x06a3] {
            assert_eq!(decode_key_row(42, 2, vec![ks, 0], 0, MOD5), None, "{ks:#x}");
        }
    }

    #[test]
    fn test_cli_emoji_and_restart_parsing() {
        assert_eq!(
            parse_cli_action(&["--emoji".into()]),
            ClipCliAction::Emoji { toggle: false }
        );
        assert_eq!(
            parse_cli_action(&["--emoji".into(), "--toggle".into()]),
            ClipCliAction::Emoji { toggle: true }
        );
        assert_eq!(
            parse_cli_action(&["--toggle".into(), "--emoji".into()]),
            ClipCliAction::Emoji { toggle: true }
        );
        assert_eq!(
            parse_cli_action(&["--restart".into()]),
            ClipCliAction::Restart
        );
        assert_eq!(
            parse_cli_action(&["--daemon".into()]),
            ClipCliAction::Daemon
        );
    }

    #[test]
    fn test_primary_paste_enabled_follows_session_and_gtk3() {
        let dir = env::temp_dir().join(format!("nfua-clip-pp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sess = dir.join("session.json");
        let gtk3 = dir.join("settings.ini");

        assert!(primary_paste_enabled_from(&sess, &gtk3));
        fs::write(&gtk3, "[Settings]\ngtk-enable-primary-paste=false\n").unwrap();
        assert!(!primary_paste_enabled_from(&sess, &gtk3));
        fs::write(&sess, r#"{"xsettings_extra":{"Gtk/EnablePrimaryPaste":1}}"#).unwrap();
        assert!(primary_paste_enabled_from(&sess, &gtk3));
        fs::write(&sess, r#"{"xsettings_extra":{"Gtk/EnablePrimaryPaste":0}}"#).unwrap();
        assert!(!primary_paste_enabled_from(&sess, &gtk3));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_i18n_uk_clipboard_and_emoji_labels() {
        let _lg = crate::test_locale_guard("uk");
        assert_eq!(i18n::tr("Clipboard"), "Буфер обміну");
        assert_eq!(i18n::tr("Clipboard history"), "Журнал буфера обміну");
        assert_eq!(FilterTab::All.label(), "Усі");
        assert_eq!(FilterTab::Pinned.label(), "Закріплені");
        assert_eq!(FilterTab::Images.label(), "Зображення");
        assert_eq!(FilterTab::Files.label(), "Файли");
        assert_eq!(i18n::tr("Type to filter clipboard…"), "Введіть текст для фільтрування буфера обміну…");

        let dir = env::temp_dir().join(format!("nfua-clip-i18n-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 10, 10, 16);
        let mut te = TextEngine::new(None);
        st.add_text("alpha");
        let lay = PopupLayout::build(&st, "", FilterTab::All, &mut te, 2.0, 2160, true);
        assert_eq!(lay.header_label, "Очистити все");
        assert!(!lay.header_is_restore);

        st.clear_unpinned();
        let lay_rest = PopupLayout::build(&st, "", FilterTab::All, &mut te, 2.0, 2160, true);
        assert_eq!(lay_rest.header_label, "Відновити");
        assert!(lay_rest.header_is_restore);

        let est = EmojiPickerState::open(dir.clone());
        let cats = est.cat_headers();
        assert_eq!(cats[0].0.as_ref(), "Нещодавні");
        assert_eq!(cats[1].0.as_ref(), "Смайлики");
        let _ = fs::remove_dir_all(&dir);
        let _ = i18n::set_active_locale("en");
    }

    #[test]
    fn test_default_excluded_apps_and_stats_previews_gating() {
        let keys = key_table();
        let eff = keys.effective(&Map::new());
        let excluded: Vec<String> = eff
            .get("excluded_apps")
            .and_then(Value::as_array)
            .expect("excluded_apps array")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        for expected in DEFAULT_EXCLUDED_APPS {
            assert!(
                excluded.iter().any(|x| x == expected),
                "missing default excluded app: {expected}"
            );
        }

        let dir = env::temp_dir().join(format!("nfua-clip-stats-gate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 10, 10, 16);
        st.add_text("top-secret-password");
        assert!(stats_previews(&st, false).is_none());
        let test_prevs = stats_previews(&st, true).expect("previews present in test_mode");
        assert_eq!(test_prevs.len(), 1);
        assert_eq!(test_prevs[0][2], json!("top-secret-password"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_clipboard_and_emoji_filter_full_editing_mouse_and_ukrainian() {
        use nfua_common_rs::text::FontRole;
        let mut eng = TextEngine::new(None).expect("UI font");
        let mut filter = String::from("привіт clipboard_42");
        let mut ed = FilterEditState::default();
        ed.cursor = filter.chars().count();
        let t0 = Instant::now();

        // Shift+Left / Home / End selection & replacement
        ed.move_home(&filter, false);
        assert_eq!(ed.cursor, 0);
        ed.move_right(&filter, true);
        ed.move_right(&filter, true);
        assert_eq!(ed.selected_text(&filter).as_deref(), Some("пр"));
        assert!(ed.insert_str(&mut filter, "Пр"));
        assert_eq!(filter, "Привіт clipboard_42");
        assert_eq!(ed.cursor, 2);

        // Mouse click-to-place caret, drag highlight, double-click word, triple-click all
        let x7 = eng.measure_width(
            &filter[..FilterEditState::byte_idx(&filter, 7)],
            12.5,
            2.0,
            FontRole::UiRegular,
        );
        let x16 = eng.measure_width(
            &filter[..FilterEditState::byte_idx(&filter, 16)],
            12.5,
            2.0,
            FontRole::UiRegular,
        );
        ed.mouse_press_x(&filter, x7, 600, &mut eng, 12.5, 2.0, false, t0);
        assert_eq!(ed.cursor, 7);
        assert!(ed.dragging);
        assert!(ed.mouse_drag_x(&filter, x16, 600, &mut eng, 12.5, 2.0));
        assert_eq!(ed.selected_text(&filter).as_deref(), Some("clipboard"));
        ed.mouse_release();

        // Shift+click extends to end of string
        let x_end = eng.measure_width(&filter, 12.5, 2.0, FontRole::UiRegular);
        ed.mouse_press_x(
            &filter,
            x_end,
            600,
            &mut eng,
            12.5,
            2.0,
            true,
            t0 + Duration::from_millis(600),
        );
        assert_eq!(ed.selected_text(&filter).as_deref(), Some("clipboard_42"));
        ed.mouse_release();

        // Double-click selects Ukrainian word "Привіт"
        let t1 = t0 + Duration::from_millis(1200);
        let x2 = eng.measure_width(
            &filter[..FilterEditState::byte_idx(&filter, 2)],
            12.5,
            2.0,
            FontRole::UiRegular,
        );
        ed.mouse_press_x(&filter, x2, 600, &mut eng, 12.5, 2.0, false, t1);
        ed.mouse_press_x(
            &filter,
            x2,
            600,
            &mut eng,
            12.5,
            2.0,
            false,
            t1 + Duration::from_millis(100),
        );
        assert_eq!(ed.selected_text(&filter).as_deref(), Some("Привіт"));

        // Triple-click selects all, Backspace clears all
        ed.mouse_press_x(
            &filter,
            x2,
            600,
            &mut eng,
            12.5,
            2.0,
            false,
            t1 + Duration::from_millis(200),
        );
        assert_eq!(ed.selected_text(&filter).as_deref(), Some("Привіт clipboard_42"));
        assert!(ed.backspace(&mut filter));
        assert!(filter.is_empty());

        // Emoji search box hit test
        let dir = env::temp_dir().join(format!("nfua-clip-emoji-hit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let est = EmojiPickerState::open(dir.clone());
        let sr = est.search_rect();
        assert_eq!(
            est.hit_test((sr.x + 20) * 2, (sr.y + 10) * 2, 2.0),
            Some(EmojiHit::SearchBox)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_window_scale_live_switch_preserves_filter_and_recomputes_layout() {
        use nfua_common_rs::monitor_scale::WindowScaleValue;
        let dir = env::temp_dir().join(format!("nfua-clip-scale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = ClipStore::open(dir.clone(), 50, 50, 32);
        let _ = store.add_text("hello per-monitor DPI");
        let mut te = TextEngine::new(None);
        let mut ws = WindowScale::detached(11, 2.0);
        let filter = "hello".to_string();
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws.apply(WindowScaleValue { pct, gen: 1, monitor: 1 }).expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            let lay = PopupLayout::build(
                &store,
                &filter,
                FilterTab::All,
                &mut te,
                ch.new,
                1080,
                true,
            );
            assert!(lay.width > 0 && lay.height > 0);
            assert_eq!(lay.cards.len(), 1);
        }
        let src = include_str!("lib.rs");
        let code = src.split("\n#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, pop_win, scale_cell.get())"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
        let _ = fs::remove_dir_all(&dir);
    }
}
