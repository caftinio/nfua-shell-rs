//! `nfua-run-rs`: 1:1 native Rust drop-in replacement for NFUA OS's `Win+R` Run dialog.
//!
//! Zero-flicker uncomposited 160 Hz X11 rendering (`BackPixmap::NONE`, `NorthWestGravity`,
//! `graphics_exposures(0)`, atomic `ShmSurface::present()`, paint-before-map), real CC0 `app-run`
//! icon, desktop-themed HiDPI Xcursors, full `names.toml` / `$PATH` / `.desktop` / URL / SMB /
//! power-safe resolver, inline autocomplete + live semantic suggestions popup + MRU dropdown popup
//! + modal ErrorBox with `"Did you mean…?"` & `"Search NFUA OS"`, window position save/restore,
//!   and 100% CLI + Unix socket IPC compatibility.

mod complete;
mod config_store;
mod edit;
mod elevate;
mod fuzzy;
mod nav;
mod resolver;
mod theme_pal;
mod toml_mini;
mod ui;
mod x11_util;

use std::env;
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_ALT_L, XK_ALT_R, XK_DELETE, XK_DOWN,
    XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode, ThemeTarget, UiStyle};
use nfua_common_rs::x11::{self, Rect};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask,
    Gravity, KeyButMask, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::complete::{Completer, Suggestion};
use crate::config_store::{RunSettings, SavedPosition, APP};
use crate::edit::TextEdit;
use crate::resolver::{Context, ResolveResult};
use crate::theme_pal::{px, Palette};
use crate::ui::{ErrorHit, ErrorLayout, Focus, MainHit, MainLayout, MainRenderState};
use crate::x11_util::{ThemedCursors, X11Atoms};

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F4: u32 = 0xffc1;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const WHEEL_BURST_MS: u128 = 45;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

const HELP_TEXT: &str = "\
The Run box (Win+R).

    nfua-run [TEXT]            open the Run box (pre-filled with TEXT), or bring the open one
                               to the front (TEXT, when given, replaces its text)
    nfua-run --exec TEXT       resolve and run TEXT without the box: exit 0, or 1 with error on stderr
    nfua-run --resolve TEXT    print what TEXT would run, as JSON; runs nothing (exit 1 on miss)
    nfua-run --table           the names table as JSON, every program entry resolved
    nfua-run --quit            close the open Run box
    nfua-run --status          JSON: open or not, pid, every setting (read only)
    nfua-run --get KEY         one setting as JSON
    nfua-run --set KEY VALUE   change a setting (KEY=VALUE too); keys: history, history_size,
                               autocomplete
    nfua-run --do clear_history   empty the history (also: nfua-run --clear-history)
    nfua-run --standalone      run without single-instance lock (for isolated testing)
    nfua-run --dry-run         resolve and record history without spawning launched programs

In the box: typing shows a live fuzzy list (recent history first, then apps, commands);
Up / Down pick a row, Tab completes, Enter runs, Ctrl+Enter runs as administrator (pkexec).";

struct PopupWin {
    win: Window,
    gc: u32,
    surf: ShmSurface,
    visible: bool,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    shaped_radius: i32,
}

impl PopupWin {
    fn new(conn: &RustConnection, screen_num: usize) -> Result<Self, String> {
        let mask = EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW;
        let (win, gc) = shm_surface::create_popup_window(conn, screen_num, -2000, -2000, 1, 1, mask)?;
        Ok(Self {
            win,
            gc,
            surf: ShmSurface::new(conn),
            visible: false,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            shaped_radius: 0,
        })
    }

    fn show_at(&mut self, conn: &RustConnection, x: i32, y: i32, w: u32, h: u32, radius_px: i32) {
        let old_w = self.w;
        let old_h = self.h;
        self.x = x;
        self.y = y;
        self.w = w.max(1);
        self.h = h.max(1);
        self.surf.ensure_size(conn, self.w, self.h);
        let _ = conn.configure_window(
            self.win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(self.w)
                .height(self.h)
                .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
        );
        if (radius_px > 0 || self.shaped_radius > 0)
            && (old_w != self.w || old_h != self.h || radius_px != self.shaped_radius)
        {
            x11_util::apply_popup_shape(conn, self.win, self.w as i32, self.h as i32, radius_px);
            self.shaped_radius = radius_px;
        }
    }

    fn map_and_present(&mut self, conn: &RustConnection, depth: u8) {
        if !self.visible {
            let _ = conn.map_window(self.win);
            self.visible = true;
        }
        let _ = self.surf.present(conn, self.win, self.gc, depth);
        let _ = conn.flush();
    }

    fn hide(&mut self, conn: &RustConnection) {
        if self.visible {
            let _ = conn.unmap_window(self.win);
            self.visible = false;
            self.surf.release(conn);
            let _ = conn.flush();
        }
    }

    fn destroy(&mut self, conn: &RustConnection) {
        self.hide(conn);
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.win);
    }
}

fn popup_card_radius(pal: &Palette, w: u32, h: u32, scale: f32) -> i32 {
    if pal.is_modern() {
        ModernTokens::radius_px(pal.tok.r_card, w as i32, h as i32, scale)
    } else {
        0
    }
}

struct ActiveErrorBox {
    win: Window,
    gc: u32,
    surf: ShmSurface,
    layout: ErrorLayout,
    message: String,
    query: String,
    sugs: Vec<Suggestion>,
    hover: Option<ErrorHit>,
    pressed: Option<ErrorHit>,
    focus: ErrorHit,
}

impl ActiveErrorBox {
    fn focus_order(&self) -> Vec<ErrorHit> {
        let mut order = Vec::with_capacity(self.layout.sug_rects.len() + 2);
        for i in 0..self.layout.sug_rects.len() {
            order.push(ErrorHit::Suggest(i));
        }
        if self.layout.search_rect.is_some() {
            order.push(ErrorHit::Search);
        }
        order.push(ErrorHit::Ok);
        order
    }

    fn destroy(&mut self, conn: &RustConnection) {
        let _ = conn.unmap_window(self.win);
        self.surf.release(conn);
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.win);
        let _ = conn.flush();
    }
}

struct LaunchOptions {
    initial_text: Option<String>,
    standalone: bool,
    dry_run: bool,
    shot: Option<PathBuf>,
    test_sock: Option<PathBuf>,
    open_dropdown: bool,
}

fn stopped_state_map() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("visible".into(), json!(false));
    m.insert("history_items".into(), json!(config_store::load_history().len()));
    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
        m.insert(k, v);
    }
    m
}

/// Sanitize `SHOW\t=<cmd>` pre-fill text from IPC: keeps only the first line, strips control chars, and caps length.
pub(crate) fn sanitize_show_prefill(raw: &str) -> String {
    let first_line = raw.split(['\r', '\n']).next().unwrap_or("");
    let cleaned: String = edit::single_line(first_line)
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect();
    cleaned.trim().to_string()
}

