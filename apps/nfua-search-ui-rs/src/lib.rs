//! `nfua-search-ui-rs`: Drop-in Rust Super+S Instant Search Flyout daemon (`< 6 MB` hidden RSS,
//! `< 10 ms` show latency, 1:1 pixel & behavior parity with `nfua-search` at 200% HiDPI).
//!
//! Connects directly to Python `searchd.py` OR Rust `nfua-searchd-rs` over the canonical
//! JSON-lines Unix socket protocol, with instant inline math evaluation and offline catalog
//! fallback, MIT-SHM zero-flicker presentation, HiDPI themed Xcursors, US + Ukrainian typing,
//! `ClipboardManager`, `WheelCoalescer`, `show_context_menu_with_expose`, and RAII grabs.

mod glyphs;
mod keymap;
mod model;
mod placement;
#[path = "../../nfua-searchd-rs/src/power_cmd.rs"]
mod power_cmd;
mod protocol;
mod render;

use std::collections::HashMap;
use std::env;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config as common_cfg;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::glass::{
    self, PopupGlassCache, WallpaperBlurReader, ATOM_FULLSCREEN_ACTIVE, ATOM_GLASS_BACKDROP_GEN,
    ATOM_WALLPAPER_BLUR_SEQ,
};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::monitor_scale;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, create_popup_window, detect_scale_strict, ShmSurface};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode, UiStyle};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ClipOrdering, ConfigureWindowAux, ConnectionExt, EventMask,
    InputFocus, Rectangle, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::glyphs::ThumbCache;
use crate::keymap::{
    mapping_reload_needed,
    MultiGroupKeymap, XK_BACKSPACE, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_ISO_LEFT_TAB, XK_KP_ENTER, XK_LEFT, XK_PAGE_DOWN, XK_PAGE_UP, XK_RETURN, XK_RIGHT, XK_TAB,
    XK_UP,
};
use crate::model::{
    build_actions, build_rows, index_status_text, item_location, pin_fail_deadline, ActionItem,
    DaemonStatus, HitKind, HitZone, HomeResponse, Launcher, LayoutMetrics, RectI, Row, RowKind,
    SearchItem, SearchResponse, COMPACT_METRICS, FULL_METRICS, TABS,
};
use crate::placement::{
    box_edge, choose_layout_mode, compact_size, place_physical_with_gap, read_taskbar_geometry,
    work_area, BarEdge, LayoutMode, TaskbarGeom, UiConfig, MODERN_FLOAT_GAP_LPX,
};
use crate::protocol::{flyout_socket_path, SearchReply, SearchdLink};
use crate::render::{
    box_char_index_at, compute_panel_regions, pill_char_index_at, render_flyout_with_glass,
    render_pill_overlay, slice_chars, PanelRegions, PillRenderCtx, RenderCtx,
};

const APP: &str = "nfua-search-flyout";
const GRAB_RETRY_MS: u64 = 15;

const HELP: &str = "\
nfua-search-ui-rs: drop-in Rust Super+S Search flyout for NFUA OS.

    nfua-search-ui-rs                     toggle the flyout (Super+S)
    nfua-search-ui-rs --show              open the flyout
    nfua-search-ui-rs --toggle            toggle the flyout
    nfua-search-ui-rs --pill-rect X,Y,W,H open inline over taskbar search pill
    nfua-search-ui-rs --query TEXT        open the flyout with TEXT typed in
    nfua-search-ui-rs --daemon            start the hidden pre-loaded flyout daemon
    nfua-search-ui-rs --standalone        run inline and show immediately
    nfua-search-ui-rs --hide              hide the flyout
    nfua-search-ui-rs --quit              stop the flyout daemon
    nfua-search-ui-rs --stats             print flyout state & latency stats (JSON)
    nfua-search-ui-rs --status|--get KEY|--set KEY=VAL|--keys [--json]
    nfua-search-ui-rs --help | -h         show this help";

/// Parse `--pill-rect X,Y,W,H` or IPC `PILL_RECT X,Y,W,H` / `SHOW_PILL X Y W H`.
pub fn parse_pill_rect(s: &str) -> Option<(i32, i32, u32, u32)> {
    let parts: Vec<&str> = s
        .trim()
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() != 4 {
        return None;
    }
    let x = parts[0].parse::<i32>().ok()?;
    let y = parts[1].parse::<i32>().ok()?;
    let w = parts[2].parse::<i32>().ok()?;
    let h = parts[3].parse::<i32>().ok()?;
    if w <= 0 || h <= 0 || w > 16384 || h > 4096 {
        return None;
    }
    Some((x, y, w as u32, h as u32))
}

fn read_taskbar_pill_style() -> (Option<(u8, u8, u8)>, String) {
    let p = paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskbar")
        .join("config.json");
    let map = common_cfg::read(&p);
    let tb_bg = map
        .get("colors")
        .and_then(Value::as_object)
        .and_then(|c| c.get("background"))
        .and_then(Value::as_str)
        .and_then(theme::hex_to_rgb);
    let shell_bg = if tb_bg.is_none() {
        common_cfg::read(&theme::theme_file())
            .get("taskbar_bg")
            .and_then(Value::as_str)
            .and_then(theme::hex_to_rgb)
    } else {
        None
    };
    let placeholder = map
        .get("search")
        .and_then(Value::as_object)
        .and_then(|s| s.get("box_text"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| i18n::tr_dyn(s).into_owned())
        .unwrap_or_else(|| i18n::tr("Type here to search").to_string());
    (tb_bg.or(shell_bg), placeholder)
}

fn read_theme_custom_colors() -> Map<String, Value> {
    common_cfg::read(&theme::theme_file())
        .get("modern_colors")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// A left press on an activatable target (row, home tile, preview action) waiting for its release.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PressArm {
    hit: HitKind,
    /// Key of the item selected at press time: an async result refresh between press and
    /// release must not activate a different item that now sits under the same row index.
    key: Option<String>,
}

/// Click-on-release rule: the press and the release must land on the same activatable target,
/// and the selected item must still be the one that was pressed. Dragging away cancels.
fn release_completes_click(armed: Option<&PressArm>, released: Option<HitKind>, key_now: Option<&str>) -> bool {
    let Some(arm) = armed else {
        return false;
    };
    if released != Some(arm.hit) || arm.key.as_deref() != key_now {
        return false;
    }
    matches!(arm.hit, HitKind::Row(_) | HitKind::Tile(_, _) | HitKind::Act(_))
}

/// Turn clipboard text into a one-line query: every control character (newline, CR, tab,
/// form feed...) becomes a plain space, so no invisible characters end up in the box or in
/// the web-search URL; trimmed and capped at 300 characters.
/// Longest query (in chars) the box accepts from typing, paste or IPC.
const MAX_QUERY_CHARS: usize = 300;

/// One-line query text: control chars become spaces, capped at `MAX_QUERY_CHARS`.
fn sanitize_query(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_QUERY_CHARS)
        .collect()
}

fn clean_pasted_query(raw: &str) -> String {
    let one_line: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    one_line.trim().chars().take(MAX_QUERY_CHARS).collect()
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_sig as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_sig as *const () as usize as libc::sighandler_t,
        );
    }
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "memory_cap",
        KeySpec::word(
            "auto",
            &["auto", "on", "off"],
            "Low-RAM memory cap mode (auto / on / off)",
        ),
    );
    t.insert(
        "flyout.layout",
        KeySpec::word(
            "auto",
            &["auto", "full", "compact"],
            "Search flyout size (auto / full / compact)",
        ),
    );
    t
}

