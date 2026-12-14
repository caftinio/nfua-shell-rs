//! NFUA Fonts Folder & Font Viewer (`nfua-fontmgr-rs`).
//!
//! 1:1 drop-in native X11 Rust implementation of `nfua-fontmgr`:
//! - Fonts folder (Large icons + sortable Details views, breadcrumb address bar, live search,
//!   custom preview text, drag-and-drop XDND install, Hide/Show via fontconfig conf.d,
//!   Delete user fonts to Recycle Bin, details pane, task links)
//! - Font Viewer (`--view FILE` or positional `FILE`, waterfall 12-72 pt, collection face
//!   selector, custom preview text, Install button)
//! - Single-process multi-window event loop + Unix socket IPC (`--status`, `--get`, `--set`,
//!   `--keys`, `--do refresh`, `--quit`, `PING`/`PONG`), plus `--standalone` mode.

mod appconf;
mod fontdb;
mod fontface;
mod folder_ui;
mod text_input;
mod theme_pal;
mod viewer_ui;

use crate::appconf::{APP, SHORT};
use crate::fontface::FaceRenderer;
use crate::folder_ui::{FolderAction, FontsFolderWin, ViewMode};
use crate::theme_pal::Palette;
use crate::viewer_ui::FontViewerWin;

use nfua_common_rs::cli;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::shm_surface::{self, PhysicalKeys};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, WindowGeomStore};
use nfua_common_rs::xcursor::CursorManager;
use nfua_common_rs::xdnd::{XdndEvent, XdndTarget};
use nfua_common_rs::xkb;

use serde_json::{json, Map, Value};
use std::env;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const HELP_TEXT: &str = "\
The Fonts folder and the Font Viewer (nfua-fontmgr).

    nfua-fontmgr                     open the Fonts folder (or bring it to the front)
    nfua-fontmgr --view FILE         the Font Viewer for a font file (.ttf .otf .ttc .woff2 .woff)
    nfua-fontmgr FILE                the same (how the file manager opens a font file)
    nfua-fontmgr --install FILE...   install font files / folders into ~/.local/share/fonts/<family>/
                                     without a window; duplicates skipped unless --replace
    nfua-fontmgr --list [--json]     the families: name, styles, where (yours / system), hidden
    nfua-fontmgr --status            JSON: running, pid, font counts, hidden list, view, theme,
                                     font smoothing (read-only, also when not running)
    nfua-fontmgr --get KEY / --set KEY=VALUE / --keys   options (view: icons | details)
    nfua-fontmgr --do refresh        read the fonts again in the open window
    nfua-fontmgr --quit              close every window
    nfua-fontmgr --standalone        run an isolated instance without IPC lock/socket";

#[derive(Debug, Default)]
struct ParsedArgs {
    standalone: bool,
    view_file: Option<PathBuf>,
    shot_path: Option<PathBuf>,
    theme_override: Option<ThemeMode>,
    view_mode_override: Option<ViewMode>,
    select_name: Option<String>,
    preview_text: Option<String>,
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();

    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return ExitCode::SUCCESS;
    }
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("{APP} 0.1.0");
        return ExitCode::SUCCESS;
    }

    let keys = appconf::key_table();
    let sock = appconf::socket_path();
    let cfg = appconf::options_file();

    // Handle --do ACTION directly (matches nfua_common.cli --do contract)
    if args.first().map(String::as_str) == Some("--do") {
        let Some(action) = args.get(1).map(String::as_str) else {
            eprintln!("{APP}: usage: {APP} --do ACTION");
            return ExitCode::from(2);
        };
        if action != "refresh" {
            eprintln!("{APP}: unknown action {action:?} (known: refresh)");
            return ExitCode::from(1);
        }
        return match ipc::ask(&sock, "DO refresh", Duration::from_secs(5)) {
            AskResult::Reply(r) if r.starts_with("OK") => ExitCode::SUCCESS,
            AskResult::NoServer => {
                eprintln!("{APP}: not running");
                ExitCode::from(1)
            }
            AskResult::Reply(r) => {
                eprintln!("{APP}: {}", r.strip_prefix("ERR ").unwrap_or(&r));
                ExitCode::from(1)
            }
            AskResult::NoReply => {
                eprintln!("{APP}: the running app did not answer");
                ExitCode::from(1)
            }
        };
    }

    // Standard CLI hooks (--status, --get, --set, --keys)
    if args
        .first()
        .is_some_and(|a| cli::HOOKS.contains(&a.as_str()))
    {
        let mut out = std::io::stdout();
        let mut err = std::io::stderr();
        if let Some(code) = cli::run_hooks(
            &args,
            APP,
            &keys,
            Some(&sock),
            &cfg,
            true,
            appconf::stopped_state,
            || ipc::lock_pid(APP),
            &mut out,
            &mut err,
        ) {
            return ExitCode::from(code as u8);
        }
    }

    if args.first().map(String::as_str) == Some("--install") {
        return ExitCode::from(appconf::cmd_install(&args[1..]) as u8);
    }
    if args.first().map(String::as_str) == Some("--list") {
        return ExitCode::from(appconf::cmd_list(&args[1..]) as u8);
    }
    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return ExitCode::SUCCESS;
    }

    let parsed = match parse_gui_args(&args) {
        Ok(p) => p,
        Err((code, msg)) => {
            eprintln!("{APP}: {msg}");
            return ExitCode::from(code);
        }
    };

    if let Some(ref vp) = parsed.view_file {
        if !vp.is_file() {
            eprintln!("{APP}: no such file: {}", vp.display());
            return ExitCode::from(1);
        }
    }

    // Deterministic screenshot capture mode (for automated HiDPI visual checks)
    if let Some(ref shot) = parsed.shot_path {
        return match run_shot(&parsed, shot) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{APP}: {e}");
                ExitCode::from(1)
            }
        };
    }

    // Single-instance handover unless --standalone
    let mut _lock_guard: Option<InstanceLock> = None;
    let mut server: Option<LineServer> = None;

    if !parsed.standalone {
        let msg = match parsed.view_file {
            Some(ref p) => format!("VIEW\t{}", p.to_string_lossy()),
            None => "SHOW".to_string(),
        };
        match ipc::ask(&sock, &msg, Duration::from_secs(5)) {
            AskResult::Reply(r) => {
                if let Some(err) = r.strip_prefix("ERR ") {
                    eprintln!("{APP}: {err}");
                    return ExitCode::from(1);
                }
                return ExitCode::SUCCESS;
            }
            AskResult::NoReply => {
                eprintln!("{APP}: the open Fonts window does not answer");
                return ExitCode::from(1);
            }
            AskResult::NoServer => {}
        }

        match InstanceLock::acquire_app(APP) {
            Ok(Some(g)) => {
                _lock_guard = Some(g);
            }
            Ok(None) => {
                return if ipc::hand_over(&sock, &msg, Duration::from_secs(8), Duration::from_secs(3))
                    .is_some()
                {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                };
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                return ExitCode::from(1);
            }
        }
        server = LineServer::bind(&sock).ok().flatten();
    }

    match run_gui(parsed, server, keys) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{APP}: {e}");
            ExitCode::from(1)
        }
    }
}

