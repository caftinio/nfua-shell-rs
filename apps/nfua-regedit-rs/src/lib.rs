//! NFUA OS Native Registry Editor (`nfua-regedit-rs`).
//!
//! 1:1 drop-in Rust rewrite of `nfua-regedit`: classic regedit tree + value list
//! split pane over the NFUA OS JSON settings (`~/.config/nfua`), dconf (`~/.config/dconf/user` +
//! `ca.desrt.dconf.Writer`), live app options (`--status`/`--set`), and read-only HKLM
//! system defaults (`/usr/share/nfua`, `/etc/nfua`, `/etc/dconf/db`), with 3-tier guard warnings, fsync'd undo journal, export/import,
//! search/find, favorites, Dark & Light themes, and strict read-only agent gate.

mod dialogs_ui;
mod guards;
mod gvdb;
mod i18n;
mod icons;
mod nfua_config;
mod registry;
mod stores;
mod ui;
mod values;

use crate::dialogs_ui::{
    handle_text_input_key, is_alt_chord, load_text_keymap, MODAL_DEPTH, show_changes_dialog, show_edit_value_dialog, show_find_dialog,
    show_import_preview_dialog, show_message_dialog, show_prompt_dialog,
    show_remove_favorites_dialog, DialogCtx, ImportRowPreview, MsgKind, MsgOpts, XK_DELETE,
};
use crate::guards::{GuardLevel, Rule};
use crate::registry::{FindHit, KeyPath, RegError, RegOp, Registry, StoreId};
use crate::ui::{
    pt_in, render_main_window, DragMode, InlineRename, MainLayout, Palette, PaneFocus, TextInput,
    UiState, MENUBAR_ITEMS,
};
use crate::values::{Val, NEW_KINDS};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::dialogs::{self as common_dialogs, AboutInfo};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    configure_glibc_allocator, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END,
    XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self, ThemeCache, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;
use serde_json::{json, Map, Value as JsonValue};
use std::env;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as XprotoExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

/// Set by SIGTERM / SIGINT: the main loop saves its state and ends.
static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the quit self-pipe (`-1` until made): wakes the main loop's `poll(2)` at once.
static SIG_WAKE_TX: AtomicI32 = AtomicI32::new(-1);
static SIG_WAKE_RX: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_quit_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    // This crate's modal dialogs block on the X socket and cannot see the flag: nothing is being
    // written while one is open (changes are applied after it closes), so end at once.
    if MODAL_DEPTH.load(Ordering::SeqCst) > 0 {
        // SAFETY: _exit(2) is async-signal-safe.
        unsafe { libc::_exit(0) };
    }
    let fd = SIG_WAKE_TX.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = 1u8;
        // SAFETY: write(2) is async-signal-safe; a full non-blocking pipe just drops the byte.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

/// SIGTERM / SIGINT end the window cleanly (state saved, X resources freed) instead of killing it.
fn install_quit_signals() {
    let mut fds = [-1; 2];
    // SAFETY: valid 2-int array; O_CLOEXEC | O_NONBLOCK so children never inherit it and the
    // handler can never block.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == 0 {
        SIG_WAKE_RX.store(fds[0], Ordering::SeqCst);
        SIG_WAKE_TX.store(fds[1], Ordering::SeqCst);
    }
    // SAFETY: installing a plain async-signal-safe handler.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_quit_signal as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

/// How long the idle main loop sleeps at most: only the live theme watcher needs a timer.
const IDLE_TICK_MS: i32 = 250;

const APP: &str = "nfua-regedit";
const FILES: &str = "regedit";
const TITLE: &str = "Registry Editor";

const XK_F2: u32 = 0xffbf;
const XK_F3: u32 = 0xffc0;
const XK_F5: u32 = 0xffc2;
const XK_F10: u32 = 0xffc7;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

const HELP_TEXT: &str = "\
Registry Editor (nfua-regedit) over desktop settings stores.

    nfua-regedit                       open the Registry Editor, or bring the open window up
    nfua-regedit --key PATH            open (or switch the open window) at a key
    nfua-regedit --standalone          run an independent window without socket handover
    nfua-regedit --theme dark|light    override Dark or Light theme
    nfua-regedit --query PATH [NAME]   print a key's subkeys and values
    nfua-regedit --export PATH FILE|-  write a key and everything below it as an export text
    nfua-regedit --import FILE [--dry-run] [--yes]
                                       apply an export text (old values journalled first)
    nfua-regedit --undo [--yes]        undo the newest change not undone yet
    nfua-regedit --changes             print the undo journal, newest first
    nfua-regedit --guards              list protected (critical / danger) and careful (warn) keys
    nfua-regedit --status | --do refresh | --keys | --quit

Keys: HKEY_CURRENT_USER\\Software\\NFUA = the NFUA OS settings files in ~/.config/nfua (each folder
and *.json file is a key; live app options under NFUA\\Apps), HKEY_CURRENT_USER\\Software\\dconf =
the dconf user database; HKEY_LOCAL_MACHINE\\SOFTWARE\\NFUA (/usr/share/nfua, /etc/nfua) and
HKEY_LOCAL_MACHINE\\SOFTWARE\\dconf (/etc/dconf/db) are read-only.";

fn key_table() -> KeyTable {
    let mut kt = KeyTable::new();
    kt.insert(
        "refresh",
        KeySpec::Action {
            help: "read every store again (View > Refresh)".into(),
        },
    );
    kt
}

fn state_file() -> PathBuf {
    if let Ok(over) = env::var("NFUA_REGEDIT_CONFIG") {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::app_dir(XdgKind::Config, FILES)
        .unwrap_or_else(|_| stores::home_dir().join(".config/nfua/regedit"))
        .join("state.json")
}

fn stopped_status() -> Map<String, JsonValue> {
    let mut m = Map::new();
    m.insert("visible".into(), json!(false));
    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
        m.insert(k, v);
    }
    m
}

// ====================================================================== CLI subcommands

fn cmd_query(reg: &mut Registry, raw_path: &str, val_name: Option<&str>) -> i32 {
    let parsed = registry::parse_path(raw_path);
    let (found, missing) = reg.find_path(&parsed);
    if missing.is_some() {
        eprintln!("ERROR: The system was unable to find the specified registry key or value.");
        return 1;
    }
    let vals = reg.values(&found);
    println!("{}", registry::path_text(&found));
    if let Some(name) = val_name {
        let Some(v) = vals.get(name) else {
            eprintln!("ERROR: The system was unable to find the specified registry key or value.");
            return 1;
        };
        println!("    {}    {}    {}", name, v.reg_type(), v.data_text());
        return 0;
    }
    let mut names: Vec<&String> = vals.keys().collect();
    names.sort_by_key(|a| a.to_lowercase());
    for n in names {
        let v = &vals[n];
        println!("    {}    {}    {}", n, v.reg_type(), v.data_text());
    }
    println!();
    for k in reg.keys(&found) {
        let mut child = found.clone();
        child.push(k);
        println!("{}", registry::path_text(&child));
    }
    0
}

fn cli_red_ok(reg: &Registry, ops: &[RegOp], yes: bool) -> bool {
    let mut red: Vec<&'static Rule> = Vec::new();
    for (p, n, _) in ops {
        if let Some(r) = reg.guard_value(p, n) {
            if r.is_red() && !red.contains(&r) {
                red.push(r);
            }
        }
    }
    for r in &red {
        eprintln!(
            "WARNING ({}): {}",
            r.level.as_str(),
            r.text().replace("\n\n", " ")
        );
    }
    if !red.is_empty() && !yes {
        eprintln!(
            "nfua-regedit: this changes protected settings of this PC; add --yes to go on (the old values go to the undo journal first)"
        );
        return false;
    }
    true
}

fn cmd_changes() -> i32 {
    for e in registry::journal_read().into_iter().rev() {
        let state = if e.done == Some(true) {
            "done".to_string()
        } else if e.done == Some(false) {
            let tag = match e.state.as_deref() {
                Some("rolled_back") => "ROLLED BACK",
                Some("partial") => "PARTIAL",
                _ => "FAILED",
            };
            format!("{tag}: {}", e.error.as_deref().unwrap_or(""))
        } else {
            "not finished".to_string()
        };
        let undone = match e.undone_by {
            Some(by) => format!(" undone by #{by}"),
            None => String::new(),
        };
        println!("#{} {} {} ({}){}", e.id, e.time, e.what, state, undone);
        for r in &e.rows {
            println!(
                "    {}  {}: {} -> {}",
                r.path,
                r.name,
                r.old.as_deref().unwrap_or("None"),
                r.new.as_deref().unwrap_or("None")
            );
        }
    }
    0
}

fn run_cli_op(op: &str, raw_args: &[String]) -> i32 {
    if op == "--changes" {
        return cmd_changes();
    }
    let yes = raw_args.iter().any(|a| a == "--yes");
    let dry_run = raw_args.iter().any(|a| a == "--dry-run");
    let args: Vec<&str> = raw_args
        .iter()
        .map(String::as_str)
        .filter(|&a| a != "--yes" && a != "--dry-run")
        .collect();

    if let Some(why) = registry::session_guard() {
        if op == "--undo" || (op == "--import" && !dry_run) {
            eprintln!("nfua-regedit: refused: {why}");
            return 1;
        }
    }

    let mut reg = Registry::new();
    match op {
        "--query" => {
            let Some(&p) = args.get(1) else {
                eprintln!("nfua-regedit: --query needs a key path");
                return 2;
            };
            cmd_query(&mut reg, p, args.get(2).copied())
        }
        "--export" => {
            let Some(&p) = args.get(1) else {
                eprintln!("nfua-regedit: --export needs a key path");
                return 2;
            };
            let Some(&dest) = args.get(2) else {
                eprintln!("nfua-regedit: --export needs a file name (or -)");
                return 2;
            };
            let parsed = registry::parse_path(p);
            let (found, missing) = reg.find_path(&parsed);
            if missing.is_some() {
                eprintln!("nfua-regedit: no key {}", registry::path_text(&parsed));
                return 1;
            }
            let text = reg.export_text(&found);
            if dest == "-" {
                print!("{text}");
                0
            } else if let Err(e) = registry::write_export_file(Path::new(dest), &text) {
                eprintln!("nfua-regedit: {e}");
                1
            } else {
                0
            }
        }
        "--undo" => {
            let (entry, uops, _) = match reg.undo_plan(None) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("nfua-regedit: {e}");
                    return 1;
                }
            };
            if entry.is_some() && !cli_red_ok(&reg, &uops, yes) {
                return 1;
            }
            match reg.undo(entry, yes) {
                Ok(e) => {
                    println!("undone: #{}", e.id);
                    0
                }
                Err(e) => {
                    eprintln!(
                        "nfua-regedit: refused: {}",
                        e.to_string().replace("\n\n", " ")
                    );
                    1
                }
            }
        }
        "--import" => {
            let Some(&fn_path) = args.get(1) else {
                eprintln!("nfua-regedit: --import needs a file name");
                return 2;
            };
            let text = match registry::read_import_file(Path::new(fn_path)) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("nfua-regedit: {e}");
                    return 1;
                }
            };
            let (ops, problems) = match reg.import_plan(&text) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("nfua-regedit: {e}");
                    return 1;
                }
            };
            for p in &problems {
                eprintln!("nfua-regedit: {p}");
            }
            if !problems.is_empty() {
                return 1;
            }
            for (p, n, v) in &ops {
                let old = reg.get(p, n);
                println!(
                    "{}  {}: {} -> {}",
                    registry::path_text(p),
                    n,
                    old.as_ref().map(Val::to_text).unwrap_or_else(|| "None".into()),
                    v.as_ref().map(Val::to_text).unwrap_or_else(|| "(delete)".into())
                );
            }
            if dry_run || ops.is_empty() {
                cli_red_ok(&reg, &ops, true);
                return 0;
            }
            if !cli_red_ok(&reg, &ops, yes) {
                return 1;
            }
            let base = Path::new(fn_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(fn_path);
            match reg.apply(&ops, &format!("Import {base}"), true, yes) {
                Ok(_) => 0,
                Err(RegError::Refused(msg, _) | RegError::NeedsConfirm(msg, _)) => {
                    eprintln!("nfua-regedit: refused: {}", msg.replace("\n\n", " "));
                    1
                }
                Err(e) => {
                    eprintln!("nfua-regedit: {e}");
                    1
                }
            }
        }
        _ => 2,
    }
}

// ====================================================================== GUI Application

struct App {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    win: Window,
    gc: u32,
    depth: u8,
    wm_delete: u32,
    wm_protocols: u32,
    wm_icon: Vec<u32>,

    surf: ShmSurface,
    text: TextEngine,
    icons_loader: IconLoader,
    clip: ClipboardManager,
    cursors: CursorManager,
    pkeys: PhysicalKeys,
    /// XKB first event code (keymap change notifications), `None` without XKEYBOARD.
    xkb_event: Option<u8>,
    geom_store: Option<WindowGeomStore>,

    theme_cache: ThemeCache,
    theme_sig: Option<config::FileSig>,
    locale_sig: Option<config::FileSig>,
    theme_override: Option<bool>,
    pal: Palette,
    scale: f32,
    win_scale: WindowScale,
    width: u32,
    height: u32,

    reg: Registry,
    ui: UiState,
    layout: MainLayout,

    last_click_time: Instant,
    last_click_pos: (i32, i32),
    last_click_pane: PaneFocus,
    running: bool,
}

impl App {
    fn window_title(reg: &Registry) -> String {
        let base = i18n::tr(TITLE);
        if reg.readonly.is_some() {
            format!("{base} ({})", i18n::tr("read-only"))
        } else {
            base.to_string()
        }
    }