fn run_dialog(opts: LaunchOptions) -> i32 {
    if opts.shot.is_none() && lockwatch::is_session_locked() {
        return 0;
    }
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }

    let sock_path = opts
        .test_sock
        .clone()
        .unwrap_or_else(config_store::socket_path);

    // Single-instance hand-over unless `--standalone` or `--shot` or `--test-sock`
    let _instance_lock: Option<InstanceLock> = if !opts.standalone && opts.shot.is_none() && opts.test_sock.is_none() {
        let msg = match &opts.initial_text {
            Some(t) => format!("SHOW\t={}", edit::single_line(t)),
            None => "SHOW\t".to_string(),
        };
        match ipc::ask(&sock_path, &msg, Duration::from_secs(3)) {
            AskResult::Reply(_) => return 0,
            AskResult::NoReply => {
                eprintln!("{APP}: the open Run box does not answer");
                return 1;
            }
            AskResult::NoServer => {}
        }
        match InstanceLock::acquire_app(APP) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                return if ipc::hand_over(&sock_path, &msg, Duration::from_secs(8), Duration::from_secs(3)).is_some() {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-run-rs: X11 connection failed: {e}");
            return 1;
        }
    };
    let screen = conn.setup().roots[screen_num].clone();
    let root = screen.root;
    // Core keymap (all groups) read once; reloaded on MappingNotify instead of a round-trip
    // per key press.
    let mut keymap = nfua_common_rs::xkb::CoreKeymap::from_connection(&conn);
    let mut level3 = nfua_common_rs::xkb::level3_mask(&conn, &keymap);
    let depth = screen.root_depth;
    let atoms = match X11Atoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nfua-run-rs: intern atoms failed: {e}");
            return 1;
        }
    };

    let saved_pos = config_store::load_saved_position();
    let place_hint = saved_pos.map(|p| (p.x + 120, p.y + 60));
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let scale_cell = std::cell::Cell::new(scale);
    let mut active_locale = i18n::reload_active_locale();
    let mut theme_cache = ThemeCache::new();
    let mut pal = Palette::from_snapshot(theme_cache.snapshot(), theme::ui_style());
    let mut text_engine = match TextEngine::new(None) {
        Some(te) => te,
        None => {
            eprintln!("nfua-run-rs: FreeType/Fontconfig init failed");
            return 1;
        }
    };
    text_engine.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));

    let mut pw = px(ui::LOGICAL_W, scale).max(1) as u32;
    let mut ph = px(ui::LOGICAL_H, scale).max(1) as u32;
    let size_cell = std::cell::Cell::new((pw, ph));

    // Determine exact initial outer window position (saved dragged pos or taskbar corner)
    let fallback_rect = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let workarea = x11::workarea(&conn, root, fallback_rect);
    let mut frame_ext = config_store::load_frame_extents(scale);
    let frame_w = pw as i32 + frame_ext.left + frame_ext.right;
    let frame_h = ph as i32 + frame_ext.top + frame_ext.bottom;
    let tb_geo = config_store::read_taskbar_geometry();
    let (target_x, target_y) = if let Some(saved) = saved_pos {
        config_store::clamp_position(saved, workarea, frame_w, frame_h)
    } else {
        config_store::box_corner(tb_geo.as_ref(), workarea, frame_w, frame_h, px(12, scale))
    };

    // Create zero-flicker main window (`BackPixmap::NONE`, `NorthWestGravity`, `graphics_exposures(0)`)
    let (Ok(win), Ok(gc)) = (conn.generate_id(), conn.generate_id()) else {
        eprintln!("{APP}: X server ran out of resource ids");
        return 1;
    };
    let main_mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::ENTER_WINDOW
        | EventMask::LEAVE_WINDOW
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::FOCUS_CHANGE
        | EventMask::PROPERTY_CHANGE;
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(main_mask);
    if let Err(e) = conn.create_window(
        depth,
        win,
        root,
        target_x as i16,
        target_y as i16,
        pw as u16,
        ph as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    ) {
        eprintln!("nfua-run-rs: create_window failed: {e}");
        return 1;
    }
    let _ = conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0));
    let mut win_scale = WindowScale::attach(&conn, root, win, scale);
    x11_util::set_window_title(&conn, win, &atoms, i18n::tr("Run"));
    x11_util::set_wm_class(&conn, win, APP, APP);
    x11_util::set_dialog_type(&conn, win, &atoms);
    x11_util::set_wm_normal_hints_fixed(&conn, win, &atoms, target_x, target_y, pw, ph);

    let mut run_icon_main = theme_pal::load_run_icon(px(32, scale).max(16) as u32);

    // State needed for first paint
    let mut settings: RunSettings = config_store::load_settings();
    let mut history: Vec<String> = if settings.history {
        config_store::load_history()
    } else {
        Vec::new()
    };

    let mut edit = TextEdit::new();
    let start_text = match &opts.initial_text {
        Some(t) => t.clone(),
        None => history.first().cloned().unwrap_or_default(),
    };
    edit.set_text_selected(&start_text);

    let mut focus = Focus::Combo;
    let mut hover: Option<MainHit> = None;
    let mut pressed: Option<MainHit> = None;
    let mut alt_held = false;
    let mut own_clip = String::new();
    let mut history_cycle_idx: Option<usize> = None;

    // Allocate & paint initial frame BEFORE map_window (zero flash, < 15ms cold start!)
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, pw, ph);
    let mut caret_visible = true;
    let mut last_blink = Instant::now();

    ui::render_main(
        &mut surf,
        &mut text_engine,
        &mut MainRenderState {
            pal: &pal,
            scale,
            run_icon: run_icon_main.as_ref(),
            edit: &mut edit,
            focus,
            hover,
            pressed,
            alt_held,
            dropdown_open: false,
            caret_visible,
        },
    );

    let _ = conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(target_x)
            .y(target_y)
            .width(pw)
            .height(ph),
    );
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    x11_util::raise_and_focus(&conn, root, win, &atoms);
    let _ = conn.flush();

    let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
    if let Ok(t0_str) = env::var("NFUA_RUN_T0") {
        if let Ok(t0_epoch) = t0_str.parse::<f64>() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(t0_epoch);
            eprintln!("{APP}: visible after {:.0} ms", (now - t0_epoch) * 1000.0);
        }
    }

    if let Some(ref shot_path) = opts.shot {
        if opts.open_dropdown && !history.is_empty() {
            if let Ok(mut dd) = PopupWin::new(&conn, screen_num) {
                let layout = MainLayout::compute_for_engine(&mut text_engine, scale, pal.ui_style);
                let (dw, dh) =
                    ui::dropdown_size_for_width(layout.combo.w, history.len(), scale, pal.ui_style);
                let dd_gap = if pal.is_modern() { px(4, scale) } else { 0 };
                let dd_r = popup_card_radius(&pal, dw, dh, scale);
                let (cx, cy) = x11_util::client_screen_pos(&conn, root, win).unwrap_or((target_x, target_y));
                dd.show_at(
                    &conn,
                    cx + layout.combo.x,
                    cy + layout.combo.y + layout.combo.h + dd_gap,
                    dw,
                    dh,
                    dd_r,
                );
                ui::render_dropdown(&mut dd.surf, &mut text_engine, &history, 0, None, None, false, &pal, scale);
                dd.map_and_present(&conn, depth);
                let _ = save_composite_png(
                    &surf,
                    Some((&dd, layout.combo.x, layout.combo.y + layout.combo.h + dd_gap)),
                    shot_path,
                );
                dd.destroy(&conn);
            } else {
                let _ = surf.save_png(shot_path);
            }
        } else {
            let _ = surf.save_png(shot_path);
        }
        println!("{}", json!({"open_ms": open_ms, "shot": shot_path}));
        surf.release(&conn);
        return 0;
    }

    // Deferred post-first-paint setup (icons, themed HiDPI cursor, resolver, popups, IPC)
    let pkeys = PhysicalKeys::from_connection(&conn);
    let mut wm_icons: Vec<IconPixmap> = Vec::new();
    for sz in [32u32, 64] {
        if let Some(ic) = theme_pal::load_run_icon(sz) {
            wm_icons.push(ic);
        }
    }
    x11_util::set_net_wm_icon(&conn, win, &atoms, &wm_icons);
    let mut error_icon: Option<IconPixmap> = None;
    let mut cursors = ThemedCursors::new(&conn, root, scale);

    let keys_table = config_store::key_table();
    let mut ctx = Context::new();
    let mut completer = Completer::new(history.clone());

    // Popups & error dialog
    let mut dropdown = PopupWin::new(&conn, screen_num).ok();
    let mut dd_scroll: usize = 0;
    let mut dd_dragging_sb: Option<i32> = None;
    let mut dd_sb_hover = false;
    let mut dd_selected: Option<usize> = None;
    let mut dd_hover: Option<usize> = None;
    // Row under a held left button in the MRU dropdown: commits on release over the same row.
    let mut dd_pressed: Option<usize> = None;
    let mut last_wheel_time = Instant::now() - Duration::from_secs(1);

    let mut suggest_pop = PopupWin::new(&conn, screen_num).ok();
    let mut suggestions: Vec<Suggestion> = Vec::new();
    let mut sug_selected: Option<usize> = None;
    let mut sug_hover: Option<usize> = None;
    let mut sug_navigated = false;
    // Row under a held left button: it fires on release over the same row (drag-off cancels).
    let mut sug_pressed: Option<usize> = None;

    let mut error_box: Option<ActiveErrorBox> = None;

    // Async Browse... file picker state
    let browse_result: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
    let browse_active = Arc::new(AtomicBool::new(false));

    // IPC LineServer
    let mut server: Option<LineServer> = LineServer::bind(&sock_path).ok().flatten();

    // Track user-dragged position so we save on close if moved
    let mapped_at = Instant::now();
    let mut initial_outer: Option<(i32, i32)> = None;
    let mut current_outer: (i32, i32) = (target_x, target_y);
    let mut moved_by_user = false;
    let mut frame_synced = false;

    let mut layout = MainLayout::compute_for_engine(&mut text_engine, scale, pal.ui_style);
    if opts.open_dropdown && !history.is_empty() {
        if let Some(ref mut dd) = dropdown {
            let (dw, dh) =
                ui::dropdown_size_for_width(layout.combo.w, history.len(), scale, pal.ui_style);
            let dd_gap = if pal.is_modern() { px(4, scale) } else { 0 };
            let dd_r = popup_card_radius(&pal, dw, dh, scale);
            let (cx, cy) = x11_util::client_screen_pos(&conn, root, win).unwrap_or((target_x, target_y));
            dd.show_at(
                &conn,
                cx + layout.combo.x,
                cy + layout.combo.y + layout.combo.h + dd_gap,
                dw,
                dh,
                dd_r,
            );
            ui::render_dropdown(&mut dd.surf, &mut text_engine, &history, dd_scroll, dd_selected, dd_hover, false, &pal, scale);
            dd.map_and_present(&conn, depth);
        }
    }

    let xfd = conn.stream().as_raw_fd();
    let mut running = true;
    let mut need_main = false;
    let mut need_dd = false;
    let mut need_sug = false;
    let mut need_err = false;
    let mut last_theme_check = Instant::now();

    // Helper closures via inline functions
    let open_dropdown_fn = |dd: &mut Option<PopupWin>,
                            sp: &mut Option<PopupWin>,
                            history: &[String],
                            dd_scroll: &mut usize,
                            dd_selected: &mut Option<usize>,
                            dd_hover: &mut Option<usize>,
                            sug_navigated: &mut bool,
                            text_engine: &mut TextEngine,
                            pal: &Palette,
                            layout: &MainLayout| {
        if let Some(ref mut s) = sp {
            s.hide(&conn);
            *sug_navigated = false;
        }
        if history.is_empty() {
            return;
        }
        let Some(ref mut d) = dd else { return };
        let scale = scale_cell.get();
        let (dw, dh) = ui::dropdown_size_for_width(layout.combo.w, history.len(), scale, pal.ui_style);
        let dd_gap = if pal.is_modern() { px(4, scale) } else { 0 };
        let (cx, cy) = x11_util::client_screen_pos(&conn, root, win).unwrap_or((target_x, target_y));
        let mut py = cy + layout.combo.y + layout.combo.h + dd_gap;
        if py + dh as i32 > i32::from(screen.height_in_pixels) {
            py = (cy + layout.combo.y - dh as i32 - dd_gap).max(0);
        }
        *dd_scroll = 0;
        *dd_selected = None;
        *dd_hover = None;
        let dd_r = popup_card_radius(pal, dw, dh, scale);
        d.show_at(&conn, cx + layout.combo.x, py, dw, dh, dd_r);
        ui::render_dropdown(&mut d.surf, text_engine, history, *dd_scroll, *dd_selected, *dd_hover, false, pal, scale);
        d.map_and_present(&conn, depth);
    };

    let hide_dropdown_fn = |dd: &mut Option<PopupWin>| -> bool {
        if let Some(ref mut d) = dd {
            if d.visible {
                d.hide(&conn);
                return true;
            }
        }
        false
    };

    let hide_suggest_fn = |sp: &mut Option<PopupWin>,
                           suggestions: &mut Vec<Suggestion>,
                           sug_selected: &mut Option<usize>,
                           sug_hover: &mut Option<usize>,
                           sug_navigated: &mut bool| {
        suggestions.clear();
        *sug_selected = None;
        *sug_hover = None;
        *sug_navigated = false;
        if let Some(ref mut s) = sp {
            s.hide(&conn);
        }
    };

    let update_suggestions_fn = |sp: &mut Option<PopupWin>,
                                 dd: &Option<PopupWin>,
                                 settings: &RunSettings,
                                 typed: &str,
                                 completer: &mut Completer,
                                 ctx: &mut Context,
                                 suggestions: &mut Vec<Suggestion>,
                                 sug_selected: &mut Option<usize>,
                                 sug_hover: &mut Option<usize>,
                                 sug_navigated: &mut bool,
                                 text_engine: &mut TextEngine,
                                 pal: &Palette,
                                 layout: &MainLayout| {
        if !settings.autocomplete
            || typed.trim().is_empty()
            || dd.as_ref().is_some_and(|d| d.visible)
        {
            hide_suggest_fn(sp, suggestions, sug_selected, sug_hover, sug_navigated);
            return;
        }
        let sugs = completer.live_suggest(typed, ctx, ui::SUGGEST_MAX_VISIBLE);
        if sugs.is_empty() {
            hide_suggest_fn(sp, suggestions, sug_selected, sug_hover, sug_navigated);
            return;
        }
        *suggestions = sugs;
        *sug_selected = None;
        *sug_hover = None;
        *sug_navigated = false;
        if let Some(ref mut s) = sp {
            let scale = scale_cell.get();
            let (sw, sh) =
                ui::suggest_size_for_width(layout.combo.w, suggestions.len(), scale, pal.ui_style);
            let sug_gap = if pal.is_modern() { px(4, scale) } else { px(2, scale) };
            let (cx, cy) = x11_util::client_screen_pos(&conn, root, win).unwrap_or((target_x, target_y));
            let mut py = cy + layout.combo.y + layout.combo.h + sug_gap;
            if py + sh as i32 > i32::from(screen.height_in_pixels) {
                py = (cy + layout.combo.y - sh as i32 - sug_gap).max(0);
            }
            let sr = popup_card_radius(pal, sw, sh, scale);
            s.show_at(&conn, cx + layout.combo.x, py, sw, sh, sr);
            ui::render_suggest(&mut s.surf, text_engine, suggestions, None, None, pal, scale);
            s.map_and_present(&conn, depth);
        }
    };

    let spawn_error_box = |error_box: &mut Option<ActiveErrorBox>,
                           title: &str,
                           message: &str,
                           sugs: Vec<Suggestion>,
                           query: &str,
                           ctx: &mut Context,
                           text_engine: &mut TextEngine,
                           error_icon_slot: &mut Option<IconPixmap>,
                           pal: &Palette,
                           frame: config_store::FrameExtents| {
        if let Some(mut old) = error_box.take() {
            old.destroy(&conn);
        }
        let scale = scale_cell.get();
        let (pw, ph) = size_cell.get();
        let error_icon = error_icon_slot.get_or_insert_with(|| {
            theme_pal::load_error_icon(px(32, scale).max(16) as u32, pal.error_badge_color())
        });
        let show_search = !query.is_empty() && ctx.app("search").is_some();
        let el = ErrorLayout::compute(text_engine, message, &sugs, show_search, scale, pal.ui_style);
        let (cx, cy) = x11_util::client_screen_pos(&conn, root, win).unwrap_or((target_x, target_y));
        let (ex, ey) = nav::centered_in_area(
            (cx, cy, pw as i32, ph as i32),
            el.width as i32,
            el.height as i32,
            workarea,
            frame,
        );
        let Ok(ewin) = conn.generate_id() else { return };
        let Ok(egc) = conn.generate_id() else { return };
        let eaux = CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW,
            );
        if conn
            .create_window(
                depth,
                ewin,
                root,
                ex.max(0) as i16,
                ey.max(0) as i16,
                el.width as u16,
                el.height as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &eaux,
            )
            .is_err()
        {
            return;
        }
        let _ = conn.create_gc(egc, ewin, &CreateGCAux::new().graphics_exposures(0));
        x11_util::set_window_title(&conn, ewin, &atoms, title);
        x11_util::set_wm_class(&conn, ewin, APP, APP);
        x11_util::set_dialog_type(&conn, ewin, &atoms);
        x11_util::set_wm_normal_hints_fixed(&conn, ewin, &atoms, ex.max(0), ey.max(0), el.width, el.height);
        x11_util::set_net_wm_icon(&conn, ewin, &atoms, std::slice::from_ref(error_icon));
        let mut esurf = ShmSurface::new(&conn);
        esurf.ensure_size(&conn, el.width, el.height);
        ui::render_error_box(
            &mut esurf,
            text_engine,
            &el,
            error_icon,
            &sugs,
            None,
            None,
            ErrorHit::Ok,
            pal,
            scale,
        );
        let _ = conn.map_window(ewin);
        let _ = esurf.present(&conn, ewin, egc, depth);
        x11_util::raise_and_focus(&conn, root, ewin, &atoms);
        let _ = conn.flush();
        *error_box = Some(ActiveErrorBox {
            win: ewin,
            gc: egc,
            surf: esurf,
            layout: el,
            message: message.to_string(),
            query: query.to_string(),
            sugs,
            hover: None,
            pressed: None,
            focus: ErrorHit::Ok,
        });
    };

    let trigger_browse = |browse_active: &Arc<AtomicBool>,
                          browse_result: &Arc<Mutex<Option<Option<String>>>>,
                          home: String| {
        if env::var("NFUA_RUN_NO_PORTAL").ok().as_deref() == Some("1") || opts.dry_run {
            return;
        }
        if browse_active.swap(true, Ordering::SeqCst) {
            return;
        }
        let res_slot = Arc::clone(browse_result);
        let active_flag = Arc::clone(browse_active);
        std::thread::spawn(move || {
            let picked = pick_file_dialog(&home);
            if let Ok(mut g) = res_slot.lock() {
                *g = Some(picked);
            }
            active_flag.store(false, Ordering::SeqCst);
        });
    };

    let lock_triggered = Arc::new(AtomicBool::new(false));
    let (lock_wake_rd, lock_wake_wr) = {
        let mut fds = [-1 as libc::c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } == 0 {
            (fds[0], fds[1])
        } else {
            (-1, -1)
        }
    };
    let _lock_watch = if opts.shot.is_none() && !paths::in_test() {
        let trig = Arc::clone(&lock_triggered);
        Some(lockwatch::LockWatchListener::spawn(
            lockwatch::LockWatchConfig::default(),
            move |_ev| {
                trig.store(true, Ordering::SeqCst);
                if lock_wake_wr >= 0 {
                    let b = [1u8];
                    unsafe {
                        let _ = libc::write(lock_wake_wr, b.as_ptr().cast(), 1);
                    }
                }
            },
        ))
    } else {
        None
    };

    while running && !STOP.load(Ordering::SeqCst) {
        if opts.shot.is_none()
            && (lock_triggered.load(Ordering::SeqCst)
                || lockwatch::has_live_lock_marker())
        {
            hide_dropdown_fn(&mut dropdown);
            hide_suggest_fn(
                &mut suggest_pop,
                &mut suggestions,
                &mut sug_selected,
                &mut sug_hover,
                &mut sug_navigated,
            );
            if let Some(mut eb) = error_box.take() {
                eb.destroy(&conn);
            }
            break;
        }
        // Check completed async Browse... picker
        if let Ok(mut guard) = browse_result.lock() {
            if let Some(picked_opt) = guard.take() {
                if let Some(path) = picked_opt {
                    let quoted = resolver::quote_path(&path);
                    edit.set_text_at_end(&quoted);
                    focus = Focus::Ok;
                    need_main = true;
                }
                x11_util::raise_and_focus(&conn, root, win, &atoms);
            }
        }

        // Sync real frame extents shortly after map (matching Python's 150ms fix_place)
        if !frame_synced && mapped_at.elapsed() >= Duration::from_millis(120) {
            frame_synced = true;
            if let Some(real_ext) = x11_util::query_frame_extents(&conn, win, &atoms) {
                if real_ext.top >= 0
                    && real_ext.top <= px(80, scale)
                    && real_ext != frame_ext
                {
                    frame_ext = real_ext;
                    config_store::save_frame_extents(real_ext);
                }
            }
            if let Some(pos) = x11_util::outer_window_pos(&conn, root, win, &atoms) {
                initial_outer = Some(pos);
                current_outer = pos;
            }
        }

        // Live theme / ui_style / smoothing / locale reload every 250ms
        if last_theme_check.elapsed() >= Duration::from_millis(250) {
            last_theme_check = Instant::now();
            let new_locale = i18n::reload_active_locale();
            let locale_changed = new_locale != active_locale;
            if locale_changed {
                active_locale = new_locale;
                x11_util::set_window_title(&conn, win, &atoms, i18n::tr("Run"));
            }
            if theme_cache.refresh() || locale_changed {
                let prev_style = pal.ui_style;
                pal = Palette::from_snapshot(theme_cache.snapshot(), theme_cache.ui_style());
                text_engine.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));
                error_icon = None;
                need_main = true;
                if pal.ui_style != prev_style || locale_changed {
                    layout = MainLayout::compute_for_engine(&mut text_engine, scale, pal.ui_style);
                    if dropdown.as_ref().is_some_and(|d| d.visible) {
                        open_dropdown_fn(
                            &mut dropdown,
                            &mut suggest_pop,
                            &history,
                            &mut dd_scroll,
                            &mut dd_selected,
                            &mut dd_hover,
                            &mut sug_navigated,
                            &mut text_engine,
                            &pal,
                            &layout,
                        );
                    }
                    if suggest_pop.as_ref().is_some_and(|s| s.visible) {
                        hide_suggest_fn(
                            &mut suggest_pop,
                            &mut suggestions,
                            &mut sug_selected,
                            &mut sug_hover,
                            &mut sug_navigated,
                        );
                    }
                    if let Some(ref mut eb) = error_box {
                        let show_s = eb.layout.search_rect.is_some();
                        eb.layout = ErrorLayout::compute(
                            &mut text_engine,
                            &eb.message,
                            &eb.sugs,
                            show_s,
                            scale,
                            pal.ui_style,
                        );
                        eb.surf.ensure_size(&conn, eb.layout.width, eb.layout.height);
                        let _ = conn.configure_window(
                            eb.win,
                            &ConfigureWindowAux::new()
                                .width(eb.layout.width)
                                .height(eb.layout.height),
                        );
                    }
                } else {
                    if dropdown.as_ref().is_some_and(|d| d.visible) {
                        need_dd = true;
                    }
                    if suggest_pop.as_ref().is_some_and(|s| s.visible) {
                        need_sug = true;
                    }
                }
                if error_box.is_some() {
                    need_err = true;
                }
            }
        }

        // Caret blink (530ms)
        if focus == Focus::Combo
            && edit.selection_range().is_none()
            && error_box.is_none()
            && !dropdown.as_ref().is_some_and(|d| d.visible)
            && last_blink.elapsed() >= Duration::from_millis(530)
        {
            caret_visible = !caret_visible;
            last_blink = Instant::now();
            need_main = true;
        }

        // Service Unix socket IPC commands
        if let Some(ref mut srv) = server {
            let ipc_test_mode = env::var("NFUA_RUN_TEST").ok().as_deref() == Some("1");
            srv.poll_once(|line, pid| {
                let verb = line
                    .split(|c: char| c.is_whitespace())
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                let mutating = matches!(
                    verb.as_str(),
                    "SET" | "SETMANY" | "DO" | "QUIT"
                ) || line.starts_with("SHOW\t=");
                if mutating && !ipc_test_mode && !paths::in_test() && ipc::peer_is_automation(pid) {
                    return Some("ERR refused: automation session may not mutate Run dialog".into());
                }
                // Standard CLI hook protocol (`STATUS`, `GET`, `SET`, `SETMANY`)
                if let Some(reply) = cli::serve_hook(
                    line,
                    &keys_table,
                    || config::read(&config_store::config_file()),
                    |k, v| {
                        config_store::write_setting(k, v)?;
                        settings = config_store::load_settings();
                        if k == "history" || k == "history_size" {
                            history = if settings.history {
                                config_store::load_history()
                            } else {
                                Vec::new()
                            };
                            completer.set_history(history.clone());
                            need_main = true;
                        }
                        Ok(())
                    },
                    || {
                        let mut st = Map::new();
                        st.insert("visible".into(), json!(true));
                        st.insert("text".into(), json!(edit.text));
                        st.insert("ok_enabled".into(), json!(!edit.text.trim().is_empty()));
                        st.insert("history_items".into(), json!(config_store::load_history().len()));
                        st.insert(
                            "error_box".into(),
                            error_box
                                .as_ref()
                                .map(|eb| json!(eb.message))
                                .unwrap_or(Value::Null),
                        );
                        for (k, v) in theme::status_fields(ThemeTarget::Apps) {
                            st.insert(k, v);
                        }
                        st
                    },
                ) {
                    return Some(reply);
                }

                if line == "DO clear_history" {
                    return match config_store::clear_history() {
                        Ok(()) => {
                            history.clear();
                            completer.set_history(Vec::new());
                            hide_dropdown_fn(&mut dropdown);
                            hide_suggest_fn(
                                &mut suggest_pop,
                                &mut suggestions,
                                &mut sug_selected,
                                &mut sug_hover,
                                &mut sug_navigated,
                            );
                            need_main = true;
                            Some("OK".into())
                        }
                        Err(e) => Some(format!("ERR {e}")),
                    };
                }
                if line == "SHOW" || line.starts_with("SHOW\t") {
                    if lockwatch::is_session_locked() {
                        hide_dropdown_fn(&mut dropdown);
                        hide_suggest_fn(
                            &mut suggest_pop,
                            &mut suggestions,
                            &mut sug_selected,
                            &mut sug_hover,
                            &mut sug_navigated,
                        );
                        return Some("ERR session locked".into());
                    }
                    let new_locale = i18n::reload_active_locale();
                    if new_locale != active_locale {
                        active_locale = new_locale;
                        x11_util::set_window_title(&conn, win, &atoms, i18n::tr("Run"));
                        layout = MainLayout::compute_for_engine(&mut text_engine, scale, pal.ui_style);
                        need_main = true;
                    }
                    if let Some(arg) = line.strip_prefix("SHOW\t") {
                        if let Some(new_txt) = arg.strip_prefix('=') {
                            let safe = sanitize_show_prefill(new_txt);
                            edit.set_text_selected(&safe);
                            hide_dropdown_fn(&mut dropdown);
                            hide_suggest_fn(
                                &mut suggest_pop,
                                &mut suggestions,
                                &mut sug_selected,
                                &mut sug_hover,
                                &mut sug_navigated,
                            );
                            focus = Focus::Combo;
                            need_main = true;
                        }
                    }
                    let target = error_box.as_ref().map(|eb| eb.win).unwrap_or(win);
                    x11_util::raise_and_focus(&conn, root, target, &atoms);
                    return Some("OK".into());
                }
                if line == "QUIT" {
                    running = false;
                    return Some("OK".into());
                }
                // Test / A-B benchmark helpers (restricted to NFUA_RUN_TEST=1)
                if let Some(path) = line.strip_prefix("SHOT ") {
                    if !ipc_test_mode {
                        return Some("ERR test mode only".into());
                    }
                    let p = Path::new(path.trim());
                    if fs::symlink_metadata(p).is_ok() || p.extension().and_then(|e| e.to_str()) != Some("png") {
                        return Some("ERR invalid shot path".into());
                    }
                    ui::render_main(
                        &mut surf,
                        &mut text_engine,
                        &mut MainRenderState {
                            pal: &pal,
                            scale,
                            run_icon: run_icon_main.as_ref(),
                            edit: &mut edit,
                            focus,
                            hover,
                            pressed,
                            alt_held,
                            dropdown_open: dropdown.as_ref().is_some_and(|d| d.visible),
                            caret_visible: false,
                        },
                    );
                    let _ = surf.present(&conn, win, gc, depth);
                    let dd_gap = if pal.is_modern() { px(4, scale) } else { 0 };
                    let dd_info = dropdown
                        .as_ref()
                        .filter(|d| d.visible)
                        .map(|d| (d, layout.combo.x, layout.combo.y + layout.combo.h + dd_gap));
                    return match save_composite_png(&surf, dd_info, p) {
                        Ok(()) => Some("OK".into()),
                        Err(e) => Some(format!("ERR {e}")),
                    };
                }
                if let Some(mode_str) = line.strip_prefix("THEME ") {
                    let m = if mode_str.trim().eq_ignore_ascii_case("light") {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    };
                    pal = Palette::from_mode(m, &theme_cache.snapshot().accent, pal.ui_style);
                    error_icon = None;
                    need_main = true;
                    if dropdown.as_ref().is_some_and(|d| d.visible) {
                        need_dd = true;
                    }
                    return Some("OK".into());
                }
                if let Some(style_str) = line.strip_prefix("STYLE ") {
                    let st = UiStyle::from_str_opt(style_str).unwrap_or(UiStyle::Classic);
                    let mode = if pal.tok.is_light {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    };
                    pal = Palette::from_mode(mode, &theme_cache.snapshot().accent, st);
                    layout = MainLayout::compute_for_engine(&mut text_engine, scale, pal.ui_style);
                    error_icon = None;
                    need_main = true;
                    if dropdown.as_ref().is_some_and(|d| d.visible) {
                        open_dropdown_fn(
                            &mut dropdown,
                            &mut suggest_pop,
                            &history,
                            &mut dd_scroll,
                            &mut dd_selected,
                            &mut dd_hover,
                            &mut sug_navigated,
                            &mut text_engine,
                            &pal,
                            &layout,
                        );
                    }
                    if suggest_pop.as_ref().is_some_and(|s| s.visible) {
                        hide_suggest_fn(
                            &mut suggest_pop,
                            &mut suggestions,
                            &mut sug_selected,
                            &mut sug_hover,
                            &mut sug_navigated,
                        );
                    }
                    if let Some(ref mut eb) = error_box {
                        let show_s = eb.layout.search_rect.is_some();
                        eb.layout = ErrorLayout::compute(
                            &mut text_engine,
                            &eb.message,
                            &eb.sugs,
                            show_s,
                            scale,
                            pal.ui_style,
                        );
                        eb.surf.ensure_size(&conn, eb.layout.width, eb.layout.height);
                        let _ = conn.configure_window(
                            eb.win,
                            &ConfigureWindowAux::new()
                                .width(eb.layout.width)
                                .height(eb.layout.height),
                        );
                        need_err = true;
                    }
                    return Some("OK".into());
                }
                if line == "OPEN_DROPDOWN" {
                    if lockwatch::is_session_locked() {
                        hide_dropdown_fn(&mut dropdown);
                        return Some("ERR session locked".into());
                    }
                    open_dropdown_fn(
                        &mut dropdown,
                        &mut suggest_pop,
                        &history,
                        &mut dd_scroll,
                        &mut dd_selected,
                        &mut dd_hover,
                        &mut sug_navigated,
                        &mut text_engine,
                        &pal,
                        &layout,
                    );
                    need_main = true;
                    return Some("OK".into());
                }
                if line == "CLOSE_DROPDOWN" {
                    if hide_dropdown_fn(&mut dropdown) {
                        need_main = true;
                    }
                    return Some("OK".into());
                }
                if let Some(t) = line.strip_prefix("SET_TEXT ") {
                    if !ipc_test_mode {
                        return Some("ERR test mode only".into());
                    }
                    edit.set_text_selected(&edit::single_line(t));
                    need_main = true;
                    return Some("OK".into());
                }
                if line == "STATE" {
                    let (ox, oy) = x11_util::outer_window_pos(&conn, root, win, &atoms)
                        .unwrap_or(current_outer);
                    let j = json!({
                        "text": edit.text,
                        "cursor": edit.cursor,
                        "anchor": edit.anchor,
                        "dropdown_open": dropdown.as_ref().is_some_and(|d| d.visible),
                        "suggest_open": suggest_pop.as_ref().is_some_and(|s| s.visible),
                        "dd_selected": dd_selected,
                        "dd_hover": dd_hover,
                        "dd_rect": dropdown
                            .as_ref()
                            .filter(|d| d.visible)
                            .map(|d| json!([d.x, d.y, d.w, d.h])),
                        "error_open": error_box.is_some(),
                        "ok_enabled": !edit.text.trim().is_empty(),
                        "ui_style": pal.ui_style.as_str(),
                        "win_x": ox,
                        "win_y": oy,
                        "history": history,
                    });
                    return Some(j.to_string());
                }
                None
            });
        }

        // Drain X11 events
        let mut pending_run = false;
        let mut pending_admin = false;
        let mut pending_search_query: Option<String> = None;

        while let Ok(Some(ev)) = conn.poll_for_event() {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                scale = ch.new;
                scale_cell.set(scale);
                pw = px(ui::LOGICAL_W, scale).max(1) as u32;
                ph = px(ui::LOGICAL_H, scale).max(1) as u32;
                size_cell.set((pw, ph));
                frame_ext = config_store::load_frame_extents(scale);
                x11_util::set_wm_normal_hints_fixed(
                    &conn,
                    win,
                    &atoms,
                    current_outer.0,
                    current_outer.1,
                    pw,
                    ph,
                );
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new().width(pw).height(ph),
                );
                surf.ensure_size(&conn, pw, ph);
                run_icon_main = theme_pal::load_run_icon(px(32, scale).max(16) as u32);
                error_icon = None;
                cursors.release(&conn);
                cursors = ThemedCursors::new(&conn, root, scale);
                layout = MainLayout::compute_for_engine(&mut text_engine, scale, pal.ui_style);
                hover = None;
                pressed = None;
                dd_dragging_sb = None;
                dd_pressed = None;
                sug_pressed = None;
                hide_dropdown_fn(&mut dropdown);
                hide_suggest_fn(
                    &mut suggest_pop,
                    &mut suggestions,
                    &mut sug_selected,
                    &mut sug_hover,
                    &mut sug_navigated,
                );
                if let Some(ref mut eb) = error_box {
                    let show_search = !eb.query.is_empty() && ctx.app("search").is_some();
                    eb.layout = ErrorLayout::compute(
                        &mut text_engine,
                        &eb.message,
                        &eb.sugs,
                        show_search,
                        scale,
                        pal.ui_style,
                    );
                    eb.hover = None;
                    eb.pressed = None;
                    eb.surf.ensure_size(&conn, eb.layout.width, eb.layout.height);
                    let _ = conn.configure_window(
                        eb.win,
                        &ConfigureWindowAux::new()
                            .width(eb.layout.width)
                            .height(eb.layout.height),
                    );
                    need_err = true;
                }
                need_main = true;
            }
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win {
                        need_main = true;
                    } else if dropdown.as_ref().is_some_and(|d| d.visible && d.win == ex.window) {
                        need_dd = true;
                    } else if suggest_pop.as_ref().is_some_and(|s| s.visible && s.win == ex.window) {
                        need_sug = true;
                    } else if error_box.as_ref().is_some_and(|eb| eb.win == ex.window) {
                        need_err = true;
                    }
                }
                Event::ConfigureNotify(cn) if cn.window == win => {
                    if let Some((ox, oy)) = x11_util::outer_window_pos(&conn, root, win, &atoms) {
                        current_outer = (ox, oy);
                        if let Some((ix, iy)) = initial_outer {
                            if (ox - ix).abs() > 2 || (oy - iy).abs() > 2 {
                                moved_by_user = true;
                            }
                        } else if mapped_at.elapsed() >= Duration::from_millis(120) {
                            initial_outer = Some((ox, oy));
                        }
                    }
                    // Keep popups aligned if host moved
                    if dropdown.as_ref().is_some_and(|d| d.visible) {
                        hide_dropdown_fn(&mut dropdown);
                        need_main = true;
                    }
                    if suggest_pop.as_ref().is_some_and(|s| s.visible) {
                        hide_suggest_fn(
                            &mut suggest_pop,
                            &mut suggestions,
                            &mut sug_selected,
                            &mut sug_hover,
                            &mut sug_navigated,
                        );
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == atoms.wm_protocols && cm.data.as_data32()[0] == atoms.wm_delete_window {
                        if error_box.as_ref().is_some_and(|eb| eb.win == cm.window) {
                            if let Some(mut eb) = error_box.take() {
                                eb.destroy(&conn);
                            }
                            edit.select_all();
                            focus = Focus::Combo;
                            x11_util::raise_and_focus(&conn, root, win, &atoms);
                            need_main = true;
                        } else if cm.window == win {
                            running = false;
                        }
                    }
                }
                Event::SelectionRequest(req) => {
                    x11_util::handle_selection_request(&conn, &atoms, &req, &own_clip);
                }
                Event::MappingNotify(_) => {
                    keymap = nfua_common_rs::xkb::CoreKeymap::from_connection(&conn);
                    level3 = nfua_common_rs::xkb::level3_mask(&conn, &keymap);
                }
                Event::FocusOut(fo) if fo.event == win => {
                    if alt_held {
                        alt_held = false;
                        need_main = true;
                    }
                    if nav::focus_out_closes_popups(fo.mode, fo.detail) {
                        dd_dragging_sb = None;
                        dd_pressed = None;
                        if hide_dropdown_fn(&mut dropdown) {
                            need_main = true;
                        }
                        hide_suggest_fn(
                            &mut suggest_pop,
                            &mut suggestions,
                            &mut sug_selected,
                            &mut sug_hover,
                            &mut sug_navigated,
                        );
                    }
                }
                Event::LeaveNotify(ln) => {
                    if ln.event == win {
                        if hover.take().is_some() {
                            need_main = true;
                        }
                        cursors.set_ibeam(&conn, win, false);
                    } else if dropdown.as_ref().is_some_and(|d| d.win == ln.event) {
                        if dd_hover.take().is_some() || dd_sb_hover {
                            dd_sb_hover = false;
                            need_dd = true;
                        }
                    } else if suggest_pop.as_ref().is_some_and(|s| s.win == ln.event) {
                        if sug_hover.take().is_some() {
                            need_sug = true;
                        }
                    } else if let Some(ref mut eb) = error_box {
                        if eb.win == ln.event && eb.hover.take().is_some() {
                            need_err = true;
                        }
                    }
                }
                Event::MotionNotify(mn) => {
                    let (mx, my) = (i32::from(mn.event_x), i32::from(mn.event_y));
                    if let Some(ref mut eb) = error_box {
                        if eb.win == mn.event {
                            let nh = eb.layout.hit_test(mx, my);
                            if nh != eb.hover {
                                eb.hover = nh;
                                need_err = true;
                            }
                            continue;
                        }
                    }
                    if let Some(ref d) = dropdown {
                        if d.visible && d.win == mn.event {
                            if let Some(grab) = dd_dragging_sb {
                                if let Some(sb) = ui::dropdown_scrollbar(
                                    d.surf.width() as i32,
                                    d.surf.height() as i32,
                                    history.len(),
                                    dd_scroll,
                                    scale,
                                    pal.ui_style,
                                ) {
                                    let ns = sb.drag_scroll(my, grab).clamp(0, sb.max_scroll) as usize;
                                    if ns != dd_scroll {
                                        dd_scroll = ns;
                                        need_dd = true;
                                    }
                                }
                            } else {
                                let sb_hit = ui::dropdown_scrollbar(
                                    d.surf.width() as i32,
                                    d.surf.height() as i32,
                                    history.len(),
                                    dd_scroll,
                                    scale,
                                    pal.ui_style,
                                )
                                .is_some_and(|sb| sb.hit_track(mx, my));
                                let nh = if sb_hit {
                                    None
                                } else {
                                    ui::dropdown_hit_row(my, history.len(), dd_scroll, scale, pal.ui_style)
                                };
                                if nh != dd_hover || sb_hit != dd_sb_hover {
                                    dd_hover = nh;
                                    if nh.is_some() {
                                        // One highlight only: the hovered row is the selection,
                                        // and Up / Down continue from it.
                                        dd_selected = nh;
                                    }
                                    dd_sb_hover = sb_hit;
                                    need_dd = true;
                                }
                            }
                            continue;
                        }
                    }
                    if suggest_pop.as_ref().is_some_and(|s| s.visible && s.win == mn.event) {
                        let in_x = suggest_pop
                            .as_ref()
                            .is_some_and(|s| mx >= 0 && mx < s.surf.width() as i32);
                        let nh = if in_x {
                            ui::suggest_hit_row(my, suggestions.len(), scale, pal.ui_style)
                        } else {
                            None
                        };
                        if nh != sug_hover {
                            sug_hover = nh;
                            need_sug = true;
                        }
                    } else if mn.event == win {
                        if edit.dragging {
                            edit.on_mouse_drag(
                                mx - layout.combo_text.x,
                                &mut text_engine,
                                ui::FONT_PX,
                                scale,
                            );
                            need_main = true;
                        }
                        let over_text = layout.combo_text.contains(mx, my);
                        cursors.set_ibeam(&conn, win, over_text);
                        let nh = layout.hit_test(mx, my);
                        if nh != hover {
                            hover = nh;
                            need_main = true;
                        }
                    }
                }
                Event::ButtonPress(bp) => {
                    let (bx, by) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    // Error box events take priority
                    if let Some(ref mut eb) = error_box {
                        if eb.win == bp.event && bp.detail == 1 {
                            eb.pressed = eb.layout.hit_test(bx, by);
                            if let Some(hit) = eb.pressed {
                                eb.focus = hit;
                            }
                            need_err = true;
                        } else if bp.event == win {
                            x11_util::raise_and_focus(&conn, root, eb.win, &atoms);
                        }
                        continue;
                    }

                    // Dropdown popup mouse click & scroll wheel
                    if dropdown.as_ref().is_some_and(|d| d.visible && d.win == bp.event) {
                        if bp.detail == 4 || bp.detail == 5 {
                            if last_wheel_time.elapsed().as_millis() >= WHEEL_BURST_MS {
                                last_wheel_time = Instant::now();
                                let max_s = history.len().saturating_sub(ui::DROPDOWN_MAX_VISIBLE);
                                if bp.detail == 4 {
                                    dd_scroll = dd_scroll.saturating_sub(1);
                                } else {
                                    dd_scroll = (dd_scroll + 1).min(max_s);
                                }
                                // The rows moved under a still pointer: highlight the one it is on now.
                                if !dd_sb_hover {
                                    dd_hover = ui::dropdown_hit_row(by, history.len(), dd_scroll, scale, pal.ui_style);
                                    if dd_hover.is_some() {
                                        dd_selected = dd_hover;
                                    }
                                }
                                need_dd = true;
                            }
                        } else if bp.detail == 1 {
                            if let Some(ref d) = dropdown {
                                if let Some(sb) = ui::dropdown_scrollbar(
                                    d.surf.width() as i32,
                                    d.surf.height() as i32,
                                    history.len(),
                                    dd_scroll,
                                    scale,
                                    pal.ui_style,
                                ) {
                                    if let Some((grab, jumped)) = sb.on_press(bx, by) {
                                        if let Some(ns) = jumped {
                                            dd_scroll = ns.clamp(0, sb.max_scroll) as usize;
                                        }
                                        dd_dragging_sb = Some(grab);
                                        dd_sb_hover = true;
                                        dd_hover = None;
                                        need_dd = true;
                                        continue;
                                    }
                                }
                            }
                            dd_pressed = ui::dropdown_hit_row(by, history.len(), dd_scroll, scale, pal.ui_style);
                            if dd_pressed.is_some() {
                                dd_hover = dd_pressed;
                                dd_selected = dd_pressed;
                                need_dd = true;
                            } else {
                                dd_dragging_sb = None;
                                dd_sb_hover = false;
                                hide_dropdown_fn(&mut dropdown);
                                focus = Focus::Combo;
                                need_main = true;
                            }
                        }
                        continue;
                    }

                    // Suggest popup click
                    if suggest_pop.as_ref().is_some_and(|s| s.visible && s.win == bp.event) {
                        if bp.detail == 1 {
                            sug_pressed = ui::suggest_hit_row(by, suggestions.len(), scale, pal.ui_style);
                            sug_hover = sug_pressed;
                            need_sug = true;
                        }
                        continue;
                    }

                    if bp.event == win && bp.detail == 1 {
                        let hit = layout.hit_test(bx, by);
                        hover = hit;
                        if hit != Some(MainHit::ComboArrow) && hide_dropdown_fn(&mut dropdown) {
                            need_main = true;
                        }
                        match hit {
                            Some(MainHit::ComboArrow) => {
                                if dropdown.as_ref().is_some_and(|d| d.visible) {
                                    hide_dropdown_fn(&mut dropdown);
                                } else {
                                    open_dropdown_fn(
                                        &mut dropdown,
                                        &mut suggest_pop,
                                        &history,
                                        &mut dd_scroll,
                                        &mut dd_selected,
                                        &mut dd_hover,
                                        &mut sug_navigated,
                                        &mut text_engine,
                                        &pal,
                                        &layout,
                                    );
                                }
                                focus = Focus::Combo;
                                need_main = true;
                            }
                            Some(MainHit::ComboText) => {
                                hide_suggest_fn(
                                    &mut suggest_pop,
                                    &mut suggestions,
                                    &mut sug_selected,
                                    &mut sug_hover,
                                    &mut sug_navigated,
                                );
                                focus = Focus::Combo;
                                let shift = bp.state.contains(KeyButMask::SHIFT);
                                edit.on_mouse_down(
                                    bx - layout.combo_text.x,
                                    shift,
                                    &mut text_engine,
                                    ui::FONT_PX,
                                    scale,
                                );
                                caret_visible = true;
                                last_blink = Instant::now();
                                need_main = true;
                            }
                            Some(MainHit::Ok) => {
                                if !edit.text.trim().is_empty() {
                                    pressed = Some(MainHit::Ok);
                                    focus = Focus::Ok;
                                    need_main = true;
                                }
                            }
                            Some(MainHit::Cancel) => {
                                pressed = Some(MainHit::Cancel);
                                focus = Focus::Cancel;
                                need_main = true;
                            }
                            Some(MainHit::Browse) => {
                                pressed = Some(MainHit::Browse);
                                focus = Focus::Browse;
                                need_main = true;
                            }
                            None => {
                                hide_suggest_fn(
                                    &mut suggest_pop,
                                    &mut suggestions,
                                    &mut sug_selected,
                                    &mut sug_hover,
                                    &mut sug_navigated,
                                );
                            }
                        }
                    }
                }
                Event::ButtonRelease(br) => {
                    if br.detail == 1 && dd_dragging_sb.take().is_some() {
                        need_dd = true;
                    }
                    let (bx, by) = (i32::from(br.event_x), i32::from(br.event_y));
                    if let Some(ref mut eb) = error_box {
                        if eb.win == br.event && br.detail == 1 {
                            let hit = eb.layout.hit_test(bx, by);
                            let was = eb.pressed.take();
                            if was.is_some() && was == hit {
                                match hit {
                                    Some(ErrorHit::Ok) => {
                                        if let Some(mut old) = error_box.take() {
                                            old.destroy(&conn);
                                        }
                                        edit.select_all();
                                        focus = Focus::Combo;
                                        x11_util::raise_and_focus(&conn, root, win, &atoms);
                                        need_main = true;
                                    }
                                    Some(ErrorHit::Search) => {
                                        let q = eb.query.clone();
                                        if let Some(mut old) = error_box.take() {
                                            old.destroy(&conn);
                                        }
                                        pending_search_query = Some(q);
                                    }
                                    Some(ErrorHit::Suggest(idx)) => {
                                        let chosen = eb.sugs.get(idx).map(|s| s.run_text.clone());
                                        if let Some(mut old) = error_box.take() {
                                            old.destroy(&conn);
                                        }
                                        if let Some(rt) = chosen {
                                            edit.set_text_at_end(&rt);
                                            pending_run = true;
                                        }
                                    }
                                    None => {}
                                }
                            } else {
                                need_err = true;
                            }
                        }
                        continue;
                    }
                    if br.detail == 1 && dropdown.as_ref().is_some_and(|d| d.visible && d.win == br.event) {
                        if let Some(was) = dd_pressed.take() {
                            let inside = dropdown.as_ref().is_some_and(|d| {
                                let w = d.surf.width() as i32;
                                let h = d.surf.height() as i32;
                                let on_sb = ui::dropdown_scrollbar(
                                    w,
                                    h,
                                    history.len(),
                                    dd_scroll,
                                    scale,
                                    pal.ui_style,
                                )
                                .is_some_and(|sb| sb.hit_track(bx, by));
                                bx >= 0 && bx < w && !on_sb
                            });
                            let now_row = if inside {
                                ui::dropdown_hit_row(by, history.len(), dd_scroll, scale, pal.ui_style)
                            } else {
                                None
                            };
                            if now_row == Some(was) {
                                if let Some(chosen) = history.get(was).cloned() {
                                    edit.set_text_selected(&chosen);
                                    history_cycle_idx = Some(was);
                                }
                                dd_dragging_sb = None;
                                dd_sb_hover = false;
                                hide_dropdown_fn(&mut dropdown);
                                focus = Focus::Combo;
                                need_main = true;
                            } else {
                                need_dd = true;
                            }
                        }
                        continue;
                    }
                    if br.detail == 1 && dd_pressed.take().is_some() {
                        need_dd = true;
                    }
                    if br.detail == 1 && suggest_pop.as_ref().is_some_and(|s| s.win == br.event) {
                        if let Some(was) = sug_pressed.take() {
                            let inside = suggest_pop
                                .as_ref()
                                .is_some_and(|s| s.visible && bx >= 0 && bx < s.surf.width() as i32);
                            let now_row = if inside {
                                ui::suggest_hit_row(by, suggestions.len(), scale, pal.ui_style)
                            } else {
                                None
                            };
                            if now_row == Some(was) {
                                if let Some(sug) = suggestions.get(was).cloned() {
                                    edit.set_text_at_end(&sug.run_text);
                                }
                                hide_suggest_fn(
                                    &mut suggest_pop,
                                    &mut suggestions,
                                    &mut sug_selected,
                                    &mut sug_hover,
                                    &mut sug_navigated,
                                );
                                focus = Focus::Combo;
                                need_main = true;
                            } else {
                                need_sug = true;
                            }
                        }
                        continue;
                    }
                    if br.event == win && br.detail == 1 {
                        edit.dragging = false;
                        if let Some(was) = pressed.take() {
                            let now_hit = layout.hit_test(bx, by);
                            if now_hit == Some(was) {
                                match was {
                                    MainHit::Ok => pending_run = true,
                                    MainHit::Cancel => running = false,
                                    MainHit::Browse => {
                                        trigger_browse(&browse_active, &browse_result, ctx.home.clone());
                                    }
                                    _ => {}
                                }
                            }
                            need_main = true;
                        }
                    }
                }
                Event::KeyRelease(kr) => {
                    let ks = pkeys.group0_keysym(kr.detail);
                    if (ks == XK_ALT_L || ks == XK_ALT_R) && alt_held {
                        alt_held = false;
                        need_main = true;
                    }
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let alt = kp.state.contains(KeyButMask::MOD1);

                    // ErrorBox keyboard handling (Tab / arrows cycle focus across suggestions, Search, OK)
                    if error_box.is_some() {
                        if ks == XK_ESCAPE {
                            if let Some(mut old) = error_box.take() {
                                old.destroy(&conn);
                            }
                            edit.select_all();
                            focus = Focus::Combo;
                            x11_util::raise_and_focus(&conn, root, win, &atoms);
                            need_main = true;
                        } else if matches!(
                            ks,
                            XK_TAB | XK_ISO_LEFT_TAB | XK_UP | XK_DOWN | XK_LEFT | XK_RIGHT
                        ) {
                            if let Some(ref mut eb) = error_box {
                                let order = eb.focus_order();
                                if !order.is_empty() {
                                    let idx = order.iter().position(|&h| h == eb.focus).unwrap_or(order.len() - 1);
                                    let back = shift || matches!(ks, XK_ISO_LEFT_TAB | XK_UP | XK_LEFT);
                                    let next = if back {
                                        (idx + order.len() - 1) % order.len()
                                    } else {
                                        (idx + 1) % order.len()
                                    };
                                    eb.focus = order[next];
                                    need_err = true;
                                }
                            }
                        } else if matches!(ks, XK_RETURN | XK_KP_ENTER | XK_SPACE) {
                            let target = error_box.as_ref().map(|eb| eb.focus).unwrap_or(ErrorHit::Ok);
                            match target {
                                ErrorHit::Ok => {
                                    if let Some(mut old) = error_box.take() {
                                        old.destroy(&conn);
                                    }
                                    edit.select_all();
                                    focus = Focus::Combo;
                                    x11_util::raise_and_focus(&conn, root, win, &atoms);
                                    need_main = true;
                                }
                                ErrorHit::Search => {
                                    let q = error_box
                                        .as_ref()
                                        .map(|eb| eb.query.clone())
                                        .unwrap_or_default();
                                    if let Some(mut old) = error_box.take() {
                                        old.destroy(&conn);
                                    }
                                    pending_search_query = Some(q);
                                }
                                ErrorHit::Suggest(idx) => {
                                    let chosen = error_box
                                        .as_ref()
                                        .and_then(|eb| eb.sugs.get(idx).map(|s| s.run_text.clone()));
                                    if let Some(mut old) = error_box.take() {
                                        old.destroy(&conn);
                                    }
                                    if let Some(rt) = chosen {
                                        edit.set_text_at_end(&rt);
                                        pending_run = true;
                                    }
                                }
                            }
                        }
                        continue;
                    }

                    if ks == XK_ALT_L || ks == XK_ALT_R {
                        if !alt_held {
                            alt_held = true;
                            need_main = true;
                        }
                        continue;
                    }

                    // Alt+O focuses Open combo, Alt+B opens Browse..., Alt+Down opens MRU dropdown
                    if alt && !ctrl {
                        match ks {
                            0x006f | 0x004f => {
                                focus = Focus::Combo;
                                edit.select_all();
                                need_main = true;
                                continue;
                            }
                            0x0062 | 0x0042 => {
                                trigger_browse(&browse_active, &browse_result, ctx.home.clone());
                                continue;
                            }
                            XK_DOWN => {
                                open_dropdown_fn(
                                    &mut dropdown,
                                    &mut suggest_pop,
                                    &history,
                                    &mut dd_scroll,
                                    &mut dd_selected,
                                    &mut dd_hover,
                                    &mut sug_navigated,
                                    &mut text_engine,
                                    &pal,
                                    &layout,
                                );
                                need_main = true;
                                continue;
                            }
                            _ => {}
                        }
                    }

                    // F4 toggles MRU dropdown
                    if ks == XK_F4 && !ctrl && !alt {
                        if dropdown.as_ref().is_some_and(|d| d.visible) {
                            hide_dropdown_fn(&mut dropdown);
                        } else {
                            open_dropdown_fn(
                                &mut dropdown,
                                &mut suggest_pop,
                                &history,
                                &mut dd_scroll,
                                &mut dd_selected,
                                &mut dd_hover,
                                &mut sug_navigated,
                                &mut text_engine,
                                &pal,
                                &layout,
                            );
                        }
                        need_main = true;
                        continue;
                    }

                    // MRU Dropdown keyboard navigation
                    if dropdown.as_ref().is_some_and(|d| d.visible) {
                        match ks {
                            XK_ESCAPE => {
                                hide_dropdown_fn(&mut dropdown);
                                need_main = true;
                                continue;
                            }
                            XK_DOWN => {
                                if !history.is_empty() {
                                    let next = match dd_selected {
                                        None => 0,
                                        Some(i) => (i + 1).min(history.len() - 1),
                                    };
                                    dd_selected = Some(next);
                                    dd_hover = None;
                                    if next >= dd_scroll + ui::DROPDOWN_MAX_VISIBLE {
                                        dd_scroll = next + 1 - ui::DROPDOWN_MAX_VISIBLE;
                                    }
                                    need_dd = true;
                                }
                                continue;
                            }
                            XK_UP => {
                                if !history.is_empty() {
                                    let next = match dd_selected {
                                        None => history.len() - 1,
                                        Some(i) => i.saturating_sub(1),
                                    };
                                    dd_selected = Some(next);
                                    dd_hover = None;
                                    if next < dd_scroll {
                                        dd_scroll = next;
                                    }
                                    need_dd = true;
                                }
                                continue;
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                if let Some(idx) = dd_selected {
                                    if let Some(chosen) = history.get(idx).cloned() {
                                        edit.set_text_selected(&chosen);
                                        history_cycle_idx = Some(idx);
                                    }
                                }
                                hide_dropdown_fn(&mut dropdown);
                                need_main = true;
                                continue;
                            }
                            _ => {
                                hide_dropdown_fn(&mut dropdown);
                                need_main = true;
                            }
                        }
                    }

                    // Live suggestions popup keyboard navigation
                    if suggest_pop.as_ref().is_some_and(|s| s.visible) && focus == Focus::Combo {
                        match ks {
                            XK_DOWN | XK_UP => {
                                let cnt = suggestions.len().min(ui::SUGGEST_MAX_VISIBLE);
                                if cnt > 0 {
                                    let next = if ks == XK_DOWN {
                                        match sug_selected {
                                            None => 0,
                                            Some(i) => (i + 1) % cnt,
                                        }
                                    } else {
                                        match sug_selected {
                                            None | Some(0) => cnt - 1,
                                            Some(i) => i - 1,
                                        }
                                    };
                                    sug_selected = Some(next);
                                    sug_navigated = true;
                                    need_sug = true;
                                }
                                continue;
                            }
                            XK_TAB if sug_navigated => {
                                if let Some(pick) = sug_selected {
                                    if let Some(sug) = suggestions.get(pick).cloned() {
                                        edit.set_text_at_end(&sug.run_text);
                                        hide_suggest_fn(
                                            &mut suggest_pop,
                                            &mut suggestions,
                                            &mut sug_selected,
                                            &mut sug_hover,
                                            &mut sug_navigated,
                                        );
                                        need_main = true;
                                    }
                                }
                                continue;
                            }
                            XK_ESCAPE => {
                                hide_suggest_fn(
                                    &mut suggest_pop,
                                    &mut suggestions,
                                    &mut sug_selected,
                                    &mut sug_hover,
                                    &mut sug_navigated,
                                );
                                continue;
                            }
                            XK_RETURN | XK_KP_ENTER if sug_navigated => {
                                if let Some(pick) = sug_selected {
                                    if let Some(sug) = suggestions.get(pick).cloned() {
                                        edit.set_text_at_end(&sug.run_text);
                                        hide_suggest_fn(
                                            &mut suggest_pop,
                                            &mut suggestions,
                                            &mut sug_selected,
                                            &mut sug_hover,
                                            &mut sug_navigated,
                                        );
                                        pending_run = true;
                                        pending_admin = ctrl;
                                        need_main = true;
                                        continue;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    // Global dialog keys
                    match ks {
                        XK_ESCAPE => {
                            running = false;
                            continue;
                        }
                        XK_TAB => {
                            hide_suggest_fn(
                                &mut suggest_pop,
                                &mut suggestions,
                                &mut sug_selected,
                                &mut sug_hover,
                                &mut sug_navigated,
                            );
                            let ok_enabled = !edit.text.trim().is_empty();
                            focus = if shift {
                                match focus {
                                    Focus::Combo => Focus::Browse,
                                    Focus::Ok => Focus::Combo,
                                    Focus::Cancel => {
                                        if ok_enabled { Focus::Ok } else { Focus::Combo }
                                    }
                                    Focus::Browse => Focus::Cancel,
                                }
                            } else {
                                match focus {
                                    Focus::Combo => {
                                        if ok_enabled { Focus::Ok } else { Focus::Cancel }
                                    }
                                    Focus::Ok => Focus::Cancel,
                                    Focus::Cancel => Focus::Browse,
                                    Focus::Browse => Focus::Combo,
                                }
                            };
                            if focus == Focus::Combo {
                                edit.select_all();
                            }
                            need_main = true;
                            continue;
                        }
                        XK_RETURN | XK_KP_ENTER => {
                            match focus {
                                Focus::Cancel => running = false,
                                Focus::Browse => {
                                    trigger_browse(&browse_active, &browse_result, ctx.home.clone());
                                }
                                Focus::Ok | Focus::Combo => {
                                    if !edit.text.trim().is_empty() {
                                        pending_run = true;
                                        // Ctrl+Enter: run as administrator (pkexec).
                                        pending_admin = ctrl;
                                    }
                                }
                            }
                            continue;
                        }
                        XK_SPACE if focus != Focus::Combo => {
                            match focus {
                                Focus::Ok if !edit.text.trim().is_empty() => pending_run = true,
                                Focus::Cancel => running = false,
                                Focus::Browse => {
                                    trigger_browse(&browse_active, &browse_result, ctx.home.clone());
                                }
                                _ => {}
                            }
                            continue;
                        }
                        _ => {}
                    }

                    // Editable ComboBox input handling
                    if focus == Focus::Combo {
                        let mut text_edited = false;
                        if ctrl {
                            match ks {
                                0x0061 | 0x0041 => {
                                    // Ctrl+A
                                    edit.select_all();
                                    need_main = true;
                                }
                                0x0063 | 0x0043 => {
                                    // Ctrl+C
                                    if let Some(sel) = edit.selected_text() {
                                        own_clip = sel;
                                        x11_util::claim_clipboard(&conn, win, &atoms);
                                    }
                                }
                                0x0078 | 0x0058 => {
                                    // Ctrl+X
                                    if let Some(sel) = edit.selected_text() {
                                        own_clip = sel;
                                        x11_util::claim_clipboard(&conn, win, &atoms);
                                        edit.delete_selection();
                                        text_edited = true;
                                    }
                                }
                                0x0076 | 0x0056 => {
                                    // Ctrl+V
                                    if let Some(pasted) =
                                        x11_util::read_clipboard(&conn, win, &atoms, &own_clip)
                                    {
                                        edit.insert_str(&pasted);
                                        text_edited = true;
                                    }
                                }
                                XK_LEFT => {
                                    edit.move_left(shift, true);
                                    need_main = true;
                                }
                                XK_RIGHT => {
                                    edit.move_right(shift, true);
                                    need_main = true;
                                }
                                XK_BACKSPACE if edit.delete_word_back() => {
                                    text_edited = true;
                                }
                                _ => {}
                            }
                        } else {
                            match ks {
                                XK_LEFT => {
                                    edit.move_left(shift, false);
                                    need_main = true;
                                }
                                XK_RIGHT => {
                                    edit.move_right(shift, false);
                                    need_main = true;
                                }
                                XK_HOME => {
                                    edit.move_home(shift);
                                    need_main = true;
                                }
                                XK_END => {
                                    edit.move_end(shift);
                                    need_main = true;
                                }
                                XK_UP => {
                                    if !history.is_empty() {
                                        let cur = history_cycle_idx
                                            .filter(|&i| history.get(i) == Some(&edit.text))
                                            .or_else(|| nav::history_index_of(&history, &edit.text));
                                        let next = nav::cycle_history(history.len(), cur, false)
                                            .unwrap_or(0);
                                        history_cycle_idx = Some(next);
                                        edit.set_text_selected(&history[next]);
                                        hide_suggest_fn(
                                            &mut suggest_pop,
                                            &mut suggestions,
                                            &mut sug_selected,
                                            &mut sug_hover,
                                            &mut sug_navigated,
                                        );
                                        need_main = true;
                                    }
                                }
                                XK_DOWN => {
                                    if !history.is_empty() {
                                        let cur = history_cycle_idx
                                            .filter(|&i| history.get(i) == Some(&edit.text))
                                            .or_else(|| nav::history_index_of(&history, &edit.text));
                                        let next = nav::cycle_history(history.len(), cur, true)
                                            .unwrap_or(0);
                                        history_cycle_idx = Some(next);
                                        edit.set_text_selected(&history[next]);
                                        hide_suggest_fn(
                                            &mut suggest_pop,
                                            &mut suggestions,
                                            &mut sug_selected,
                                            &mut sug_hover,
                                            &mut sug_navigated,
                                        );
                                        need_main = true;
                                    }
                                }
                                XK_BACKSPACE => {
                                    if edit.backspace() {
                                        text_edited = true;
                                    }
                                }
                                XK_DELETE => {
                                    if edit.delete_forward() {
                                        text_edited = true;
                                    }
                                }
                                _ => {
                                    if let Some(ch) = nfua_common_rs::xkb::keysym_to_char(
                                        keymap.lookup_with_level3(kp.detail, u16::from(kp.state), level3),
                                    ) {
                                        if !ch.is_control() {
                                            let mut buf = [0u8; 4];
                                            edit.insert_str(ch.encode_utf8(&mut buf));
                                            text_edited = true;
                                        }
                                    }
                                }
                            }
                        }

                        if text_edited {
                            history_cycle_idx = None;
                            let grew = edit.text.len() > edit.typed.len();
                            edit.typed = edit.text.clone();
                            caret_visible = true;
                            last_blink = Instant::now();
                            if settings.autocomplete && edit.cursor == edit.char_len() {
                                if grew {
                                    if let Some(cand) = completer.complete(&edit.typed, &mut ctx) {
                                        if cand.len() > edit.typed.len()
                                            && cand
                                                .to_ascii_lowercase()
                                                .starts_with(&edit.typed.to_ascii_lowercase())
                                        {
                                            edit.apply_inline_completion(&cand);
                                        }
                                    }
                                }
                                update_suggestions_fn(
                                    &mut suggest_pop,
                                    &dropdown,
                                    &settings,
                                    &edit.typed,
                                    &mut completer,
                                    &mut ctx,
                                    &mut suggestions,
                                    &mut sug_selected,
                                    &mut sug_hover,
                                    &mut sug_navigated,
                                    &mut text_engine,
                                    &pal,
                                    &layout,
                                );
                            } else {
                                hide_suggest_fn(
                                    &mut suggest_pop,
                                    &mut suggestions,
                                    &mut sug_selected,
                                    &mut sug_hover,
                                    &mut sug_navigated,
                                );
                            }
                            need_main = true;
                        } else if need_main {
                            caret_visible = true;
                            last_blink = Instant::now();
                        }
                    }
                }
                _ => {}
            }
        }

        // Execute "Search NFUA OS" if clicked in ErrorBox
        if let Some(q) = pending_search_query.take() {
            if let Some(argv) = ctx.app("search") {
                let mut cmd = vec![argv[0].clone()];
                if !q.is_empty() {
                    cmd.push("--query".into());
                    cmd.push(q.clone());
                } else {
                    cmd.extend(argv.into_iter().skip(1));
                }
                let r = ResolveResult {
                    ok: true,
                    kind: "alias".into(),
                    text: q.clone(),
                    argv: cmd,
                    cwd: ctx.home.clone(),
                    terminal: false,
                    title: String::new(),
                    message: String::new(),
                    extra: Map::new(),
                };
                match resolver::launch_result(&r, opts.dry_run) {
                    Ok(()) => running = false,
                    Err(err) => {
                        spawn_error_box(
                            &mut error_box,
                            if q.is_empty() { i18n::tr("Search") } else { &q },
                            &err,
                            Vec::new(),
                            "",
                            &mut ctx,
                            &mut text_engine,
                            &mut error_icon,
                            &pal,
                            frame_ext,
                        );
                    }
                }
            }
        }

        // Execute OK / Enter
        if pending_run && running {
            hide_dropdown_fn(&mut dropdown);
            hide_suggest_fn(
                &mut suggest_pop,
                &mut suggestions,
                &mut sug_selected,
                &mut sug_hover,
                &mut sug_navigated,
            );
            let cmd_text = edit.text.clone();
            if !cmd_text.trim().is_empty() {
                let res = resolver::resolve(&cmd_text, &mut ctx);
                if !res.ok {
                    let sugs = if res.kind == "notfound" {
                        complete::suggest_for_miss(cmd_text.trim(), &mut ctx, 3)
                    } else {
                        Vec::new()
                    };
                    spawn_error_box(
                        &mut error_box,
                        &res.title,
                        &res.message,
                        sugs,
                        cmd_text.trim(),
                        &mut ctx,
                        &mut text_engine,
                        &mut error_icon,
                        &pal,
                        frame_ext,
                    );
                } else {
                    let launch = if pending_admin {
                        let dry = opts.dry_run
                            || env::var("NFUA_RUN_DRYRUN").is_ok_and(|v| !v.is_empty());
                        elevate::elevate(
                            &res,
                            env::var("DISPLAY").ok().as_deref(),
                            env::var("XAUTHORITY").ok().as_deref(),
                            nfua_common_rs::paths::in_automation(),
                            dry,
                        )
                        .and_then(|r| resolver::launch_result(&r, opts.dry_run))
                    } else {
                        resolver::launch_result(&res, opts.dry_run)
                    };
                    match launch {
                        Ok(()) => {
                            config_store::add_history(&cmd_text);
                            running = false;
                        }
                        Err(err) => {
                            spawn_error_box(
                                &mut error_box,
                                cmd_text.trim(),
                                &err,
                                Vec::new(),
                                "",
                                &mut ctx,
                                &mut text_engine,
                                &mut error_icon,
                                &pal,
                                frame_ext,
                            );
                        }
                    }
                }
            }
        }

        // Atomic SHM repaints
        if running && !STOP.load(Ordering::SeqCst) {
            if need_main {
                need_main = false;
                ui::render_main(
                    &mut surf,
                    &mut text_engine,
                    &mut MainRenderState {
                        pal: &pal,
                        scale,
                        run_icon: run_icon_main.as_ref(),
                        edit: &mut edit,
                        focus,
                        hover,
                        pressed,
                        alt_held,
                        dropdown_open: dropdown.as_ref().is_some_and(|d| d.visible),
                        caret_visible,
                    },
                );
                let _ = surf.present(&conn, win, gc, depth);
                let _ = conn.flush();
            }
            if need_dd {
                need_dd = false;
                if let Some(ref mut d) = dropdown {
                    if d.visible {
                        ui::render_dropdown(
                            &mut d.surf,
                            &mut text_engine,
                            &history,
                            dd_scroll,
                            dd_selected,
                            dd_hover,
                            dd_sb_hover || dd_dragging_sb.is_some(),
                            &pal,
                            scale,
                        );
                        let _ = d.surf.present(&conn, d.win, d.gc, depth);
                        let _ = conn.flush();
                    }
                }
            }
            if need_sug {
                need_sug = false;
                if let Some(ref mut s) = suggest_pop {
                    if s.visible {
                        // Pressed feedback: the held row shows selected while the pointer stays on it.
                        let shown_sel = match sug_pressed {
                            Some(p) if sug_hover == Some(p) => Some(p),
                            _ => sug_selected,
                        };
                        ui::render_suggest(
                            &mut s.surf,
                            &mut text_engine,
                            &suggestions,
                            shown_sel,
                            sug_hover,
                            &pal,
                            scale,
                        );
                        let _ = s.surf.present(&conn, s.win, s.gc, depth);
                        let _ = conn.flush();
                    }
                }
            }
            if need_err {
                need_err = false;
                if let Some(ref mut eb) = error_box {
                    let eic = error_icon.get_or_insert_with(|| {
                        theme_pal::load_error_icon(px(32, scale).max(16) as u32, pal.error_badge_color())
                    });
                    ui::render_error_box(
                        &mut eb.surf,
                        &mut text_engine,
                        &eb.layout,
                        eic,
                        &eb.sugs,
                        eb.hover,
                        eb.pressed,
                        eb.focus,
                        &pal,
                        scale,
                    );
                    let _ = eb.surf.present(&conn, eb.win, eb.gc, depth);
                    let _ = conn.flush();
                }
            }

            // Poll X11 + IPC listener + IPC clients cleanly (low CPU, instant wake)
            let mut pfds = Vec::with_capacity(8);
            pfds.push(libc::pollfd {
                fd: xfd,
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
            if lock_wake_rd >= 0 {
                pfds.push(libc::pollfd {
                    fd: lock_wake_rd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let caret_blinking = focus == Focus::Combo
                && edit.selection_range().is_none()
                && error_box.is_none()
                && !dropdown.as_ref().is_some_and(|d| d.visible);
            let timeout_ms = nav::idle_poll_timeout_ms(
                last_theme_check.elapsed(),
                caret_blinking.then(|| last_blink.elapsed()),
                (!frame_synced).then(|| mapped_at.elapsed()),
                browse_active.load(Ordering::SeqCst),
            );
            unsafe {
                libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
            }
        }
    }

    drop(_lock_watch);
    if lock_wake_rd >= 0 {
        unsafe { libc::close(lock_wake_rd); }
    }
    if lock_wake_wr >= 0 {
        unsafe { libc::close(lock_wake_wr); }
    }

    // Persist moved outer window position if user dragged the dialog
    if moved_by_user {
        if let Some((ox, oy)) = x11_util::outer_window_pos(&conn, root, win, &atoms) {
            config_store::save_position(SavedPosition { x: ox, y: oy });
        } else {
            config_store::save_position(SavedPosition {
                x: current_outer.0,
                y: current_outer.1,
            });
        }
    }

    if let Some(mut eb) = error_box.take() {
        eb.destroy(&conn);
    }
    if let Some(ref mut d) = dropdown {
        d.destroy(&conn);
    }
    if let Some(ref mut s) = suggest_pop {
        s.destroy(&conn);
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    drop(server);
    0
}

fn pick_file_dialog(home: &str) -> Option<String> {
    let browse_title = format!("--title={}", i18n::tr("Browse...").trim_end_matches("..."));
    let candidates: &[(&str, &[&str])] = &[
        ("zenity", &["--file-selection", &browse_title]),
        ("kdialog", &["--getopenfilename", home]),
    ];
    for &(bin, args) in candidates {
        if let Ok(out) = Command::new(bin)
            .args(args)
            .current_dir(home)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
            return None;
        }
    }
    None
}

/// Composite main window + optional visible popup into one PNG (for `--shot` / A-B dropdown proofs).
fn save_composite_png(
    main_surf: &ShmSurface,
    popup: Option<(&PopupWin, i32, i32)>,
    out_path: &Path,
) -> Result<(), String> {
    let Some((pop, px_off, py_off)) = popup else {
        return main_surf.save_png(out_path);
    };
    let mw = main_surf.width() as i32;
    let mh = main_surf.height() as i32;
    let pw = pop.surf.width() as i32;
    let ph = pop.surf.height() as i32;
    let total_w = mw.max(px_off + pw).max(1) as u32;
    let total_h = mh.max(py_off + ph).max(1) as u32;

    let mut rgba = vec![0u8; (total_w as usize) * (total_h as usize) * 4];
    // Fill opaque black background below main window (matches Xvfb root background)
    for ch in rgba.as_chunks_mut::<4>().0 {
        ch[3] = 255;
    }

    let blit_bgra = |dst: &mut [u8], tw: usize, src: &[u8], sw: usize, sh: usize, ox: i32, oy: i32| {
        for y in 0..sh {
            let dy = oy + y as i32;
            if dy < 0 {
                continue;
            }
            for x in 0..sw {
                let dx = ox + x as i32;
                if dx < 0 || dx >= tw as i32 {
                    continue;
                }
                let si = (y * sw + x) * 4;
                let di = ((dy as usize) * tw + dx as usize) * 4;
                if si + 3 < src.len() && di + 3 < dst.len() {
                    dst[di] = src[si + 2];
                    dst[di + 1] = src[si + 1];
                    dst[di + 2] = src[si];
                    dst[di + 3] = 255;
                }
            }
        }
    };

    blit_bgra(
        &mut rgba,
        total_w as usize,
        main_surf.pixels(),
        mw as usize,
        mh as usize,
        0,
        0,
    );
    blit_bgra(
        &mut rgba,
        total_w as usize,
        pop.surf.pixels(),
        pw as usize,
        ph as usize,
        px_off,
        py_off,
    );

    // Encode via ShmSurface's png dependency indirectly? No — write minimal valid PNG or reuse ShmSurface!
    // We can encode directly using a tiny uncompressed-store PNG encoder (zero extra crate needed!)
    write_rgba_png(out_path, total_w, total_h, &rgba)
}

/// Pure-Rust zero-dep RGBA PNG writer (uses valid zlib stored blocks + CRC32 + Adler32).
fn write_rgba_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let mut raw = Vec::with_capacity((h as usize) * (1 + (w as usize) * 4));
    let row_bytes = (w as usize) * 4;
    for y in 0..h as usize {
        raw.push(0u8); // filter type None
        raw.extend_from_slice(&rgba[y * row_bytes..(y + 1) * row_bytes]);
    }

    // Build zlib stream with uncompressed deflate blocks (max 65535 bytes per block)
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut offset = 0usize;
    while offset < raw.len() {
        let len = (raw.len() - offset).min(65535);
        let is_last = offset + len >= raw.len();
        zlib.push(if is_last { 0x01 } else { 0x00 });
        zlib.extend_from_slice(&(len as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(len as u16)).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
    }
    let adler = adler32(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);

    fs::write(path, &png).map_err(|e| format!("write png: {e}"))
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32_png(kind, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

fn crc32_png(kind: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in kind.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn handle_do_clear_history(sock: &Path) -> i32 {
    match ipc::ask(sock, "DO clear_history", Duration::from_secs(3)) {
        AskResult::Reply(r) if r.starts_with("OK") => return 0,
        AskResult::Reply(r) => {
            eprintln!("{APP}: {}", r.strip_prefix("ERR ").unwrap_or(&r));
            return 1;
        }
        AskResult::NoReply => {
            eprintln!("{APP}: the open Run box does not answer");
            return 1;
        }
        AskResult::NoServer => {}
    }
    match config_store::clear_history() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{APP}: {e}");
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
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return;
    }
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("{APP} 0.1.0");
        return;
    }

    // --resolve TEXT / --exec TEXT
    if matches!(args.first().map(String::as_str), Some("--resolve" | "--exec")) {
        let flag = args[0].as_str();
        let rest = &args[1..];
        if rest.is_empty() {
            eprintln!("{APP}: {flag} needs the text to run");
            std::process::exit(2);
        }
        let text = rest.join(" ");
        let mut ctx = Context::new();
        let r = resolver::resolve(&text, &mut ctx);
        if flag == "--resolve" {
            println!(
                "{}",
                serde_json::to_string_pretty(&r.to_json()).unwrap_or_else(|_| "{}".into())
            );
            std::process::exit(if r.ok { 0 } else { 1 });
        }
        if !r.ok {
            eprintln!("{APP}: {}", r.message.replace('\n', " "));
            std::process::exit(1);
        }
        if let Err(err) = resolver::launch_result(&r, false) {
            eprintln!("{APP}: {err}");
            std::process::exit(1);
        }
        return;
    }

    // --table
    if args.first().map(String::as_str) == Some("--table") {
        let mut ctx = Context::new();
        let tbl = resolver::table_json(&mut ctx);
        println!(
            "{}",
            serde_json::to_string_pretty(&tbl).unwrap_or_else(|_| "{}".into())
        );
        return;
    }

    let sock = config_store::socket_path();

    // --clear-history / --do clear_history
    if args.first().map(String::as_str) == Some("--clear-history") {
        std::process::exit(handle_do_clear_history(&sock));
    }
    if args.first().map(String::as_str) == Some("--do") {
        let action = args.get(1).map(String::as_str).unwrap_or("");
        if action == "clear_history" && args.len() == 2 {
            std::process::exit(handle_do_clear_history(&sock));
        }
        eprintln!("{APP}: unknown action {action:?} (known: clear_history)");
        std::process::exit(1);
    }

    // --quit
    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return;
    }

    // Standard CLI hooks (`--status`, `--get`, `--set`, `--keys`)
    let keys = config_store::key_table();
    let cfg = config_store::config_file();
    if let Some(first) = args.first().map(String::as_str) {
        if cli::HOOKS.contains(&first) {
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            if let Some(code) = cli::run_hooks(
                &args,
                APP,
                &keys,
                Some(&sock),
                &cfg,
                true,
                stopped_state_map,
                || ipc::lock_pid(APP),
                &mut out,
                &mut err,
            ) {
                let _ = out.flush();
                let _ = err.flush();
                std::process::exit(code);
            }
        }
    }

    // Parse UI launch options & optional positional text
    let mut standalone = false;
    let mut dry_run = false;
    let mut open_dropdown = false;
    let mut shot: Option<PathBuf> = None;
    let mut test_sock: Option<PathBuf> = None;
    let mut explicit_text: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => standalone = true,
            "--dry-run" => dry_run = true,
            "--open-dropdown" => open_dropdown = true,
            "--shot" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    shot = Some(PathBuf::from(v));
                }
            }
            "--test-sock" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    test_sock = Some(PathBuf::from(v));
                }
            }
            "--text" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    explicit_text = Some(v.clone());
                }
            }
            other if other.starts_with("--") => {
                eprintln!("{APP}: unknown option {other} (see --help)");
                std::process::exit(2);
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    let initial_text = explicit_text
        .or_else(|| {
            if positional.is_empty() {
                None
            } else {
                Some(positional.join(" "))
            }
        })
        .map(|t| edit::single_line(&t));

    std::process::exit(run_dialog(LaunchOptions {
        initial_text,
        standalone,
        dry_run,
        shot,
        test_sock,
        open_dropdown,
    }));
}

#[cfg(test)]
mod lib_tests {
    use super::sanitize_show_prefill;

    #[test]
    fn sanitize_show_prefill_strips_controls_and_caps_length() {
        assert_eq!(sanitize_show_prefill("  calc\r\nrm -rf /  "), "calc");
        assert_eq!(sanitize_show_prefill("echo\x07\x1b[31mhi"), "echo[31mhi");
        let long = "a".repeat(800);
        assert_eq!(sanitize_show_prefill(&long).len(), 512);
    }

    #[test]
    fn scale_change_recomputes_layout_and_preserves_edit_state() {
        use super::*;
        use nfua_common_rs::monitor_scale::WindowScaleValue;
        let mut ws = WindowScale::detached(1, 2.0);
        let mut te = TextEngine::new(None).expect("TextEngine");
        let mut edit = TextEdit::new();
        edit.set_text_selected("nfua-explorer /tmp");
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws.apply(WindowScaleValue { pct, gen: 1, monitor: 1 }).expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            let pw = px(ui::LOGICAL_W, ch.new).max(1) as u32;
            let ph = px(ui::LOGICAL_H, ch.new).max(1) as u32;
            let lay = MainLayout::compute_for_engine(&mut te, ch.new, UiStyle::Classic);
            assert_eq!(pw, (ui::LOGICAL_W as f32 * ch.new).round() as u32);
            assert_eq!(ph, (ui::LOGICAL_H as f32 * ch.new).round() as u32);
            assert!(lay.combo.w > 0 && lay.combo.h > 0);
            assert_eq!(edit.text, "nfua-explorer /tmp");
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, win, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }
}