fn parse_gui_args(args: &[String]) -> Result<ParsedArgs, (u8, String)> {
    let mut out = ParsedArgs::default();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => {
                out.standalone = true;
                i += 1;
            }
            "--view" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "--view needs one font file".into()));
                };
                out.view_file = Some(abs_decoded(val));
                i += 2;
            }
            "--shot" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "--shot needs an output PNG path".into()));
                };
                out.shot_path = Some(PathBuf::from(val));
                out.standalone = true;
                i += 2;
            }
            "--theme" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "--theme needs dark or light".into()));
                };
                out.theme_override = ThemeMode::from_str_opt(val);
                if out.theme_override.is_none() {
                    return Err((2, format!("invalid --theme value: {val}")));
                }
                i += 2;
            }
            "--view-mode" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "--view-mode needs icons or details".into()));
                };
                out.view_mode_override = Some(ViewMode::from_str(val));
                i += 2;
            }
            "--select" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "--select needs a family name".into()));
                };
                out.select_name = Some(val.clone());
                i += 2;
            }
            "--preview-text" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "--preview-text needs text".into()));
                };
                out.preview_text = Some(val.clone());
                i += 2;
            }
            other if other.starts_with('-') => {
                return Err((2, format!("unknown argument {other} (see --help)")));
            }
            pos => {
                if out.view_file.is_some() {
                    return Err((2, format!("unexpected argument {pos} (see --help)")));
                }
                out.view_file = Some(abs_decoded(pos));
                i += 1;
            }
        }
    }
    Ok(out)
}

fn abs_decoded(raw: &str) -> PathBuf {
    let p = appconf::decode_file_uri(raw);
    if p.is_absolute() {
        p
    } else {
        env::current_dir().unwrap_or_default().join(p)
    }
}

fn run_shot(parsed: &ParsedArgs, out_png: &Path) -> Result<(), String> {
    i18n::reload_active_locale();
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let geom_store = WindowGeomStore::for_app(SHORT)
        .unwrap_or_else(|_| WindowGeomStore::from_path(appconf::options_file().with_file_name("windows.json")));
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = geom_store
        .load("main", fallback_scale)
        .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
    let scale = WindowScale::guess(&conn, screen_num, place_hint);
    let snap = theme::current_theme();
    let mode = parsed.theme_override.unwrap_or(snap.apps_mode);
    let pal = Palette::from_mode(mode, &snap.accent);
    let mut text_eng = TextEngine::new(None).ok_or("failed to init FreeType TextEngine")?;
    let mut faces = FaceRenderer::new(text_eng.mode()).ok_or("failed to init FaceRenderer")?;

    if let Some(ref vp) = parsed.view_file {
        let mut viewer = FontViewerWin::open(
            &conn,
            screen_num,
            vp.clone(),
            0,
            scale,
            0,
            Some((40, 40)),
            EventMask::EXPOSURE,
        )?;
        if let Some(ref pt) = parsed.preview_text {
            viewer.preview_input.set_text(pt);
            viewer.mark_dirty();
        }
        viewer.render(&conn, &mut text_eng, &mut faces, &pal, scale, false);
        let res = viewer.surf.save_png(out_png);
        viewer.destroy(&conn);
        return res;
    }

    let geom_store = WindowGeomStore::from_path(
        env::temp_dir().join(format!("nfua-fontmgr-shot-{}.json", std::process::id())),
    );
    let view_mode = parsed
        .view_mode_override
        .unwrap_or_else(|| ViewMode::from_str(&appconf::load_view_option()));
    let mut folder = FontsFolderWin::open(
        &conn,
        screen_num,
        scale,
        view_mode,
        &geom_store,
        EventMask::EXPOSURE,
    )?;
    if let Some(ref pt) = parsed.preview_text {
        folder.custom_preview_open = true;
        folder.custom_preview.set_text(pt);
    }
    if let Some(ref sel) = parsed.select_name {
        folder.select_names(std::slice::from_ref(sel));
    }
    folder.render(&conn, &mut text_eng, &mut faces, &pal, scale, false);
    let res = folder.surf.save_png(out_png);
    folder.destroy(&conn);
    let _ = std::fs::remove_file(geom_store.path());
    res
}