    fn update_title(&self) {
        let title = Self::window_title(&self.reg);
        window_geom::set_window_title(&self.conn, self.win, &title);
    }

    fn new(
        initial_key: Option<&str>,
        theme_override: Option<bool>,
    ) -> Result<Self, String> {
        i18n::reload();
        let (conn, screen_num) =
            RustConnection::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let geom_store = WindowGeomStore::for_app(APP).ok();
        let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
        let place_hint = geom_store
            .as_ref()
            .and_then(|st| st.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
        let scale = WindowScale::guess(&conn, screen_num, place_hint);

        let mut text = TextEngine::new(None).ok_or_else(|| "Failed to initialize TextEngine".to_string())?;
        let icons_loader = IconLoader::new();
        let clip = ClipboardManager::new(&conn)?;
        let cursors = CursorManager::new(&conn, screen_num, scale);
        let pkeys = PhysicalKeys::from_connection(&conn);
        // XKB-aware: key states carry the active layout group, so text fields type Ukrainian too.
        let xkb_event = xkb::enable_xkb_text_input(&conn);
        load_text_keymap(&conn);
        let theme_cache = ThemeCache::new();
        let theme_sig = config::signature(&theme::theme_file());
        let locale_sig = config::signature(&nfua_common_rs::i18n::locale_file());
        let pal = Palette::from_theme(theme_cache.snapshot(), theme_override);

        let mut reg = Registry::new();
        let mut ui = UiState::new();

        // Load persisted state.json (splitter, columns, favorites, bars, last_key)
        let saved = config::read(&state_file());
        if let Some(sp) = saved.get("splitter").and_then(|v| v.as_array()) {
            if let Some(w0) = sp.first().and_then(|v| v.as_i64()) {
                // state.json stores device px in Python; normalize roughly to logical
                let logical = if (w0 as f32) > 400.0 && scale > 1.2 {
                    ((w0 as f32) / scale).round() as i32
                } else {
                    w0 as i32
                };
                ui.splitter_logical = logical.clamp(120, 600);
            }
        }
        if let Some(cols) = saved.get("columns").and_then(|v| v.as_array()) {
            if cols.len() >= 2 {
                for i in 0..2 {
                    if let Some(cw) = cols[i].as_i64() {
                        let logical = if (cw as f32) > 320.0 && scale > 1.2 {
                            ((cw as f32) / scale).round() as i32
                        } else {
                            cw as i32
                        };
                        ui.col_widths_logical[i] = logical.clamp(60, 500);
                    }
                }
            }
        }
        if let Some(b) = saved.get("address_bar").and_then(|v| v.as_bool()) {
            ui.show_address_bar = b;
        }
        if let Some(b) = saved.get("status_bar").and_then(|v| v.as_bool()) {
            ui.show_status_bar = b;
        }
        if let Some(favs) = saved.get("favorites").and_then(|v| v.as_object()) {
            for (k, v) in favs {
                if let Some(s) = v.as_str() {
                    ui.favorites.insert(k.clone(), s.to_string());
                }
            }
        }

        // Default / restored geometry via window_geom
        let def_w = (860.0 * scale).round() as u32;
        let def_h = (560.0 * scale).round() as u32;
        let g = geom_store
            .as_ref()
            .and_then(|st| st.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(120, 80, def_w, def_h, false, scale));
        let min_w = (480.0 * scale).round() as u32;
        let min_h = (320.0 * scale).round() as u32;
        let (wx, wy, ww, wh) =
            window_geom::clamp_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h);

        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE;
        let zfw = window_geom::create_zero_flicker_window(
            &conn,
            screen_num,
            wx,
            wy,
            ww,
            wh,
            min_w,
            min_h,
            None,
            mask,
        )?;
        let title = Self::window_title(&reg);
        window_geom::set_window_title(&conn, zfw.window, &title);
        window_geom::set_wm_class(&conn, zfw.window, APP, APP);
        let win_scale = WindowScale::attach(&conn, root, zfw.window, scale);

        let wm_protocols = conn
            .intern_atom(false, b"WM_PROTOCOLS")
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?
            .atom;
        let wm_delete = conn
            .intern_atom(false, b"WM_DELETE_WINDOW")
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?
            .atom;
        let _ = conn.change_property32(
            PropMode::REPLACE,
            zfw.window,
            wm_protocols,
            AtomEnum::ATOM,
            &[wm_delete],
        );
        let wm_icon = icons::build_wm_icon_argb();
        if let Ok(Ok(rep)) = conn
            .intern_atom(false, b"_NET_WM_ICON")
            .map(|c| c.reply())
        {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                zfw.window,
                rep.atom,
                AtomEnum::CARDINAL,
                &wm_icon,
            );
        }

        // Populate initial key selection
        if let Some(k) = initial_key {
            ui.go(&mut reg, &registry::parse_path(k), false, None);
        } else if let Some(last) = saved.get("last_key").and_then(|v| v.as_str()) {
            ui.go(&mut reg, &registry::parse_path(last), true, None);
        } else {
            ui.rebuild_tree(&mut reg);
            ui.fill_values(&mut reg, None);
        }

        let layout = MainLayout::compute(ww as i32, wh as i32, scale, &ui, &mut text);
        if let Some(idx) = ui.selected_tree_idx() {
            let vh = layout.tree_viewport_h();
            let rh = layout.row_h;
            ui.ensure_tree_visible(idx, vh, rh);
        }
        let mut surf = ShmSurface::new(&conn);
        surf.ensure_size(&conn, ww, wh);
        render_main_window(&mut surf, &mut text, &ui, &layout, &pal);

        // Map AFTER painting initial frame into SHM surface (zero flash!)
        let _ = conn.map_window(zfw.window);
        let _ = surf.present(&conn, zfw.window, zfw.gc, depth);
        let _ = conn.flush();