/// Apply an X11 SHAPE rounded-corner bounding mask (works with xfwm4 compositor OFF).
/// Passing `radius_px <= 0` resets the window to a full sharp rectangle (Classic mode).
fn apply_window_shape(conn: &RustConnection, win: Window, w: i32, h: i32, radius_px: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius_px.min(w / 2).min(h / 2);
    if r <= 0 {
        let full = [Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        }];
        let _ = shape::rectangles(
            conn,
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::YX_BANDED,
            win,
            0,
            0,
            &full,
        );
        return;
    }
    let mut rects: Vec<Rectangle> = Vec::with_capacity((r as usize) * 2 + 1);
    let rf = r as f32;
    for row in 0..r {
        let dy = rf - (row as f32 + 0.5);
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor() as i32;
        let rw = (w - 2 * dx).max(1);
        rects.push(Rectangle {
            x: dx as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    if h > 2 * r {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: (h - 2 * r) as u16,
        });
    }
    for i in 0..r {
        let row = h - r + i;
        let dy = i as f32 + 0.5;
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor() as i32;
        let rw = (w - 2 * dx).max(1);
        rects.push(Rectangle {
            x: dx as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = shape::rectangles(
        conn,
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

struct BoxState {
    rect: [i32; 4],
    edge: BarEdge,
    monitor: [i32; 4],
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

struct FlyoutApp {
    cfg: UiConfig,
    scr_w: i32,
    scr_h: i32,
    scale: f32,
    win_x: i32,
    win_y: i32,
    w: i32,
    h: i32,
    lw: i32,
    mode: LayoutMode,
    expanded: bool,
    metrics: LayoutMetrics,
    work: [i32; 4],
    bar_edge: Option<BarEdge>,
    box_top: bool,
    box_state: Option<BoxState>,
    pill_rect: Option<(i32, i32, u32, u32)>,
    pill_mapped: bool,
    taskbar_bg_override: Option<(u8, u8, u8)>,
    pill_placeholder: String,

    visible: bool,
    hidden_at: Option<Instant>,
    light_override: Option<bool>,
    test_mode: bool,

    // Editable search box state (char indices, UTF-8 / Ukrainian safe)
    query: String,
    cur: usize,
    anchor: Option<usize>,
    dragging_box: bool,
    blink: bool,
    last_blink: Instant,

    // Results & selection state
    cat: usize,
    home: Option<HomeResponse>,
    res: Option<SearchResponse>,
    status: DaemonStatus,
    rows: Vec<Row>,
    sel: isize,
    tile: usize,
    scroll: i32,
    content_h: i32,
    dragging_scrollbar: Option<i32>,
    actions: Vec<ActionItem>,
    pane_focus: bool,
    act_sel: usize,
    hover: Option<HitKind>,
    hits: Vec<HitZone>,
    overflow_tabs: Vec<usize>,
    manual_sel: bool,
    note: String,
    snippets: HashMap<String, Vec<String>>,
    snip_ids: HashMap<u64, String>,
    search_id: u64,
    home_id: u64,
    pin_fail: Option<(String, Instant)>,

    // Timing & telemetry
    t_key: Option<Instant>,
    last_box_click: Option<Instant>,
    last_box_click_x: i32,
    box_click_count: u8,
    /// Left press armed on a row / tile / action: it fires on the release over the same target.
    press: Option<PressArm>,
    lat_ms: Vec<f64>,
    show_ms: f64,
    query_ms: f64,

    // Subsystems
    theme_cache: ThemeCache,
    glass_cache: PopupGlassCache,
    glass_coalescer: LiveGlassCoalescer,
    card_surface: Option<ShmSurface>,
    theme_file_sig: Option<common_cfg::FileSig>,
    locale_file_sig: Option<common_cfg::FileSig>,
    custom_colors: Map<String, Value>,
    link: SearchdLink,
    launcher: Launcher,
    prev_focus: Option<Window>,
}

impl FlyoutApp {
    fn new(scr_w: i32, scr_h: i32, scale: f32, dryrun: bool, test_mode: bool) -> Self {
        let cfg = UiConfig::load();
        let w = cfg.full_w;
        let h = cfg.full_h;
        let lw = (w * 47) / 100;
        let mut app = Self {
            cfg,
            scr_w,
            scr_h,
            scale,
            win_x: 0,
            win_y: 0,
            w,
            h,
            lw,
            mode: LayoutMode::Full,
            expanded: false,
            metrics: FULL_METRICS,
            work: [0, 0, (scr_w as f32 / scale) as i32, (scr_h as f32 / scale) as i32],
            bar_edge: None,
            box_top: false,
            box_state: None,
            pill_rect: None,
            pill_mapped: false,
            taskbar_bg_override: None,
            pill_placeholder: i18n::tr("Type here to search").into(),
            visible: false,
            hidden_at: None,
            light_override: None,
            test_mode,
            query: String::new(),
            cur: 0,
            anchor: None,
            dragging_box: false,
            blink: true,
            last_blink: Instant::now(),
            cat: 0,
            home: None,
            res: None,
            status: DaemonStatus::default(),
            rows: Vec::new(),
            sel: -1,
            tile: 0,
            scroll: 0,
            content_h: 0,
            dragging_scrollbar: None,
            actions: Vec::new(),
            pane_focus: false,
            act_sel: 0,
            hover: None,
            hits: Vec::new(),
            overflow_tabs: Vec::new(),
            manual_sel: false,
            note: String::new(),
            snippets: HashMap::new(),
            snip_ids: HashMap::new(),
            search_id: 0,
            home_id: 0,
            pin_fail: None,
            t_key: None,
            last_box_click: None,
            last_box_click_x: 0,
            box_click_count: 0,
            press: None,
            lat_ms: Vec::new(),
            show_ms: 0.0,
            query_ms: 0.0,
            theme_cache: ThemeCache::new(),
            glass_cache: PopupGlassCache::new(),
            glass_coalescer: LiveGlassCoalescer::new(glass::current_config()),
            card_surface: None,
            theme_file_sig: common_cfg::signature(&theme::theme_file()),
            locale_file_sig: common_cfg::signature(&i18n::locale_file()),
            custom_colors: read_theme_custom_colors(),
            link: SearchdLink::new(),
            launcher: Launcher::new(dryrun),
            prev_focus: None,
        };
        app.relayout(None);
        app
    }

    fn ui_style(&self) -> UiStyle {
        self.theme_cache.ui_style()
    }

    fn refresh_theme_state(&mut self) -> bool {
        let sig = common_cfg::signature(&theme::theme_file());
        let loc_sig = common_cfg::signature(&i18n::locale_file());
        let file_changed = sig != self.theme_file_sig;
        let loc_changed = loc_sig != self.locale_file_sig;
        if loc_changed {
            self.locale_file_sig = loc_sig;
            let _ = i18n::reload_active_locale();
        }
        let cache_changed = self.theme_cache.refresh();
        if file_changed || cache_changed || loc_changed {
            self.theme_file_sig = sig;
            self.glass_coalescer.sync_config(glass::current_config());
            self.custom_colors = read_theme_custom_colors();
            if self.pill_rect.is_some() {
                let (bg_ov, ph_txt) = read_taskbar_pill_style();
                self.taskbar_bg_override = bg_ov;
                self.pill_placeholder = ph_txt;
            } else {
                self.pill_placeholder = i18n::tr("Type here to search").into();
            }
            return true;
        }
        false
    }

    fn is_modern(&self) -> bool {
        self.ui_style().is_modern()
    }

    fn window_shape_radius_px(&self) -> i32 {
        if self.is_modern() {
            ModernTokens::radius_px(
                14,
                self.phys_w() as i32,
                self.phys_h() as i32,
                self.scale,
            )
        } else {
            0
        }
    }

    /// Whether the main results flyout renders its own internal search input box.
    /// Hidden in both Protocol P1 `BOX` mode and seamless inline taskbar `pill_rect` mode.
    fn has_panel_box(&self) -> bool {
        self.box_state.is_none() && self.pill_rect.is_none()
    }

    /// Whether `nfua-search-ui` itself owns keyboard/pointer grabs, text editing, and caret blink.
    /// True in normal `Super+S` mode AND seamless inline taskbar `pill_rect` mode.
    fn owns_input(&self) -> bool {
        self.box_state.is_none()
    }

    fn pill_contains_root(&self, rx: i32, ry: i32) -> bool {
        if let Some((px, py, pw, ph)) = self.pill_rect {
            rx >= px && rx < px + pw as i32 && ry >= py && ry < py + ph as i32
        } else {
            false
        }
    }

    fn pane_shown(&self) -> bool {
        self.mode == LayoutMode::Full || self.expanded
    }

    fn regions(&self) -> PanelRegions {
        compute_panel_regions(
            self.w,
            self.h,
            self.lw,
            self.mode,
            self.metrics,
            self.box_top,
            self.has_panel_box(),
            self.ui_style(),
        )
    }

    fn list_rect(&self) -> RectI {
        self.regions().list_rect
    }

    fn max_scroll(&self) -> i32 {
        (self.content_h - self.list_rect().h).max(0)
    }

    fn list_scrollbar(&self) -> Option<VScrollbar> {
        let lr = self.list_rect();
        VScrollbar::compute(self.lw - 6, lr.y, 6, lr.h, lr.h, self.content_h, self.scroll, 24, 14)
    }

    fn phys_w(&self) -> u32 {
        ((self.w as f32) * self.scale).round().max(1.0) as u32
    }

    fn phys_h(&self) -> u32 {
        ((self.h as f32) * self.scale).round().max(1.0) as u32
    }

    fn selected_item(&self) -> Option<SearchItem> {
        if self.sel < 0 {
            return None;
        }
        let r = self.rows.get(self.sel as usize)?;
        match r.kind {
            RowKind::Tiles => {
                if r.items.is_empty() {
                    None
                } else {
                    Some(r.items[self.tile.min(r.items.len() - 1)].clone())
                }
            }
            RowKind::Search => Some(SearchItem {
                item_type: "search".into(),
                key: format!("search:{}", r.title),
                name: r.title.clone(),
                ..Default::default()
            }),
            _ => r.item.clone(),
        }
    }

    fn selected_key(&self) -> Option<String> {
        self.selected_item().map(|it| it.key)
    }

    fn choose_layout_and_place(&mut self) -> bool {
        self.cfg.reload_if_changed();
        let bar = read_taskbar_geometry();
        self.work = work_area(self.scr_w, self.scr_h, self.scale, bar.as_ref());
        let old_mode = self.mode;
        self.mode = choose_layout_mode(&self.cfg.layout_setting, self.work);
        match self.mode {
            LayoutMode::Full => {
                self.expanded = false;
                self.metrics = FULL_METRICS;
                self.w = self.cfg.full_w;
                self.h = self.cfg.full_h;
                self.lw = (self.w * 47) / 100;
            }
            LayoutMode::Compact => {
                self.metrics = COMPACT_METRICS;
                let (w, h, lw) =
                    compact_size(self.work, self.cfg.full_w, self.cfg.full_h, self.expanded);
                self.w = w;
                self.h = h;
                self.lw = lw;
            }
        }
        let modern = self.is_modern();
        let gap_px = if modern {
            ((MODERN_FLOAT_GAP_LPX as f32) * self.scale).round() as i32
        } else {
            0
        };
        if let Some(ref b) = self.box_state {
            self.h = (self.h - self.metrics.box_h).max(1);
            let box_geom = TaskbarGeom {
                edge: b.edge,
                scale: self.scale,
                rect: [
                    b.rect[0] as f64,
                    b.rect[1] as f64,
                    b.rect[2] as f64,
                    b.rect[3] as f64,
                ],
                monitor: Some([
                    b.monitor[0] as f64,
                    b.monitor[1] as f64,
                    b.monitor[2] as f64,
                    b.monitor[3] as f64,
                ]),
                anchor: [
                    b.rect[0] as f64,
                    b.rect[1] as f64,
                    b.rect[2] as f64,
                    b.rect[3] as f64,
                ],
            };
            let (px, py, edge) = place_physical_with_gap(
                Some(&box_geom),
                self.phys_w() as i32,
                self.phys_h() as i32,
                self.scr_w,
                self.scr_h,
                gap_px,
            );
            self.win_x = px;
            self.win_y = py;
            self.bar_edge = edge;
            self.box_top = if modern { true } else { b.edge == BarEdge::Top };
        } else if let Some((px, py, pw, ph)) = self.pill_rect {
            self.h = (self.h - self.metrics.box_h).max(1);
            let anchor = [px as f64, py as f64, pw as f64, ph as f64];
            let pill_geom = if let Some(mut b) = bar {
                b.anchor = anchor;
                b
            } else {
                let mon = [0, 0, self.scr_w, self.scr_h];
                let edge = box_edge([px, py, pw as i32, ph as i32], mon);
                TaskbarGeom {
                    edge,
                    scale: self.scale,
                    rect: anchor,
                    monitor: Some([0.0, 0.0, self.scr_w as f64, self.scr_h as f64]),
                    anchor,
                }
            };
            let (wx, wy, edge) = place_physical_with_gap(
                Some(&pill_geom),
                self.phys_w() as i32,
                self.phys_h() as i32,
                self.scr_w,
                self.scr_h,
                gap_px,
            );
            self.win_x = wx;
            self.win_y = wy;
            self.bar_edge = edge;
            self.box_top = if modern {
                true
            } else {
                edge == Some(BarEdge::Top)
            };
        } else {
            let (px, py, edge) = place_physical_with_gap(
                bar.as_ref(),
                self.phys_w() as i32,
                self.phys_h() as i32,
                self.scr_w,
                self.scr_h,
                gap_px,
            );
            self.win_x = px;
            self.win_y = py;
            self.bar_edge = edge;
            self.box_top = if modern {
                true
            } else {
                edge == Some(BarEdge::Top)
            };
        }
        old_mode != self.mode
    }

    fn relayout(&mut self, keep_key: Option<&str>) {
        let (rows, content_h) = build_rows(
            &self.query,
            self.cat,
            self.mode,
            self.metrics,
            self.lw,
            self.home.as_ref(),
            self.res.as_ref(),
            &self.note,
        );
        self.rows = rows;
        self.content_h = content_h;

        let trimmed_empty = self.query.trim().is_empty();
        let mut sel: isize = -1;
        if let Some(kk) = keep_key {
            for (i, r) in self.rows.iter().enumerate() {
                if matches!(r.kind, RowKind::Best | RowKind::Item)
                    && r.item.as_ref().map(|it| it.key.as_str()) == Some(kk)
                {
                    sel = i as isize;
                    break;
                }
            }
        }
        if sel < 0 {
            self.manual_sel = false;
            for (i, r) in self.rows.iter().enumerate() {
                if matches!(r.kind, RowKind::Best | RowKind::Item)
                    || (r.kind == RowKind::Tiles && trimmed_empty)
                {
                    sel = i as isize;
                    break;
                }
            }
        }
        self.sel = sel;
        self.tile = 0;
        self.pane_focus = false;
        self.scroll = 0;
        self.ensure_visible();
        self.rebuild_actions();
    }

    fn rebuild_actions(&mut self) {
        let it = self.selected_item();
        self.actions = build_actions(it.as_ref(), self.pin_fail.as_ref());
        if self.actions.is_empty() {
            self.act_sel = 0;
        } else {
            self.act_sel = self.act_sel.min(self.actions.len() - 1);
        }
        // Request snippet from searchd if selected file has indexed text content
        if let Some(ref item) = it {
            if item.item_type == "file"
                && item.content
                && !self.query.trim().is_empty()
                && !item.path.is_empty()
                && !self.snippets.contains_key(&item.path)
            {
                self.snippets.insert(item.path.clone(), Vec::new());
                let rid = self.link.send_snippet(&item.path, self.query.trim());
                self.snip_ids.insert(rid, item.path.clone());
            }
        }
    }

    fn ensure_visible(&mut self) {
        if self.sel < 0 || (self.sel as usize) >= self.rows.len() {
            return;
        }
        let idx = self.sel as usize;
        let r = &self.rows[idx];
        let lr = self.list_rect();
        let mut top = r.y;
        if idx > 0 && self.rows[idx - 1].kind == RowKind::Header {
            top = self.rows[idx - 1].y;
        }
        if top - self.scroll < 0 {
            self.scroll = if idx > 1 { top } else { 0 };
        } else if r.y + r.h - self.scroll > lr.h {
            self.scroll = r.y + r.h - lr.h + 4;
        }
        self.scroll = self.scroll.clamp(0, self.max_scroll());
    }

    fn trigger_query(&mut self) {
        let trimmed = self.query.trim().to_string();
        let cat = TABS.get(self.cat).map(|t| t.0).unwrap_or("all");
        if trimmed.is_empty() {
            self.res = None;
            self.search_id = 0;
            self.home_id = self.link.send_home(&self.cfg);
            self.relayout(None);
            return;
        }
        self.search_id = self.link.send_search(&trimmed, cat, &self.cfg);
    }

    fn process_search_replies(&mut self) -> bool {
        let replies = self.link.poll_replies();
        let mut changed = false;
        for rep in replies {
            match rep {
                SearchReply::Search { id, resp } => {
                    if id == self.search_id {
                        let keep = if self.manual_sel {
                            self.selected_key()
                        } else {
                            None
                        };
                        if let Some(t0) = self.t_key.take() {
                            let ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                            self.lat_ms.push(ms);
                            if self.lat_ms.len() > 500 {
                                self.lat_ms.drain(..250);
                            }
                        }
                        self.query_ms = resp.took_ms;
                        self.note = if resp.offline {
                            "Search service is not running: apps, settings and the web only".into()
                        } else {
                            String::new()
                        };
                        self.res = Some(*resp);
                        self.relayout(keep.as_deref());
                        changed = true;
                    }
                }
                SearchReply::Home { id, resp } => {
                    if id == self.home_id || self.home.is_none() {
                        self.home = Some(resp);
                        if self.query.trim().is_empty() {
                            self.relayout(None);
                            changed = true;
                        }
                    }
                }
                SearchReply::Status { status } => {
                    self.status = status;
                    changed = true;
                }
                SearchReply::Snippet { id, lines } => {
                    if let Some(path) = self.snip_ids.remove(&id) {
                        self.snippets.insert(path, lines);
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    fn set_tab(&mut self, idx: usize) {
        let next = idx % TABS.len();
        self.cat = next;
        self.manual_sel = false;
        if !self.query.trim().is_empty() {
            self.t_key = Some(Instant::now());
            self.trigger_query();
        }
    }

    fn set_expanded(&mut self, on: bool, focus: bool) -> bool {
        if self.mode != LayoutMode::Compact {
            return false;
        }
        self.pane_focus = on && focus && !self.actions.is_empty();
        if on != self.expanded {
            self.expanded = on;
            self.hover = None;
            self.choose_layout_and_place();
            return true;
        }
        false
    }

    fn move_sel(&mut self, delta: isize) {
        if self.pane_focus {
            if !self.actions.is_empty() {
                let n = self.actions.len() as isize;
                self.act_sel = ((self.act_sel as isize + delta).rem_euclid(n)) as usize;
            }
            return;
        }
        let n = self.rows.len() as isize;
        let mut i = self.sel;
        loop {
            i += delta;
            if i < 0 || i >= n {
                return;
            }
            if matches!(
                self.rows[i as usize].kind,
                RowKind::Best | RowKind::Item | RowKind::Tiles | RowKind::Search
            ) {
                break;
            }
        }
        self.sel = i;
        self.manual_sel = true;
        self.ensure_visible();
        self.rebuild_actions();
    }

    fn hit_at(&self, lx: i32, ly: i32) -> Option<HitKind> {
        let lr = self.list_rect();
        for hz in self.hits.iter().rev() {
            if hz.rect.contains(lx, ly) {
                if matches!(
                    hz.kind,
                    HitKind::Row(_) | HitKind::Chev(_) | HitKind::Tile(_, _) | HitKind::Head(_)
                ) && !lr.contains(lx, ly)
                {
                    continue;
                }
                return Some(hz.kind);
            }
        }
        None
    }

    fn cursor_for_hit(hit: Option<HitKind>) -> CursorKind {
        match hit {
            Some(HitKind::Box) => CursorKind::Text,
            Some(
                HitKind::Tab(_)
                | HitKind::TabMore
                | HitKind::More
                | HitKind::Collapse
                | HitKind::Head(_)
                | HitKind::Row(_)
                | HitKind::Chev(_)
                | HitKind::Tile(_, _)
                | HitKind::Act(_)
                | HitKind::Recent(_)
                | HitKind::Scrollbar,
            ) => CursorKind::Pointer,
            None => CursorKind::Arrow,
        }
    }

    fn query_char_len(&self) -> usize {
        self.query.chars().count()
    }

    fn replace_range(&mut self, a: usize, b: usize, ins: &str) {
        let chars: Vec<char> = self.query.chars().collect();
        let a = a.min(chars.len());
        let b = b.min(chars.len()).max(a);
        let mut out = String::with_capacity(self.query.len() + ins.len());
        for &c in &chars[..a] {
            out.push(c);
        }
        out.push_str(ins);
        for &c in &chars[b..] {
            out.push(c);
        }
        if out.chars().count() > MAX_QUERY_CHARS {
            return;
        }
        self.query = out;
        self.cur = a + ins.chars().count();
        self.anchor = None;
        self.pane_focus = false;
        self.blink = true;
        self.last_blink = Instant::now();
        self.manual_sel = false;
        self.t_key = Some(Instant::now());
        self.trigger_query();
    }

    fn set_cur(&mut self, pos: usize, keep_sel: bool) {
        let max_len = self.query_char_len();
        if keep_sel {
            if self.anchor.is_none() {
                self.anchor = Some(self.cur);
            }
        } else {
            self.anchor = None;
        }
        self.cur = pos.min(max_len);
        self.blink = true;
        self.last_blink = Instant::now();
    }

    fn word_jump(&self, mut pos: usize, dir: isize) -> usize {
        let chars: Vec<char> = self.query.chars().collect();
        let n = chars.len();
        if dir < 0 {
            while pos > 0 && !chars[pos - 1].is_alphanumeric() {
                pos -= 1;
            }
            while pos > 0 && chars[pos - 1].is_alphanumeric() {
                pos -= 1;
            }
        } else {
            while pos < n && !chars[pos].is_alphanumeric() {
                pos += 1;
            }
            while pos < n && chars[pos].is_alphanumeric() {
                pos += 1;
            }
        }
        pos
    }

    fn sel_range(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        if a == self.cur {
            None
        } else if a < self.cur {
            Some((a, self.cur))
        } else {
            Some((self.cur, a))
        }
    }

    /// Word boundary `(start, end)` (char indices) around `idx` for double-click selection.
    fn word_bounds_at(&self, idx: usize) -> (usize, usize) {
        let chars: Vec<char> = self.query.chars().collect();
        let n = chars.len();
        if n == 0 {
            return (0, 0);
        }
        let pos = idx.min(n - 1);
        let classify = |c: char| -> u8 {
            if c.is_alphanumeric() || c == '_' {
                0
            } else if c.is_whitespace() {
                1
            } else {
                2
            }
        };
        let cls = classify(chars[pos]);
        let mut start = pos;
        while start > 0 && classify(chars[start - 1]) == cls {
            start -= 1;
        }
        let mut end = pos + 1;
        while end < n && classify(chars[end]) == cls {
            end += 1;
        }
        (start, end)
    }

    /// Handle left mouse button press in the search box / taskbar pill:
    /// - `Shift+click`: extend selection from current anchor/caret to `idx`
    /// - Single click: place caret at `idx` and begin drag-selection
    /// - Double click (<=400ms, within 8px): select word around `idx`
    /// - Triple click: select all
    fn handle_box_mouse_press(&mut self, idx: usize, click_x: i32, shift: bool, now: Instant) {
        let len = self.query_char_len();
        let idx = idx.min(len);
        let is_multi = !shift
            && self
                .last_box_click
                .map(|t| {
                    now.saturating_duration_since(t) <= Duration::from_millis(400)
                        && (click_x - self.last_box_click_x).abs() <= 8
                })
                .unwrap_or(false);
        self.box_click_count = if is_multi {
            (self.box_click_count % 3) + 1
        } else {
            1
        };
        self.last_box_click = Some(now);
        self.last_box_click_x = click_x;

        if shift {
            self.set_cur(idx, true);
            self.dragging_box = true;
        } else {
            match self.box_click_count {
                2 if !self.query.is_empty() => {
                    let (ws, we) = self.word_bounds_at(idx);
                    self.anchor = Some(ws);
                    self.cur = we;
                    self.dragging_box = false;
                }
                3 if !self.query.is_empty() => {
                    self.anchor = Some(0);
                    self.cur = len;
                    self.dragging_box = false;
                }
                _ => {
                    self.cur = idx;
                    self.anchor = Some(idx);
                    self.dragging_box = true;
                }
            }
        }
        self.pane_focus = false;
        self.blink = true;
        self.last_blink = now;
    }

    /// Apply layout-independent search box editing keys (Ctrl+A, Ctrl+U, Backspace, Delete,
    /// Ctrl+Backspace/Delete, Left/Right/Home/End, and printable character replacement).
    /// Returns `true` if UI repaint is needed.
    fn apply_box_edit_key(
        &mut self,
        g0: u32,
        decoded_char: Option<char>,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) -> bool {
        let sel = self.sel_range();
        if g0 == XK_LEFT {
            if let (Some((a, _)), false) = (sel, shift) {
                self.set_cur(a, false);
            } else {
                let target = if ctrl {
                    self.word_jump(self.cur, -1)
                } else {
                    self.cur.saturating_sub(1)
                };
                self.set_cur(target, shift);
            }
            return true;
        }
        if g0 == XK_RIGHT {
            if let (Some((_, b)), false) = (sel, shift) {
                self.set_cur(b, false);
            } else {
                let target = if ctrl {
                    self.word_jump(self.cur, 1)
                } else {
                    self.cur + 1
                };
                self.set_cur(target, shift);
            }
            return true;
        }
        if g0 == XK_HOME {
            self.set_cur(0, shift);
            return true;
        }
        if g0 == XK_END {
            let n = self.query_char_len();
            self.set_cur(n, shift);
            return true;
        }
        if g0 == XK_BACKSPACE {
            if let Some((a, b)) = sel {
                self.replace_range(a, b, "");
            } else if self.cur > 0 {
                let start = if ctrl {
                    self.word_jump(self.cur, -1)
                } else {
                    self.cur - 1
                };
                let end = self.cur;
                self.replace_range(start, end, "");
            }
            return true;
        }
        if g0 == XK_DELETE {
            if let Some((a, b)) = sel {
                self.replace_range(a, b, "");
            } else if self.cur < self.query_char_len() {
                let start = self.cur;
                let end = if ctrl {
                    self.word_jump(self.cur, 1)
                } else {
                    self.cur + 1
                };
                self.replace_range(start, end, "");
            }
            return true;
        }
        if ctrl && !alt {
            match g0 {
                0x61 | 0x41 => {
                    // Ctrl+A (Select All, layout-independent via shortcut_keysym)
                    let n = self.query_char_len();
                    if n > 0 {
                        self.anchor = Some(0);
                        self.cur = n;
                    } else {
                        self.anchor = None;
                        self.cur = 0;
                    }
                    self.pane_focus = false;
                    self.blink = true;
                    self.last_blink = Instant::now();
                    return true;
                }
                0x75 | 0x55 => {
                    // Ctrl+U (Clear line)
                    let n = self.query_char_len();
                    if n > 0 {
                        self.replace_range(0, n, "");
                        return true;
                    }
                    return false;
                }
                _ => return false,
            }
        }
        if !ctrl && !alt {
            if let Some(ch) = decoded_char {
                if !ch.is_control() {
                    let (a, b) = sel.unwrap_or((self.cur, self.cur));
                    let mut buf = [0u8; 4];
                    self.replace_range(a, b, ch.encode_utf8(&mut buf));
                    return true;
                }
            }
        }
        false
    }

    /// Execute an item action. Returns `true` if the flyout should close afterward.
    fn do_action(
        &mut self,
        aid: &str,
        close_default: bool,
        conn: &RustConnection,
        win: Window,
        clip: &mut ClipboardManager,
    ) -> bool {
        let Some(it) = self.selected_item() else {
            return false;
        };
        let mut close = close_default;
        let mut ok = false;
        match aid {
            "open" => {
                ok = self.launcher.open_item(&it);
            }
            "location" => {
                if let Some(loc) = item_location(&it) {
                    ok = self.launcher.show_in_folder(&loc);
                } else if matches!(it.item_type.as_str(), "web" | "url" | "calc") {
                    return false;
                }
            }
            "calc" => {
                ok = self.launcher.run(&it.argv, None);
            }
            "copy" => {
                let is_val_copy = matches!(it.item_type.as_str(), "calc" | "color");
                let payload = if is_val_copy {
                    it.value.clone()
                } else if !it.path.is_empty() {
                    it.path.clone()
                } else if !it.url.is_empty() {
                    it.url.clone()
                } else {
                    it.name.clone()
                };
                clip.set_text(conn, win, payload);
                ok = is_val_copy;
                if !close {
                    return false;
                }
            }
            "copy_alt" => {
                if it.alt_value.is_empty() {
                    return false;
                }
                clip.set_text(conn, win, it.alt_value.clone());
                ok = true;
                if !close {
                    return false;
                }
            }
            "copy_third" => {
                if it.third_value.is_empty() {
                    return false;
                }
                clip.set_text(conn, win, it.third_value.clone());
                ok = true;
                if !close {
                    return false;
                }
            }
            "apply" => {
                if it.item_type != "command" {
                    return false;
                }
                ok = self.launcher.execute_power(&it.cmd_kind, &it.cmd_target);
                if ok && it.cmd_kind == "theme" {
                    self.refresh_theme_state();
                }
            }
            "open_settings" => {
                let page = match it.cmd_kind.as_str() {
                    "theme" | "wallpaper" => "personalization",
                    "lang" => "date-time",
                    _ => return false,
                };
                ok = self.launcher.run(
                    &["nfua-settings".into(), "--page".into(), page.into()],
                    None,
                );
            }
            "admin" => {
                if it.item_type != "app" || it.install {
                    return false;
                }
                ok = self.launcher.run_as_admin(&it);
            }
            "pin" | "unpin" => {
                ok = self.launcher.taskbar_pin(&it, aid == "pin");
                close = false;
                self.rebuild_actions();
            }
            "startpin" | "startunpin" => {
                ok = self.launcher.start_pin(&it, aid == "startpin");
                close = false;
                self.pin_fail = if ok {
                    None
                } else {
                    Some((it.key.clone(), pin_fail_deadline()))
                };
                self.rebuild_actions();
            }
            "desktop_shortcut" => {
                ok = self.launcher.create_desktop_shortcut(&it);
            }
            "uninstall" => {
                ok = self.launcher.uninstall_app(&it);
            }
            other if other.starts_with("jump:") => {
                if let Ok(idx) = other[5..].parse::<usize>() {
                    if let Some(ja) = it.actions.get(idx) {
                        let argv = if it.terminal {
                            model::terminal_argv(&ja.argv)
                        } else {
                            ja.argv.clone()
                        };
                        ok = self.launcher.run(&argv, None);
                    }
                }
            }
            _ => {}
        }
        if ok && !matches!(aid, "pin" | "unpin" | "startpin" | "startunpin") {
            self.link
                .send_opened(&it.key, &it.name, self.query.trim());
        }
        if close && !matches!(aid, "copy" | "copy_alt" | "copy_third") {
            self.prev_focus = None;
        }
        close
    }

    /// Activate the currently selected item (`Enter` / left-click on row). Returns `true` to hide.
    fn activate(
        &mut self,
        conn: &RustConnection,
        win: Window,
        clip: &mut ClipboardManager,
    ) -> bool {
        let Some(it) = self.selected_item() else {
            return false;
        };
        if matches!(it.item_type.as_str(), "calc" | "color") {
            return self.do_action("copy", true, conn, win, clip);
        }
        if it.item_type == "command" {
            return self.do_action("apply", true, conn, win, clip);
        }
        if it.item_type == "search" {
            self.query = it.name;
            self.cur = self.query.chars().count();
            self.anchor = None;
            self.t_key = Some(Instant::now());
            self.trigger_query();
            return false;
        }
        self.do_action("open", true, conn, win, clip)
    }

    fn reset_on_hide(&mut self) {
        self.query.clear();
        self.cur = 0;
        self.anchor = None;
        self.res = None;
        self.note.clear();
        self.snippets.clear();
        self.snip_ids.clear();
        self.rows.clear();
        self.sel = -1;
        self.tile = 0;
        self.pane_focus = false;
        self.scroll = 0;
        self.box_state = None;
        self.pill_rect = None;
        self.dragging_box = false;
        self.dragging_scrollbar = None;
        self.press = None;
        self.hover = None;
        self.cat = 0;
    }

    fn stats_json(&self, shm_bytes: u64) -> Value {
        let mut lat = self.lat_ms.clone();
        lat.sort_by(|a, b| a.total_cmp(b));
        let median = if lat.is_empty() {
            Value::Null
        } else {
            json!(lat[lat.len() / 2])
        };
        let p95 = if lat.is_empty() {
            Value::Null
        } else {
            json!(lat[((lat.len() as f64) * 0.95) as usize % lat.len()])
        };
        let sel_it = self.selected_item();
        let lr = self.list_rect();
        let vis_res = self
            .rows
            .iter()
            .filter(|r| {
                matches!(r.kind, RowKind::Best | RowKind::Item)
                    && r.y - self.scroll >= 0
                    && r.y + r.h - self.scroll <= lr.h
            })
            .count();
        let th_mode = if self
            .light_override
            .unwrap_or(self.theme_cache.snapshot().shell_mode == ThemeMode::Light)
        {
            "light"
        } else {
            "dark"
        };
        json!({
            "visible": self.visible,
            "text": self.query,
            "query": self.query,
            "tab": TABS.get(self.cat).map(|t| t.0).unwrap_or("all"),
            "rows": self.rows.len(),
            "hits": self.rows.iter().filter(|r| matches!(r.kind, RowKind::Best | RowKind::Item)).count(),
            "selected": sel_it.as_ref().map(|i| i.key.as_str()),
            "selected_name": sel_it.as_ref().map(|i| i.name.as_str()),
            "actions": self.actions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            "action_labels": self.actions.iter().map(|a| a.label.as_str()).collect::<Vec<_>>(),
            "pane_focus": self.pane_focus,
            "act_sel": self.act_sel,
            "show_ms": self.show_ms,
            "open_ms": self.show_ms,
            "query_ms": self.query_ms,
            "latency_ms": {
                "n": lat.len(),
                "median": median,
                "p95": p95,
                "last": self.lat_ms.last().copied(),
            },
            "online": self.link.online,
            "note": self.note,
            "geometry": [self.win_x, self.win_y, self.w, self.h],
            "scale": self.scale,
            "bar_edge": self.bar_edge.map(BarEdge::as_str),
            "box_top": self.box_top,
            "has_box": self.has_panel_box(),
            "pill_rect": self.pill_rect.map(|(x, y, w, h)| [x, y, w as i32, h as i32]),
            "layout": self.mode.as_str(),
            "layout_setting": self.cfg.layout_setting,
            "expanded": self.expanded,
            "pane_shown": self.pane_shown(),
            "work": self.work,
            "list_rect": [lr.x, lr.y, lr.w, lr.h],
            "row_h": self.metrics.row_h,
            "visible_results": vis_res,
            "theme": th_mode,
            "ui_style": self.ui_style().as_str(),
            "status": index_status_text(&self.status, self.cfg.memory_cap_on()),
            "shm_bytes": shm_bytes,
            "admin_note": self.launcher.admin_note,
            "launched": self.launcher.launched,
        })
    }
}

struct StandaloneOpts {
    initial_query: Option<String>,
    dry_run: bool,
    shot_path: Option<PathBuf>,
    theme_override: Option<bool>,
    test_sock: Option<PathBuf>,
    pill_rect: Option<(i32, i32, u32, u32)>,
}

fn run_event_loop(standalone: Option<StandaloneOpts>) -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    install_signals();

    let is_standalone = standalone.is_some();
    let sock = standalone
        .as_ref()
        .and_then(|s| s.test_sock.clone())
        .unwrap_or_else(flyout_socket_path);

    let _lock = if is_standalone && standalone.as_ref().and_then(|s| s.test_sock.as_ref()).is_none() {
        None
    } else {
        match InstanceLock::acquire_at(&sock.with_extension("lock"), Duration::ZERO) {
            Ok(Some(l)) => Some(l),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("{APP}: lock failed: {e}");
                return 1;
            }
        }
    };

    let mut server = if is_standalone
        && standalone.as_ref().and_then(|s| s.test_sock.as_ref()).is_none()
    {
        None
    } else {
        match LineServer::bind(&sock) {
            Ok(Some(s)) => Some(s),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("{APP}: bind failed: {e}");
                return 1;
            }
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
    let base_scale = detect_scale_strict(Some(&conn), screen_num);
    let scale = base_scale;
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
    let xkb_event = nfua_common_rs::xkb::enable_xkb_text_input(&conn);
    let mut keymap = MultiGroupKeymap::from_connection(&conn);

    let (win, gc) = match create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        1,
        1,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("{APP}: popup window failed: {e}");
            return 1;
        }
    };
    let (pill_win, pill_gc) = match create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        1,
        1,
        EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("{APP}: pill overlay window failed: {e}");
            return 1;
        }
    };
    let _ = conn.flush();

    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: clipboard init failed: {e}");
            return 1;
        }
    };
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut surface = ShmSurface::new(&conn);
    let mut pill_surface = ShmSurface::new(&conn);
    let mut text_engine: Option<TextEngine> = None;
    let mut icons = IconLoader::new();
    let mut thumbs = ThumbCache::new(32);
    let mut kbd_grab: Option<KeyboardGrabGuard<'_, RustConnection>> = None;
    let mut ptr_grab: Option<PointerGrabGuard<'_, RustConnection>> = None;

    let test_mode = env::var("NFUA_SEARCH_UI_TEST").as_deref() == Ok("1") || is_standalone;
    let dryrun = standalone.as_ref().map(|s| s.dry_run).unwrap_or(false)
        || env::var("NFUA_SEARCH_DRYRUN").as_deref() == Ok("1")
        || paths::in_automation()
        || env::var("NFUA_SEARCH_UI_TEST").as_deref() == Ok("1");

    let mut app = FlyoutApp::new(scr_w, scr_h, scale, dryrun, test_mode);
    if let Some(ref so) = standalone {
        app.light_override = so.theme_override;
    }
    let mut live_watcher = FileWatcher::new(&[theme::theme_file(), i18n::locale_file()]).ok();

    let keys = key_table();
    let cfg_path = UiConfig::config_path();

    // Trim heap at startup so hidden resident RSS is strictly minimal (< 6 MB)!
    shm_surface::trim_heap();

    let render_into_surface = |conn: &RustConnection,
                               surface: &mut ShmSurface,
                               text_engine: &mut Option<TextEngine>,
                               icons: &mut IconLoader,
                               thumbs: &mut ThumbCache,
                               app: &mut FlyoutApp| {
        let mode = match app.theme_cache.snapshot().font_smoothing {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        };
        if text_engine.is_none() {
            *text_engine = TextEngine::new(None);
        }
        if let Some(ref mut eng) = text_engine {
            eng.set_mode(mode);
            let pw = app.phys_w();
            let ph = app.phys_h();
            let use_glass_composite = app.glass_cache.is_active()
                && app.glass_cache.card_size() == (pw, ph);
            let (win_w, win_h) = if use_glass_composite {
                app.glass_cache.window_size()
            } else {
                (pw, ph)
            };
            surface.ensure_size(conn, win_w, win_h);
            let sel_item = app.selected_item();
            let ui_style = app.ui_style();
            let (hits, overflow) = {
                let ctx = RenderCtx {
                    w: app.w,
                    h: app.h,
                    lw: app.lw,
                    scale: app.scale,
                    mode: app.mode,
                    expanded: app.expanded,
                    box_top: app.box_top,
                    has_box: app.has_panel_box(),
                    metrics: app.metrics,
                    query: &app.query,
                    cur: app.cur,
                    anchor: app.anchor,
                    blink: app.blink,
                    cat: app.cat,
                    rows: &app.rows,
                    sel: app.sel,
                    tile: app.tile,
                    scroll: app.scroll,
                    content_h: app.content_h,
                    dragging_scrollbar: app.dragging_scrollbar.is_some(),
                    selected_item: sel_item.as_ref(),
                    actions: &app.actions,
                    pane_focus: app.pane_focus,
                    act_sel: app.act_sel,
                    hover: app.hover,
                    home: app.home.as_ref(),
                    status: &app.status,
                    cfg_cap_on: app.cfg.memory_cap_on(),
                    snippets: &app.snippets,
                    light_override: app.light_override,
                    ui_style,
                    theme: app.theme_cache.snapshot(),
                    custom_colors: Some(&app.custom_colors),
                };
                if use_glass_composite {
                    let need_new = app
                        .card_surface
                        .as_ref()
                        .is_none_or(|s| s.width() != pw || s.height() != ph);
                    if need_new {
                        app.card_surface = Some(ShmSurface::new_offscreen(pw, ph));
                    }
                    let card_s = app.card_surface.as_mut().unwrap();
                    let res = render_flyout_with_glass(
                        card_s,
                        eng,
                        icons,
                        thumbs,
                        &ctx,
                        Some(&app.glass_cache),
                    );
                    app.glass_cache.composite_card_into(card_s, surface);
                    res
                } else {
                    render_flyout_with_glass(surface, eng, icons, thumbs, &ctx, None)
                }
            };
            app.hits = hits;
            app.overflow_tabs = overflow;
        }
    };

    let render_pill_into_surface = |conn: &RustConnection,
                                    pill_surface: &mut ShmSurface,
                                    text_engine: &mut Option<TextEngine>,
                                    icons: &mut IconLoader,
                                    app: &FlyoutApp| {
        let Some((_, _, pw, ph)) = app.pill_rect else {
            return;
        };
        let mode = match app.theme_cache.snapshot().font_smoothing {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        };
        if text_engine.is_none() {
            *text_engine = TextEngine::new(None);
        }
        if let Some(ref mut eng) = text_engine {
            eng.set_mode(mode);
            pill_surface.ensure_size(conn, pw, ph);
            let ctx = PillRenderCtx {
                scale: app.scale,
                query: &app.query,
                cur: app.cur,
                anchor: app.anchor,
                blink: app.blink,
                pane_focus: app.pane_focus,
                light_override: app.light_override,
                ui_style: app.ui_style(),
                theme: app.theme_cache.snapshot(),
                taskbar_bg_override: app.taskbar_bg_override,
                placeholder: &app.pill_placeholder,
                custom_colors: Some(&app.custom_colors),
            };
            render_pill_overlay(pill_surface, eng, icons, &ctx);
        }
    };

    let paint_and_present_pill = |conn: &RustConnection,
                                  pill_surface: &mut ShmSurface,
                                  text_engine: &mut Option<TextEngine>,
                                  icons: &mut IconLoader,
                                  app: &FlyoutApp| {
        if app.pill_mapped && app.pill_rect.is_some() {
            render_pill_into_surface(conn, pill_surface, text_engine, icons, app);
            let _ = pill_surface.present(conn, pill_win, pill_gc, depth);
            let _ = conn.flush();
        }
    };

    let paint_and_present = |conn: &RustConnection,
                             surface: &mut ShmSurface,
                             pill_surface: &mut ShmSurface,
                             text_engine: &mut Option<TextEngine>,
                             icons: &mut IconLoader,
                             thumbs: &mut ThumbCache,
                             app: &mut FlyoutApp| {
        render_into_surface(conn, surface, text_engine, icons, thumbs, app);
        let _ = surface.present(conn, win, gc, depth);
        if app.pill_mapped && app.pill_rect.is_some() {
            render_pill_into_surface(conn, pill_surface, text_engine, icons, app);
            let _ = pill_surface.present(conn, pill_win, pill_gc, depth);
        }
        let _ = conn.flush();
    };

    let do_hide = |conn: &RustConnection,
                   surface: &mut ShmSurface,
                   pill_surface: &mut ShmSurface,
                   icons: &mut IconLoader,
                   thumbs: &mut ThumbCache,
                   cursors: &mut CursorManager,
                   kbd_grab: &mut Option<KeyboardGrabGuard<'_, RustConnection>>,
                   ptr_grab: &mut Option<PointerGrabGuard<'_, RustConnection>>,
                   app: &mut FlyoutApp| {
        kbd_grab.take();
        ptr_grab.take();
        cursors.set(conn, win, CursorKind::Arrow);
        let prev_focus = app.prev_focus.take();
        let mut need_flush = false;
        if app.pill_mapped {
            let _ = conn.unmap_window(pill_win);
            app.pill_mapped = false;
            need_flush = true;
        }
        if app.visible {
            let _ = conn.unmap_window(win);
            if let Some(fw) = prev_focus {
                let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, fw, x11rb::CURRENT_TIME);
            }
            need_flush = true;
            app.visible = false;
            app.hidden_at = Some(Instant::now());
        }
        if need_flush {
            let _ = conn.flush();
        }
        app.reset_on_hide();
        app.glass_coalescer.reset_on_hide();
        app.glass_cache.clear();
        app.card_surface = None;
        surface.release(conn);
        pill_surface.release(conn);
        icons.clear();
        thumbs.clear();
        shm_surface::trim_heap();
    };

    let do_show = |conn: &RustConnection,
                   surface: &mut ShmSurface,
                   pill_surface: &mut ShmSurface,
                   text_engine: &mut Option<TextEngine>,
                   icons: &mut IconLoader,
                   thumbs: &mut ThumbCache,
                   cursors: &mut CursorManager,
                   app: &mut FlyoutApp,
                   initial_text: Option<&str>,
                   pill_rect: Option<(i32, i32, u32, u32)>|
     -> bool {
        if lockwatch::is_session_locked() {
            return false;
        }
        let t0 = Instant::now();
        app.refresh_theme_state();
        app.box_state = None;
        app.pill_rect = pill_rect;
        if pill_rect.is_some() {
            let (bg_ov, ph_txt) = read_taskbar_pill_style();
            app.taskbar_bg_override = bg_ov;
            app.pill_placeholder = ph_txt;
        }
        if let Some(txt) = initial_text {
            app.query = sanitize_query(txt);
            app.cur = app.query.chars().count();
            app.anchor = None;
        } else if !app.query.is_empty() {
            app.anchor = Some(0);
            app.cur = app.query.chars().count();
        }
        // Per-monitor DPI: resolve exact native scale of the monitor Search UI opens on.
        let anchor = pill_rect
            .map(|(px, py, pw, ph)| (px + pw as i32 / 2, py + ph as i32 / 2))
            .or_else(|| monitor_scale::query_pointer_root(conn, screen_num))
            .unwrap_or((0, 0));
        let next_scale =
            monitor_scale::resolve_surface_scale(conn, screen_num, anchor, base_scale);
        if (next_scale - app.scale).abs() > 0.001 {
            app.scale = next_scale;
            cursors.release(conn);
            *cursors = CursorManager::new(conn, screen_num, app.scale);
        }
        app.expanded = false;
        let layout_changed = app.choose_layout_and_place();
        if layout_changed || app.res.is_none() {
            app.relayout(None);
        }
        app.hover = None;
        app.blink = true;
        app.last_blink = Instant::now();
        app.trigger_query();
        app.link.send_status();
        // Drain any instant local/fast replies before first paint so frame 1 already has hits!
        if app.link.has_pending_local() {
            app.process_search_replies();
        }
        let pw = app.phys_w();
        let ph = app.phys_h();
        // Tier 1 Pre-Map MIT-SHM root backdrop capture with Modern (Soft) smooth rounded corners
        // + Gaussian outer drop shadow (strict 90° sharp in Classic; skipped in fullscreen_suspend).
        let (wx, wy, ww, wh) = if !app.visible {
            let gcfg = glass::current_config();
            app.glass_coalescer.sync_config(gcfg);
            app.glass_coalescer.mark_refreshed_now(Instant::now());
            let is_light = app
                .light_override
                .unwrap_or(app.theme_cache.snapshot().shell_mode == ThemeMode::Light);
            let g_modern = app.ui_style().is_modern();
            let g_r = glass::popup_corner_radius(g_modern, pw as i32, ph as i32, app.scale);
            match app.glass_cache.capture_card_with_pad(
                conn,
                screen_num,
                app.win_x,
                app.win_y,
                pw,
                ph,
                g_modern,
                g_r,
                app.scale,
                is_light,
                gcfg,
            ) {
                Some(pr) => (pr.win_x, pr.win_y, pr.win_w, pr.win_h),
                None => (app.win_x, app.win_y, pw, ph),
            }
        } else if app.glass_cache.is_active() && app.glass_cache.card_size() == (pw, ph) {
            let (gox, goy) = app.glass_cache.card_offset();
            let (ww, wh) = app.glass_cache.window_size();
            (app.win_x - gox, app.win_y - goy, ww, wh)
        } else {
            app.glass_cache.clear();
            (app.win_x, app.win_y, pw, ph)
        };
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(wx)
                .y(wy)
                .width(ww)
                .height(wh)
                .stack_mode(StackMode::ABOVE),
        );
        let shape_r = if app.glass_cache.is_active() {
            0
        } else {
            app.window_shape_radius_px()
        };
        apply_window_shape(conn, win, ww as i32, wh as i32, shape_r);
        // Render full frame BEFORE mapping, then map + single atomic ShmPutImage (zero flash, < 10 ms!)
        render_into_surface(conn, surface, text_engine, icons, thumbs, app);
        if !app.visible {
            app.prev_focus = conn
                .get_input_focus()
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.focus)
                .filter(|&fw| fw > 1 && fw != win && fw != pill_win);
            let _ = conn.map_window(win);
            app.visible = true;
        }
        let _ = surface.present(conn, win, gc, depth);

        if let Some((px, py, plw, plh)) = app.pill_rect {
            let _ = conn.configure_window(
                pill_win,
                &ConfigureWindowAux::new()
                    .x(px)
                    .y(py)
                    .width(plw)
                    .height(plh)
                    .stack_mode(StackMode::ABOVE),
            );
            render_pill_into_surface(conn, pill_surface, text_engine, icons, app);
            cursors.set(conn, pill_win, CursorKind::Text);
            if !app.pill_mapped {
                let _ = conn.map_window(pill_win);
                app.pill_mapped = true;
            }
            let _ = pill_surface.present(conn, pill_win, pill_gc, depth);
        } else {
            if app.pill_mapped {
                let _ = conn.unmap_window(pill_win);
                app.pill_mapped = false;
            }
            pill_surface.release(conn);
        }

        let _ = conn.flush();
        app.show_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
        true
    };

    fn acquire_focus_and_grabs<'a>(
        conn: &'a RustConnection,
        win: Window,
        kbd_grab: &mut Option<KeyboardGrabGuard<'a, RustConnection>>,
        ptr_grab: &mut Option<PointerGrabGuard<'a, RustConnection>>,
        last_grab_retry: &mut Instant,
    ) {
        let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
        let _ = conn.flush();
        try_acquire_grabs_once(conn, win, kbd_grab, ptr_grab);
        *last_grab_retry = Instant::now();
    }

    fn try_acquire_grabs_once<'a>(
        conn: &'a RustConnection,
        win: Window,
        kbd_grab: &mut Option<KeyboardGrabGuard<'a, RustConnection>>,
        ptr_grab: &mut Option<PointerGrabGuard<'a, RustConnection>>,
    ) {
        if kbd_grab.is_none() {
            if let Ok(Some(g)) = KeyboardGrabGuard::acquire(conn, win, true) {
                *kbd_grab = Some(g);
                let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
                let _ = conn.flush();
            }
        }
        if ptr_grab.is_none() {
            let mask = EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION;
            if let Ok(Some(g)) = PointerGrabGuard::acquire(conn, win, true, mask) {
                *ptr_grab = Some(g);
            }
        }
    }

    let mut last_grab_retry = Instant::now() - Duration::from_secs(1);

    // Standalone immediate show + optional `--shot` exit
    if let Some(ref so) = standalone {
        let init_q = so.initial_query.as_deref();
        if do_show(
            &conn,
            &mut surface,
            &mut pill_surface,
            &mut text_engine,
            &mut icons,
            &mut thumbs,
            &mut cursors,
            &mut app,
            init_q,
            so.pill_rect,
        ) {
            // Give searchd up to 80 ms to respond if online before taking standalone --shot
            if app.link.fd().is_some() {
                let dl = Instant::now() + Duration::from_millis(80);
                while Instant::now() < dl {
                    if app.process_search_replies() {
                        paint_and_present(
                            &conn,
                            &mut surface,
                            &mut pill_surface,
                            &mut text_engine,
                            &mut icons,
                            &mut thumbs,
                            &mut app,
                        );
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            }
            if let Some(ref shot_p) = so.shot_path {
                let _ = surface.save_png(shot_p);
                let out = app.stats_json((surface.width() as u64) * (surface.height() as u64) * 4);
                println!("{}", serde_json::to_string(&out).unwrap_or_default());
                do_hide(
                    &conn,
                    &mut surface,
                    &mut pill_surface,
                    &mut icons,
                    &mut thumbs,
                    &mut cursors,
                    &mut kbd_grab,
                    &mut ptr_grab,
                    &mut app,
                );
                cursors.release(&conn);
                return 0;
            }
            if app.owns_input() {
                acquire_focus_and_grabs(&conn, win, &mut kbd_grab, &mut ptr_grab, &mut last_grab_retry);
            }
        }
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);

    while !STOP.load(Ordering::SeqCst) {
        let mut need_repaint = false;
        let mut need_resize_win = false;

        // 1. Drain async replies from searchd (Python or Rust)
        if app.process_search_replies() && app.visible {
            need_repaint = true;
        }

        // 2. Drain X11 events (coalescing MotionNotify for zero-flicker 160 Hz hover/drag)
        let mut pending_motion: Option<(Window, i16, i16, i16, i16)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                }
                Event::MappingNotify(m) => {
                    // Layout switch / setxkbmap / temporary remaps: re-read the table so
                    // typed keys never decode through a stale keymap.
                    if mapping_reload_needed(m.request) {
                        keymap = MultiGroupKeymap::from_connection(&conn);
                    }
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    keymap = MultiGroupKeymap::from_connection(&conn);
                }
                Event::PropertyNotify(pn) if pn.window == root_win => {
                    if pn.atom == atom_fs_active && atom_fs_active != 0 {
                        fullscreen_active = glass::is_fullscreen_active(&conn, root_win);
                    } else if (pn.atom == atom_glass_gen || pn.atom == atom_blur_seq)
                        && app.visible
                        && app.glass_cache.is_active()
                    {
                        app.glass_coalescer.on_property_notify(
                            pn.atom == atom_glass_gen,
                            pn.atom == atom_blur_seq,
                        );
                    }
                }
                Event::Expose(e) if app.visible && e.count == 0 => {
                    if e.window == win {
                        let _ = surface.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                    } else if e.window == pill_win && app.pill_mapped {
                        let _ = pill_surface.present(&conn, pill_win, pill_gc, depth);
                        let _ = conn.flush();
                    }
                }
                Event::MotionNotify(m) if app.visible => {
                    pending_motion = Some((m.event, m.event_x, m.event_y, m.root_x, m.root_y));
                }
                Event::LeaveNotify(ln) if app.visible => {
                    if ln.event == win {
                        if app.hover.is_some() {
                            app.hover = None;
                            need_repaint = true;
                        }
                        cursors.set(&conn, win, CursorKind::Arrow);
                    }
                }
                Event::ButtonRelease(br) if app.visible => {
                    if br.detail == 1 {
                        if app.dragging_box {
                            app.dragging_box = false;
                            if app.anchor == Some(app.cur) {
                                app.anchor = None;
                            }
                        }
                        if app.dragging_scrollbar.take().is_some() {
                            need_repaint = true;
                        }
                        let armed = app.press.take();
                        if armed.is_some() {
                            let (gox, goy) = app.glass_cache.card_offset();
                            let ex = br.event_x as i32 - gox;
                            let ey = br.event_y as i32 - goy;
                            let released = if br.event == win
                                && ex >= 0
                                && ey >= 0
                                && ex < app.phys_w() as i32
                                && ey < app.phys_h() as i32
                            {
                                let lx = (ex as f32 / app.scale).round() as i32;
                                let ly = (ey as f32 / app.scale).round() as i32;
                                app.hit_at(lx, ly)
                            } else {
                                None
                            };
                            let key_now = app.selected_key();
                            if release_completes_click(armed.as_ref(), released, key_now.as_deref()) {
                                let close = match armed.map(|a| a.hit) {
                                    Some(HitKind::Act(aidx)) => {
                                        match app.actions.get(aidx).map(|a| a.id.clone()) {
                                            Some(aid) => app.do_action(&aid, true, &conn, win, &mut clip),
                                            None => false,
                                        }
                                    }
                                    _ => app.activate(&conn, win, &mut clip),
                                };
                                if close {
                                    do_hide(
                                        &conn,
                                        &mut surface,
                                        &mut pill_surface,
                                        &mut icons,
                                        &mut thumbs,
                                        &mut cursors,
                                        &mut kbd_grab,
                                        &mut ptr_grab,
                                        &mut app,
                                    );
                                } else {
                                    need_repaint = true;
                                }
                            }
                        }
                    }
                }
                Event::ButtonPress(bp) if app.visible => {
                    // Any new press drops a stale arm (e.g. its release went to another window).
                    app.press = None;
                    let rx = bp.root_x as i32;
                    let ry = bp.root_y as i32;

                    // Click inside seamless taskbar pill overlay -> place/drag text cursor (NEVER dismiss!)
                    if app.pill_mapped && (bp.event == pill_win || app.pill_contains_root(rx, ry)) {
                        if app.owns_input() && (kbd_grab.is_none() || ptr_grab.is_none()) {
                            acquire_focus_and_grabs(
                                &conn,
                                win,
                                &mut kbd_grab,
                                &mut ptr_grab,
                                &mut last_grab_retry,
                            );
                        }
                        if bp.detail == 1 {
                            if let Some((px, _, plw, _)) = app.pill_rect {
                                let shift = (u16::from(bp.state) & 0x0001) != 0;
                                if let Some(ref mut eng) = text_engine {
                                    let rel_x = rx - px;
                                    let idx = pill_char_index_at(
                                        eng,
                                        &app.query,
                                        app.cur,
                                        plw as i32,
                                        app.scale,
                                        rel_x,
                                        app.ui_style(),
                                    );
                                    app.handle_box_mouse_press(
                                        idx,
                                        (rel_x as f32 / app.scale).round() as i32,
                                        shift,
                                        Instant::now(),
                                    );
                                    need_repaint = true;
                                }
                            }
                        }
                        continue;
                    }

                    let pw = app.phys_w() as i32;
                    let ph = app.phys_h() as i32;
                    let (gox, goy) = app.glass_cache.card_offset();
                    let ex = bp.event_x as i32 - gox;
                    let ey = bp.event_y as i32 - goy;

                    // Mouse wheel (Button4/5) — preserve natural per-event scroll steps
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if bp.event == win && ex >= 0 && ey >= 0 && ex < pw && ey < ph {
                            let lx = (ex as f32 / app.scale).round() as i32;
                            let ly = (ey as f32 / app.scale).round() as i32;
                            if app.list_rect().contains(lx, ly) && app.max_scroll() > 0 {
                                let step = app.metrics.row_h * 3;
                                app.scroll = (app.scroll - dir * step).clamp(0, app.max_scroll());
                                app.hover = app.hit_at(lx, ly);
                                need_repaint = true;
                            }
                        }
                        continue;
                    }

                    // Click outside BOTH main results panel and pill overlay -> close both cleanly!
                    if bp.event != win || ex < 0 || ey < 0 || ex >= pw || ey >= ph {
                        do_hide(
                            &conn,
                            &mut surface,
                            &mut pill_surface,
                            &mut icons,
                            &mut thumbs,
                            &mut cursors,
                            &mut kbd_grab,
                            &mut ptr_grab,
                            &mut app,
                        );
                        continue;
                    }
                    if app.owns_input() && (kbd_grab.is_none() || ptr_grab.is_none()) {
                        acquire_focus_and_grabs(
                            &conn,
                            win,
                            &mut kbd_grab,
                            &mut ptr_grab,
                            &mut last_grab_retry,
                        );
                    }

                    let lx = (ex as f32 / app.scale).round() as i32;
                    let ly = (ey as f32 / app.scale).round() as i32;
                    let right_btn = bp.detail == 3;
                    let left_btn = bp.detail == 1;

                    let Some(hit) = app.hit_at(lx, ly) else {
                        continue;
                    };

                    match hit {
                        HitKind::Scrollbar if left_btn => {
                            if let Some(sb) = app.list_scrollbar() {
                                if let Some((grab, jumped)) = sb.on_press(lx, ly) {
                                    if let Some(ns) = jumped {
                                        app.scroll = ns.clamp(0, app.max_scroll());
                                    }
                                    app.dragging_scrollbar = Some(grab);
                                    need_repaint = true;
                                }
                            }
                        }
                        HitKind::Tab(i) if left_btn => {
                            app.set_tab(i);
                            need_repaint = true;
                        }
                        HitKind::TabMore if left_btn => {
                            if !app.overflow_tabs.is_empty() {
                                let menu_items: Vec<MenuItem> = app
                                    .overflow_tabs
                                    .iter()
                                    .map(|&ti| {
                                        let m = if ti == app.cat {
                                            MenuMark::Check
                                        } else {
                                            MenuMark::None
                                        };
                                        MenuItem::action(format!("tab:{ti}"), i18n::tr(TABS[ti].1))
                                            .with_mark(m)
                                    })
                                    .collect();
                                kbd_grab.take();
                                ptr_grab.take();
                                let pill_vis = app.pill_mapped;
                                let mut on_expose = || {
                                    let _ = surface.present(&conn, win, gc, depth);
                                    if pill_vis {
                                        let _ = pill_surface.present(&conn, pill_win, pill_gc, depth);
                                    }
                                    let _ = conn.flush();
                                };
                                let picked = if let Some(ref mut eng) = text_engine {
                                    show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        eng,
                                        &mut icons,
                                        &menu_items,
                                        bp.root_x as i32,
                                        bp.root_y as i32,
                                        app.scale,
                                        None,
                                        app.light_override,
                                        Some(&mut on_expose),
                                    )
                                } else {
                                    None
                                };
                                if let Some(id) = picked {
                                    if let Some(rest) = id.strip_prefix("tab:") {
                                        if let Ok(ti) = rest.parse::<usize>() {
                                            app.set_tab(ti);
                                        }
                                    }
                                }
                                if app.visible && app.owns_input() {
                                    acquire_focus_and_grabs(
                                        &conn,
                                        win,
                                        &mut kbd_grab,
                                        &mut ptr_grab,
                                        &mut last_grab_retry,
                                    );
                                }
                                need_repaint = true;
                            }
                        }
                        HitKind::More if left_btn => {
                            let paused = app.status.manual_pause;
                            let menu_items = vec![
                                MenuItem::action("settings", i18n::tr("Search settings")),
                                MenuItem::action(
                                    "pause",
                                    if paused {
                                        i18n::tr("Resume indexing")
                                    } else {
                                        i18n::tr("Pause indexing")
                                    },
                                ),
                                MenuItem::Separator,
                                MenuItem::action(
                                    "clear_history",
                                    i18n::tr("Clear search history"),
                                ),
                            ];
                            kbd_grab.take();
                            ptr_grab.take();
                            let pill_vis = app.pill_mapped;
                            let mut on_expose = || {
                                let _ = surface.present(&conn, win, gc, depth);
                                if pill_vis {
                                    let _ = pill_surface.present(&conn, pill_win, pill_gc, depth);
                                }
                                let _ = conn.flush();
                            };
                            let picked = if let Some(ref mut eng) = text_engine {
                                show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    eng,
                                    &mut icons,
                                    &menu_items,
                                    bp.root_x as i32,
                                    bp.root_y as i32,
                                    app.scale,
                                    None,
                                    app.light_override,
                                    Some(&mut on_expose),
                                )
                            } else {
                                None
                            };
                            match picked.as_deref() {
                                Some("settings") => {
                                    app.prev_focus = None;
                                    app.launcher
                                        .run(&["nfua-settings".into(), "--page".into(), "search".into()], None);
                                    do_hide(
                                        &conn,
                                        &mut surface,
                                        &mut pill_surface,
                                        &mut icons,
                                        &mut thumbs,
                                        &mut cursors,
                                        &mut kbd_grab,
                                        &mut ptr_grab,
                                        &mut app,
                                    );
                                }
                                Some("pause") => {
                                    app.link.send_pause(!paused);
                                    app.link.send_status();
                                }
                                Some("clear_history") => {
                                    app.link.send_clear_history();
                                    app.trigger_query();
                                }
                                _ => {}
                            }
                            if app.visible && app.owns_input() {
                                acquire_focus_and_grabs(
                                    &conn,
                                    win,
                                    &mut kbd_grab,
                                    &mut ptr_grab,
                                    &mut last_grab_retry,
                                );
                                need_repaint = true;
                            }
                        }
                        HitKind::Collapse if left_btn => {
                            if app.set_expanded(false, false) {
                                need_resize_win = true;
                            }
                            need_repaint = true;
                        }
                        HitKind::Head(idx) if left_btn => {
                            if let Some(cat) = app.rows.get(idx).map(|r| r.cat.clone()) {
                                if let Some(ti) = TABS.iter().position(|(c, _)| *c == cat) {
                                    app.set_tab(ti);
                                    need_repaint = true;
                                }
                            }
                        }
                        HitKind::Row(idx) | HitKind::Chev(idx) => {
                            let is_chev = matches!(hit, HitKind::Chev(_));
                            let again = is_chev && app.sel == idx as isize;
                            app.sel = idx as isize;
                            app.manual_sel = true;
                            app.pane_focus = false;
                            app.rebuild_actions();
                            if is_chev && app.mode == LayoutMode::Compact {
                                let next_exp = !(again && app.expanded);
                                if app.set_expanded(next_exp, false) {
                                    need_resize_win = true;
                                }
                            }
                            need_repaint = true;

                            if right_btn {
                                if let Some(sel_it) = app.selected_item() {
                                    if sel_it.item_type == "search" {
                                        paint_and_present(
                                            &conn,
                                            &mut surface,
                                            &mut pill_surface,
                                            &mut text_engine,
                                            &mut icons,
                                            &mut thumbs,
                                            &mut app,
                                        );
                                        let menu_items = vec![MenuItem::action(
                                            "forget",
                                            i18n::tr("Remove from history"),
                                        )];
                                        kbd_grab.take();
                                        ptr_grab.take();
                                        let pill_vis = app.pill_mapped;
                                        let mut on_expose = || {
                                            let _ = surface.present(&conn, win, gc, depth);
                                            if pill_vis {
                                                let _ = pill_surface
                                                    .present(&conn, pill_win, pill_gc, depth);
                                            }
                                            let _ = conn.flush();
                                        };
                                        let picked = if let Some(ref mut eng) = text_engine {
                                            show_context_menu_with_expose(
                                                &conn,
                                                screen_num,
                                                eng,
                                                &mut icons,
                                                &menu_items,
                                                bp.root_x as i32,
                                                bp.root_y as i32,
                                                app.scale,
                                                None,
                                                app.light_override,
                                                Some(&mut on_expose),
                                            )
                                        } else {
                                            None
                                        };
                                        if picked.as_deref() == Some("forget") {
                                            app.link.send_forget(&sel_it.name);
                                            app.home_id = app.link.send_home(&app.cfg);
                                        }
                                        if app.visible && app.owns_input() {
                                            acquire_focus_and_grabs(
                                                &conn,
                                                win,
                                                &mut kbd_grab,
                                                &mut ptr_grab,
                                                &mut last_grab_retry,
                                            );
                                        }
                                    } else if !app.actions.is_empty() {
                                        // Paint selection first, then open native context menu!
                                        paint_and_present(
                                            &conn,
                                            &mut surface,
                                            &mut pill_surface,
                                            &mut text_engine,
                                            &mut icons,
                                            &mut thumbs,
                                            &mut app,
                                        );
                                        let menu_items: Vec<MenuItem> = app
                                            .actions
                                            .iter()
                                            .map(|a| {
                                                MenuItem::action(
                                                    &a.id,
                                                    i18n::tr_dyn(&a.label).into_owned(),
                                                )
                                            })
                                            .collect();
                                        kbd_grab.take();
                                        ptr_grab.take();
                                        let pill_vis = app.pill_mapped;
                                        let mut on_expose = || {
                                            let _ = surface.present(&conn, win, gc, depth);
                                            if pill_vis {
                                                let _ = pill_surface
                                                    .present(&conn, pill_win, pill_gc, depth);
                                            }
                                            let _ = conn.flush();
                                        };
                                        let picked = if let Some(ref mut eng) = text_engine {
                                            show_context_menu_with_expose(
                                                &conn,
                                                screen_num,
                                                eng,
                                                &mut icons,
                                                &menu_items,
                                                bp.root_x as i32,
                                                bp.root_y as i32,
                                                app.scale,
                                                None,
                                                app.light_override,
                                                Some(&mut on_expose),
                                            )
                                        } else {
                                            None
                                        };
                                        let mut closed = false;
                                        if let Some(aid) = picked {
                                            if app.do_action(&aid, true, &conn, win, &mut clip) {
                                                do_hide(
                                                    &conn,
                                                    &mut surface,
                                                    &mut pill_surface,
                                                    &mut icons,
                                                    &mut thumbs,
                                                    &mut cursors,
                                                    &mut kbd_grab,
                                                    &mut ptr_grab,
                                                    &mut app,
                                                );
                                                closed = true;
                                            }
                                        }
                                        if !closed && app.visible && app.owns_input() {
                                            acquire_focus_and_grabs(
                                                &conn,
                                                win,
                                                &mut kbd_grab,
                                                &mut ptr_grab,
                                                &mut last_grab_retry,
                                            );
                                        }
                                    }
                                }
                            } else if !is_chev && left_btn {
                                app.press = Some(PressArm { hit, key: app.selected_key() });
                            }
                        }
                        HitKind::Tile(ridx, tidx) => {
                            app.sel = ridx as isize;
                            app.tile = tidx;
                            app.manual_sel = true;
                            app.pane_focus = false;
                            app.rebuild_actions();
                            need_repaint = true;
                            if right_btn && !app.actions.is_empty() {
                                paint_and_present(
                                    &conn,
                                    &mut surface,
                                    &mut pill_surface,
                                    &mut text_engine,
                                    &mut icons,
                                    &mut thumbs,
                                    &mut app,
                                );
                                let menu_items: Vec<MenuItem> = app
                                    .actions
                                    .iter()
                                    .map(|a| {
                                        MenuItem::action(&a.id, i18n::tr_dyn(&a.label).into_owned())
                                    })
                                    .collect();
                                kbd_grab.take();
                                ptr_grab.take();
                                let pill_vis = app.pill_mapped;
                                let mut on_expose = || {
                                    let _ = surface.present(&conn, win, gc, depth);
                                    if pill_vis {
                                        let _ = pill_surface.present(&conn, pill_win, pill_gc, depth);
                                    }
                                    let _ = conn.flush();
                                };
                                let picked = if let Some(ref mut eng) = text_engine {
                                    show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        eng,
                                        &mut icons,
                                        &menu_items,
                                        bp.root_x as i32,
                                        bp.root_y as i32,
                                        app.scale,
                                        None,
                                        app.light_override,
                                        Some(&mut on_expose),
                                    )
                                } else {
                                    None
                                };
                                let mut closed = false;
                                if let Some(aid) = picked {
                                    if app.do_action(&aid, true, &conn, win, &mut clip) {
                                        do_hide(
                                            &conn,
                                            &mut surface,
                                            &mut pill_surface,
                                            &mut icons,
                                            &mut thumbs,
                                            &mut cursors,
                                            &mut kbd_grab,
                                            &mut ptr_grab,
                                            &mut app,
                                        );
                                        closed = true;
                                    }
                                }
                                if !closed && app.visible && app.owns_input() {
                                    acquire_focus_and_grabs(
                                        &conn,
                                        win,
                                        &mut kbd_grab,
                                        &mut ptr_grab,
                                        &mut last_grab_retry,
                                    );
                                }
                            } else if left_btn {
                                app.press = Some(PressArm { hit, key: app.selected_key() });
                            }
                        }
                        HitKind::Act(aidx) if left_btn => {
                            if app.actions.get(aidx).is_some() {
                                app.press = Some(PressArm { hit, key: app.selected_key() });
                            }
                        }
                        HitKind::Recent(ridx) => {
                            let s = app
                                .home
                                .as_ref()
                                .and_then(|h| h.searches.get(ridx).cloned());
                            if let Some(q_str) = s {
                                if right_btn {
                                    let menu_items = vec![MenuItem::action(
                                        "forget",
                                        i18n::tr("Remove from history"),
                                    )];
                                    kbd_grab.take();
                                    ptr_grab.take();
                                    let pill_vis = app.pill_mapped;
                                    let mut on_expose = || {
                                        let _ = surface.present(&conn, win, gc, depth);
                                        if pill_vis {
                                            let _ = pill_surface
                                                .present(&conn, pill_win, pill_gc, depth);
                                        }
                                        let _ = conn.flush();
                                    };
                                    let picked = if let Some(ref mut eng) = text_engine {
                                        show_context_menu_with_expose(
                                            &conn,
                                            screen_num,
                                            eng,
                                            &mut icons,
                                            &menu_items,
                                            bp.root_x as i32,
                                            bp.root_y as i32,
                                            app.scale,
                                            None,
                                            app.light_override,
                                            Some(&mut on_expose),
                                        )
                                    } else {
                                        None
                                    };
                                    if picked.as_deref() == Some("forget") {
                                        app.link.send_forget(&q_str);
                                        app.home_id = app.link.send_home(&app.cfg);
                                    }
                                    if app.visible && app.owns_input() {
                                        acquire_focus_and_grabs(
                                            &conn,
                                            win,
                                            &mut kbd_grab,
                                            &mut ptr_grab,
                                            &mut last_grab_retry,
                                        );
                                        need_repaint = true;
                                    }
                                } else if left_btn {
                                    app.query = q_str;
                                    app.cur = app.query.chars().count();
                                    app.anchor = None;
                                    app.t_key = Some(Instant::now());
                                    app.trigger_query();
                                    need_repaint = true;
                                }
                            }
                        }
                        HitKind::Box if left_btn => {
                            let shift = (u16::from(bp.state) & 0x0001) != 0;
                            if let Some(ref mut eng) = text_engine {
                                let idx = box_char_index_at(
                                    eng,
                                    &app.query,
                                    app.cur,
                                    app.w,
                                    app.scale,
                                    lx,
                                    app.mode,
                                    app.ui_style(),
                                );
                                app.handle_box_mouse_press(idx, lx, shift, Instant::now());
                                need_repaint = true;
                            }
                        }
                        _ => {}
                    }
                }
                Event::KeyPress(e) if app.visible => {
                    let st = u16::from(e.state);
                    let shift = (st & 0x0001) != 0;
                    let ctrl = (st & 0x0004) != 0;
                    let alt = (st & 0x0008) != 0;
                    let g0 = keymap.shortcut_keysym(e.detail);
                    let ks = keymap.keysym_for_event(e.detail, st);

                    if g0 == XK_ESCAPE || ks == XK_ESCAPE {
                        if app.mode == LayoutMode::Compact && app.expanded {
                            if app.set_expanded(false, false) {
                                need_resize_win = true;
                            }
                            need_repaint = true;
                        } else {
                            do_hide(
                                &conn,
                                &mut surface,
                                &mut pill_surface,
                                &mut icons,
                                &mut thumbs,
                                &mut cursors,
                                &mut kbd_grab,
                                &mut ptr_grab,
                                &mut app,
                            );
                        }
                        continue;
                    }
                    if g0 == XK_RETURN || g0 == XK_KP_ENTER || ks == XK_RETURN || ks == XK_KP_ENTER {
                        let should_close = if app.pane_focus && !app.actions.is_empty() {
                            let aid = app.actions[app.act_sel].id.clone();
                            app.do_action(&aid, true, &conn, win, &mut clip)
                        } else if ctrl && shift {
                            app.do_action("admin", true, &conn, win, &mut clip)
                        } else if ctrl {
                            app.do_action("location", true, &conn, win, &mut clip)
                        } else {
                            app.activate(&conn, win, &mut clip)
                        };
                        if should_close {
                            do_hide(
                                &conn,
                                &mut surface,
                                &mut pill_surface,
                                &mut icons,
                                &mut thumbs,
                                &mut cursors,
                                &mut kbd_grab,
                                &mut ptr_grab,
                                &mut app,
                            );
                        } else {
                            need_repaint = true;
                        }
                        continue;
                    }
                    if g0 == XK_TAB || ks == XK_TAB || ks == XK_ISO_LEFT_TAB {
                        let delta = if shift || ks == XK_ISO_LEFT_TAB {
                            TABS.len() - 1
                        } else {
                            1
                        };
                        app.set_tab((app.cat + delta) % TABS.len());
                        need_repaint = true;
                        continue;
                    }
                    if g0 == XK_DOWN || g0 == XK_UP {
                        app.move_sel(if g0 == XK_DOWN { 1 } else { -1 });
                        need_repaint = true;
                        continue;
                    }
                    if g0 == XK_PAGE_DOWN || g0 == XK_PAGE_UP {
                        let d = if g0 == XK_PAGE_DOWN { 1 } else { -1 };
                        for _ in 0..8 {
                            app.move_sel(d);
                        }
                        need_repaint = true;
                        continue;
                    }

                    let row_is_tiles = app.sel >= 0
                        && app
                            .rows
                            .get(app.sel as usize)
                            .map(|r| r.kind == RowKind::Tiles)
                            .unwrap_or(false);
                    if g0 == XK_RIGHT && !shift && !ctrl {
                        if row_is_tiles && app.query.is_empty() {
                            let n_tiles = app.rows[app.sel as usize].items.len();
                            if n_tiles > 0 {
                                app.tile = (app.tile + 1).min(n_tiles - 1);
                                app.rebuild_actions();
                                need_repaint = true;
                            }
                            continue;
                        }
                        let has_sel = app.anchor.is_some_and(|a| a != app.cur);
                        if app.cur >= app.query_char_len()
                            && !has_sel
                            && !app.actions.is_empty()
                            && !app.pane_focus
                        {
                            app.pane_focus = true;
                            app.act_sel = 0;
                            if app.set_expanded(true, true) {
                                need_resize_win = true;
                            }
                            need_repaint = true;
                            continue;
                        }
                    }
                    if g0 == XK_LEFT && !shift && !ctrl {
                        if app.pane_focus || (app.mode == LayoutMode::Compact && app.expanded) {
                            app.pane_focus = false;
                            if app.set_expanded(false, false) {
                                need_resize_win = true;
                            }
                            need_repaint = true;
                            continue;
                        }
                        if row_is_tiles && app.query.is_empty() {
                            app.tile = app.tile.saturating_sub(1);
                            app.rebuild_actions();
                            need_repaint = true;
                            continue;
                        }
                    }

                    // Search box text editing (normal flyout mode AND inline taskbar pill mode)
                    if app.owns_input() {
                        let sel = app.sel_range();
                        if ctrl && !alt && matches!(g0, 0x63 | 0x43 | 0x78 | 0x58 | 0x76 | 0x56) {
                            match g0 {
                                0x63 | 0x43 | 0x78 | 0x58 => {
                                    // Ctrl+C / Ctrl+X
                                    let is_cut = g0 == 0x78 || g0 == 0x58;
                                    if let Some((a, b)) = sel {
                                        let txt = slice_chars(&app.query, a, b);
                                        clip.set_text(&conn, win, txt);
                                        if is_cut {
                                            app.replace_range(a, b, "");
                                            need_repaint = true;
                                        }
                                    } else if !is_cut {
                                        app.do_action("copy", false, &conn, win, &mut clip);
                                    }
                                }
                                0x76 | 0x56 => {
                                    // Ctrl+V (Paste via ClipboardManager)
                                    if let Some(raw) =
                                        clip.read_text(&conn, win, false, Duration::from_millis(180))
                                    {
                                        let cleaned = clean_pasted_query(&raw);
                                        if !cleaned.is_empty() {
                                            let (a, b) = sel.unwrap_or((app.cur, app.cur));
                                            app.replace_range(a, b, &cleaned);
                                            need_repaint = true;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        } else {
                            let decoded = if !ctrl && !alt {
                                keymap.decode_char(e.detail, st)
                            } else {
                                None
                            };
                            if app.apply_box_edit_key(g0, decoded, ctrl, shift, alt) {
                                need_repaint = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced MotionNotify (hover highlight + HiDPI themed cursor + box/pill drag-select)
        if let Some((ev_win, mx, my, rx, ry)) = pending_motion {
            if app.visible {
                let over_pill = app.pill_mapped
                    && (ev_win == pill_win || app.pill_contains_root(rx as i32, ry as i32));
                if let Some(grab) = app.dragging_scrollbar {
                    if let Some(sb) = app.list_scrollbar() {
                        let ly = ((ry as i32 - app.win_y) as f32 / app.scale).round() as i32;
                        let ns = sb.drag_scroll(ly, grab).clamp(0, app.max_scroll());
                        if ns != app.scroll {
                            app.scroll = ns;
                            need_repaint = true;
                        }
                    }
                } else if app.dragging_box {
                    if let Some(ref mut eng) = text_engine {
                        let idx = if let Some((px, _, plw, _)) = app.pill_rect {
                            pill_char_index_at(
                                eng,
                                &app.query,
                                app.cur,
                                plw as i32,
                                app.scale,
                                (rx as i32) - px,
                                app.ui_style(),
                            )
                        } else {
                            let (gox, _) = app.glass_cache.card_offset();
                            let lx = ((mx as i32 - gox) as f32 / app.scale).round() as i32;
                            box_char_index_at(
                                eng,
                                &app.query,
                                app.cur,
                                app.w,
                                app.scale,
                                lx,
                                app.mode,
                                app.ui_style(),
                            )
                        };
                        if idx != app.cur {
                            app.cur = idx;
                            need_repaint = true;
                        }
                    }
                } else if over_pill {
                    cursors.set(&conn, pill_win, CursorKind::Text);
                    if app.hover.is_some() {
                        app.hover = None;
                        need_repaint = true;
                    }
                } else if ev_win == win {
                    let (gox, goy) = app.glass_cache.card_offset();
                    let lx = ((mx as i32 - gox) as f32 / app.scale).round() as i32;
                    let ly = ((my as i32 - goy) as f32 / app.scale).round() as i32;
                    let hit = app.hit_at(lx, ly);
                    cursors.set(&conn, win, FlyoutApp::cursor_for_hit(hit));
                    if hit != app.hover {
                        app.hover = hit;
                        need_repaint = true;
                    }
                }
            }
        }

        // 3. Poll flyout IPC server socket
        if app.glass_coalescer.take_due_refresh(
            app.visible,
            app.glass_cache.is_active(),
            fullscreen_active,
            Instant::now(),
        ) && app.glass_cache.refresh_from_wallpaper_shm(
            &mut blur_reader,
            app.win_x,
            app.win_y,
            app.glass_coalescer.cfg,
        ) {
            need_repaint = true;
        }
        let mut quit_now = false;
        let mut cfg_dirty = false;
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                if let Some(r) = cli::serve_hook(
                    trimmed,
                    &keys,
                    || UiConfig::load().effective_hook_values(),
                    |k, v| {
                        let res = UiConfig::write_hook_key(&cfg_path, k, v);
                        if res.is_ok() {
                            cfg_dirty = true;
                        }
                        res
                    },
                    || {
                        let mut st = Map::new();
                        st.insert("visible".into(), json!(app.visible));
                        st.insert("query".into(), json!(app.query));
                        st.insert(
                            "hits".into(),
                            json!(app
                                .rows
                                .iter()
                                .filter(|r| matches!(r.kind, RowKind::Best | RowKind::Item))
                                .count()),
                        );
                        st.insert("query_ms".into(), json!(app.query_ms));
                        st.insert("open_ms".into(), json!(app.show_ms));
                        st.insert("layout".into(), json!(app.mode.as_str()));
                        st.insert(
                            "shm_bytes".into(),
                            json!((surface.width() as u64) * (surface.height() as u64) * 4),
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
                    "STATS" => {
                        if app.refresh_theme_state() && app.visible {
                            let layout_changed = app.choose_layout_and_place();
                            if layout_changed {
                                app.relayout(app.selected_key().as_deref());
                            }
                            need_resize_win = true;
                            need_repaint = true;
                        }
                        let sb = (surface.width() as u64) * (surface.height() as u64) * 4;
                        Some(format!("OK {}", app.stats_json(sb)))
                    }
                    "SHOW" => {
                        if !app.visible || !app.has_panel_box() {
                            kbd_grab.take();
                            ptr_grab.take();
                            if do_show(
                                &conn,
                                &mut surface,
                                &mut pill_surface,
                                &mut text_engine,
                                &mut icons,
                                &mut thumbs,
                                &mut cursors,
                                &mut app,
                                None,
                                None,
                            ) {
                                acquire_focus_and_grabs(
                                    &conn,
                                    win,
                                    &mut kbd_grab,
                                    &mut ptr_grab,
                                    &mut last_grab_retry,
                                );
                            }
                        }
                        Some("OK".into())
                    }
                    "PILL_RECT" | "SHOW_PILL" => {
                        let Some(rect) = parse_pill_rect(rest) else {
                            return Some("ERR usage: PILL_RECT X,Y,W,H".into());
                        };
                        kbd_grab.take();
                        ptr_grab.take();
                        if do_show(
                            &conn,
                            &mut surface,
                            &mut pill_surface,
                            &mut text_engine,
                            &mut icons,
                            &mut thumbs,
                            &mut cursors,
                            &mut app,
                            None,
                            Some(rect),
                        ) {
                            acquire_focus_and_grabs(
                                &conn,
                                win,
                                &mut kbd_grab,
                                &mut ptr_grab,
                                &mut last_grab_retry,
                            );
                        }
                        Some("OK".into())
                    }
                    "QUERY" => {
                        let rest = sanitize_query(rest);
                        let rest = rest.as_str();
                        if app.visible && app.owns_input() {
                            app.query = rest.to_string();
                            app.cur = app.query.chars().count();
                            app.anchor = None;
                            app.t_key = Some(Instant::now());
                            app.trigger_query();
                            if app.link.has_pending_local() {
                                app.process_search_replies();
                            }
                            need_repaint = true;
                        } else {
                            kbd_grab.take();
                            ptr_grab.take();
                            if do_show(
                                &conn,
                                &mut surface,
                                &mut pill_surface,
                                &mut text_engine,
                                &mut icons,
                                &mut thumbs,
                                &mut cursors,
                                &mut app,
                                Some(rest),
                                None,
                            ) {
                                acquire_focus_and_grabs(
                                    &conn,
                                    win,
                                    &mut kbd_grab,
                                    &mut ptr_grab,
                                    &mut last_grab_retry,
                                );
                            }
                        }
                        Some("OK".into())
                    }
                    "TOGGLE" => {
                        if app.visible {
                            do_hide(
                                &conn,
                                &mut surface,
                                &mut pill_surface,
                                &mut icons,
                                &mut thumbs,
                                &mut cursors,
                                &mut kbd_grab,
                                &mut ptr_grab,
                                &mut app,
                            );
                        } else {
                            let ok_debounce = app
                                .hidden_at
                                .map(|t| t.elapsed() > Duration::from_millis(250))
                                .unwrap_or(true);
                            if ok_debounce {
                                kbd_grab.take();
                                ptr_grab.take();
                                if do_show(
                                    &conn,
                                    &mut surface,
                                    &mut pill_surface,
                                    &mut text_engine,
                                    &mut icons,
                                    &mut thumbs,
                                    &mut cursors,
                                    &mut app,
                                    None,
                                    None,
                                ) {
                                    acquire_focus_and_grabs(
                                        &conn,
                                        win,
                                        &mut kbd_grab,
                                        &mut ptr_grab,
                                        &mut last_grab_retry,
                                    );
                                }
                            }
                        }
                        Some("OK".into())
                    }
                    "HIDE" | "BOXCLOSE" => {
                        do_hide(
                            &conn,
                            &mut surface,
                            &mut pill_surface,
                            &mut icons,
                            &mut thumbs,
                            &mut cursors,
                            &mut kbd_grab,
                            &mut ptr_grab,
                            &mut app,
                        );
                        Some("OK".into())
                    }
                    "BOX" => {
                        let nums: Vec<i32> = rest
                            .split_whitespace()
                            .filter_map(|s| s.parse::<f64>().ok().map(|n| n.round() as i32))
                            .collect();
                        if nums.len() != 4 || nums[2] <= 0 || nums[3] <= 0 {
                            return Some("ERR usage: BOX x y w h".into());
                        }
                        let rect = [nums[0], nums[1], nums[2], nums[3]];
                        let mon = [0, 0, scr_w, scr_h];
                        let edge = box_edge(rect, mon);
                        kbd_grab.take();
                        ptr_grab.take();
                        if app.pill_mapped {
                            let _ = conn.unmap_window(pill_win);
                            app.pill_mapped = false;
                        }
                        app.pill_rect = None;
                        pill_surface.release(&conn);
                        app.refresh_theme_state();
                        let box_anchor = (rect[0] + rect[2] / 2, rect[1] + rect[3] / 2);
                        let next_scale = monitor_scale::resolve_surface_scale(
                            &conn,
                            screen_num,
                            box_anchor,
                            base_scale,
                        );
                        if (next_scale - app.scale).abs() > 0.001 {
                            app.scale = next_scale;
                            cursors.release(&conn);
                            cursors = CursorManager::new(&conn, screen_num, app.scale);
                        }
                        app.box_state = Some(BoxState { rect, edge, monitor: mon });
                        app.query.clear();
                        app.cur = 0;
                        app.anchor = None;
                        app.expanded = false;
                        app.choose_layout_and_place();
                        app.trigger_query();
                        app.link.send_status();
                        let pw = app.phys_w();
                        let ph = app.phys_h();
                        let (wx, wy, ww, wh) = if !app.visible {
                            let gcfg = glass::current_config();
                            app.glass_coalescer.sync_config(gcfg);
                            app.glass_coalescer.mark_refreshed_now(Instant::now());
                            let is_light = app
                                .light_override
                                .unwrap_or(app.theme_cache.snapshot().shell_mode == ThemeMode::Light);
                            let g_modern = app.ui_style().is_modern();
                            let g_r = glass::popup_corner_radius(g_modern, pw as i32, ph as i32, app.scale);
                            match app.glass_cache.capture_card_with_pad(
                                &conn,
                                screen_num,
                                app.win_x,
                                app.win_y,
                                pw,
                                ph,
                                g_modern,
                                g_r,
                                app.scale,
                                is_light,
                                gcfg,
                            ) {
                                Some(pr) => (pr.win_x, pr.win_y, pr.win_w, pr.win_h),
                                None => (app.win_x, app.win_y, pw, ph),
                            }
                        } else {
                            app.glass_cache.clear();
                            (app.win_x, app.win_y, pw, ph)
                        };
                        let _ = conn.configure_window(
                            win,
                            &ConfigureWindowAux::new()
                                .x(wx)
                                .y(wy)
                                .width(ww)
                                .height(wh)
                                .stack_mode(StackMode::ABOVE),
                        );
                        let shape_r = if app.glass_cache.is_active() {
                            0
                        } else {
                            app.window_shape_radius_px()
                        };
                        apply_window_shape(
                            &conn,
                            win,
                            ww as i32,
                            wh as i32,
                            shape_r,
                        );
                        render_into_surface(
                            &conn,
                            &mut surface,
                            &mut text_engine,
                            &mut icons,
                            &mut thumbs,
                            &mut app,
                        );
                        if !app.visible {
                            let _ = conn.map_window(win);
                            app.visible = true;
                        }
                        let _ = surface.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                        Some("OK".into())
                    }
                    "BOXTEXT" => {
                        if app.box_state.is_none() {
                            return Some("ERR no box open".into());
                        }
                        let raw = line.trim_start();
                        let txt = if raw.len() > 7 {
                            raw[8..].trim_end_matches(['\r', '\n'])
                        } else {
                            ""
                        };
                        if txt != app.query {
                            app.query = txt.to_string();
                            app.cur = app.query.chars().count();
                            app.anchor = None;
                            app.manual_sel = false;
                            app.t_key = Some(Instant::now());
                            app.trigger_query();
                            need_repaint = true;
                        }
                        Some("OK".into())
                    }
                    "BOXKEY" => {
                        if app.box_state.is_none() {
                            return Some("ERR no box open".into());
                        }
                        let lower = rest.to_ascii_lowercase();
                        match lower.as_str() {
                            "up" => {
                                app.move_sel(-1);
                                need_repaint = true;
                            }
                            "down" => {
                                app.move_sel(1);
                                need_repaint = true;
                            }
                            "tab" => {
                                app.set_tab((app.cat + 1) % TABS.len());
                                need_repaint = true;
                            }
                            "shift+tab" => {
                                app.set_tab((app.cat + TABS.len() - 1) % TABS.len());
                                need_repaint = true;
                            }
                            "escape" | "esc" => {
                                do_hide(
                                    &conn,
                                    &mut surface,
                                    &mut pill_surface,
                                    &mut icons,
                                    &mut thumbs,
                                    &mut cursors,
                                    &mut kbd_grab,
                                    &mut ptr_grab,
                                    &mut app,
                                );
                            }
                            "return" | "enter" => {
                                if app.activate(&conn, win, &mut clip) {
                                    do_hide(
                                        &conn,
                                        &mut surface,
                                        &mut pill_surface,
                                        &mut icons,
                                        &mut thumbs,
                                        &mut cursors,
                                        &mut kbd_grab,
                                        &mut ptr_grab,
                                        &mut app,
                                    );
                                }
                            }
                            _ => return Some(format!("ERR unknown key {rest}")),
                        }
                        Some("OK".into())
                    }
                    "THEME" if app.test_mode => {
                        app.light_override = match rest.to_ascii_lowercase().as_str() {
                            "light" => Some(true),
                            "dark" => Some(false),
                            _ => None,
                        };
                        need_repaint = true;
                        Some("OK".into())
                    }
                    "SHOT" if app.test_mode && !rest.is_empty() => {
                        // Ensure latest async replies & theme are rendered before saving PNG
                        app.process_search_replies();
                        if app.refresh_theme_state() && app.visible {
                            let layout_changed = app.choose_layout_and_place();
                            if layout_changed {
                                app.relayout(app.selected_key().as_deref());
                            }
                            let pw = app.phys_w();
                            let ph = app.phys_h();
                            let _ = conn.configure_window(
                                win,
                                &ConfigureWindowAux::new()
                                    .x(app.win_x)
                                    .y(app.win_y)
                                    .width(pw)
                                    .height(ph)
                                    .stack_mode(StackMode::ABOVE),
                            );
                            apply_window_shape(
                                &conn,
                                win,
                                pw as i32,
                                ph as i32,
                                app.window_shape_radius_px(),
                            );
                        }
                        if app.visible {
                            paint_and_present(
                                &conn,
                                &mut surface,
                                &mut pill_surface,
                                &mut text_engine,
                                &mut icons,
                                &mut thumbs,
                                &mut app,
                            );
                        }
                        match surface.save_png(Path::new(rest)) {
                            Ok(()) => Some("OK".into()),
                            Err(e) => Some(format!("ERR {e}")),
                        }
                    }
                    "QUIT" => {
                        do_hide(
                            &conn,
                            &mut surface,
                            &mut pill_surface,
                            &mut icons,
                            &mut thumbs,
                            &mut cursors,
                            &mut kbd_grab,
                            &mut ptr_grab,
                            &mut app,
                        );
                        quit_now = true;
                        Some("OK".into())
                    }
                    _ => Some("ERR unknown".into()),
                }
            });
        }

        if cfg_dirty {
            app.cfg.reload_now();
        }
        if quit_now {
            break;
        }

        // 4. Live reload theme.json / locale.json / ui_style + blink caret while visible (0 wakeups when hidden!)
        if let Some(ref mut w) = live_watcher {
            if !app.visible {
                let _ = w.drain_changes();
            } else if !w.drain_changes().is_empty() && app.refresh_theme_state() {
                let old_geom = (app.win_x, app.win_y, app.w, app.h, app.box_top);
                let layout_changed = app.choose_layout_and_place();
                if layout_changed {
                    app.relayout(app.selected_key().as_deref());
                }
                if old_geom != (app.win_x, app.win_y, app.w, app.h, app.box_top) {
                    need_resize_win = true;
                } else {
                    apply_window_shape(
                        &conn,
                        win,
                        app.phys_w() as i32,
                        app.phys_h() as i32,
                        app.window_shape_radius_px(),
                    );
                }
                need_repaint = true;
            }
        }
        if app.visible && app.refresh_theme_state() {
            let old_geom = (app.win_x, app.win_y, app.w, app.h, app.box_top);
            let layout_changed = app.choose_layout_and_place();
            if layout_changed {
                app.relayout(app.selected_key().as_deref());
            }
            if old_geom != (app.win_x, app.win_y, app.w, app.h, app.box_top) {
                need_resize_win = true;
            } else {
                apply_window_shape(
                    &conn,
                    win,
                    app.phys_w() as i32,
                    app.phys_h() as i32,
                    app.window_shape_radius_px(),
                );
            }
            need_repaint = true;
        }
        if needs_grab_retry(
            app.visible,
            app.owns_input(),
            kbd_grab.is_some(),
            ptr_grab.is_some(),
        ) && last_grab_retry.elapsed() >= Duration::from_millis(GRAB_RETRY_MS)
        {
            last_grab_retry = Instant::now();
            try_acquire_grabs_once(&conn, win, &mut kbd_grab, &mut ptr_grab);
        }

        if app.visible && app.owns_input() && app.last_blink.elapsed() >= Duration::from_millis(530)
        {
            app.blink = !app.blink;
            app.last_blink = Instant::now();
            if app.pill_mapped && !need_repaint && !need_resize_win {
                paint_and_present_pill(&conn, &mut pill_surface, &mut text_engine, &mut icons, &app);
            } else {
                need_repaint = true;
            }
        }

        if need_resize_win && app.visible {
            let pw = app.phys_w();
            let ph = app.phys_h();
            app.glass_cache.clear();
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(app.win_x)
                    .y(app.win_y)
                    .width(pw)
                    .height(ph)
                    .stack_mode(StackMode::ABOVE),
            );
            apply_window_shape(
                &conn,
                win,
                pw as i32,
                ph as i32,
                app.window_shape_radius_px(),
            );
            need_repaint = true;
        }

        if need_repaint && app.visible {
            paint_and_present(
                &conn,
                &mut surface,
                &mut pill_surface,
                &mut text_engine,
                &mut icons,
                &mut thumbs,
                &mut app,
            );
        }

        // 5. Event-driven poll(2): include LineServer client_fds so accepted-but-unread clients never stall!
        let mut pfds = Vec::with_capacity(8);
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
        if let Some(dfd) = app.link.fd() {
            pfds.push(libc::pollfd {
                fd: dfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if app.visible {
            if let Some(ref w) = live_watcher {
                pfds.push(libc::pollfd {
                    fd: w.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let grabs_missing = needs_grab_retry(
            app.visible,
            app.owns_input(),
            kbd_grab.is_some(),
            ptr_grab.is_some(),
        );
        let mut timeout_ms = compute_poll_timeout_ms(
            app.link.has_pending_local(),
            app.visible,
            app.owns_input(),
            grabs_missing,
            last_grab_retry.elapsed(),
            app.last_blink.elapsed(),
        );
        if let Some(gt) = app.glass_coalescer.poll_timeout_ms(
            app.visible,
            app.glass_cache.is_active(),
            Instant::now(),
        ) {
            timeout_ms = if timeout_ms < 0 { gt } else { timeout_ms.min(gt) };
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    do_hide(
        &conn,
        &mut surface,
        &mut pill_surface,
        &mut icons,
        &mut thumbs,
        &mut cursors,
        &mut kbd_grab,
        &mut ptr_grab,
        &mut app,
    );
    cursors.release(&conn);
    0
}

fn needs_grab_retry(
    visible: bool,
    owns_input: bool,
    has_kbd_grab: bool,
    has_ptr_grab: bool,
) -> bool {
    visible && owns_input && (!has_kbd_grab || !has_ptr_grab)
}

fn compute_poll_timeout_ms(
    has_pending_local: bool,
    visible: bool,
    owns_input: bool,
    grabs_missing: bool,
    since_grab_retry: Duration,
    since_blink: Duration,
) -> libc::c_int {
    if has_pending_local {
        0
    } else if grabs_missing {
        let rem = Duration::from_millis(GRAB_RETRY_MS).saturating_sub(since_grab_retry);
        rem.as_millis().clamp(5, GRAB_RETRY_MS as u128) as libc::c_int
    } else if visible && owns_input {
        let rem = Duration::from_millis(530).saturating_sub(since_blink);
        rem.as_millis().clamp(15, 530) as libc::c_int
    } else if visible {
        500
    } else {
        -1
    }
}

fn run_hooks(args: &[String]) -> i32 {
    let keys = key_table();
    let cfg_path = UiConfig::config_path();
    let sock = flyout_socket_path();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let stopped_fn = || {
        let cfg = UiConfig::load();
        let mut m = Map::new();
        m.insert("memory_cap_on".into(), json!(cfg.memory_cap_on()));
        m.insert("memory_cap".into(), json!(cfg.memory_cap));
        m.insert("flyout.layout".into(), json!(cfg.layout_setting));
        m
    };
    let running_fn = || {
        match ipc::ask(&sock, "PING", Duration::from_millis(500)) {
            AskResult::Reply(_) => Some(std::process::id()),
            _ => None,
        }
    };
    match cli::run_hooks(
        args,
        "nfua-search",
        &keys,
        Some(&sock),
        &cfg_path,
        true,
        stopped_fn,
        running_fn,
        &mut stdout,
        &mut stderr,
    ) {
        Some(rc) => rc,
        None => {
            eprintln!("{HELP}");
            2
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        std::process::exit(0);
    }

    // Standard NFUA CLI hooks (--status, --get, --set, --keys)
    if let Some(first) = args.first().map(String::as_str) {
        if matches!(first, "--status" | "--get" | "--set" | "--keys") {
            std::process::exit(run_hooks(&args));
        }
    }

    // Daemon mode
    if args.iter().any(|a| a == "--daemon" || a == "--resident") {
        std::process::exit(run_event_loop(None));
    }

    // Standalone mode (opens directly without needing a separate daemon; supports --query/--shot/--dry-run/--theme/--test-sock/--pill-rect)
    if args.iter().any(|a| a == "--standalone") {
        let mut initial_query = None;
        let mut dry_run = false;
        let mut shot_path = None;
        let mut theme_override = None;
        let mut test_sock = None;
        let mut pill_rect = None;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--standalone" => {}
                "--dry-run" => dry_run = true,
                "--query" => {
                    if i + 1 < args.len() {
                        initial_query = Some(args[i + 1].clone());
                        i += 1;
                    }
                }
                "--shot" => {
                    if i + 1 < args.len() {
                        shot_path = Some(PathBuf::from(&args[i + 1]));
                        i += 1;
                    }
                }
                "--theme" => {
                    if i + 1 < args.len() {
                        theme_override = match args[i + 1].to_ascii_lowercase().as_str() {
                            "light" => Some(true),
                            "dark" => Some(false),
                            _ => None,
                        };
                        i += 1;
                    }
                }
                "--test-sock" => {
                    if i + 1 < args.len() {
                        test_sock = Some(PathBuf::from(&args[i + 1]));
                        i += 1;
                    }
                }
                "--pill-rect" => {
                    if i + 1 < args.len() {
                        match parse_pill_rect(&args[i + 1]) {
                            Some(r) => pill_rect = Some(r),
                            None => {
                                eprintln!(
                                    "nfua-search-ui-rs: invalid --pill-rect {} (expected X,Y,W,H)",
                                    args[i + 1]
                                );
                                std::process::exit(2);
                            }
                        }
                        i += 1;
                    } else {
                        eprintln!("nfua-search-ui-rs: --pill-rect requires X,Y,W,H");
                        std::process::exit(2);
                    }
                }
                other if other.starts_with("--pill-rect=") => {
                    let val = &other["--pill-rect=".len()..];
                    match parse_pill_rect(val) {
                        Some(r) => pill_rect = Some(r),
                        None => {
                            eprintln!(
                                "nfua-search-ui-rs: invalid --pill-rect {val} (expected X,Y,W,H)"
                            );
                            std::process::exit(2);
                        }
                    }
                }
                other => {
                    eprintln!("nfua-search-ui-rs: unknown option {other}");
                    std::process::exit(2);
                }
            }
            i += 1;
        }
        std::process::exit(run_event_loop(Some(StandaloneOpts {
            initial_query,
            dry_run,
            shot_path,
            theme_override,
            test_sock,
            pill_rect,
        })));
    }

    // Validate client flags strictly (never turn an unknown flag into TOGGLE!)
    let sock = flyout_socket_path();
    let mut client_pill_rect: Option<(i32, i32, u32, u32)> = None;
    let cmd = match args.first().map(String::as_str) {
        None | Some("--toggle") => {
            if args.len() > 1 {
                eprintln!("nfua-search-ui-rs: unexpected argument {}", args[1]);
                std::process::exit(2);
            }
            "TOGGLE".to_string()
        }
        Some("--show") => {
            if args.len() == 1 {
                "SHOW".to_string()
            } else if args.len() == 3 && args[1] == "--pill-rect" {
                let Some(r) = parse_pill_rect(&args[2]) else {
                    eprintln!(
                        "nfua-search-ui-rs: invalid --pill-rect {} (expected X,Y,W,H)",
                        args[2]
                    );
                    std::process::exit(2);
                };
                client_pill_rect = Some(r);
                format!("PILL_RECT {},{},{},{}", r.0, r.1, r.2, r.3)
            } else if args.len() == 2 && args[1].starts_with("--pill-rect=") {
                let val = &args[1]["--pill-rect=".len()..];
                let Some(r) = parse_pill_rect(val) else {
                    eprintln!("nfua-search-ui-rs: invalid --pill-rect {val} (expected X,Y,W,H)");
                    std::process::exit(2);
                };
                client_pill_rect = Some(r);
                format!("PILL_RECT {},{},{},{}", r.0, r.1, r.2, r.3)
            } else {
                eprintln!("nfua-search-ui-rs: unexpected argument {}", args[1]);
                std::process::exit(2);
            }
        }
        Some("--pill-rect") => {
            if args.len() != 2 {
                eprintln!("nfua-search-ui-rs: --pill-rect requires X,Y,W,H");
                std::process::exit(2);
            }
            let Some(r) = parse_pill_rect(&args[1]) else {
                eprintln!(
                    "nfua-search-ui-rs: invalid --pill-rect {} (expected X,Y,W,H)",
                    args[1]
                );
                std::process::exit(2);
            };
            client_pill_rect = Some(r);
            format!("PILL_RECT {},{},{},{}", r.0, r.1, r.2, r.3)
        }
        Some(arg) if arg.starts_with("--pill-rect=") => {
            if args.len() > 1 {
                eprintln!("nfua-search-ui-rs: unexpected argument {}", args[1]);
                std::process::exit(2);
            }
            let val = &arg["--pill-rect=".len()..];
            let Some(r) = parse_pill_rect(val) else {
                eprintln!("nfua-search-ui-rs: invalid --pill-rect {val} (expected X,Y,W,H)");
                std::process::exit(2);
            };
            client_pill_rect = Some(r);
            format!("PILL_RECT {},{},{},{}", r.0, r.1, r.2, r.3)
        }
        Some("--hide") => "HIDE".to_string(),
        Some("--quit") => "QUIT".to_string(),
        Some("--stats") => "STATS".to_string(),
        Some("--query") => format!("QUERY {}", args[1..].join(" ")),
        Some(other) => {
            eprintln!("nfua-search-ui-rs: unknown option {other} (see --help)");
            std::process::exit(2);
        }
    };

    match ipc::ask(&sock, &cmd, Duration::from_secs(2)) {
        AskResult::Reply(reply) => {
            if matches!(cmd.as_str(), "STATS" | "QUIT") {
                println!("{reply}");
            }
            std::process::exit(0);
        }
        _ => {
            if matches!(cmd.as_str(), "QUIT" | "STATS" | "HIDE") {
                println!("not running");
                std::process::exit(0);
            }
            // No daemon running -> launch inline standalone for SHOW/TOGGLE/QUERY/PILL_RECT!
            let init_q = if args.first().map(String::as_str) == Some("--query") {
                Some(args[1..].join(" "))
            } else {
                None
            };
            std::process::exit(run_event_loop(Some(StandaloneOpts {
                initial_query: init_q,
                dry_run: false,
                shot_path: None,
                theme_override: None,
                test_sock: None,
                pill_rect: client_pill_rect,
            })));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_search_ui_ctrl_a_backspace_delete_replace_us_and_ukrainian() {
        let mut app = FlyoutApp::new(3840, 2160, 2.0, true, true);
        app.query = "settings display".into();
        app.cur = app.query_char_len();
        app.anchor = None;

        // 1. Ctrl+A (group0 'a' = 0x61 — layout-independent across US & Ukrainian!) -> Backspace clears all
        assert!(app.apply_box_edit_key(0x61, Some('ф'), true, false, false));
        assert_eq!(app.sel_range(), Some((0, 16)));
        assert!(app.apply_box_edit_key(XK_BACKSPACE, None, false, false, false));
        assert_eq!(app.query, "");
        assert_eq!(app.cur, 0);
        assert_eq!(app.sel_range(), None);

        // 2. Ukrainian text + Ctrl+A -> Delete clears all
        app.query = "пошук файлів".into();
        app.cur = app.query_char_len();
        assert!(app.apply_box_edit_key(0x61, Some('ф'), true, false, false));
        assert_eq!(app.sel_range(), Some((0, 12)));
        assert!(app.apply_box_edit_key(XK_DELETE, None, false, false, false));
        assert_eq!(app.query, "");

        // 3. Ctrl+A -> typing replaces selected text
        app.query = "old query".into();
        app.cur = app.query_char_len();
        assert!(app.apply_box_edit_key(0x61, None, true, false, false));
        assert!(app.apply_box_edit_key(b'n' as u32, Some('n'), false, false, false));
        assert_eq!(app.query, "n");
        assert_eq!(app.cur, 1);
        assert_eq!(app.sel_range(), None);

        // 4. Ctrl+Backspace deletes word, Ctrl+U clears line, Left/Right collapse selection
        app.query = "alpha beta".into();
        app.cur = app.query_char_len();
        assert!(app.apply_box_edit_key(XK_BACKSPACE, None, true, false, false));
        assert_eq!(app.query, "alpha ");
        assert!(app.apply_box_edit_key(0x61, None, true, false, false));
        assert!(app.apply_box_edit_key(XK_LEFT, None, false, false, false));
        assert_eq!(app.sel_range(), None);
        assert_eq!(app.cur, 0);
        assert!(app.apply_box_edit_key(0x75, Some('г'), true, false, false));
        assert_eq!(app.query, "");
    }

    #[test]
    fn test_clean_pasted_query_drops_invisible_control_chars() {
        assert_eq!(clean_pasted_query("line one\nline two\tTAB"), "line one line two TAB");
        assert_eq!(clean_pasted_query("\r\n  звіт\u{0c}бюджет \n"), "звіт бюджет");
        assert_eq!(clean_pasted_query("\t\n"), "");
        assert_eq!(clean_pasted_query(&"x".repeat(500)).chars().count(), 300);
        assert!(!clean_pasted_query("a\u{7f}b\u{0}c").chars().any(char::is_control));
    }

    #[test]
    fn test_ipc_query_is_one_line_and_capped() {
        // IPC / --query text keeps inner and trailing spaces but never control chars or huge input
        assert_eq!(sanitize_query("budget "), "budget ");
        assert_eq!(sanitize_query("a\tb\u{1b}[31m"), "a b [31m");
        assert_eq!(sanitize_query(&"ї".repeat(10_000)).chars().count(), MAX_QUERY_CHARS);
        assert_eq!(sanitize_query(""), "");
    }

    #[test]
    fn test_click_activates_on_release_over_same_target_only() {
        let arm = PressArm { hit: HitKind::Row(3), key: Some("app:a".into()) };
        // Press + release on the same row with the same item -> activate
        assert!(release_completes_click(Some(&arm), Some(HitKind::Row(3)), Some("app:a")));
        // Drag away to another row / outside the window -> cancelled
        assert!(!release_completes_click(Some(&arm), Some(HitKind::Row(4)), Some("app:a")));
        assert!(!release_completes_click(Some(&arm), None, Some("app:a")));
        // Results refreshed between press and release: another item now sits at row 3
        assert!(!release_completes_click(Some(&arm), Some(HitKind::Row(3)), Some("app:b")));
        // Nothing armed (e.g. release after a tab click) -> nothing happens
        assert!(!release_completes_click(None, Some(HitKind::Row(3)), Some("app:a")));
        // Tiles and preview actions use the same rule; chevrons / tabs never arm
        let tile = PressArm { hit: HitKind::Tile(1, 2), key: Some("app:t".into()) };
        assert!(release_completes_click(Some(&tile), Some(HitKind::Tile(1, 2)), Some("app:t")));
        assert!(!release_completes_click(Some(&tile), Some(HitKind::Tile(1, 3)), Some("app:t")));
        let act = PressArm { hit: HitKind::Act(0), key: Some("file:/x".into()) };
        assert!(release_completes_click(Some(&act), Some(HitKind::Act(0)), Some("file:/x")));
        assert!(!release_completes_click(Some(&act), Some(HitKind::Act(1)), Some("file:/x")));
        let chev = PressArm { hit: HitKind::Chev(3), key: Some("app:a".into()) };
        assert!(!release_completes_click(Some(&chev), Some(HitKind::Chev(3)), Some("app:a")));
    }

    #[test]
        fn test_parse_pill_rect_valid_and_invalid() {
        assert_eq!(parse_pill_rect("108,2078,592,68"), Some((108, 2078, 592, 68)));
        assert_eq!(parse_pill_rect(" 108, 2078, 592, 68 "), Some((108, 2078, 592, 68)));
        assert_eq!(parse_pill_rect("108 2078 592 68"), Some((108, 2078, 592, 68)));
        assert_eq!(parse_pill_rect("-10,0,300,40"), Some((-10, 0, 300, 40)));
        assert_eq!(parse_pill_rect("108,2078,0,68"), None);
        assert_eq!(parse_pill_rect("108,2078,592,-4"), None);
        assert_eq!(parse_pill_rect("108,2078,592"), None);
        assert_eq!(parse_pill_rect("108,2078,abc,68"), None);
        assert_eq!(parse_pill_rect(""), None);
    }

    #[test]
    fn test_pill_rect_layout_hides_duplicate_panel_box_and_keeps_input() {
        let mut app = FlyoutApp::new(3840, 2160, 2.0, true, true);
        // Plain Super+S / icon mode: pill_rect == None -> internal panel box IS shown
        app.pill_rect = None;
        app.choose_layout_and_place();
        assert!(app.has_panel_box());
        assert!(app.owns_input());
        let reg_normal = app.regions();
        assert!(reg_normal.box_rect.h > 0, "Normal Super+S must show internal search box");
        let normal_h = app.h;

        // Taskbar pill mode: pill_rect == Some(...) -> internal duplicate box is HIDDEN,
        // panel shrinks by box_h, input ownership stays ON, and root hit-testing works!
        app.pill_rect = Some((108, 2078, 592, 68));
        app.choose_layout_and_place();
        assert!(!app.has_panel_box());
        assert!(app.owns_input());
        let reg_pill = app.regions();
        assert_eq!(reg_pill.box_rect.h, 0, "Pill mode must hide duplicate panel search box");
        assert!(app.h < normal_h);
        assert!(app.pill_contains_root(108, 2078));
        assert!(app.pill_contains_root(108 + 591, 2078 + 67));
        assert!(!app.pill_contains_root(107, 2078));
        assert!(!app.pill_contains_root(108 + 592, 2078));
        assert!(!app.pill_contains_root(108, 2078 + 68));
    }

    fn test_locale_guard(lang: &str) -> std::sync::MutexGuard<'static, ()> {
        static LOCALE_MTX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCALE_MTX.lock().unwrap_or_else(|e| e.into_inner());
        let _ = nfua_common_rs::i18n::set_active_locale(lang);
        guard
    }

    #[test]
    fn test_i18n_uk_search_ui_labels() {
        let _lg = test_locale_guard("uk");
        assert_eq!(i18n::tr("Type here to search"), "Введіть текст для пошуку");
        assert_eq!(i18n::tr("Best match"), "Найкращий збіг");
        assert_eq!(i18n::tr("Search the web"), "Шукати в інтернеті");
        assert_eq!(i18n::tr("More"), "Більше");
        assert_eq!(i18n::tr("Clear search history"), "Очистити історію пошуку");
        let _ = i18n::set_active_locale("en");
    }

    #[test]
    fn test_grab_retry_and_poll_timeout_keep_zero_wakeups_when_hidden() {
        assert!(!needs_grab_retry(false, true, false, false));
        assert!(!needs_grab_retry(true, false, false, false));
        assert!(!needs_grab_retry(true, true, true, true));
        assert!(needs_grab_retry(true, true, false, true));
        assert!(needs_grab_retry(true, true, true, false));
        assert!(needs_grab_retry(true, true, false, false));

        // Hidden: poll blocks indefinitely (-1).
        assert_eq!(
            compute_poll_timeout_ms(false, false, true, false, Duration::ZERO, Duration::ZERO),
            -1
        );
        // Visible + missing grab: short bounded 15 ms retry window (5..=15 ms).
        let t = compute_poll_timeout_ms(
            false,
            true,
            true,
            true,
            Duration::from_millis(5),
            Duration::ZERO,
        );
        assert!((5..=15).contains(&t), "expected 5..=15 ms retry timeout, got {t}");
        // Visible + both grabs held: normal caret blink cadence (15..=530 ms).
        assert_eq!(
            compute_poll_timeout_ms(false, true, true, false, Duration::ZERO, Duration::ZERO),
            530
        );
    }

    #[test]
    fn test_files_tab_reset_on_hide_and_fresh_install_recent_selection() {
        // 1. TABS includes ("files", "Files") so clicking "Other files" header switches tab cleanly.
        assert!(
            TABS.iter().any(|&(c, l)| c == "files" && l == "Files"),
            "TABS must include (\"files\", \"Files\")"
        );

        // 2. Fresh-install Home with empty Top apps + non-empty Recent selects the first Recent item (not -1)!
        let mut app = FlyoutApp::new(3840, 2160, 2.0, true, true);
        app.home = Some(HomeResponse {
            apps: Vec::new(),
            recent: vec![SearchItem {
                item_type: "file".into(),
                key: "file:/tmp/notes.txt".into(),
                name: "notes.txt".into(),
                path: "/tmp/notes.txt".into(),
                ..Default::default()
            }],
            searches: vec!["calc".into()],
        });
        app.relayout(None);
        assert!(app.sel >= 0, "fresh install with Recent items must select first Recent item");
        assert_eq!(
            app.selected_item().map(|i| i.key),
            Some("file:/tmp/notes.txt".to_string())
        );

        // 3. reset_on_hide() clears stale query, cursor, selection, results, and rows!
        app.query = "stale query".into();
        app.cur = 11;
        app.anchor = Some(0);
        app.cat = 2;
        app.res = Some(SearchResponse::default());
        app.reset_on_hide();
        assert!(app.query.is_empty());
        assert_eq!(app.cur, 0);
        assert_eq!(app.anchor, None);
        assert!(app.res.is_none());
        assert!(app.rows.is_empty());
        assert_eq!(app.sel, -1);
        assert_eq!(app.cat, 0);
    }

    #[test]
    fn test_box_mouse_click_double_word_triple_all_and_shift_extend() {
        let mut app = FlyoutApp::new(3840, 2160, 2.0, true, true);
        app.query = "привіт world_42 test".into();
        let t0 = Instant::now();

        // 1x click inside "world_42" (char index 9 -> 'r') places caret and arms drag
        app.handle_box_mouse_press(9, 100, false, t0);
        assert_eq!(app.cur, 9);
        assert_eq!(app.sel_range(), None);
        assert!(app.dragging_box);

        // 2x click within 400ms selects the word "world_42" (chars 7..15)
        app.handle_box_mouse_press(9, 101, false, t0 + Duration::from_millis(120));
        assert_eq!(app.sel_range(), Some((7, 15)));
        assert!(!app.dragging_box);

        // 3x click within 400ms selects all (chars 0..20)
        app.handle_box_mouse_press(9, 101, false, t0 + Duration::from_millis(240));
        assert_eq!(app.sel_range(), Some((0, 20)));
        assert!(!app.dragging_box);

        // 1x click after timeout inside Ukrainian word "привіт" (char 2)
        let t1 = t0 + Duration::from_millis(900);
        app.handle_box_mouse_press(2, 30, false, t1);
        assert_eq!(app.cur, 2);
        assert_eq!(app.sel_range(), None);

        // 2x click selects Ukrainian word "привіт" (chars 0..6)
        app.handle_box_mouse_press(2, 30, false, t1 + Duration::from_millis(100));
        assert_eq!(app.sel_range(), Some((0, 6)));

        // Single click at char 3, then Shift+click at char 12 extends selection 3..12
        let t2 = t1 + Duration::from_millis(900);
        app.handle_box_mouse_press(3, 40, false, t2);
        app.anchor = None; // simulate release without drag
        app.handle_box_mouse_press(12, 120, true, t2 + Duration::from_millis(100));
        assert_eq!(app.sel_range(), Some((3, 12)));
        assert_eq!(app.cur, 12);

        // Shift+click backward to char 1 keeps anchor at 3 -> selection 1..3
        app.handle_box_mouse_press(1, 10, true, t2 + Duration::from_millis(200));
        assert_eq!(app.sel_range(), Some((1, 3)));
        assert_eq!(app.cur, 1);
    }
}