fn window_event_mask() -> EventMask {
    EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE
        | EventMask::PROPERTY_CHANGE
}

/// poll(2) timeout for the idle loop: block until X11 / IPC / inotify wakes us (0 % idle CPU).
/// Only while an IPC client is connected but silent do we wake every 250 ms so the shared
/// line server can drop it after its idle timeout.
fn idle_poll_timeout_ms(ipc_clients: usize) -> libc::c_int {
    if ipc_clients > 0 {
        250
    } else {
        -1
    }
}

fn run_gui(
    parsed: ParsedArgs,
    mut server: Option<LineServer>,
    keys: cli::KeyTable,
) -> Result<(), String> {
    i18n::reload_active_locale();
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let geom_store = WindowGeomStore::for_app(SHORT)
        .unwrap_or_else(|_| WindowGeomStore::from_path(appconf::options_file().with_file_name("windows.json")));
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = geom_store
        .load("main", fallback_scale)
        .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
    let scale = WindowScale::guess(&conn, screen_num, place_hint);
    let scale_cell = std::cell::Cell::new(scale);

    let mut theme_cache = ThemeCache::new();
    let mut theme_sig = config::signature(&theme::theme_file());
    let snap = theme_cache.snapshot().clone();
    let mut pal = Palette::from_mode(
        parsed.theme_override.unwrap_or(snap.apps_mode),
        &snap.accent,
    );

    let mut text_eng = TextEngine::new(None).ok_or("failed to init FreeType TextEngine")?;
    let mut faces = FaceRenderer::new(text_eng.mode()).ok_or("failed to init FaceRenderer")?;
    let mut icons = IconLoader::new();
    fontdb::migrate_hidden_globs();
    // Become XKB-aware so core key events carry the active layout group (state bits 13-14);
    // without it the server folds the group away and the Ukrainian layout typed Latin letters.
    // The shared helper also selects XKB keymap-change events so a layout switch re-reads
    // the cached keymap instead of costing a GetKeyboardMapping round trip per key press.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut phys_keys = PhysicalKeys::from_connection(&conn);
    let mut text_keys = xkb::CoreKeymap::from_connection(&conn);
    let mut level3 = xkb::level3_mask(&conn, &text_keys);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = ClipboardManager::new(&conn)?;
    let mut xdnd = XdndTarget::new(&conn)?;

    // Watch theme, smoothing, hidden list, and user font dir via inotify (zero polling!)
    let watch_paths = vec![
        theme::theme_file(),
        theme::fonts_file(),
        theme::font_roles_file(),
        fontdb::hidden_file(),
        fontdb::user_font_dir().join(".watch"),
    ];
    let mut watcher = FileWatcher::new(&watch_paths).ok();

    let mut folder: Option<FontsFolderWin> = None;
    let mut viewers: Vec<FontViewerWin> = Vec::new();
    let mut installed_this_run = 0usize;

    let open_folder = |folder: &mut Option<FontsFolderWin>,
                       xdnd: &XdndTarget,
                       text_eng: &mut TextEngine,
                       faces: &mut FaceRenderer,
                       pal: &Palette|
     -> Result<(), String> {
        if let Some(ref f) = folder {
            window_geom::raise_and_activate(&conn, f.win.root, f.win.window);
            return Ok(());
        }
        let vm = parsed
            .view_mode_override
            .unwrap_or_else(|| ViewMode::from_str(&appconf::load_view_option()));
        let mut f = FontsFolderWin::open(
            &conn,
            screen_num,
            scale_cell.get(),
            vm,
            &geom_store,
            window_event_mask(),
        )?;
        let fscale = f.scale;
        let _ = xdnd.advertise(&conn, f.window_id());
        if let Some(ref pt) = parsed.preview_text {
            f.custom_preview_open = true;
            f.custom_preview.set_text(pt);
        }
        if let Some(ref sel) = parsed.select_name {
            f.select_names(std::slice::from_ref(sel));
        }
        // Paint initial frame BEFORE mapping -> zero flash!
        f.render(&conn, text_eng, faces, pal, fscale, false);
        let _ = conn.map_window(f.window_id());
        let _ = f.surf.present(&conn, f.win.window, f.win.gc, f.win.depth);
        let _ = conn.flush();
        *folder = Some(f);
        Ok(())
    };

    let open_viewer = |viewers: &mut Vec<FontViewerWin>,
                       folder: &Option<FontsFolderWin>,
                       path: PathBuf,
                       idx: i32,
                       text_eng: &mut TextEngine,
                       faces: &mut FaceRenderer,
                       pal: &Palette|
     -> Result<(), String> {
        if !path.is_file() {
            return Err(format!("not a file: {}", path.display()));
        }
        let abs = fontdb::normalize_path(&path);
        for v in viewers.iter() {
            if fontdb::normalize_path(&v.path) == abs
                && v.current_face().map(|f| f.index).unwrap_or(0) == idx
            {
                window_geom::raise_and_activate(&conn, v.win.root, v.win.window);
                return Ok(());
            }
        }
        let parent_pos = folder.as_ref().and_then(|f| {
            window_geom::query_outer_geometry(&conn, f.win.root, f.win.window)
                .map(|(x, y, _, _)| (x, y))
        });
        let vscale = folder.as_ref().map(|f| f.scale).unwrap_or_else(|| scale_cell.get());
        let mut v = FontViewerWin::open(
            &conn,
            screen_num,
            abs,
            idx,
            vscale,
            viewers.len(),
            parent_pos,
            window_event_mask(),
        )?;
        if let Some(ref pt) = parsed.preview_text {
            v.preview_input.set_text(pt);
            v.mark_dirty();
        }
        // Paint initial frame BEFORE mapping -> zero flash!
        v.render(&conn, text_eng, faces, pal, v.scale, false);
        let _ = conn.map_window(v.window_id());
        let _ = v.surf.present(&conn, v.win.window, v.win.gc, v.win.depth);
        let _ = conn.flush();
        viewers.push(v);
        Ok(())
    };

    if let Some(ref vp) = parsed.view_file {
        open_viewer(
            &mut viewers,
            &folder,
            vp.clone(),
            0,
            &mut text_eng,
            &mut faces,
            &pal,
        )?;
    } else {
        open_folder(&mut folder, &xdnd, &mut text_eng, &mut faces, &pal)?;
    }

    let mut last_click: Option<(Window, Instant, i32, i32)> = None;
    let mut should_quit = false;
    let x_fd = conn.stream().as_raw_fd();
    let mut x_lost = false;
    // An event x11rb already buffered (read while waiting for a reply during render) never wakes
    // poll(2): it is fetched before blocking and handled first on the next pass.
    let mut stashed_event: Option<Event> = None;

    while !should_quit && (folder.is_some() || !viewers.is_empty()) {
        // 1. Drain X11 events
        let mut folder_dirty = false;
        let mut viewer_dirty: Vec<bool> = vec![false; viewers.len()];
        let mut pending_actions: Vec<FolderAction> = Vec::new();
        let mut any_installed = false;

        loop {
            let ev = match stashed_event.take().map(|e| Ok(Some(e))).unwrap_or_else(|| conn.poll_for_event()) {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    // X server gone: stop instead of spinning on a hung-up socket in poll(2).
                    x_lost = true;
                    break;
                }
            };
            if let Some(ref mut f) = folder {
                if let Some(ch) = f.win_scale.on_event(&conn, &ev) {
                    let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                    f.scale = ch.new;
                    scale_cell.set(ch.new);
                    icons.clear();
                    faces.clear_caches();
                    cursors.release(&conn);
                    cursors = CursorManager::new(&conn, screen_num, f.scale);
                    let min_w = (640.0 * f.scale).round().max(1.0) as u32;
                    let min_h = (420.0 * f.scale).round().max(1.0) as u32;
                    let mut hints = [0u32; 18];
                    hints[0] = 1 << 4; // PMinSize
                    hints[5] = min_w;
                    hints[6] = min_h;
                    let _ = conn.change_property32(
                        PropMode::REPLACE,
                        f.window_id(),
                        AtomEnum::WM_NORMAL_HINTS,
                        AtomEnum::WM_SIZE_HINTS,
                        &hints,
                    );
                    f.scroll_y = ((f.scroll_y as f32) * ratio).round().max(0.0) as i32;
                    f.sb_drag_offset = None;
                    f.hover_pos = (-1, -1);
                    folder_dirty = true;
                }
            }
            for (vi, v) in viewers.iter_mut().enumerate() {
                if let Some(ch) = v.win_scale.on_event(&conn, &ev) {
                    let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                    v.scale = ch.new;
                    icons.clear();
                    faces.clear_caches();
                    cursors.release(&conn);
                    cursors = CursorManager::new(&conn, screen_num, v.scale);
                    let min_w = (440.0 * v.scale).round().max(1.0) as u32;
                    let min_h = (320.0 * v.scale).round().max(1.0) as u32;
                    let mut hints = [0u32; 18];
                    hints[0] = 1 << 4; // PMinSize
                    hints[5] = min_w;
                    hints[6] = min_h;
                    let _ = conn.change_property32(
                        PropMode::REPLACE,
                        v.window_id(),
                        AtomEnum::WM_NORMAL_HINTS,
                        AtomEnum::WM_SIZE_HINTS,
                        &hints,
                    );
                    v.scroll_y = ((v.scroll_y as f32) * ratio).round().max(0.0) as i32;
                    v.sb_drag_offset = None;
                    v.hover_pos = (-1, -1);
                    v.mark_dirty();
                    if vi < viewer_dirty.len() {
                        viewer_dirty[vi] = true;
                    }
                }
            }
            match ev {
                Event::Expose(e) => {
                    if e.count == 0 {
                        if folder.as_ref().is_some_and(|f| f.window_id() == e.window) {
                            folder_dirty = true;
                        } else if let Some(vi) =
                            viewers.iter().position(|v| v.window_id() == e.window)
                        {
                            viewer_dirty[vi] = true;
                        }
                    }
                }
                Event::ConfigureNotify(e) => {
                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.window {
                            let nw = u32::from(e.width).max(1);
                            let nh = u32::from(e.height).max(1);
                            if f.width != nw || f.height != nh {
                                f.width = nw;
                                f.height = nh;
                                folder_dirty = true;
                            }
                        }
                    }
                    if let Some(vi) = viewers.iter().position(|v| v.window_id() == e.window) {
                        let nw = u32::from(e.width).max(1);
                        let nh = u32::from(e.height).max(1);
                        if viewers[vi].width != nw || viewers[vi].height != nh {
                            viewers[vi].width = nw;
                            viewers[vi].height = nh;
                            viewer_dirty[vi] = true;
                        }
                    }
                }
                Event::DestroyNotify(e) => {
                    // Window destroyed from outside (window manager crash, a killer tool):
                    // close it like WM_DELETE_WINDOW so the process never lingers windowless.
                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.window {
                            f.closed = true;
                        }
                    }
                    for v in viewers.iter_mut() {
                        if v.window_id() == e.window {
                            v.closed = true;
                        }
                    }
                }
                Event::FocusIn(e) => {
                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.event {
                            f.active = true;
                            folder_dirty = true;
                        }
                    }
                }
                Event::FocusOut(e) => {
                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.event {
                            f.active = false;
                            folder_dirty = true;
                        }
                    }
                }
                Event::LeaveNotify(e) => {
                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.event {
                            f.hover_pos = (-1, -1);
                            folder_dirty = true;
                        }
                    }
                    if let Some(vi) = viewers.iter().position(|v| v.window_id() == e.event) {
                        viewers[vi].hover_pos = (-1, -1);
                        viewer_dirty[vi] = true;
                    }
                }
                Event::MotionNotify(e) => {
                    let x = i32::from(e.event_x);
                    let y = i32::from(e.event_y);
                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.event {
                            let ck = f.cursor_at(x, y);
                            cursors.set(&conn, e.event, ck);
                            if f.handle_motion(x, y) {
                                folder_dirty = true;
                            }
                        }
                    }
                    if let Some(vi) = viewers.iter().position(|v| v.window_id() == e.event) {
                        let ck = viewers[vi].cursor_at(x, y);
                        cursors.set(&conn, e.event, ck);
                        if viewers[vi].handle_motion(x, y) {
                            viewer_dirty[vi] = true;
                        }
                    }
                }
                Event::ButtonPress(e) => {
                    let x = i32::from(e.event_x);
                    let y = i32::from(e.event_y);
                    let rx = i32::from(e.root_x);
                    let ry = i32::from(e.root_y);
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let ctrl = e.state.contains(KeyButMask::CONTROL);

                    // Mouse wheel: every event scrolls a small natural step (never coalesced)
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        if let Some(ref mut f) = folder {
                            if f.window_id() == e.event {
                                let step = ((20.0 * f.scale).round() as i32) * (-dir);
                                f.scroll_by(step);
                                folder_dirty = true;
                            }
                        }
                        if let Some(vi) = viewers.iter().position(|v| v.window_id() == e.event)
                        {
                            let step = ((20.0 * viewers[vi].scale).round() as i32) * (-dir);
                            viewers[vi].scroll_by(step);
                            viewer_dirty[vi] = true;
                        }
                        continue;
                    }

                    let now = Instant::now();
                    let is_dbl = e.detail == 1
                        && last_click.is_some_and(|(w, t, lx, ly)| {
                            w == e.event
                                && now.duration_since(t) < Duration::from_millis(400)
                                && (x - lx).abs() <= 6
                                && (y - ly).abs() <= 6
                        });
                    if e.detail == 1 {
                        last_click = if is_dbl {
                            None
                        } else {
                            Some((e.event, now, x, y))
                        };
                    }

                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.event {
                            let (dirty, acts) = f.handle_button_press(
                                &conn,
                                screen_num,
                                e.detail,
                                x,
                                y,
                                rx,
                                ry,
                                shift,
                                ctrl,
                                is_dbl,
                                &mut text_eng,
                                &mut faces,
                                &mut icons,
                                &pal,
                                f.scale,
                            );
                            if dirty {
                                folder_dirty = true;
                            }
                            pending_actions.extend(acts);
                        }
                    }
                    if let Some(vi) = viewers.iter().position(|v| v.window_id() == e.event) {
                        if e.detail == 1 {
                            let before_inst = viewers[vi].installs;
                            let vscale = viewers[vi].scale;
                            let (dirty, db_changed) = viewers[vi].handle_button_press(
                                &conn,
                                screen_num,
                                x,
                                y,
                                rx,
                                ry,
                                is_dbl,
                                &mut text_eng,
                                &mut icons,
                                &pal,
                                vscale,
                            );
                            if dirty {
                                viewer_dirty[vi] = true;
                            }
                            if viewers[vi].installs > before_inst {
                                installed_this_run += viewers[vi].installs - before_inst;
                            }
                            if db_changed {
                                any_installed = true;
                            }
                        }
                    }
                }
                Event::ButtonRelease(e) => {
                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.event {
                            f.handle_button_release();
                        }
                    }
                    if let Some(vi) = viewers.iter().position(|v| v.window_id() == e.event) {
                        viewers[vi].handle_button_release();
                    }
                }
                Event::KeyPress(e) => {
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    // Shortcuts (Ctrl / Alt) stay on the layout-independent physical key; typed
                    // text follows the active layout (Ukrainian group) and a live mapping.
                    let phys = phys_keys.shifted_keysym(e.detail, shift);
                    let keysym = if ctrl || alt {
                        phys
                    } else {
                        Some(text_keys.lookup_with_level3(e.detail, u16::from(e.state), level3))
                            .filter(|&k| k != 0)
                            .unwrap_or(phys)
                    };

                    if let Some(ref mut f) = folder {
                        if f.window_id() == e.event {
                            let (dirty, acts) = f.handle_key(
                                &conn,
                                screen_num,
                                keysym,
                                shift,
                                ctrl,
                                alt,
                                &mut text_eng,
                                &mut faces,
                                &mut clip,
                                &pal,
                                f.scale,
                            );
                            if dirty {
                                folder_dirty = true;
                            }
                            pending_actions.extend(acts);
                        }
                    }
                    if let Some(vi) = viewers.iter().position(|v| v.window_id() == e.event) {
                        let vscale = viewers[vi].scale;
                        if viewers[vi].handle_key(keysym, shift, ctrl, &conn, &mut clip, vscale) {
                            viewer_dirty[vi] = true;
                        }
                    }
                }
                Event::MappingNotify(_) => {
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                }
                Event::SelectionNotify(ev) => {
                    if let Some(ref mut f) = folder {
                        if ev.requestor == f.window_id() {
                            if let Some(paths) = xdnd.handle_selection_notify(&conn, f.window_id(), &ev)
                            {
                                f.xdnd_hovering = false;
                                if f.install_dropped_paths(
                                    &conn,
                                    screen_num,
                                    &paths,
                                    &mut text_eng,
                                    &mut faces,
                                    &pal,
                                    f.scale,
                                ) {
                                    installed_this_run += 1;
                                    any_installed = true;
                                }
                                folder_dirty = true;
                            }
                        }
                    }
                }
                Event::ClientMessage(ev) => {
                    let data32 = ev.data.as_data32();
                    // WM_DELETE_WINDOW check
                    if let Some(ref mut f) = folder {
                        if ev.window == f.window_id()
                            && ev.type_ == f.win.wm_protocols
                            && data32[0] == f.win.wm_delete_window
                        {
                            f.closed = true;
                            continue;
                        }
                        if ev.window == f.window_id() {
                            match xdnd.handle_client_message(&conn, f.window_id(), &ev) {
                                XdndEvent::Hover { .. } => {
                                    if !f.xdnd_hovering {
                                        f.xdnd_hovering = true;
                                        folder_dirty = true;
                                    }
                                }
                                XdndEvent::Leave => {
                                    if f.xdnd_hovering {
                                        f.xdnd_hovering = false;
                                        folder_dirty = true;
                                    }
                                }
                                XdndEvent::DropRequested => {
                                    f.xdnd_hovering = false;
                                    folder_dirty = true;
                                }
                                XdndEvent::None => {}
                            }
                        }
                    }
                    for v in viewers.iter_mut() {
                        if ev.window == v.window_id()
                            && ev.type_ == v.win.wm_protocols
                            && data32[0] == v.win.wm_delete_window
                        {
                            v.closed = true;
                        }
                    }
                }
                _ => {}
            }
        }

        // 2. Handle pending folder actions (OpenViewer)
        for act in pending_actions {
            match act {
                FolderAction::OpenViewer(p, idx) => {
                    if open_viewer(
                        &mut viewers,
                        &folder,
                        p,
                        idx,
                        &mut text_eng,
                        &mut faces,
                        &pal,
                    )
                    .is_ok()
                    {
                        viewer_dirty.push(false);
                    }
                }
            }
        }

        // 3. Synchronize state if any font was installed
        if any_installed {
            faces.clear_caches();
            if let Some(ref mut f) = folder {
                f.load(&conn, Some(&mut faces));
                folder_dirty = true;
            }
            for (vi, v) in viewers.iter_mut().enumerate() {
                v.update_state();
                if vi < viewer_dirty.len() {
                    viewer_dirty[vi] = true;
                }
            }
        }

        // 4. Service IPC LineServer
        if let Some(ref mut srv) = server {
            let mut ipc_show = false;
            let mut ipc_view: Option<PathBuf> = None;
            let mut ipc_refresh = false;
            let mut ipc_set_view: Option<ViewMode> = None;
            let mut ipc_quit = false;

            srv.poll_once(|line, _pid| {
                let hook_reply = cli::serve_hook(
                    line,
                    &keys,
                    || config::read(&appconf::options_file()),
                    |k, v| {
                        if k == "view" {
                            if let Some(s) = v.as_str() {
                                appconf::save_view_option(s);
                                ipc_set_view = Some(ViewMode::from_str(s));
                                return Ok(());
                            }
                        }
                        Err(format!("cannot set {k}"))
                    },
                    || {
                        let mut st = Map::new();
                        let vis = folder.as_ref().is_some_and(|f| !f.closed)
                            || viewers.iter().any(|v| !v.closed);
                        st.insert("visible".into(), json!(vis));
                        st.insert(
                            "folder".into(),
                            folder
                                .as_ref()
                                .map(FontsFolderWin::status_json)
                                .unwrap_or(Value::Null),
                        );
                        st.insert(
                            "viewers".into(),
                            Value::Array(viewers.iter().map(FontViewerWin::status_json).collect()),
                        );
                        st.insert("installed_this_run".into(), json!(installed_this_run));
                        st.insert(
                            "hidden_files".into(),
                            json!(fontdb::hidden_files().len()),
                        );
                        st.insert(
                            "hidden_file".into(),
                            json!(fontdb::hidden_file().to_string_lossy().into_owned()),
                        );
                        st.insert(
                            "user_font_dir".into(),
                            json!(fontdb::user_font_dir().to_string_lossy().into_owned()),
                        );
                        for (k, v) in theme::status_fields(ThemeTarget::Apps) {
                            st.insert(k, v);
                        }
                        st.insert(
                            "font_smoothing".into(),
                            json!(theme::font_smoothing().as_str()),
                        );
                        st
                    },
                );
                if let Some(r) = hook_reply {
                    return Some(r);
                }
                if line == "DO refresh" || line == "DO refresh " || line == "REFRESH" {
                    ipc_refresh = true;
                    return Some("OK".into());
                }
                if line == "SHOW" {
                    ipc_show = true;
                    return Some("OK".into());
                }
                if let Some(path) = line.strip_prefix("VIEW\t") {
                    let p = PathBuf::from(path);
                    if p.is_file() {
                        ipc_view = Some(p);
                        return Some("OK".into());
                    }
                    return Some(format!("ERR not a file: {path}"));
                }
                if line == "PING" {
                    return Some("PONG".into());
                }
                if line == "QUIT" {
                    ipc_quit = true;
                    return Some("OK".into());
                }
                None
            });

            if let Some(vm) = ipc_set_view {
                if let Some(ref mut f) = folder {
                    f.set_view(&conn, vm, false);
                    folder_dirty = true;
                }
            }
            if ipc_refresh {
                faces.clear_caches();
                if let Some(ref mut f) = folder {
                    f.load(&conn, Some(&mut faces));
                    folder_dirty = true;
                }
                for (vi, v) in viewers.iter_mut().enumerate() {
                    v.update_state();
                    if vi < viewer_dirty.len() {
                        viewer_dirty[vi] = true;
                    }
                }
            }
            if ipc_show {
                let _ = open_folder(&mut folder, &xdnd, &mut text_eng, &mut faces, &pal);
            }
            if let Some(vp) = ipc_view {
                if open_viewer(
                    &mut viewers,
                    &folder,
                    vp,
                    0,
                    &mut text_eng,
                    &mut faces,
                    &pal,
                )
                .is_ok()
                {
                    viewer_dirty.push(false);
                }
            }
            if ipc_quit {
                should_quit = true;
            }
        }

        // 5. Service inotify changes (theme / smoothing / hidden list / user font dir)
        if let Some(ref mut w) = watcher {
            let hits = w.drain_changes();
            if !hits.is_empty() {
                let next_sig = config::signature(&theme::theme_file());
                let file_changed = next_sig != theme_sig;
                theme_sig = next_sig;
                if theme_cache.refresh() || file_changed {
                    let snap = theme_cache.snapshot();
                    pal = Palette::from_mode(
                        parsed.theme_override.unwrap_or(snap.apps_mode),
                        &snap.accent,
                    );
                    text_eng.reload_smoothing();
                    faces.set_mode(text_eng.mode());
                    faces.clear_caches();
                    folder_dirty = true;
                    for (vi, v) in viewers.iter_mut().enumerate() {
                        v.mark_dirty();
                        if vi < viewer_dirty.len() {
                            viewer_dirty[vi] = true;
                        }
                    }
                }
                let hid_p = fontdb::hidden_file();
                let udir = fontdb::user_font_dir();
                if hits.iter().any(|h| *h == hid_p || h.starts_with(&udir)) {
                    faces.clear_caches();
                    if let Some(ref mut f) = folder {
                        f.load(&conn, Some(&mut faces));
                        folder_dirty = true;
                    }
                    for (vi, v) in viewers.iter_mut().enumerate() {
                        v.update_state();
                        if vi < viewer_dirty.len() {
                            viewer_dirty[vi] = true;
                        }
                    }
                }
            }
        }

        // 6. Close any windows requested to close
        if folder.as_ref().is_some_and(|f| f.closed) {
            if let Some(mut f) = folder.take() {
                f.save_geometry(&conn, &geom_store, f.scale);
                f.destroy(&conn);
            }
        }
        let mut vi = 0;
        while vi < viewers.len() {
            if viewers[vi].closed {
                let mut v = viewers.remove(vi);
                if vi < viewer_dirty.len() {
                    viewer_dirty.remove(vi);
                }
                v.destroy(&conn);
            } else {
                vi += 1;
            }
        }
        if x_lost {
            return Err(i18n::tr("X11 connection lost").into());
        }
        if should_quit || (folder.is_none() && viewers.is_empty()) {
            break;
        }

        // 7. Repaint dirty windows
        if folder_dirty {
            if let Some(ref mut f) = folder {
                let fs = f.scale;
                f.render(&conn, &mut text_eng, &mut faces, &pal, fs, true);
            }
        }
        for (i, v) in viewers.iter_mut().enumerate() {
            if viewer_dirty.get(i).copied().unwrap_or(false) {
                let vs = v.scale;
                v.render(&conn, &mut text_eng, &mut faces, &pal, vs, true);
            }
        }

        // 8. Sleep in poll(2) with zero busy-wait until X11, IPC, or inotify wakes us
        let mut pfds = Vec::with_capacity(8);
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
        if let Some(ref w) = watcher {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let _ = conn.flush();
        match conn.poll_for_event() {
            Ok(Some(ev)) => {
                stashed_event = Some(ev);
                continue;
            }
            Ok(None) => {}
            Err(_) => return Err("X11 connection lost".into()),
        }
        let timeout = idle_poll_timeout_ms(server.as_ref().map_or(0, |s| s.client_fds().len()));
        // SAFETY: `pfds` is valid contiguous memory of `pfds.len()` `pollfd` structs.
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout);
        }
        if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err("X11 connection lost".into());
        }
    }

    // Clean teardown
    if let Some(mut f) = folder.take() {
        f.save_geometry(&conn, &geom_store, scale);
        f.destroy(&conn);
    }
    for mut v in viewers {
        v.destroy(&conn);
    }
    cursors.release(&conn);
    let _ = conn.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_idle_loop_blocks_without_ipc_clients() {
        assert_eq!(idle_poll_timeout_ms(0), -1, "no idle wakeups when nothing is pending");
        assert!(idle_poll_timeout_ms(1) > 0, "a silent IPC client must still time out");
    }

    #[test]
    fn test_parse_gui_args_variants() {
        let p = parse_gui_args(&["--standalone".into()]).unwrap();
        assert!(p.standalone);
        assert!(p.view_file.is_none());

        let p2 = parse_gui_args(&["--view".into(), "/tmp/test.ttf".into()]).unwrap();
        assert_eq!(p2.view_file, Some(PathBuf::from("/tmp/test.ttf")));

        let p3 = parse_gui_args(&["file:///tmp/my%20font.otf".into()]).unwrap();
        assert_eq!(p3.view_file, Some(PathBuf::from("/tmp/my font.otf")));

        assert!(parse_gui_args(&["--bogus".into()]).is_err());
    }

    #[test]
    fn test_cli_keys_contract() {
        let kt = appconf::key_table();
        assert!(kt.get("view").is_some());
        assert!(kt.get("refresh").is_some());
        assert_eq!(
            kt.parse("view", &json!("details")).unwrap(),
            json!("details")
        );
        assert!(kt.parse("view", &json!("invalid")).is_err());
    }

    #[test]
    fn test_decode_file_uri_and_view_mode() {
        assert_eq!(
            appconf::decode_file_uri("file:///tmp/Test%20Font.ttf"),
            PathBuf::from("/tmp/Test Font.ttf")
        );
        assert_eq!(
            appconf::decode_file_uri("file://localhost/usr/share/fonts/a.otf"),
            PathBuf::from("/usr/share/fonts/a.otf")
        );
        assert_eq!(ViewMode::from_str("details").as_str(), "details");
        assert_eq!(ViewMode::from_str("icons").as_str(), "icons");
        assert_eq!(ViewMode::from_str("other").as_str(), "icons");
    }

    #[test]
    fn scale_change_updates_window_scale_across_scales() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            let min_w = (640.0 * ch.new).round() as u32;
            let min_h = (420.0 * ch.new).round() as u32;
            assert_eq!(min_w, (640.0 * want).round() as u32);
            assert_eq!(min_h, (420.0 * want).round() as u32);
        }
        let fsrc = include_str!("folder_ui.rs");
        let vsrc = include_str!("viewer_ui.rs");
        let lsrc = include_str!("lib.rs").split("#[cfg(test)]").next().unwrap();
        assert!(fsrc.contains("WindowScale::attach(conn, win.root, win.window, scale)"));
        assert!(vsrc.contains("WindowScale::attach(conn, win.root, win.window, scale)"));
        assert!(lsrc.contains("f.win_scale.on_event(&conn, &ev)"));
        assert!(lsrc.contains("v.win_scale.on_event(&conn, &ev)"));
    }
}