        Ok(Self {
            conn,
            screen_num,
            root,
            win: zfw.window,
            gc: zfw.gc,
            depth,
            wm_delete,
            wm_protocols,
            wm_icon,
            surf,
            text,
            icons_loader,
            clip,
            cursors,
            pkeys,
            xkb_event,
            geom_store,
            theme_cache,
            theme_sig,
            locale_sig,
            theme_override,
            pal,
            scale,
            win_scale,
            width: ww,
            height: wh,
            reg,
            ui,
            layout,
            last_click_time: Instant::now() - Duration::from_secs(10),
            last_click_pos: (-100, -100),
            last_click_pane: PaneFocus::Tree,
            running: true,
        })
    }

    fn repaint(&mut self) {
        self.layout = MainLayout::compute(
            self.width as i32,
            self.height as i32,
            self.scale,
            &self.ui,
            &mut self.text,
        );
        self.surf.ensure_size(&self.conn, self.width, self.height);
        render_main_window(
            &mut self.surf,
            &mut self.text,
            &self.ui,
            &self.layout,
            &self.pal,
        );
        let _ = self.surf.present(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }

    fn present_only(&self) {
        let _ = self.surf.present(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }

    fn save_state(&self) {
        if let Some(ref st) = self.geom_store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(&self.conn, self.root, self.win)
            {
                let max = window_geom::is_maximized(&self.conn, self.win);
                let _ = st.save("main", SavedGeom::new(ox, oy, ow, oh, max, self.scale));
            }
        }
        let mut map = config::read(&state_file());
        map.insert("address_bar".into(), json!(self.ui.show_address_bar));
        map.insert("status_bar".into(), json!(self.ui.show_status_bar));
        map.insert(
            "splitter".into(),
            json!([
                self.layout.tree_rect.2,
                self.layout.vals_rect.2
            ]),
        );
        map.insert(
            "columns".into(),
            json!([self.layout.col0_w, self.layout.col1_w]),
        );
        map.insert(
            "last_key".into(),
            json!(registry::computer_path_text(&self.ui.selected_path)),
        );
        let mut fav_obj = Map::new();
        for (k, v) in &self.ui.favorites {
            fav_obj.insert(k.clone(), json!(v));
        }
        map.insert("favorites".into(), JsonValue::Object(fav_obj));
        let _ = config::atomic_write_json(&state_file(), &map);
    }

    fn status_map(&mut self) -> Map<String, JsonValue> {
        let path = self.ui.selected_path.clone();
        let mut m = Map::new();
        m.insert("visible".into(), json!(true));
        m.insert("key".into(), json!(registry::computer_path_text(&path)));
        m.insert("values".into(), json!(self.reg.values(&path).len()));
        m.insert("selected".into(), json!(self.ui.selected_value_names()));
        m.insert(
            "readonly".into(),
            match &self.reg.readonly {
                Some(r) => json!(r),
                None => JsonValue::Null,
            },
        );
        for (k, v) in theme::status_fields(ThemeTarget::Apps) {
            m.insert(k, v);
        }
        m
    }

    fn window_root_origin(&self) -> (i32, i32) {
        self.conn
            .translate_coordinates(self.win, self.root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (i32::from(r.dst_x), i32::from(r.dst_y)))
            .unwrap_or((0, 0))
    }

    // ------------------------------------------------------------ Dialog helpers

    #[allow(clippy::too_many_arguments)]
    fn msg(
        &mut self,
        title: &str,
        text: &str,
        kind: MsgKind,
        buttons: &[(&str, &str)],
        detail: Option<&str>,
        default_ans: Option<&str>,
        confirm_word: Option<&str>,
    ) -> Option<String> {
        let surf_ref = &self.surf;
        let conn_ref = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let mut on_expose = || {
            let _ = surf_ref.present(conn_ref, win, gc, depth);
            let _ = conn_ref.flush();
        };
        let mut ctx = DialogCtx {
            conn: &self.conn,
            screen_num: self.screen_num,
            parent: self.win,
            text: &mut self.text,
            clip: &mut self.clip,
            cursors: &mut self.cursors,
            scale: self.scale,
            pal: &self.pal,
            pkeys: &self.pkeys,
            wm_delete: self.wm_delete,
            wm_protocols: self.wm_protocols,
            wm_icon: &self.wm_icon,
            on_parent_expose: &mut on_expose,
        };
        let ans = show_message_dialog(
            &mut ctx,
            &MsgOpts {
                title,
                text,
                kind,
                buttons,
                detail,
                default_ans,
                confirm_word,
            },
        );
        self.repaint();
        ans
    }

    #[allow(clippy::too_many_arguments)]
    fn ask_red(
        &mut self,
        title: &str,
        rule: &Rule,
        what: &str,
        export_path: Option<&[String]>,
        word: Option<&str>,
        custom_text: Option<&str>,
        extra: Option<&str>,
    ) -> bool {
        let confirm_word = if rule.level == GuardLevel::Critical {
            Some(word.unwrap_or(what))
        } else {
            None
        };
        let main_text = custom_text
            .map(String::from)
            .unwrap_or_else(|| i18n::format_change_break_pc(what));
        let mut detail = format!(
            "{}\n\n{}",
            i18n::rule_text_tr(rule),
            i18n::tr("The old value goes to the undo journal first (Edit > Undo Last Change)."),
        );
        if let Some(ex) = extra {
            detail.push_str("\n\n");
            detail.push_str(ex);
        }
        let btns_with_export: &[(&str, &str)] = &[
            (i18n::tr("Export key first..."), "export"),
            (i18n::tr("Yes"), "yes"),
            (i18n::tr("No"), "no"),
        ];
        let btns_plain: &[(&str, &str)] = &[(i18n::tr("Yes"), "yes"), (i18n::tr("No"), "no")];
        let buttons = if export_path.is_some() {
            btns_with_export
        } else {
            btns_plain
        };
        loop {
            let ans = self.msg(
                title,
                &main_text,
                MsgKind::Danger,
                buttons,
                Some(&detail),
                Some("no"),
                confirm_word,
            );
            if ans.as_deref() == Some("export") {
                if let Some(ep) = export_path {
                    self.action_export_dialog(Some(ep.to_vec()));
                }
                continue;
            }
            return ans.as_deref() == Some("yes");
        }
    }

    fn ask_guard(
        &mut self,
        title: &str,
        rule: Option<&Rule>,
        what: &str,
        export_path: Option<&[String]>,
    ) -> bool {
        let Some(r) = rule else {
            return true;
        };
        if r.is_red() {
            return self.ask_red(title, r, what, export_path, None, None, None);
        }
        if r.level == GuardLevel::Refuse {
            let rule_txt = i18n::rule_text_tr(r);
            self.msg(
                title,
                &i18n::format_protected_refuse(what),
                MsgKind::Error,
                &[(i18n::tr("OK"), "ok")],
                Some(&rule_txt),
                Some("ok"),
                None,
            );
            return false;
        }
        let rule_txt = i18n::rule_text_tr(r);
        self.msg(
            title,
            &i18n::format_warn_sure(what),
            MsgKind::Warning,
            &[(i18n::tr("Yes"), "yes"), (i18n::tr("No"), "no")],
            Some(&rule_txt),
            Some("no"),
            None,
        )
        .as_deref()
            == Some("yes")
    }

    fn readonly_stop(&mut self, path: &[String], title: &str) -> bool {
        if let Some(why) = self.reg.readonly_reason(path) {
            let localized = i18n::tr_dyn_or(&why).into_owned();
            self.msg(
                title,
                &localized,
                MsgKind::Info,
                &[(i18n::tr("OK"), "ok")],
                None,
                Some("ok"),
                None,
            );
            return true;
        }
        false
    }

    fn show_reg_error(&mut self, title: &str, err: RegError) {
        let text = match err {
            RegError::Store(e) => i18n::format_change_not_made(&e.to_string()),
            other => i18n::tr_dyn_or(&other.to_string()).into_owned(),
        };
        self.msg(
            title,
            &text,
            MsgKind::Error,
            &[(i18n::tr("OK"), "ok")],
            None,
            Some("ok"),
            None,
        );
    }

    // ------------------------------------------------------------ Core actions

    fn action_refresh(&mut self, keep_value: Option<&str>) {
        let cur = self.ui.selected_path.clone();
        let sel = keep_value
            .map(String::from)
            .or_else(|| self.ui.selected_value_names().into_iter().next());
        self.reg.refresh();
        let (found, _) = self.reg.find_path(&cur);
        self.ui.select_key(&mut self.reg, found, sel.as_deref());
        self.repaint();
    }

    fn action_modify(&mut self, name_opt: Option<&str>) {
        let path = self.ui.selected_path.clone();
        let title = i18n::tr("Edit Value");
        let Some(name) = name_opt else {
            self.msg(
                title,
                i18n::tr("Settings stores have no default value of a key: (Default) cannot be set here."),
                MsgKind::Info,
                &[(i18n::tr("OK"), "ok")],
                None,
                Some("ok"),
                None,
            );
            return;
        };
        let Some(val) = self.reg.get(&path, name) else {
            self.msg(
                title,
                &i18n::format_value_missing(name),
                MsgKind::Error,
                &[(i18n::tr("OK"), "ok")],
                None,
                Some("ok"),
                None,
            );
            return;
        };
        if self.readonly_stop(&path, title) {
            return;
        }
        let rule = self.reg.guard_value(&path, name);
        if let Some(r) = rule {
            if r.level == GuardLevel::Refuse {
                self.ask_guard(title, Some(r), name, None);
                return;
            }
        }
        if !val.editable() {
            self.msg(
                title,
                &i18n::format_cannot_edit_here(name, &val.tooltip()),
                MsgKind::Info,
                &[(i18n::tr("OK"), "ok")],
                None,
                Some("ok"),
                None,
            );
            return;
        }
        let note = if matches!(self.reg.resolve(&path), Some((StoreId::Apps, _))) {
            Some(i18n::format_saved_via_app_set(
                path.last().map(String::as_str).unwrap_or("app"),
            ))
        } else {
            None
        };

        let new_val = {
            let surf_ref = &self.surf;
            let conn_ref = &self.conn;
            let win = self.win;
            let gc = self.gc;
            let depth = self.depth;
            let mut on_expose = || {
                let _ = surf_ref.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            let mut ctx = DialogCtx {
                conn: &self.conn,
                screen_num: self.screen_num,
                parent: self.win,
                text: &mut self.text,
                clip: &mut self.clip,
                cursors: &mut self.cursors,
                scale: self.scale,
                pal: &self.pal,
                pkeys: &self.pkeys,
                wm_delete: self.wm_delete,
                wm_protocols: self.wm_protocols,
                wm_icon: &self.wm_icon,
                on_parent_expose: &mut on_expose,
            };
            show_edit_value_dialog(&mut ctx, name, &val, note.as_deref())
        };
        self.repaint();

        let Some(new_val) = new_val else {
            return;
        };
        if new_val == val {
            return;
        }
        if !self.ask_guard(title, rule, name, Some(&path)) {
            return;
        }
        let force_red = rule.map(Rule::is_red).unwrap_or(false);
        if let Err(e) = self
            .reg
            .set_value(&path, name, new_val, "Modify", true, force_red)
        {
            self.show_reg_error(title, e);
        }
        self.action_refresh(Some(name));
    }

    fn action_new_key(&mut self) {
        let path = self.ui.selected_path.clone();
        match self.reg.new_key(&path, None) {
            Ok(created) => {
                self.ui.expanded.insert(path);
                self.ui.select_key(&mut self.reg, created.clone(), None);
                if let Some(label) = created.last() {
                    let mut input = TextInput::new(label);
                    input.select_all();
                    self.ui.inline_rename = Some(InlineRename::Key {
                        path: created,
                        input,
                    });
                }
                self.repaint();
            }
            Err(e) => self.show_reg_error(i18n::tr("New Key"), e),
        }
    }

    fn action_new_value(&mut self, sig: &str) {
        let path = self.ui.selected_path.clone();
        let title = i18n::tr("New Value");
        if self.readonly_stop(&path, title) {
            return;
        }
        if let Some((sid, _)) = self.reg.resolve(&path) {
            if sid == StoreId::Apps {
                self.msg(
                    title,
                    i18n::tr("The shell apps define their own options: new values cannot be added, only changed (each through the app's --set)."),
                    MsgKind::Info,
                    &[(i18n::tr("OK"), "ok")],
                    None,
                    Some("ok"),
                    None,
                );
                return;
            }
        }
        let next_name = self.reg.next_value_name(&path);
        let rule = self.reg.guard_value(&path, &next_name);
        let is_red = rule.map(Rule::is_red).unwrap_or(false);
        if let Some(r) = rule {
            if is_red {
                let key_name = path.last().map(String::as_str).unwrap_or("key");
                let txt = i18n::format_adding_value_break(key_name);
                if !self.ask_red(title, r, key_name, Some(&path), None, Some(&txt), None) {
                    return;
                }
            }
        }
        match self.reg.new_value(&path, Val::default_for(sig), is_red) {
            Ok(name) => {
                self.action_refresh(Some(&name));
                if let Some(idx) = self
                    .ui
                    .value_rows
                    .iter()
                    .position(|r| r.name.as_deref() == Some(&name))
                {
                    let mut input = TextInput::new(&name);
                    input.select_all();
                    self.ui.focus = PaneFocus::Values;
                    self.ui.inline_rename = Some(InlineRename::Value {
                        path,
                        old_name: name,
                        row_idx: idx,
                        input,
                    });
                    self.repaint();
                }
            }
            Err(e) => self.show_reg_error(title, e),
        }
    }

    fn action_start_rename(&mut self) {
        if self.ui.focus == PaneFocus::Values {
            if let Some(idx) = self.ui.active_val {
                if let Some(name) = self.ui.value_rows.get(idx).and_then(|r| r.name.clone()) {
                    let path = self.ui.selected_path.clone();
                    if self.readonly_stop(&path, i18n::tr("Rename Value")) {
                        return;
                    }
                    let mut input = TextInput::new(&name);
                    input.select_all();
                    self.ui.inline_rename = Some(InlineRename::Value {
                        path,
                        old_name: name,
                        row_idx: idx,
                        input,
                    });
                    self.repaint();
                }
            }
            return;
        }
        let path = self.ui.selected_path.clone();
        if path.len() <= 3 {
            self.msg(
                i18n::tr("Rename Key"),
                i18n::tr("This key is part of the registry's own layout and cannot be renamed."),
                MsgKind::Info,
                &[(i18n::tr("OK"), "ok")],
                None,
                Some("ok"),
                None,
            );
            return;
        }
        let parent = &path[..path.len() - 1];
        if self.readonly_stop(parent, i18n::tr("Rename Key")) {
            return;
        }
        if let Some(last) = path.last() {
            let mut input = TextInput::new(last);
            input.select_all();
            self.ui.inline_rename = Some(InlineRename::Key { path, input });
            self.repaint();
        }
    }

    fn commit_inline_rename(&mut self) {
        let Some(ren) = self.ui.inline_rename.take() else {
            return;
        };
        match ren {
            InlineRename::Value {
                path,
                old_name,
                input,
                ..
            } => {
                let new_name = input.text.trim().to_string();
                if new_name == old_name {
                    self.repaint();
                    return;
                }
                let rule = guards::worst([
                    self.reg.guard_value(&path, &old_name),
                    self.reg.guard_value(&path, &new_name),
                ]);
                if !self.ask_guard(i18n::tr("Rename Value"), rule, &old_name, Some(&path)) {
                    self.repaint();
                    return;
                }
                let force_red = rule.map(Rule::is_red).unwrap_or(false);
                match self.reg.rename_value(&path, &old_name, &new_name, force_red) {
                    Ok(_) => self.action_refresh(Some(&new_name)),
                    Err(e) => {
                        self.show_reg_error(i18n::tr("Error Renaming Value"), e);
                        self.action_refresh(Some(&old_name));
                    }
                }
            }
            InlineRename::Key { path, input } => {
                let new_name = input.text.trim().to_string();
                let old_name = path.last().cloned().unwrap_or_default();
                if new_name == old_name {
                    self.repaint();
                    return;
                }
                let mut target = path[..path.len() - 1].to_vec();
                target.push(new_name.clone());
                let rule = guards::worst([self.reg.guard_key(&path), self.reg.guard_key(&target)]);
                if !self.ask_guard(i18n::tr("Rename Key"), rule, &old_name, Some(&path)) {
                    self.repaint();
                    return;
                }
                let force_red = rule.map(Rule::is_red).unwrap_or(false);
                match self.reg.rename_key(&path, &new_name, force_red) {
                    Ok(_) => {
                        self.reg.refresh();
                        self.ui.select_key(&mut self.reg, target, None);
                        self.repaint();
                    }
                    Err(e) => {
                        self.show_reg_error(i18n::tr("Error Renaming Key"), e);
                        self.action_refresh(None);
                    }
                }
            }
        }
    }

    fn action_delete(&mut self) {
        if self.ui.focus == PaneFocus::Values {
            let names = self.ui.selected_value_names();
            if !names.is_empty() {
                self.action_delete_values(&names);
            }
            return;
        }
        let path = self.ui.selected_path.clone();
        self.action_delete_key(&path);
    }

    fn action_delete_values(&mut self, names: &[String]) {
        let path = self.ui.selected_path.clone();
        let title = i18n::tr("Confirm Value Delete");
        if self.readonly_stop(&path, title) {
            return;
        }
        let rules: Vec<Option<&'static Rule>> = names
            .iter()
            .map(|n| self.reg.guard_value(&path, n))
            .collect();
        if let Some((n, Some(r))) = names
            .iter()
            .zip(rules.iter())
            .find(|(_, r)| r.map(|x| x.level == GuardLevel::Refuse).unwrap_or(false))
        {
            self.ask_guard(title, Some(*r), n, None);
            return;
        }
        let warn = guards::worst(rules.iter().copied());
        let detail = warn
            .filter(|r| !r.is_red())
            .map(i18n::rule_text_tr);
        let text = i18n::format_delete_values_confirm(names.len());
        let is_red = warn.map(Rule::is_red).unwrap_or(false);
        if is_red {
            let r = warn.unwrap();
            let who = names
                .iter()
                .zip(rules.iter())
                .find(|(_, x)| **x == Some(r))
                .map(|(n, _)| n.as_str())
                .unwrap_or(&names[0]);
            if !self.ask_red(title, r, who, Some(&path), None, Some(&text), detail.as_deref()) {
                return;
            }
        } else if self
            .msg(
                title,
                &text,
                MsgKind::Warning,
                &[(i18n::tr("Yes"), "yes"), (i18n::tr("No"), "no")],
                detail.as_deref(),
                Some("no"),
                None,
            )
            .as_deref()
            != Some("yes")
        {
            return;
        }
        let ops: Vec<RegOp> = names
            .iter()
            .map(|n| (path.clone(), n.clone(), None))
            .collect();
        if let Err(e) = self.reg.apply(&ops, "Delete value", true, is_red) {
            self.show_reg_error(i18n::tr("Error Deleting Values"), e);
        }
        self.action_refresh(None);
    }

    fn action_delete_key(&mut self, path: &[String]) {
        let title = i18n::tr("Confirm Key Delete");
        if path.len() <= 3 {
            self.msg(
                title,
                i18n::tr("This key is part of the registry's own layout and cannot be deleted."),
                MsgKind::Info,
                &[(i18n::tr("OK"), "ok")],
                None,
                Some("ok"),
                None,
            );
            return;
        }
        if self.readonly_stop(path, title) {
            return;
        }
        let r = self.reg.guard_key(path);
        let key_name = path.last().map(String::as_str).unwrap_or("key");
        if let Some(rule) = r {
            if rule.level == GuardLevel::Refuse {
                self.ask_guard(title, Some(rule), key_name, None);
                return;
            }
        }
        let text = i18n::tr("Are you sure you want to permanently delete this key and all of its subkeys?");
        let is_red = r.map(Rule::is_red).unwrap_or(false);
        if is_red {
            if !self.ask_red(title, r.unwrap(), key_name, Some(path), None, Some(text), None) {
                return;
            }
        } else {
            let detail = r.map(i18n::rule_text_tr).unwrap_or_else(|| {
                i18n::tr("Export saves the key to a file first; File > Import puts it back.").into()
            });
            loop {
                let ans = self.msg(
                    title,
                    text,
                    MsgKind::Warning,
                    &[
                        (i18n::tr("Export first..."), "export"),
                        (i18n::tr("Yes"), "yes"),
                        (i18n::tr("No"), "no"),
                    ],
                    Some(&detail),
                    Some("no"),
                    None,
                );
                if ans.as_deref() == Some("export") {
                    self.action_export_dialog(Some(path.to_vec()));
                    continue;
                }
                if ans.as_deref() != Some("yes") {
                    return;
                }
                break;
            }
        }
        if let Err(e) = self.reg.delete_key(path, is_red) {
            self.show_reg_error(i18n::tr("Error Deleting Key"), e);
        }
        let parent = path[..path.len() - 1].to_vec();
        self.reg.refresh();
        self.ui.select_key(&mut self.reg, parent, None);
        self.repaint();
    }

    fn action_copy_key_name(&mut self) {
        let text = registry::computer_path_text(&self.ui.selected_path);
        self.clip.set_text(&self.conn, self.win, text);
    }

    fn action_find_dialog(&mut self) {
        let opts = {
            let surf_ref = &self.surf;
            let conn_ref = &self.conn;
            let win = self.win;
            let gc = self.gc;
            let depth = self.depth;
            let mut on_expose = || {
                let _ = surf_ref.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            let mut ctx = DialogCtx {
                conn: &self.conn,
                screen_num: self.screen_num,
                parent: self.win,
                text: &mut self.text,
                clip: &mut self.clip,
                cursors: &mut self.cursors,
                scale: self.scale,
                pal: &self.pal,
                pkeys: &self.pkeys,
                wm_delete: self.wm_delete,
                wm_protocols: self.wm_protocols,
                wm_icon: &self.wm_icon,
                on_parent_expose: &mut on_expose,
            };
            show_find_dialog(&mut ctx, &self.ui.find_opts)
        };
        self.repaint();
        if let Some(o) = opts {
            self.ui.find_opts = o;
            self.action_find_next();
        }
    }

    fn action_find_next(&mut self) {
        if self.ui.find_opts.text.trim().is_empty() {
            self.action_find_dialog();
            return;
        }
        let after_path = self.ui.selected_path.clone();
        let after_val = self
            .ui
            .active_val
            .and_then(|idx| self.ui.value_rows.get(idx).and_then(|r| r.name.clone()));
        let o = self.ui.find_opts.clone();
        self.cursors.set(&self.conn, self.win, CursorKind::Wait);
        let hit = self.reg.find(
            &o.text,
            &[],
            Some((&after_path, after_val.as_deref())),
            o.keys,
            o.values,
            o.data,
            o.whole,
        );
        self.cursors.set(&self.conn, self.win, CursorKind::Arrow);

        match hit {
            None => {
                self.msg(
                    i18n::tr(TITLE),
                    i18n::tr("Finished searching through the registry."),
                    MsgKind::Info,
                    &[(i18n::tr("OK"), "ok")],
                    None,
                    Some("ok"),
                    None,
                );
            }
            Some(hit) => {
                let (focus, p, name) = match hit {
                    FindHit::Key(p) => (PaneFocus::Tree, p, None),
                    FindHit::Value(p, n) => (PaneFocus::Values, p, Some(n)),
                };
                self.ui.focus = focus;
                self.ui.select_key(&mut self.reg, p, name.as_deref());
                // The key of a value hit is scrolled into view in the tree as well, not only the value.
                self.ui.reveal_selection(
                    self.layout.tree_viewport_h(),
                    self.layout.vals_viewport_h(),
                    self.layout.row_h,
                );
                self.repaint();
            }
        }
    }

    fn action_undo(&mut self) {
        let title = i18n::tr("Undo Last Change");
        let (entry, ops, changed) = match self.reg.undo_plan(None) {
            Ok(v) => v,
            Err(e) => {
                self.show_reg_error(title, e);
                return;
            }
        };
        let Some(entry) = entry else {
            if let Some(bad) = registry::journal_incomplete_entry() {
                self.msg(
                    title,
                    &i18n::format_incomplete_undo(bad.id, &bad.what),
                    MsgKind::Warning,
                    &[(i18n::tr("OK"), "ok")],
                    None,
                    Some("ok"),
                    None,
                );
            } else {
                self.msg(
                    title,
                    i18n::tr("There is no change to undo."),
                    MsgKind::Info,
                    &[(i18n::tr("OK"), "ok")],
                    None,
                    Some("ok"),
                    None,
                );
            }
            return;
        };
        let first_target = entry
            .rows
            .first()
            .map(|r| {
                if r.name.is_empty() {
                    r.path.clone()
                } else {
                    format!("{}\\{}", r.path, r.name)
                }
            })
            .unwrap_or_default();
        let text = i18n::format_undo_question(&entry.what, &first_target, &entry.time);
        let detail = i18n::format_undo_detail(entry.rows.len(), changed.len());
        let red = guards::worst(ops.iter().map(|(p, n, _)| self.reg.guard_value(p, n)));
        let is_red = red.map(Rule::is_red).unwrap_or(false);
        if is_red {
            let r = red.unwrap();
            let (rp, rn) = ops
                .iter()
                .find(|(p, n, _)| self.reg.guard_value(p, n) == Some(r))
                .map(|(p, n, _)| (p.clone(), n.clone()))
                .unwrap_or_else(|| (Vec::new(), String::new()));
            let red_text = i18n::format_undo_protected_suffix(&text);
            if !self.ask_red(title, r, &rn, Some(&rp), None, Some(&red_text), Some(&detail)) {
                return;
            }
        } else if self
            .msg(
                title,
                &text,
                MsgKind::Question,
                &[(i18n::tr("Yes"), "yes"), (i18n::tr("No"), "no")],
                Some(&detail),
                Some("no"),
                None,
            )
            .as_deref()
            != Some("yes")
        {
            return;
        }
        if let Err(e) = self.reg.undo(Some(entry), is_red) {
            self.show_reg_error(title, e);
        }
        self.action_refresh(None);
    }

    fn action_changes_dialog(&mut self) {
        loop {
            let entries = registry::journal_read();
            let wants_undo = {
                let surf_ref = &self.surf;
                let conn_ref = &self.conn;
                let win = self.win;
                let gc = self.gc;
                let depth = self.depth;
                let mut on_expose = || {
                    let _ = surf_ref.present(conn_ref, win, gc, depth);
                    let _ = conn_ref.flush();
                };
                let mut ctx = DialogCtx {
                    conn: &self.conn,
                    screen_num: self.screen_num,
                    parent: self.win,
                    text: &mut self.text,
                    clip: &mut self.clip,
                    cursors: &mut self.cursors,
                    scale: self.scale,
                    pal: &self.pal,
                    pkeys: &self.pkeys,
                    wm_delete: self.wm_delete,
                    wm_protocols: self.wm_protocols,
                    wm_icon: &self.wm_icon,
                    on_parent_expose: &mut on_expose,
                };
                show_changes_dialog(&mut ctx, &entries)
            };
            self.repaint();
            if wants_undo {
                self.action_undo();
                continue;
            }
            break;
        }
    }

    fn action_export_dialog(&mut self, path_override: Option<KeyPath>) {
        let path = path_override.unwrap_or_else(|| self.ui.selected_path.clone());
        let stem = path
            .last()
            .map(|s| s.replace(' ', "_"))
            .unwrap_or_else(|| "registry".into());
        let def_path = stores::home_dir()
            .join(format!("{stem}.reg"))
            .display()
            .to_string();
        let dest = {
            let surf_ref = &self.surf;
            let conn_ref = &self.conn;
            let win = self.win;
            let gc = self.gc;
            let depth = self.depth;
            let mut on_expose = || {
                let _ = surf_ref.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            let mut ctx = DialogCtx {
                conn: &self.conn,
                screen_num: self.screen_num,
                parent: self.win,
                text: &mut self.text,
                clip: &mut self.clip,
                cursors: &mut self.cursors,
                scale: self.scale,
                pal: &self.pal,
                pkeys: &self.pkeys,
                wm_delete: self.wm_delete,
                wm_protocols: self.wm_protocols,
                wm_icon: &self.wm_icon,
                on_parent_expose: &mut on_expose,
            };
            show_prompt_dialog(
                &mut ctx,
                i18n::tr("Export Registry File"),
                i18n::tr("Export to file:"),
                &def_path,
                i18n::tr("Save"),
            )
        };
        self.repaint();
        let Some(dest) = dest else {
            return;
        };
        let text = self.reg.export_text(&path);
        match registry::write_export_file(Path::new(&dest), &text) {
            Ok(()) => {
                self.ui
                    .update_status(&self.reg, Some(format!("Exported to {dest}")));
                self.repaint();
            }
            Err(e) => {
                self.msg(
                    i18n::tr("Export Registry File"),
                    &i18n::format_cannot_export(&dest, &e.to_string()),
                    MsgKind::Error,
                    &[(i18n::tr("OK"), "ok")],
                    None,
                    Some("ok"),
                    None,
                );
            }
        }
    }

    fn action_import_dialog(&mut self) {
        let def_path = stores::home_dir().join("export.reg").display().to_string();
        let src = {
            let surf_ref = &self.surf;
            let conn_ref = &self.conn;
            let win = self.win;
            let gc = self.gc;
            let depth = self.depth;
            let mut on_expose = || {
                let _ = surf_ref.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            let mut ctx = DialogCtx {
                conn: &self.conn,
                screen_num: self.screen_num,
                parent: self.win,
                text: &mut self.text,
                clip: &mut self.clip,
                cursors: &mut self.cursors,
                scale: self.scale,
                pal: &self.pal,
                pkeys: &self.pkeys,
                wm_delete: self.wm_delete,
                wm_protocols: self.wm_protocols,
                wm_icon: &self.wm_icon,
                on_parent_expose: &mut on_expose,
            };
            show_prompt_dialog(
                &mut ctx,
                i18n::tr("Import Registry File"),
                i18n::tr("Import from file:"),
                &def_path,
                i18n::tr("Open"),
            )
        };
        self.repaint();
        let Some(src) = src else {
            return;
        };
        let title_main = i18n::tr(TITLE);
        let ok_lbl = i18n::tr("OK");
        let raw = match registry::read_import_file(Path::new(&src)) {
            Ok(s) => s,
            Err(e) => {
                self.msg(
                    title_main,
                    &i18n::format_cannot_import_err(&src, &e.to_string()),
                    MsgKind::Error,
                    &[(ok_lbl, "ok")],
                    None,
                    Some("ok"),
                    None,
                );
                return;
            }
        };
        let (ops, problems) = match self.reg.import_plan(&raw) {
            Ok(v) => v,
            Err(e) => {
                self.msg(
                    title_main,
                    &i18n::format_cannot_import_err(&src, &e.to_string()),
                    MsgKind::Error,
                    &[(ok_lbl, "ok")],
                    None,
                    Some("ok"),
                    None,
                );
                return;
            }
        };
        if !problems.is_empty() {
            let det = problems.iter().take(12).cloned().collect::<Vec<_>>().join("\n");
            self.msg(
                title_main,
                &i18n::format_import_has_errors(&src),
                MsgKind::Error,
                &[(ok_lbl, "ok")],
                Some(&det),
                Some("ok"),
                None,
            );
            return;
        }
        if ops.is_empty() {
            self.msg(
                title_main,
                &i18n::format_import_nothing_new(&src),
                MsgKind::Info,
                &[(ok_lbl, "ok")],
                None,
                Some("ok"),
                None,
            );
            return;
        }
        if let Some(why) = self.reg.import_blocked_reason(&ops) {
            let why_tr = i18n::tr_dyn_or(&why).into_owned();
            self.msg(
                title_main,
                &i18n::format_import_all_readonly(&src),
                MsgKind::Warning,
                &[(ok_lbl, "ok")],
                Some(&why_tr),
                Some("ok"),
                None,
            );
            return;
        }
        let mut preview_rows = Vec::with_capacity(ops.len());
        for (p, n, v) in &ops {
            let old = self.reg.get(p, n);
            let mut is_protected = false;
            let note = if self.reg.readonly_reason(p).is_some() {
                i18n::tr("read-only").into()
            } else if let Some(r) = self.reg.guard_value(p, n) {
                if r.is_red() {
                    is_protected = true;
                    i18n::tr("PROTECTED (red warning)").into()
                } else {
                    i18n::format_import_preview_note_careful(r.reason)
                }
            } else {
                String::new()
            };
            preview_rows.push(ImportRowPreview {
                path: registry::path_text(p),
                name: n.clone(),
                old: old.as_ref().map(Val::to_text),
                new: v
                    .as_ref()
                    .map(Val::to_text)
                    .unwrap_or_else(|| i18n::tr("(delete)").into()),
                note,
                is_protected,
            });
        }
        let base = Path::new(&src)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&src);
        let confirmed = {
            let surf_ref = &self.surf;
            let conn_ref = &self.conn;
            let win = self.win;
            let gc = self.gc;
            let depth = self.depth;
            let mut on_expose = || {
                let _ = surf_ref.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            let mut ctx = DialogCtx {
                conn: &self.conn,
                screen_num: self.screen_num,
                parent: self.win,
                text: &mut self.text,
                clip: &mut self.clip,
                cursors: &mut self.cursors,
                scale: self.scale,
                pal: &self.pal,
                pkeys: &self.pkeys,
                wm_delete: self.wm_delete,
                wm_protocols: self.wm_protocols,
                wm_icon: &self.wm_icon,
                on_parent_expose: &mut on_expose,
            };
            show_import_preview_dialog(&mut ctx, base, &preview_rows)
        };
        self.repaint();
        if !confirmed {
            return;
        }
        let warns = match self.reg.check(&ops) {
            Ok(w) => w,
            Err(e) => {
                let e_tr = i18n::tr_dyn_or(&e.to_string()).into_owned();
                self.msg(
                    title_main,
                    &i18n::format_import_nothing_written(&src),
                    MsgKind::Error,
                    &[(ok_lbl, "ok")],
                    Some(&e_tr),
                    Some("ok"),
                    None,
                );
                return;
            }
        };
        let red: Vec<&Rule> = warns.iter().copied().filter(|w| w.is_red()).collect();
        if let Some(&first_red) = red.first() {
            let touched: Vec<&KeyPath> = ops
                .iter()
                .filter(|(p, n, _)| self.reg.guard_value(p, n).map(Rule::is_red).unwrap_or(false))
                .map(|(p, _, _)| p)
                .collect();
            let mut common = touched.first().map(|p| (*p).clone()).unwrap_or_default();
            for p in touched.iter().skip(1) {
                let k = common
                    .iter()
                    .zip(p.iter())
                    .take_while(|(a, b)| a == b)
                    .count();
                common.truncate(k);
            }
            let export_p = if common.len() > 3 {
                Some(common.as_slice())
            } else {
                None
            };
            let txt = i18n::format_import_protected_prompt(base, touched.len());
            let extra = warns
                .iter()
                .skip(1)
                .take(2)
                .map(|w| i18n::rule_text_tr(w))
                .collect::<Vec<_>>()
                .join("\n\n");
            if !self.ask_red(
                title_main,
                first_red,
                base,
                export_p,
                Some(base),
                Some(&txt),
                if extra.is_empty() { None } else { Some(&extra) },
            ) {
                return;
            }
        } else if !warns.is_empty() {
            let det = warns
                .iter()
                .take(3)
                .map(|w| i18n::rule_text_tr(w))
                .collect::<Vec<_>>()
                .join("\n\n");
            if self
                .msg(
                    title_main,
                    i18n::tr("The file changes careful keys: are you sure?"),
                    MsgKind::Warning,
                    &[(i18n::tr("Yes"), "yes"), (i18n::tr("No"), "no")],
                    Some(&det),
                    Some("no"),
                    None,
                )
                .as_deref()
                != Some("yes")
            {
                return;
            }
        }
        match self.reg.apply(&ops, &format!("Import {base}"), true, !red.is_empty()) {
            Ok(_) => {
                self.action_refresh(None);
                self.msg(
                    title_main,
                    &i18n::format_import_success(&src),
                    MsgKind::Info,
                    &[(ok_lbl, "ok")],
                    None,
                    Some("ok"),
                    None,
                );
            }
            Err(e) => {
                self.show_reg_error(title_main, e);
                self.action_refresh(None);
            }
        }
    }

    fn action_add_favorite(&mut self) {
        if self.ui.selected_path.is_empty() {
            return;
        }
        let default_name = self.ui.selected_path.last().cloned().unwrap_or_default();
        let chosen = {
            let surf_ref = &self.surf;
            let conn_ref = &self.conn;
            let win = self.win;
            let gc = self.gc;
            let depth = self.depth;
            let mut on_expose = || {
                let _ = surf_ref.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            let mut ctx = DialogCtx {
                conn: &self.conn,
                screen_num: self.screen_num,
                parent: self.win,
                text: &mut self.text,
                clip: &mut self.clip,
                cursors: &mut self.cursors,
                scale: self.scale,
                pal: &self.pal,
                pkeys: &self.pkeys,
                wm_delete: self.wm_delete,
                wm_protocols: self.wm_protocols,
                wm_icon: &self.wm_icon,
                on_parent_expose: &mut on_expose,
            };
            show_prompt_dialog(
                &mut ctx,
                i18n::tr("Add to Favorites"),
                i18n::tr("Favorite name:"),
                &default_name,
                i18n::tr("OK"),
            )
        };
        self.repaint();
        if let Some(name) = chosen {
            self.ui
                .favorites
                .insert(name, registry::computer_path_text(&self.ui.selected_path));
            self.save_state();
        }
    }

    fn action_remove_favorites(&mut self) {
        if self.ui.favorites.is_empty() {
            return;
        }
        let mut names: Vec<String> = self.ui.favorites.keys().cloned().collect();
        names.sort_by_key(|a| a.to_lowercase());
        let chosen = {
            let surf_ref = &self.surf;
            let conn_ref = &self.conn;
            let win = self.win;
            let gc = self.gc;
            let depth = self.depth;
            let mut on_expose = || {
                let _ = surf_ref.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            let mut ctx = DialogCtx {
                conn: &self.conn,
                screen_num: self.screen_num,
                parent: self.win,
                text: &mut self.text,
                clip: &mut self.clip,
                cursors: &mut self.cursors,
                scale: self.scale,
                pal: &self.pal,
                pkeys: &self.pkeys,
                wm_delete: self.wm_delete,
                wm_protocols: self.wm_protocols,
                wm_icon: &self.wm_icon,
                on_parent_expose: &mut on_expose,
            };
            show_remove_favorites_dialog(&mut ctx, &names)
        };
        self.repaint();
        if let Some(rm) = chosen {
            for n in rm {
                self.ui.favorites.remove(&n);
            }
            self.save_state();
        }
    }

    fn action_about(&mut self) {
        let surf_ref = &self.surf;
        let conn_ref = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let mut on_expose = || {
            let _ = surf_ref.present(conn_ref, win, gc, depth);
            let _ = conn_ref.flush();
        };
        let ro_footer = self
            .reg
            .readonly
            .as_deref()
            .map(|s| i18n::tr_dyn_or(s).into_owned());
        let footer = ro_footer
            .as_deref()
            .unwrap_or_else(|| i18n::tr("NFUA OS Desktop Shell"));
        common_dialogs::show_about_dialog(
            &self.conn,
            self.screen_num,
            self.win,
            &mut self.text,
            self.scale,
            self.pal.light,
            &AboutInfo {
                app_name: i18n::tr(TITLE),
                version: "1.0.0",
                summary: i18n::tr("Browse and edit desktop settings stores in a unified key and value tree."),
                bullets: &[
                    i18n::tr("Edit NFUA OS settings files, dconf user keys, and live app options under HKEY_CURRENT_USER."),
                    i18n::tr("View package defaults under HKEY_LOCAL_MACHINE (read-only)."),
                    i18n::tr("Import and export .reg files, save Favorites, and search keys, values, or data."),
                    i18n::tr("Saves changes to an undo journal first (Edit > Changes) and warns before modifying protected keys."),
                ],
                shortcuts: &[
                    ("Ctrl+F", i18n::tr("Find keys, values, or data")),
                    ("F3", i18n::tr("Find next match")),
                    ("F2", i18n::tr("Rename selected key or value")),
                    ("Del", i18n::tr("Delete selected key or value")),
                    ("Ctrl+Z", i18n::tr("Undo last change")),
                    ("F5", i18n::tr("Refresh tree and values")),
                ],
                footer,
            },
            &mut on_expose,
        );
        self.repaint();
    }

    // ------------------------------------------------------------ Menubar & Context Menus

    fn build_new_submenu(&self) -> MenuItem {
        let path = &self.ui.selected_path;
        let ro = path.is_empty() || self.reg.readonly_reason(path).is_some();
        let can_new_key = !ro;
        let mut items = vec![
            MenuItem::action("new_key", i18n::tr("Key")).with_enabled(can_new_key),
            MenuItem::Separator,
        ];
        for spec in NEW_KINDS {
            items.push(
                MenuItem::action(format!("new_{}", spec.kind), i18n::tr(spec.label))
                    .with_enabled(!ro && spec.sig.is_some()),
            );
        }
        MenuItem::submenu(i18n::tr("New"), items)
    }

    fn build_menubar_items(&self, idx: usize) -> Vec<MenuItem> {
        let path = &self.ui.selected_path;
        let ro = path.is_empty() || self.reg.readonly_reason(path).is_some();
        let names = self.ui.selected_value_names();
        let on_vals = self.ui.focus == PaneFocus::Values;

        match idx {
            0 => vec![
                MenuItem::action("import", i18n::tr("Import...")),
                MenuItem::action("export", i18n::tr("Export...")),
                MenuItem::Separator,
                MenuItem::action("loadhive", i18n::tr("Load Hive...")).with_enabled(false),
                MenuItem::action("unloadhive", i18n::tr("Unload Hive...")).with_enabled(false),
                MenuItem::Separator,
                MenuItem::action("connect", i18n::tr("Connect Network Registry...")).with_enabled(false),
                MenuItem::action("disconnect", i18n::tr("Disconnect Network Registry...")).with_enabled(false),
                MenuItem::Separator,
                MenuItem::action("print", i18n::tr("Print..."))
                    .with_shortcut("Ctrl+P")
                    .with_enabled(false),
                MenuItem::Separator,
                MenuItem::action("exit", i18n::tr("Exit")),
            ],
            1 => vec![
                MenuItem::action("modify", i18n::tr("Modify..."))
                    .with_enabled(on_vals && names.len() == 1 && !ro),
                MenuItem::action("modifybin", i18n::tr("Modify Binary Data...")).with_enabled(false),
                MenuItem::Separator,
                self.build_new_submenu(),
                MenuItem::Separator,
                MenuItem::action("permissions", i18n::tr("Permissions...")).with_enabled(false),
                MenuItem::Separator,
                MenuItem::action("delete", i18n::tr("Delete"))
                    .with_shortcut("Del")
                    .with_enabled(!ro && ((on_vals && !names.is_empty()) || (!on_vals && path.len() > 3))),
                MenuItem::action("rename", i18n::tr("Rename"))
                    .with_shortcut("F2")
                    .with_enabled(!ro && ((on_vals && names.len() == 1) || (!on_vals && path.len() > 3))),
                MenuItem::Separator,
                MenuItem::action("copyname", i18n::tr("Copy Key Name")),
                MenuItem::Separator,
                MenuItem::action("find", i18n::tr("Find...")).with_shortcut("Ctrl+F"),
                MenuItem::action("findnext", i18n::tr("Find Next")).with_shortcut("F3"),
                MenuItem::Separator,
                MenuItem::action("undo", i18n::tr("Undo Last Change"))
                    .with_shortcut("Ctrl+Z")
                    .with_enabled(
                        self.reg.readonly.is_none() && registry::journal_last_undoable().is_some(),
                    ),
                MenuItem::action("changes", i18n::tr("Changes...")),
            ],
            2 => vec![
                MenuItem::action("toggle_status", i18n::tr("Status Bar")).with_mark(
                    if self.ui.show_status_bar {
                        MenuMark::Check
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::action("split", i18n::tr("Split")),
                MenuItem::Separator,
                MenuItem::action("toggle_address", i18n::tr("Address Bar")).with_mark(
                    if self.ui.show_address_bar {
                        MenuMark::Check
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::Separator,
                MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
            ],
            3 => {
                let mut items = vec![
                    MenuItem::action("add_fav", i18n::tr("Add to Favorites..."))
                        .with_enabled(!self.ui.selected_path.is_empty()),
                    MenuItem::action("remove_fav", i18n::tr("Remove Favorite..."))
                        .with_enabled(!self.ui.favorites.is_empty()),
                ];
                if !self.ui.favorites.is_empty() {
                    items.push(MenuItem::Separator);
                    let mut names: Vec<String> = self.ui.favorites.keys().cloned().collect();
                    names.sort_by_key(|a| a.to_lowercase());
                    for n in names {
                        items.push(MenuItem::action(format!("fav:{n}"), n));
                    }
                }
                items
            }
            4 => vec![
                MenuItem::action("helptopics", i18n::tr("Help Topics")).with_enabled(false),
                MenuItem::Separator,
                MenuItem::action("about", i18n::tr("About Registry Editor")),
            ],
            _ => Vec::new(),
        }
    }

    fn open_menubar(&mut self, start_idx: usize) {
        let mut idx = start_idx;
        let (ox, oy) = self.window_root_origin();
        let mb_root_rects: Vec<(i32, i32, i32, i32)> = self
            .layout
            .menu_item_rects
            .iter()
            .map(|&(x, y, w, h)| (ox + x, oy + y, w, h))
            .collect();

        loop {
            self.ui.active_menu = Some(idx);
            self.repaint();
            let items = self.build_menubar_items(idx);
            let anchor = mb_root_rects[idx];
            let surf_ref = &self.surf;
            let conn_ref = &self.conn;
            let win = self.win;
            let gc = self.gc;
            let depth = self.depth;
            let mut on_expose = || {
                let _ = surf_ref.present(conn_ref, win, gc, depth);
                let _ = conn_ref.flush();
            };
            let outcome = show_menubar_menu_with_expose(
                &self.conn,
                self.screen_num,
                &mut self.text,
                &mut self.icons_loader,
                &items,
                anchor.0,
                anchor.1 + anchor.3,
                self.scale,
                None,
                Some(self.pal.light),
                Some(&mut on_expose),
                &mb_root_rects,
                idx,
            );
            match outcome {
                MenuOutcome::SwitchMenu(next) if next < MENUBAR_ITEMS.len() => {
                    idx = next;
                    continue;
                }
                MenuOutcome::Picked(id) => {
                    self.ui.active_menu = None;
                    self.repaint();
                    self.dispatch_menu_action(&id);
                    break;
                }
                _ => {
                    self.ui.active_menu = None;
                    self.repaint();
                    break;
                }
            }
        }
    }

    fn open_tree_context_menu(&mut self, root_x: i32, root_y: i32) {
        let is_exp = self.ui.expanded.contains(&self.ui.selected_path);
        let path = &self.ui.selected_path;
        let ro = path.is_empty() || self.reg.readonly_reason(path).is_some();
        let items = vec![
            MenuItem::action(
                if is_exp { "collapse" } else { "expand" },
                if is_exp { i18n::tr("Collapse") } else { i18n::tr("Expand") },
            ),
            self.build_new_submenu(),
            MenuItem::Separator,
            MenuItem::action("find", i18n::tr("Find...")).with_shortcut("Ctrl+F"),
            MenuItem::Separator,
            MenuItem::action("delete", i18n::tr("Delete"))
                .with_shortcut("Del")
                .with_enabled(!ro && path.len() > 3),
            MenuItem::action("rename", i18n::tr("Rename"))
                .with_shortcut("F2")
                .with_enabled(!ro && path.len() > 3),
            MenuItem::Separator,
            MenuItem::action("export", i18n::tr("Export")),
            MenuItem::action("permissions", i18n::tr("Permissions...")).with_enabled(false),
            MenuItem::Separator,
            MenuItem::action("copyname", i18n::tr("Copy Key Name")),
        ];
        let surf_ref = &self.surf;
        let conn_ref = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let mut on_expose = || {
            let _ = surf_ref.present(conn_ref, win, gc, depth);
            let _ = conn_ref.flush();
        };
        let picked = show_context_menu_with_expose(
            &self.conn,
            self.screen_num,
            &mut self.text,
            &mut self.icons_loader,
            &items,
            root_x,
            root_y,
            self.scale,
            None,
            Some(self.pal.light),
            Some(&mut on_expose),
        );
        self.repaint();
        if let Some(id) = picked {
            self.dispatch_menu_action(&id);
        }
    }

    fn open_vals_context_menu(&mut self, root_x: i32, root_y: i32, on_item: bool) {
        let path = &self.ui.selected_path;
        let ro = path.is_empty() || self.reg.readonly_reason(path).is_some();
        let names = self.ui.selected_value_names();
        let items = if on_item {
            vec![
                MenuItem::action("modify", i18n::tr("Modify..."))
                    .with_enabled(names.len() == 1 && !ro),
                MenuItem::action("modifybin", i18n::tr("Modify Binary Data...")).with_enabled(false),
                MenuItem::Separator,
                MenuItem::action("delete", i18n::tr("Delete"))
                    .with_shortcut("Del")
                    .with_enabled(!ro && !names.is_empty()),
                MenuItem::action("rename", i18n::tr("Rename"))
                    .with_shortcut("F2")
                    .with_enabled(!ro && names.len() == 1),
            ]
        } else {
            vec![self.build_new_submenu()]
        };
        let surf_ref = &self.surf;
        let conn_ref = &self.conn;
        let win = self.win;
        let gc = self.gc;
        let depth = self.depth;
        let mut on_expose = || {
            let _ = surf_ref.present(conn_ref, win, gc, depth);
            let _ = conn_ref.flush();
        };
        let picked = show_context_menu_with_expose(
            &self.conn,
            self.screen_num,
            &mut self.text,
            &mut self.icons_loader,
            &items,
            root_x,
            root_y,
            self.scale,
            None,
            Some(self.pal.light),
            Some(&mut on_expose),
        );
        self.repaint();
        if let Some(id) = picked {
            self.dispatch_menu_action(&id);
        }
    }

    fn dispatch_menu_action(&mut self, id: &str) {
        if let Some(fav_name) = id.strip_prefix("fav:") {
            if let Some(target) = self.ui.favorites.get(fav_name).cloned() {
                self.ui
                    .go(&mut self.reg, &registry::parse_path(&target), false, None);
                self.repaint();
            }
            return;
        }
        match id {
            "import" => self.action_import_dialog(),
            "export" => self.action_export_dialog(None),
            "exit" => self.running = false,
            "modify" => {
                let name = self
                    .ui
                    .active_val
                    .and_then(|idx| self.ui.value_rows.get(idx).and_then(|r| r.name.clone()));
                self.action_modify(name.as_deref());
            }
            "new_key" => self.action_new_key(),
            "new_string" => self.action_new_value("s"),
            "new_dword" => self.action_new_value("i"),
            "new_qword" => self.action_new_value("x"),
            "new_multi" => self.action_new_value("as"),
            "new_bool" => self.action_new_value("b"),
            "delete" => self.action_delete(),
            "rename" => self.action_start_rename(),
            "copyname" => self.action_copy_key_name(),
            "find" => self.action_find_dialog(),
            "findnext" => self.action_find_next(),
            "undo" => self.action_undo(),
            "changes" => self.action_changes_dialog(),
            "toggle_status" => {
                self.ui.show_status_bar = !self.ui.show_status_bar;
                self.save_state();
                self.repaint();
            }
            "toggle_address" => {
                self.ui.show_address_bar = !self.ui.show_address_bar;
                self.save_state();
                self.repaint();
            }
            "split" => {
                self.ui.focus = PaneFocus::Tree;
                self.repaint();
            }
            "refresh" => self.action_refresh(None),
            "add_fav" => self.action_add_favorite(),
            "remove_fav" => self.action_remove_favorites(),
            "about" => self.action_about(),
            "expand" => {
                let p = self.ui.selected_path.clone();
                self.ui.expanded.insert(p);
                self.ui.rebuild_tree(&mut self.reg);
                self.repaint();
            }
            "collapse" => {
                let p = self.ui.selected_path.clone();
                self.ui.collapse(&mut self.reg, &p);
                self.repaint();
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ Event handling

    fn handle_button_press(&mut self, x: i32, y: i32, detail: u8, state: KeyButMask) {
        // Mouse wheel: one row per event (never coalesced)
        if WheelCoalescer::dir_from_button(detail).is_some() {
            let step = self.layout.row_h;
            if pt_in(self.layout.tree_rect, x, y) {
                let max_s = (self.layout.tree_content_h(self.ui.tree_rows.len())
                    - self.layout.tree_viewport_h())
                .max(0);
                if detail == 4 {
                    self.ui.tree_scroll_y = (self.ui.tree_scroll_y - step).max(0);
                } else if detail == 5 {
                    self.ui.tree_scroll_y = (self.ui.tree_scroll_y + step).min(max_s);
                }
                self.repaint();
            } else if pt_in(self.layout.vals_rect, x, y) {
                let max_s = (self.layout.vals_content_h(self.ui.value_rows.len())
                    - self.layout.vals_viewport_h())
                .max(0);
                if detail == 4 {
                    self.ui.vals_scroll_y = (self.ui.vals_scroll_y - step).max(0);
                } else if detail == 5 {
                    self.ui.vals_scroll_y = (self.ui.vals_scroll_y + step).min(max_s);
                }
                self.repaint();
            }
            // The rows moved under a still pointer: hover follows the row now under it.
            let (_, tree_h, vals_h) = self.layout.hover_at(&self.ui, x, y);
            if (tree_h, vals_h) != (self.ui.tree_hover, self.ui.vals_hover) {
                self.ui.tree_hover = tree_h;
                self.ui.vals_hover = vals_h;
                self.repaint();
            }
            return;
        }

        // Cancel inline rename on click elsewhere
        if self.ui.inline_rename.is_some() {
            self.commit_inline_rename();
        }

        // Menubar click
        if detail == 1 {
            if let Some(idx) = self
                .layout
                .menu_item_rects
                .iter()
                .position(|&r| pt_in(r, x, y))
            {
                self.open_menubar(idx);
                return;
            }
        }

        // Address bar click
        if let Some(ar) = self.layout.address_rect {
            if pt_in(ar, x, y) && detail == 1 {
                self.ui.focus = PaneFocus::Address;
                self.ui.address_input.select_all();
                self.repaint();
                return;
            }
        }

        // Splitter drag
        if detail == 1 && pt_in(self.layout.splitter_rect, x, y) {
            self.ui.drag = DragMode::Splitter;
            return;
        }

        // Value header column divider drags
        let (vx, vy, _vw, _vh) = self.layout.vals_rect;
        let px1 = self.scale.round().max(1.0) as i32;
        let c1_x = vx + px1 + self.layout.col0_w;
        let c2_x = c1_x + self.layout.col1_w;
        let hit_tol = (4.0 * self.scale).round() as i32;
        if detail == 1 && y >= vy && y <= vy + self.layout.vals_header_h {
            if (x - c1_x).abs() <= hit_tol {
                self.ui.drag = DragMode::Col0;
                return;
            }
            if (x - c2_x).abs() <= hit_tol {
                self.ui.drag = DragMode::Col1;
                return;
            }
        }

        // Tree pane interaction
        if pt_in(self.layout.tree_rect, x, y) {
            self.ui.focus = PaneFocus::Tree;
            // Scrollbar check
            if detail == 1 {
                if let Some((track, thumb)) = self.layout.scrollbar_rects(
                    self.layout.tree_rect,
                    0,
                    self.layout.tree_content_h(self.ui.tree_rows.len()),
                    self.ui.tree_scroll_y,
                ) {
                    if pt_in(track, x, y) {
                        if pt_in(thumb, x, y) {
                            self.ui.drag = DragMode::TreeScroll {
                                grab_offset: y - thumb.1,
                            };
                        } else {
                            let max_s = (self.layout.tree_content_h(self.ui.tree_rows.len())
                                - self.layout.tree_viewport_h())
                            .max(1);
                            let ratio = ((y - track.1 - thumb.3 / 2) as f64
                                / (track.3 - thumb.3).max(1) as f64)
                                .clamp(0.0, 1.0);
                            self.ui.tree_scroll_y = (ratio * max_s as f64).round() as i32;
                            self.repaint();
                        }
                        return;
                    }
                }
            }

            let rel_y = y - (self.layout.tree_rect.1 + px1) + self.ui.tree_scroll_y;
            let row_idx = (rel_y / self.layout.row_h) as usize;
            if row_idx < self.ui.tree_rows.len() {
                let row = self.ui.tree_rows[row_idx].clone();
                let indent_x = self.layout.tree_rect.0
                    + px1
                    + (2.0 * self.scale).round() as i32
                    + (row.depth as i32) * self.layout.indent;
                let on_chevron =
                    row.has_children && x >= indent_x - (2.0 * self.scale) as i32 && x < indent_x + self.layout.indent;

                if detail == 1 && on_chevron {
                    if row.is_expanded {
                        self.ui.collapse(&mut self.reg, &row.path);
                    } else {
                        self.ui.expanded.insert(row.path.clone());
                        self.ui.rebuild_tree(&mut self.reg);
                    }
                    self.repaint();
                    return;
                }

                let is_dbl = detail == 1
                    && self.last_click_pane == PaneFocus::Tree
                    && self.last_click_time.elapsed() < Duration::from_millis(400)
                    && (x - self.last_click_pos.0).abs() <= 6
                    && (y - self.last_click_pos.1).abs() <= 6;
                self.last_click_time = Instant::now();
                self.last_click_pos = (x, y);
                self.last_click_pane = PaneFocus::Tree;

                let changed_key = self.ui.selected_path != row.path;
                if changed_key {
                    self.ui.selected_path = row.path.clone();
                    self.ui.fill_values(&mut self.reg, None);
                }
                if is_dbl && row.has_children {
                    if row.is_expanded {
                        self.ui.collapse(&mut self.reg, &row.path);
                    } else {
                        self.ui.expanded.insert(row.path.clone());
                        self.ui.rebuild_tree(&mut self.reg);
                    }
                }
                self.repaint();

                if detail == 3 {
                    let (ox, oy) = self.window_root_origin();
                    self.open_tree_context_menu(ox + x, oy + y);
                }
            }
            return;
        }

        // Value list pane interaction
        if pt_in(self.layout.vals_rect, x, y) {
            self.ui.focus = PaneFocus::Values;
            if detail == 1 {
                if let Some((track, thumb)) = self.layout.scrollbar_rects(
                    self.layout.vals_rect,
                    self.layout.vals_header_h,
                    self.layout.vals_content_h(self.ui.value_rows.len()),
                    self.ui.vals_scroll_y,
                ) {
                    if pt_in(track, x, y) {
                        if pt_in(thumb, x, y) {
                            self.ui.drag = DragMode::ValsScroll {
                                grab_offset: y - thumb.1,
                            };
                        } else {
                            let max_s = (self.layout.vals_content_h(self.ui.value_rows.len())
                                - self.layout.vals_viewport_h())
                            .max(1);
                            let ratio = ((y - track.1 - thumb.3 / 2) as f64
                                / (track.3 - thumb.3).max(1) as f64)
                                .clamp(0.0, 1.0);
                            self.ui.vals_scroll_y = (ratio * max_s as f64).round() as i32;
                            self.repaint();
                        }
                        return;
                    }
                }
            }

            let body_top = self.layout.vals_rect.1 + px1 + self.layout.vals_header_h;
            if y < body_top {
                return;
            }
            let rel_y = y - body_top + self.ui.vals_scroll_y;
            let row_idx = (rel_y / self.layout.row_h) as usize;
            let on_item = row_idx < self.ui.value_rows.len();

            if on_item {
                let is_dbl = detail == 1
                    && self.last_click_pane == PaneFocus::Values
                    && self.last_click_time.elapsed() < Duration::from_millis(400)
                    && (x - self.last_click_pos.0).abs() <= 6
                    && (y - self.last_click_pos.1).abs() <= 6;
                self.last_click_time = Instant::now();
                self.last_click_pos = (x, y);
                self.last_click_pane = PaneFocus::Values;

                if state.contains(KeyButMask::CONTROL) && detail == 1 {
                    if !self.ui.selected_vals.remove(&row_idx) {
                        self.ui.selected_vals.insert(row_idx);
                    }
                    self.ui.active_val = Some(row_idx);
                } else if state.contains(KeyButMask::SHIFT) && detail == 1 {
                    let anchor = self.ui.active_val.unwrap_or(row_idx);
                    let (a, b) = if anchor <= row_idx {
                        (anchor, row_idx)
                    } else {
                        (row_idx, anchor)
                    };
                    self.ui.selected_vals.clear();
                    for i in a..=b {
                        self.ui.selected_vals.insert(i);
                    }
                } else if detail == 1 || !self.ui.selected_vals.contains(&row_idx) {
                    self.ui.selected_vals.clear();
                    self.ui.selected_vals.insert(row_idx);
                    self.ui.active_val = Some(row_idx);
                }
                self.repaint();

                if is_dbl {
                    let name = self.ui.value_rows[row_idx].name.clone();
                    self.action_modify(name.as_deref());
                } else if detail == 3 {
                    let (ox, oy) = self.window_root_origin();
                    self.open_vals_context_menu(ox + x, oy + y, true);
                }
            } else {
                self.ui.selected_vals.clear();
                self.ui.active_val = None;
                self.repaint();
                if detail == 3 {
                    let (ox, oy) = self.window_root_origin();
                    self.open_vals_context_menu(ox + x, oy + y, false);
                }
            }
        }
    }

    fn handle_motion(&mut self, x: i32, y: i32) {
        match self.ui.drag {
            DragMode::Splitter => {
                let logical = ((x - self.layout.tree_rect.0) as f32 / self.scale).round() as i32;
                let max_l = ((self.width as f32 / self.scale).round() as i32 - 160).max(120);
                self.ui.splitter_logical = logical.clamp(100, max_l);
                self.repaint();
                return;
            }
            DragMode::Col0 => {
                let px1 = self.scale.round().max(1.0) as i32;
                let w = ((x - self.layout.vals_rect.0 - px1) as f32 / self.scale).round() as i32;
                self.ui.col_widths_logical[0] = w.clamp(60, 600);
                self.repaint();
                return;
            }
            DragMode::Col1 => {
                let px1 = self.scale.round().max(1.0) as i32;
                let c1 = self.layout.vals_rect.0 + px1 + self.layout.col0_w;
                let w = ((x - c1) as f32 / self.scale).round() as i32;
                self.ui.col_widths_logical[1] = w.clamp(50, 400);
                self.repaint();
                return;
            }
            DragMode::TreeScroll { grab_offset } => {
                if let Some((track, thumb)) = self.layout.scrollbar_rects(
                    self.layout.tree_rect,
                    0,
                    self.layout.tree_content_h(self.ui.tree_rows.len()),
                    self.ui.tree_scroll_y,
                ) {
                    let max_s = (self.layout.tree_content_h(self.ui.tree_rows.len())
                        - self.layout.tree_viewport_h())
                    .max(1);
                    let ratio = ((y - grab_offset - track.1) as f64
                        / (track.3 - thumb.3).max(1) as f64)
                        .clamp(0.0, 1.0);
                    self.ui.tree_scroll_y = (ratio * max_s as f64).round() as i32;
                    self.repaint();
                }
                return;
            }
            DragMode::ValsScroll { grab_offset } => {
                if let Some((track, thumb)) = self.layout.scrollbar_rects(
                    self.layout.vals_rect,
                    self.layout.vals_header_h,
                    self.layout.vals_content_h(self.ui.value_rows.len()),
                    self.ui.vals_scroll_y,
                ) {
                    let max_s = (self.layout.vals_content_h(self.ui.value_rows.len())
                        - self.layout.vals_viewport_h())
                    .max(1);
                    let ratio = ((y - grab_offset - track.1) as f64
                        / (track.3 - thumb.3).max(1) as f64)
                        .clamp(0.0, 1.0);
                    self.ui.vals_scroll_y = (ratio * max_s as f64).round() as i32;
                    self.repaint();
                }
                return;
            }
            DragMode::None => {}
        }

        // Update themed HiDPI cursor
        let px1 = self.scale.round().max(1.0) as i32;
        let (vx, vy, _, _) = self.layout.vals_rect;
        let c1_x = vx + px1 + self.layout.col0_w;
        let c2_x = c1_x + self.layout.col1_w;
        let tol = (4.0 * self.scale).round() as i32;
        let on_col_div = y >= vy
            && y <= vy + self.layout.vals_header_h
            && ((x - c1_x).abs() <= tol || (x - c2_x).abs() <= tol);
        if pt_in(self.layout.splitter_rect, x, y) || on_col_div {
            self.cursors.set(&self.conn, self.win, CursorKind::ResizeEW);
        } else if self.layout.address_rect.map(|r| pt_in(r, x, y)).unwrap_or(false) {
            self.cursors.set(&self.conn, self.win, CursorKind::Text);
        } else {
            self.cursors.set(&self.conn, self.win, CursorKind::Arrow);
        }

        // Hover updates
        let (next_menu, next_tree, next_vals) = self.layout.hover_at(&self.ui, x, y);
        if next_menu != self.ui.hovered_menu
            || next_tree != self.ui.tree_hover
            || next_vals != self.ui.vals_hover
        {
            self.ui.hovered_menu = next_menu;
            self.ui.tree_hover = next_tree;
            self.ui.vals_hover = next_vals;
            self.repaint();
        }
    }

    fn handle_key_press(&mut self, detail: u8, state: KeyButMask) {
        let ctrl = state.contains(KeyButMask::CONTROL);
        let shift = state.contains(KeyButMask::SHIFT);
        let ks = self.pkeys.shifted_keysym(detail, shift);
        let base_ks = self.pkeys.group0_keysym(detail);

        // 1. Inline rename active
        if self.ui.inline_rename.is_some() {
            if ks == XK_ESCAPE {
                self.ui.inline_rename = None;
                self.repaint();
                return;
            }
            if ks == XK_RETURN {
                self.commit_inline_rename();
                return;
            }
            if let Some(ref mut ren) = self.ui.inline_rename {
                let input = match ren {
                    InlineRename::Key { input, .. } | InlineRename::Value { input, .. } => input,
                };
                if handle_text_input_key(
                    input,
                    detail,
                    state,
                    &self.pkeys,
                    &mut self.clip,
                    &self.conn,
                    self.win,
                ) {
                    self.repaint();
                }
            }
            return;
        }

        // Menubar access keys: Alt+F/E/V/A/H, F10 opens File.
        if !ctrl && is_alt_chord(state) {
            if let Some(idx) = ui::menubar_mnemonic(base_ks) {
                self.open_menubar(idx);
            }
            return;
        }
        if !ctrl && ks == XK_F10 {
            self.open_menubar(0);
            return;
        }

        // 2. Address bar active
        if self.ui.focus == PaneFocus::Address {
            if ks == XK_ESCAPE {
                self.ui
                    .address_input
                    .set_text(registry::computer_path_text(&self.ui.selected_path));
                self.ui.focus = PaneFocus::Tree;
                self.repaint();
                return;
            }
            if ks == XK_RETURN {
                let typed = self.ui.address_input.text.clone();
                self.ui.go(&mut self.reg, &registry::parse_path(&typed), false, None);
                self.ui.focus = PaneFocus::Tree;
                if let Some(idx) = self.ui.selected_tree_idx() {
                    let vh = self.layout.tree_viewport_h();
                    let rh = self.layout.row_h;
                    self.ui.ensure_tree_visible(idx, vh, rh);
                }
                self.repaint();
                return;
            }
            if handle_text_input_key(
                &mut self.ui.address_input,
                detail,
                state,
                &self.pkeys,
                &mut self.clip,
                &self.conn,
                self.win,
            ) {
                self.repaint();
            }
            return;
        }

        // 3. Global shortcuts
        if ctrl {
            match base_ks {
                0x66 | 0x46 => {
                    self.action_find_dialog();
                    return;
                }
                0x7a | 0x5a => {
                    self.action_undo();
                    return;
                }
                0x63 | 0x43 => {
                    self.action_copy_key_name();
                    return;
                }
                0x6c | 0x4c => {
                    if self.ui.show_address_bar {
                        self.ui.focus = PaneFocus::Address;
                        self.ui.address_input.select_all();
                        self.repaint();
                    }
                    return;
                }
                0x71 | 0x51 => {
                    self.running = false;
                    return;
                }
                _ => {}
            }
        }
        match ks {
            XK_F2 => {
                self.action_start_rename();
                return;
            }
            XK_F3 => {
                self.action_find_next();
                return;
            }
            XK_F5 => {
                self.action_refresh(None);
                return;
            }
            XK_DELETE => {
                self.action_delete();
                return;
            }
            XK_TAB => {
                self.ui.focus = match self.ui.focus {
                    PaneFocus::Tree => PaneFocus::Values,
                    _ => PaneFocus::Tree,
                };
                if self.ui.focus == PaneFocus::Values
                    && self.ui.active_val.is_none()
                    && !self.ui.value_rows.is_empty()
                {
                    self.ui.selected_vals.insert(0);
                    self.ui.active_val = Some(0);
                }
                self.repaint();
                return;
            }
            _ => {}
        }

        // 4. Pane navigation
        match self.ui.focus {
            PaneFocus::Tree => {
                let Some(cur_idx) = self.ui.selected_tree_idx() else {
                    return;
                };
                let page = (self.layout.tree_viewport_h() / self.layout.row_h).max(1) as usize;
                let next_idx = match ks {
                    XK_UP => Some(cur_idx.saturating_sub(1)),
                    XK_DOWN => Some((cur_idx + 1).min(self.ui.tree_rows.len().saturating_sub(1))),
                    XK_HOME => Some(0),
                    XK_END => Some(self.ui.tree_rows.len().saturating_sub(1)),
                    XK_PAGE_UP => Some(cur_idx.saturating_sub(page)),
                    XK_PAGE_DOWN => {
                        Some((cur_idx + page).min(self.ui.tree_rows.len().saturating_sub(1)))
                    }
                    XK_RIGHT => {
                        let row = self.ui.tree_rows[cur_idx].clone();
                        if row.has_children && !row.is_expanded {
                            self.ui.expanded.insert(row.path);
                            self.ui.rebuild_tree(&mut self.reg);
                            self.repaint();
                            return;
                        } else if cur_idx + 1 < self.ui.tree_rows.len()
                            && self.ui.tree_rows[cur_idx + 1].depth > row.depth
                        {
                            Some(cur_idx + 1)
                        } else {
                            None
                        }
                    }
                    XK_LEFT => {
                        let row = self.ui.tree_rows[cur_idx].clone();
                        if row.has_children && row.is_expanded && !row.path.is_empty() {
                            self.ui.collapse(&mut self.reg, &row.path);
                            self.repaint();
                            return;
                        } else if !row.path.is_empty() {
                            let parent = row.path[..row.path.len() - 1].to_vec();
                            self.ui.tree_rows.iter().position(|r| r.path == parent)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(ni) = next_idx {
                    if ni != cur_idx && ni < self.ui.tree_rows.len() {
                        self.ui.selected_path = self.ui.tree_rows[ni].path.clone();
                        self.ui.fill_values(&mut self.reg, None);
                        let vh = self.layout.tree_viewport_h();
                        let rh = self.layout.row_h;
                        self.ui.ensure_tree_visible(ni, vh, rh);
                        self.repaint();
                    }
                }
            }
            PaneFocus::Values => {
                if self.ui.value_rows.is_empty() {
                    return;
                }
                if ks == XK_RETURN {
                    if let Some(idx) = self.ui.active_val {
                        let name = self.ui.value_rows[idx].name.clone();
                        self.action_modify(name.as_deref());
                    }
                    return;
                }
                let cur = self.ui.active_val.unwrap_or(0);
                let page = (self.layout.vals_viewport_h() / self.layout.row_h).max(1) as usize;
                let last = self.ui.value_rows.len() - 1;
                let next = match ks {
                    XK_UP => Some(cur.saturating_sub(1)),
                    XK_DOWN => Some((cur + 1).min(last)),
                    XK_HOME => Some(0),
                    XK_END => Some(last),
                    XK_PAGE_UP => Some(cur.saturating_sub(page)),
                    XK_PAGE_DOWN => Some((cur + page).min(last)),
                    _ => None,
                };
                if let Some(ni) = next {
                    self.ui.selected_vals.clear();
                    self.ui.selected_vals.insert(ni);
                    self.ui.active_val = Some(ni);
                    let vh = self.layout.vals_viewport_h();
                    let rh = self.layout.row_h;
                    self.ui.ensure_val_visible(ni, vh, rh);
                    self.repaint();
                }
            }
            PaneFocus::Address => {}
        }
    }

    fn run(mut self, mut ipc_server: Option<LineServer>) {
        let kt = key_table();
        let mut last_theme_check = Instant::now();
        // First round: answer anything that queued up while the window was starting.
        let mut ipc_ready = true;
        // An event x11rb had already buffered (read while waiting for a reply) never makes the
        // socket readable again: it is taken here before sleeping and handled first next round.
        let mut carry: Option<Event> = None;

        while self.running {
            // Drain all pending X11 events
            while let Some(ev) = carry.take().or_else(|| self.conn.poll_for_event().ok().flatten()) {
                if let Some(ch) = self.win_scale.on_event(&self.conn, &ev) {
                    let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                    self.scale = ch.new;
                    self.icons_loader.clear();
                    self.cursors.release(&self.conn);
                    self.cursors = CursorManager::new(&self.conn, self.screen_num, self.scale);
                    let min_w = (480.0 * self.scale).round() as u32;
                    let min_h = (320.0 * self.scale).round() as u32;
                    let mut hints = [0u32; 18];
                    hints[0] = 1 << 4; // PMinSize
                    hints[5] = min_w;
                    hints[6] = min_h;
                    let _ = self.conn.change_property32(
                        PropMode::REPLACE,
                        self.win,
                        AtomEnum::WM_NORMAL_HINTS,
                        AtomEnum::WM_SIZE_HINTS,
                        &hints,
                    );
                    self.ui.tree_scroll_y =
                        ((self.ui.tree_scroll_y as f32) * ratio).round().max(0.0) as i32;
                    self.ui.vals_scroll_y =
                        ((self.ui.vals_scroll_y as f32) * ratio).round().max(0.0) as i32;
                    self.ui.drag = DragMode::None;
                    self.ui.hovered_menu = None;
                    self.ui.tree_hover = None;
                    self.ui.vals_hover = None;
                    self.repaint();
                }
                match ev {
                    Event::Expose(e) if e.window == self.win && e.count == 0 => {
                        self.present_only();
                    }
                    Event::ConfigureNotify(c) if c.window == self.win => {
                        let nw = u32::from(c.width).max(1);
                        let nh = u32::from(c.height).max(1);
                        if nw != self.width || nh != self.height {
                            self.width = nw;
                            self.height = nh;
                            self.repaint();
                        }
                    }
                    Event::ClientMessage(cm)
                        if cm.window == self.win
                            && cm.type_ == self.wm_protocols
                            && cm.data.as_data32()[0] == self.wm_delete =>
                    {
                        self.running = false;
                    }
                    Event::SelectionRequest(req) => {
                        self.clip.handle_selection_request(&self.conn, &req);
                    }
                    Event::SelectionClear(sc) => {
                        self.clip.handle_selection_clear(&sc);
                    }
                    Event::ButtonPress(b) if b.event == self.win => {
                        self.handle_button_press(
                            b.event_x as i32,
                            b.event_y as i32,
                            b.detail,
                            b.state,
                        );
                    }
                    Event::ButtonRelease(b) if b.event == self.win => {
                        if self.ui.drag != DragMode::None {
                            self.ui.drag = DragMode::None;
                            self.save_state();
                        }
                    }
                    Event::MotionNotify(m) if m.event == self.win => {
                        self.handle_motion(m.event_x as i32, m.event_y as i32);
                    }
                    Event::LeaveNotify(l) if l.event == self.win => {
                        if self.ui.hovered_menu.is_some()
                            || self.ui.tree_hover.is_some()
                            || self.ui.vals_hover.is_some()
                        {
                            self.ui.hovered_menu = None;
                            self.ui.tree_hover = None;
                            self.ui.vals_hover = None;
                            self.repaint();
                        }
                    }
                    Event::KeyPress(k) if k.event == self.win => {
                        self.handle_key_press(k.detail, k.state);
                    }
                    ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, self.xkb_event) => {
                        // A layout was added or removed: read the keyboard map again.
                        self.pkeys = PhysicalKeys::from_connection(&self.conn);
                        load_text_keymap(&self.conn);
                    }
                    _ => {}
                }
            }
            if STOP.load(Ordering::SeqCst) {
                self.running = false;
                break;
            }

            // Serve the IPC socket only when a client knocked (no work while idle).
            if let Some(ref mut srv) = ipc_server.as_mut().filter(|_| ipc_ready) {
                let mut should_refresh = false;
                let mut show_key: Option<String> = None;
                let mut should_quit = false;
                let status_snapshot = self.status_map();
                srv.poll_once(|line, _pid| {
                    if line == ipc::PING {
                        return Some(ipc::PONG.to_string());
                    }
                    if line == "QUIT" {
                        should_quit = true;
                        return Some("OK".to_string());
                    }
                    if let Some(rest) = line.strip_prefix("SHOW") {
                        let k = rest.strip_prefix('\t').unwrap_or("").trim().to_string();
                        show_key = Some(k);
                        return Some("OK".to_string());
                    }
                    if let Some(rest) = line.strip_prefix("DO ") {
                        let action = rest.split_whitespace().next().unwrap_or("");
                        if action == "refresh" {
                            should_refresh = true;
                            return Some("OK".to_string());
                        }
                        return Some(format!("ERR unknown action {action}"));
                    }
                    if let Some(res) = cli::serve_hook(
                        line,
                        &kt,
                        Map::new,
                        |_k, _v| Err("no writable settings".into()),
                        || status_snapshot.clone(),
                    ) {
                        return Some(res);
                    }
                    Some("ERR unknown command".to_string())
                });
                if should_quit {
                    self.running = false;
                }
                if should_refresh {
                    self.action_refresh(None);
                }
                if let Some(k) = show_key {
                    window_geom::raise_and_activate(&self.conn, self.root, self.win);
                    if !k.is_empty() {
                        self.ui
                            .go(&mut self.reg, &registry::parse_path(&k), false, None);
                        if let Some(idx) = self.ui.selected_tree_idx() {
                            let vh = self.layout.tree_viewport_h();
                            let rh = self.layout.row_h;
                            self.ui.ensure_tree_visible(idx, vh, rh);
                        }
                    }
                    self.repaint();
                }
            }

            // Live theme / modern_colors / ui_style / font smoothing / locale watcher (every 250ms)
            if last_theme_check.elapsed() >= Duration::from_millis(IDLE_TICK_MS as u64) {
                last_theme_check = Instant::now();
                let next_sig = config::signature(&theme::theme_file());
                let file_changed = next_sig != self.theme_sig;
                self.theme_sig = next_sig;
                let next_locale_sig = config::signature(&nfua_common_rs::i18n::locale_file());
                let locale_changed = next_locale_sig != self.locale_sig;
                self.locale_sig = next_locale_sig;
                if locale_changed {
                    i18n::reload();
                    self.update_title();
                }
                if self.theme_cache.refresh() || file_changed || locale_changed {
                    self.pal = Palette::from_theme(self.theme_cache.snapshot(), self.theme_override);
                    self.text.reload_smoothing();
                    self.repaint();
                }
            }

            if !self.running {
                break;
            }

            // Sleep until X, the IPC socket or a quit signal has work, or the theme tick is due.
            match self.conn.poll_for_event() {
                Ok(Some(ev)) => {
                    carry = Some(ev);
                    ipc_ready = false;
                    continue;
                }
                Ok(None) => {}
                Err(_) => break, // the X connection is gone
            }
            let _ = self.conn.flush();
            let mut pfds = vec![libc::pollfd {
                fd: self.conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            let sig_rx = SIG_WAKE_RX.load(Ordering::SeqCst);
            if sig_rx >= 0 {
                pfds.push(libc::pollfd { fd: sig_rx, events: libc::POLLIN, revents: 0 });
            }
            let ipc_from = pfds.len();
            if let Some(srv) = ipc_server.as_ref() {
                for fd in std::iter::once(srv.listener_fd()).chain(srv.client_fds()) {
                    pfds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
                }
            }
            let wait = IDLE_TICK_MS
                .saturating_sub(last_theme_check.elapsed().as_millis().min(i32::MAX as u128) as i32)
                .max(1);
            // SAFETY: `pfds` is a valid array of `pfds.len()` pollfd structs.
            let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait) };
            ipc_ready = n > 0 && pfds[ipc_from..].iter().any(|p| p.revents != 0);
            if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                // The X server went away: nothing left to draw on.
                self.running = false;
            }
        }

        self.save_state();
        self.cursors.release(&self.conn);
        self.surf.release(&self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

// ====================================================================== Entry point

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    configure_glibc_allocator();
    i18n::reload();
    let args: Vec<String> = env::args().skip(1).collect();

    if matches!(args.first().map(String::as_str), Some("--help" | "-h" | "/?")) {
        println!("{HELP_TEXT}");
        return;
    }

    let sock = ipc::socket_path(APP, true);
    let kt = key_table();

    if let Some(first) = args.first().map(String::as_str) {
        if first == "--do" {
            let Some(action) = args.get(1).map(String::as_str) else {
                eprintln!("{APP}: --do needs an action name (see --keys)");
                std::process::exit(2);
            };
            if action != "refresh" {
                eprintln!("{APP}: unknown action {action}");
                std::process::exit(2);
            }
            match ipc::ask(&sock, &format!("DO {action}"), Duration::from_secs(5)) {
                AskResult::Reply(r) if r.starts_with("OK") => return,
                AskResult::Reply(r) => {
                    eprintln!("{APP}: {r}");
                    std::process::exit(1);
                }
                AskResult::NoServer => {
                    eprintln!("{APP}: not running");
                    std::process::exit(1);
                }
                AskResult::NoReply => {
                    eprintln!("{APP}: the open Registry Editor does not answer");
                    std::process::exit(1);
                }
            }
        }
        if cli::HOOKS.contains(&first) {
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            let cfg = state_file();
            if let Some(code) = cli::run_hooks(
                &args,
                APP,
                &kt,
                Some(&sock),
                &cfg,
                true,
                stopped_status,
                || ipc::lock_pid(APP),
                &mut stdout,
                &mut stderr,
            ) {
                std::process::exit(code);
            }
        }
        if first == "--quit" {
            let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
            return;
        }
        if first == "--guards" {
            println!("{}", guards::table().join("\n"));
            return;
        }
        if matches!(
            first,
            "--query" | "--export" | "--import" | "--undo" | "--changes"
        ) {
            std::process::exit(run_cli_op(first, &args));
        }
    }

    // Parse GUI options: --key PATH, --standalone, --theme dark|light
    let mut key: Option<String> = None;
    let mut standalone = false;
    let mut theme_override: Option<bool> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => {
                standalone = true;
                i += 1;
            }
            "--key" => {
                if i + 1 >= args.len() {
                    eprintln!("nfua-regedit: --key needs a key path");
                    std::process::exit(2);
                }
                key = Some(args[i + 1].clone());
                i += 2;
            }
            "--theme" => {
                if i + 1 >= args.len() {
                    eprintln!("nfua-regedit: --theme needs dark or light");
                    std::process::exit(2);
                }
                match args[i + 1].to_ascii_lowercase().as_str() {
                    "light" => theme_override = Some(true),
                    "dark" => theme_override = Some(false),
                    other => {
                        eprintln!("nfua-regedit: unknown theme {other} (use dark or light)");
                        std::process::exit(2);
                    }
                }
                i += 2;
            }
            other => {
                eprintln!("nfua-regedit: unknown argument {other} (see --help)");
                std::process::exit(2);
            }
        }
    }

    // Single-instance handover unless --standalone
    let _lock: Option<InstanceLock>;
    let ipc_server: Option<LineServer>;
    if !standalone {
        let handover_msg = format!("SHOW\t{}", key.as_deref().unwrap_or(""));
        match ipc::ask(&sock, &handover_msg, Duration::from_secs(5)) {
            AskResult::Reply(_) => return,
            AskResult::NoReply => {
                eprintln!("nfua-regedit: the open Registry Editor does not answer");
                std::process::exit(1);
            }
            AskResult::NoServer => {}
        }
        match InstanceLock::acquire_app(APP) {
            Ok(Some(lk)) => {
                _lock = Some(lk);
                ipc_server = LineServer::bind(&sock).ok().flatten();
            }
            Ok(None) => {
                let ok = ipc::hand_over(
                    &sock,
                    &handover_msg,
                    Duration::from_secs(8),
                    Duration::from_secs(5),
                )
                .is_some();
                std::process::exit(if ok { 0 } else { 1 });
            }
            Err(_) => {
                _lock = None;
                ipc_server = None;
            }
        }
    } else {
        _lock = None;
        ipc_server = None;
    }

    install_quit_signals();
    match App::new(key.as_deref(), theme_override) {
        Ok(app) => app.run(ipc_server),
        Err(e) => {
            eprintln!("nfua-regedit: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_key_table_and_stopped_status() {
        let kt = key_table();
        assert!(kt.get("refresh").is_some());
        let st = stopped_status();
        assert_eq!(st.get("visible"), Some(&json!(false)));
        assert_eq!(st.get("theme_which"), Some(&json!("apps")));
    }

    #[test]
    fn test_ui_state_tree_and_values() {
        let mut reg = Registry::new();
        let mut ui = UiState::new();
        ui.rebuild_tree(&mut reg);
        // Computer + HKEY_CURRENT_USER + HKEY_LOCAL_MACHINE
        assert_eq!(ui.tree_rows.len(), 3);
        assert_eq!(ui.tree_rows[0].label, "Computer");
        assert_eq!(ui.tree_rows[1].label, "HKEY_CURRENT_USER");
        assert_eq!(ui.tree_rows[2].label, "HKEY_LOCAL_MACHINE");
    }

    #[test]
    fn test_palette_dark_and_light_contrast() {
        let dark = Palette::for_palette_style(
            nfua_common_rs::modern_ui::ModernPaletteId::TitaniumNeon,
            false,
            "#0078d7",
            false,
        );
        let light = Palette::for_palette_style(
            nfua_common_rs::modern_ui::ModernPaletteId::TitaniumNeon,
            true,
            "#0078d7",
            false,
        );
        assert!(!dark.light);
        assert!(light.light);
        assert_eq!(dark.tree, (0x12, 0x15, 0x1c));
        assert_eq!(light.tree, (0xff, 0xff, 0xff));
        assert_eq!(dark.danger_band, (0xc4, 0x2b, 0x1c));
        assert_eq!(light.danger_band, (0xc4, 0x2b, 0x1c));
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_focus() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut reg = Registry::new();
        let mut ui = UiState::new();
        ui.rebuild_tree(&mut reg);
        ui.fill_values(&mut reg, None);
        ui.focus = PaneFocus::Values;
        let pal = Palette::for_palette_style(
            nfua_common_rs::modern_ui::ModernPaletteId::TitaniumNeon,
            true,
            "#0078d7",
            false,
        );
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            let w = (860.0 * ch.new).round() as u32;
            let h = (560.0 * ch.new).round() as u32;
            let layout = MainLayout::compute(w as i32, h as i32, ch.new, &ui, &mut text);
            let mut surf = ShmSurface::new_offscreen(w, h);
            render_main_window(&mut surf, &mut text, &ui, &layout, &pal);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(ui.focus, PaneFocus::Values);
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, zfw.window, scale)"));
        assert!(code.contains("self.win_scale.on_event(&self.conn, &ev)"));
    }
}
