//! Native Rust System Information (`nfua-msinfo-rs`) — 100% 1:1 parity with `nfua-msinfo`.
//!
//! Strictly read-only: never writes to system files, never requires root, hides secret-looking
//! environment variables and agent-session UUIDs everywhere.

mod hw;
mod info;
mod secrets;
mod ui;

use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::CursorManager;
use nfua_common_rs::xkb;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::info::{PageId, Src};
use crate::ui::{AppState, DragKind, FocusZone, HoverTarget, FONT_LOGICAL_PX, TITLE};

const APP: &str = "nfua-msinfo";
const FILES: &str = "msinfo";

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_F5: u32 = 0xffc2;

const HELP_TEXT: &str = "\
System Information, read-only.

    nfua-msinfo                      open System Information, or bring the open window up
    nfua-msinfo --category NAME      open (or switch the open window) at a category, e.g.
                                     \"Components\", \"Display\", \"Environment Variables\"
    nfua-msinfo --export FILE|- [--category NAME] [--json]
                                     write the report as text (or JSON) without a window;
                                     the whole tree or one category
    nfua-msinfo --list [--json]      the category tree
    nfua-msinfo --json [--category NAME]
                                     write the report as JSON to stdout without a window
    nfua-msinfo --status             JSON: running or not, pid, category shown, theme
    nfua-msinfo --do refresh         View > Refresh in the open window
    nfua-msinfo --quit               close the open window
    nfua-msinfo --standalone         run without single-instance socket/lock

Never changes anything: no root, no network, secret-looking environment values hidden.";

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "refresh",
        KeySpec::Action {
            help: "read everything again (View > Refresh)".to_string(),
        },
    );
    t
}

fn state_file() -> PathBuf {
    paths::config_dir(FILES)
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join("state.json")
}

fn stopped_state() -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
        st.insert(k, v);
    }
    st.insert("ui_style".into(), json!(ui::resolve_ui_style().as_str()));
    st
}

fn opt_value<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, i32> {
    if let Some(i) = args.iter().position(|a| a == name) {
        if i + 1 >= args.len() {
            eprintln!("{APP}: {name} needs a value");
            return Err(2);
        }
        Ok(Some(args[i + 1].as_str()))
    } else {
        Ok(None)
    }
}

fn run_do_hook(args: &[String], sock: &Path) -> i32 {
    if args.len() < 2 {
        eprintln!("{APP}: usage: {APP} --do ACTION");
        return cli::USAGE;
    }
    let action = args[1].as_str();
    if action != "refresh" {
        eprintln!("{APP}: unknown action {action:?} (known: refresh)");
        return cli::REFUSED;
    }
    match ipc::ask(sock, "DO refresh", Duration::from_secs(5)) {
        AskResult::Reply(r) if r.starts_with("OK") => {
            let tail = r[2..].trim();
            if !tail.is_empty() {
                println!("{tail}");
            }
            cli::OK
        }
        AskResult::Reply(r) => {
            eprintln!("{APP}: {}", r.trim().strip_prefix("ERR ").unwrap_or(r.trim()));
            cli::REFUSED
        }
        AskResult::NoServer => {
            eprintln!("{APP}: not running");
            cli::REFUSED
        }
        AskResult::NoReply => {
            eprintln!("{APP}: the running app did not answer");
            cli::REFUSED
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    shm_surface::configure_glibc_allocator();
    let code = run_cli();
    std::process::exit(code);
}

fn run_cli() -> i32 {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return 0;
    }
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("{APP} 0.1.0");
        return 0;
    }

    let sock = ipc::socket_path(APP, false);
    let keys = key_table();
    let cfg = state_file();

    if args.first().map(String::as_str) == Some("--do") {
        return run_do_hook(&args, &sock);
    }

    if let Some(first) = args.first() {
        if cli::HOOKS.contains(&first.as_str()) {
            let mut out = io::stdout();
            let mut err = io::stderr();
            if let Some(rc) = cli::run_hooks(
                &args,
                APP,
                &keys,
                Some(&sock),
                &cfg,
                true,
                stopped_state,
                || ipc::lock_pid(APP),
                &mut out,
                &mut err,
            ) {
                return rc;
            }
        }
    }

    let has_json = args.iter().any(|a| a == "--json");
    let standalone = args.iter().any(|a| a == "--standalone");

    if args.first().map(String::as_str) == Some("--list") {
        let flat = info::walk_tree(&info::tree());
        if has_json {
            let arr: Vec<Value> = flat
                .iter()
                .map(|fp| {
                    json!({
                        "name": fp.name,
                        "path": fp.path.join(" > "),
                        "depth": fp.depth,
                        "columns": fp.columns,
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&arr).unwrap_or_else(|_| "[]".into())
            );
        } else {
            for fp in &flat {
                println!("{}{}", "  ".repeat(fp.depth), fp.name);
            }
        }
        return 0;
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return 0;
    }

    let category = match opt_value(&args, "--category") {
        Ok(v) => v.map(ToString::to_string),
        Err(rc) => return rc,
    };
    let export_fn = match opt_value(&args, "--export") {
        Ok(v) => v.map(ToString::to_string),
        Err(rc) => return rc,
    };
    let shot_path = match opt_value(&args, "--shot") {
        Ok(v) => v.map(PathBuf::from),
        Err(rc) => return rc,
    };
    let find_init = match opt_value(&args, "--find") {
        Ok(v) => v.map(ToString::to_string),
        Err(rc) => return rc,
    };

    // Validate unknown flags
    let mut skip_next = false;
    for a in &args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            a.as_str(),
            "--category" | "--export" | "--shot" | "--find"
        ) {
            skip_next = true;
            continue;
        }
        if matches!(a.as_str(), "--json" | "--standalone" | "--list" | "--quit") {
            continue;
        }
        if a.starts_with('-') {
            eprintln!("{APP}: unknown argument {a} (see --help)");
            return 2;
        }
    }

    let cat_page = if let Some(ref cat) = category {
        match info::find_page_by_name(cat) {
            Some(fp) => Some(fp),
            None => {
                eprintln!("{APP}: no category {cat:?} (see --list)");
                return 2;
            }
        }
    } else {
        None
    };

    if let Some(ref fn_str) = export_fn {
        let mut src = Src::new(None);
        let start = cat_page.as_ref().map(|fp| fp.path.as_slice());
        let text = if has_json {
            info::export_json(&mut src, start)
        } else {
            info::export_text(&mut src, start)
        };
        if fn_str == "-" {
            let _ = io::stdout().write_all(text.as_bytes());
        } else if let Err(e) = fs::write(fn_str, text) {
            eprintln!("{APP}: cannot write {fn_str}: {e}");
            return 1;
        }
        return 0;
    }

    if has_json && shot_path.is_none() {
        let mut src = Src::new(None);
        let start = cat_page.as_ref().map(|fp| fp.path.as_slice());
        let text = info::export_json(&mut src, start);
        let _ = io::stdout().write_all(text.as_bytes());
        return 0;
    }

    // Single-instance hand-over when not standalone and not taking an offline shot
    let _lock = if !standalone && shot_path.is_none() {
        let show_msg = format!("SHOW\t{}", category.as_deref().unwrap_or(""));
        match ipc::ask(&sock, &show_msg, Duration::from_secs(5)) {
            AskResult::Reply(_) => return 0,
            AskResult::NoReply => {
                eprintln!("{APP}: the open System Information does not answer");
                return 1;
            }
            AskResult::NoServer => {}
        }
        match InstanceLock::acquire_at(&ipc::lock_path(APP), Duration::from_millis(60)) {
            Ok(Some(lk)) => Some(lk),
            Ok(None) => {
                return if ipc::hand_over(
                    &sock,
                    &show_msg,
                    Duration::from_secs(8),
                    Duration::from_secs(3),
                )
                .is_some()
                {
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

    run_gui(
        cat_page.map(|p| p.id),
        find_init,
        standalone,
        shot_path,
        &sock,
    )
}

fn load_splitter_width() -> f32 {
    let st = config::read(&state_file());
    if let Some(arr) = st.get("splitter").and_then(Value::as_array) {
        if let Some(first) = arr.first().and_then(Value::as_f64) {
            if first >= 80.0 {
                // Saved as logical pixels in Rust state (or physical; clamp cleanly)
                let scale = shm_surface::detect_scale_strict(None, 0).max(1.0) as f64;
                let logical = if first > 320.0 && scale >= 1.5 {
                    first / scale
                } else {
                    first
                };
                return (logical as f32).clamp(150.0, 440.0);
            }
        }
    }
    232.0
}

fn save_splitter_width(tree_w_logical: f32, right_w_logical: f32) {
    let mut changes = Map::new();
    changes.insert(
        "splitter".into(),
        json!([tree_w_logical.round() as i32, right_w_logical.round() as i32]),
    );
    let _ = config::merge_write(&state_file(), &changes, &[], false);
}

/// Set by SIGTERM / SIGINT: the main loop saves geometry and exits cleanly.
static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the self-pipe that wakes an idle `poll(2)` when a signal lands.
static SIG_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_stop_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    let fd = SIG_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = [1u8];
        // SAFETY: write(2) is async-signal-safe; the fd is a non-blocking pipe end.
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

/// Self-pipe for signal wake-ups; closed (and unregistered first) on drop.
struct SignalPipe {
    rd: i32,
    wr: i32,
}

impl SignalPipe {
    fn install() -> Option<Self> {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-int array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return None;
        }
        SIG_WAKE_FD.store(fds[1], Ordering::SeqCst);
        let handler: extern "C" fn(libc::c_int) = on_stop_signal;
        for sig in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: plain sigaction with an async-signal-safe handler.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = handler as usize;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
        }
        Some(Self { rd: fds[0], wr: fds[1] })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        // SAFETY: non-blocking read into a stack buffer.
        while unsafe { libc::read(self.rd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

impl Drop for SignalPipe {
    fn drop(&mut self) {
        SIG_WAKE_FD.store(-1, Ordering::SeqCst);
        // SAFETY: closing fds this struct owns.
        unsafe {
            libc::close(self.rd);
            libc::close(self.wr);
        }
    }
}

/// `poll(2)` timeout for one idle main-loop pass: sleep until an fd wakes us (`-1`) unless a
/// toast has to disappear, then exactly until it does.
fn idle_poll_ms(toast_left_ms: Option<u64>) -> i32 {
    match toast_left_ms {
        Some(left) => i32::try_from(left).unwrap_or(i32::MAX).max(1),
        None => -1,
    }
}

fn run_gui(
    initial_page: Option<PageId>,
    find_init: Option<String>,
    standalone: bool,
    shot_path: Option<PathBuf>,
    sock_path: &Path,
) -> i32 {
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{APP}: cannot connect to X11 display");
        return 1;
    };
    let geom_store = WindowGeomStore::for_app(FILES).ok();
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = if shot_path.is_none() {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let (light, accent) = ui::current_theme_mode();

    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: failed to initialize FreeType text engine");
        return 1;
    };
    let mut icons = IconLoader::new();

    let mut state = AppState::new(Src::new(None), scale, light, accent);
    state.tree_width_logical = load_splitter_width();
    if let Some(pid) = initial_page {
        state.show_page(pid);
    }
    if let Some(ref q) = find_init {
        state.find_visible = true;
        state.find_text = q.clone();
        state.find_cursor = q.len();
        state.find_next();
    }

    // Geometry store + zero-flicker window creation
    let def_w = ((960.0 * scale).round() as u32).max(560);
    let def_h = ((640.0 * scale).round() as u32).max(380);
    let min_w = ((560.0 * scale).round() as u32).max(360);
    let min_h = ((380.0 * scale).round() as u32).max(260);

    let saved = if shot_path.is_some() {
        SavedGeom::new(
            80,
            60,
            (1040.0 * scale).round() as u32,
            (680.0 * scale).round() as u32,
            false,
            scale,
        )
    } else {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(120, 80, def_w, def_h, false, scale))
    };
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        saved.x,
        saved.y,
        saved.w,
        saved.h,
        min_w,
        min_h,
    );

    let event_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE
        | EventMask::PROPERTY_CHANGE;

    let zwin = match window_geom::create_zero_flicker_window(
        &conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, event_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, zwin.window, i18n::tr(TITLE));
    window_geom::set_wm_class(&conn, zwin.window, APP, APP);
    let mut win_scale = WindowScale::attach(&conn, zwin.root, zwin.window, scale);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    state.render(&mut surf, &mut text);

    // Offline/direct screenshot mode (renders exact X11 SHM surface and exits cleanly)
    if let Some(ref out_png) = shot_path {
        if let Some(parent) = out_png.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let rc = match surf.save_png(out_png) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{APP}: save_png failed: {e}");
                1
            }
        };
        surf.release(&conn);
        let _ = conn.destroy_window(zwin.window);
        let _ = conn.free_gc(zwin.gc);
        return rc;
    }

    // Paint initial frame BEFORE mapping -> zero white flash / zero (0,0) jump!
    let _ = conn.map_window(zwin.window);
    let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
    window_geom::raise_and_activate(&conn, zwin.root, zwin.window);

    // XKB-aware connection: key states carry the active layout group, so the Find field types
    // Ukrainian letters on a Ukrainian layout (shortcuts keep using the group-0 keysym).
    let _ = xkb::enable_xkb_text_input(&conn);
    let pkeys = PhysicalKeys::from_connection(&conn);
    let sig_pipe = SignalPipe::install();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clipboard = ClipboardManager::new(&conn).ok();
    let mut server = if !standalone {
        LineServer::bind(sock_path).ok().flatten()
    } else {
        None
    };

    // Watch ~/.config/nfua/shell/theme.json, fonts.json, and locale.json for live updates
    let mut watcher =
        FileWatcher::new(&[theme::theme_file(), theme::fonts_file(), i18n::locale_file()]).ok();

    let keys = key_table();
    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut running = true;
    let mut dirty = false;
    let mut need_present = false;

    let mut stashed_ev: Option<Event> = None;
    while running {
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        // 1. Poll IPC commands
        if let Some(ref mut srv) = server {
            let mut should_quit = false;
            let mut do_refresh = false;
            let mut show_cat: Option<String> = None;

            srv.poll_once(|line, _pid| {
                let status_fn = || {
                    let mut st = Map::new();
                    st.insert("visible".into(), json!(true));
                    st.insert("category".into(), json!(state.current_path_string()));
                    st.insert("rows".into(), json!(state.current_rows.len()));
                    st.insert("cached".into(), json!(state.cache.len()));
                    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
                        st.insert(k, v);
                    }
                    st.insert("ui_style".into(), json!(state.ui_style.as_str()));
                    st
                };
                if let Some(r) = cli::serve_hook(line, &keys, Map::new, |_k, _v| Ok(()), status_fn) {
                    return Some(r);
                }
                if line == "DO refresh" {
                    do_refresh = true;
                    return Some("OK".to_string());
                }
                if line.starts_with("SHOW") {
                    let cat = line.split_once('\t').map(|(_, c)| c).unwrap_or("");
                    show_cat = Some(cat.to_string());
                    return Some("OK".to_string());
                }
                if line == "QUIT" {
                    should_quit = true;
                    return Some("OK".to_string());
                }
                if line == "PING" {
                    return Some("OK".to_string());
                }
                Some("ERR unknown command".to_string())
            });

            if do_refresh {
                state.refresh();
                dirty = true;
            }
            if let Some(cat) = show_cat {
                if !cat.is_empty() {
                    state.show_page_by_name(&cat);
                }
                window_geom::raise_and_activate(&conn, zwin.root, zwin.window);
                dirty = true;
            }
            if should_quit {
                break;
            }
        }

        // 2. Poll live theme.json / fonts.json / locale.json changes
        if let Some(ref mut w) = watcher {
            if !w.drain_changes().is_empty() {
                let _ = i18n::reload_active_locale();
                let (new_light, new_accent) = ui::current_theme_mode();
                let new_style = ui::resolve_ui_style();
                text.reload_smoothing();
                state.light = new_light;
                state.accent = new_accent;
                state.ui_style = new_style;
                state.hero_cards = None;
                state.col_widths_auto_fitted = false;
                state.col_widths.clear();
                let cur = state.current_page;
                state.show_page(cur);
                window_geom::set_window_title(&conn, zwin.window, i18n::tr(TITLE));
                dirty = true;
            }
        }

        // 3. Drain all queued X11 events (coalescing motion & resize)
        let mut last_motion: Option<(i32, i32)> = None;
        let mut resize_to: Option<(u32, u32)> = None;
        let mut pending_action: Option<String> = None;

        while let Some(ev) = stashed_ev.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new;
                state.scale = scale;
                icons.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                let min_w = ((560.0 * scale).round() as u32).max(360);
                let min_h = ((380.0 * scale).round() as u32).max(260);
                let mut hints = [0u32; 18];
                hints[0] = 1 << 4; // PMinSize
                hints[5] = min_w;
                hints[6] = min_h;
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    zwin.window,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                );
                state.tree_scroll_y = ((state.tree_scroll_y as f32) * ratio).round().max(0.0) as i32;
                state.table_scroll_y = ((state.table_scroll_y as f32) * ratio).round().max(0.0) as i32;
                state.table_scroll_x = ((state.table_scroll_x as f32) * ratio).round().max(0.0) as i32;
                state.drag = DragKind::None;
                state.hover = HoverTarget::None;
                dirty = true;
            }
            match ev {
                Event::Expose(e) if e.window == zwin.window && e.count == 0 => {
                    need_present = true;
                }
                Event::ConfigureNotify(c) if c.window == zwin.window => {
                    let nw = (c.width as u32).max(1);
                    let nh = (c.height as u32).max(1);
                    if nw != cur_w || nh != cur_h {
                        resize_to = Some((nw, nh));
                    }
                }
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.type_ == zwin.wm_protocols {
                        let d = cm.data.as_data32();
                        if d[0] == zwin.wm_delete_window {
                            running = false;
                        }
                    }
                }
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
                Event::LeaveNotify(_) => {
                    if state.hover != HoverTarget::None {
                        state.hover = HoverTarget::None;
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    last_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::ButtonPress(b) if b.event == zwin.window => {
                    let (bx, by) = (b.event_x as i32, b.event_y as i32);
                    // Mouse wheel
                    if WheelCoalescer::dir_from_button(b.detail).is_some() {
                        let shift = b.state.contains(KeyButMask::SHIFT);
                        let (rows, horizontal) = match b.detail {
                            4 => (-1, shift),
                            5 => (1, shift),
                            6 => (-1, true),
                            7 => (1, true),
                            _ => (0, false),
                        };
                        if rows != 0 && state.wheel_scroll(bx, by, rows, horizontal) {
                            dirty = true;
                        }
                        continue;
                    }

                    // Right-click in table -> context menu
                    if b.detail == 3 && state.layout.table_body.contains(bx, by) {
                        let row_h = state.table_row_h();
                        let ri = ((by - state.layout.table_body.y + state.table_scroll_y) / row_h) as usize;
                        let hit_row = if ri < state.current_rows.len() {
                            if !state.selected_rows.contains(&ri) {
                                state.selected_rows.clear();
                                state.selected_rows.insert(ri);
                                state.current_row = Some(ri);
                                state.anchor_row = Some(ri);
                            }
                            state.focus = FocusZone::Table;
                            state.render(&mut surf, &mut text);
                            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                            let _ = conn.flush();
                            Some(ri)
                        } else {
                            None
                        };
                        let items = state.table_context_items(hit_row);
                        let mut repaint = || {
                            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                            let _ = conn.flush();
                        };
                        if let Some(act) = context_menu::show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut icons,
                            &items,
                            b.root_x as i32,
                            b.root_y as i32,
                            state.scale,
                            None,
                            Some(state.light),
                            Some(&mut repaint),
                        ) {
                            pending_action = Some(act);
                        }
                        dirty = true;
                        continue;
                    }

                    if b.detail == 1 {
                        // 1. Header Bar buttons & live search input
                        if state.layout.btn_more.contains(bx, by) {
                            state.pressed_btn = HoverTarget::MoreBtn;
                            state.render(&mut surf, &mut text);
                            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                            let _ = conn.flush();
                            if let Some(act) = state.open_more_menu(
                                &conn,
                                screen_num,
                                zwin.window,
                                zwin.gc,
                                zwin.depth,
                                &mut surf,
                                &mut text,
                                &mut icons,
                            ) {
                                pending_action = Some(act);
                            }
                            state.pressed_btn = HoverTarget::None;
                            dirty = true;
                            continue;
                        }
                        if state.layout.btn_copy.contains(bx, by) {
                            state.pressed_btn = HoverTarget::CopyBtn;
                            dirty = true;
                            continue;
                        }
                        if state.layout.btn_export.contains(bx, by) {
                            state.pressed_btn = HoverTarget::ExportBtn;
                            dirty = true;
                            continue;
                        }
                        if state.layout.btn_refresh.contains(bx, by) {
                            state.pressed_btn = HoverTarget::RefreshBtn;
                            dirty = true;
                            continue;
                        }
                        if state.layout.find_clear_btn.contains(bx, by) {
                            state.find_text.clear();
                            state.find_cursor = 0;
                            state.find_sel_anchor = None;
                            state.reset_find();
                            state.focus = FocusZone::FindEdit;
                            dirty = true;
                            continue;
                        }
                        if state.layout.find_edit.contains(bx, by) {
                            state.find_visible = true;
                            state.focus = FocusZone::FindEdit;
                            let pos = find_char_index_at_x(&state, &mut text, bx);
                            if b.state.contains(KeyButMask::SHIFT) {
                                if state.find_sel_anchor.is_none() {
                                    state.find_sel_anchor = Some(state.find_cursor);
                                }
                            } else {
                                state.find_sel_anchor = Some(pos);
                            }
                            state.find_cursor = pos;
                            state.drag = DragKind::FindSelect;
                            dirty = true;
                            continue;
                        }
                        // 2. Search filter strip controls (when visible)
                        if state.find_visible {
                            if state.layout.find_btn.contains(bx, by) {
                                state.pressed_btn = HoverTarget::FindBtn;
                                dirty = true;
                                continue;
                            } else if state.layout.close_find_btn.contains(bx, by) {
                                state.pressed_btn = HoverTarget::CloseFindBtn;
                                dirty = true;
                                continue;
                            } else if state.layout.chk_selected.contains(bx, by) {
                                state.find_only_selected = !state.find_only_selected;
                                state.reset_find();
                                dirty = true;
                                continue;
                            } else if state.layout.chk_names.contains(bx, by) {
                                state.find_only_names = !state.find_only_names;
                                state.reset_find();
                                dirty = true;
                                continue;
                            }
                        }
                        // 3. Splitter drag
                        if state.layout.splitter.contains(bx, by) {
                            state.drag = DragKind::Splitter;
                            continue;
                        }
                        // 4. Hero Hardware Card click-to-copy
                        if state.layout.has_hero_cards {
                            if let Some(ci) = state
                                .layout
                                .hero_cards
                                .iter()
                                .position(|r| r.contains(bx, by))
                            {
                                state.pressed_btn = HoverTarget::HeroCard(ci);
                                dirty = true;
                                continue;
                            }
                        }
                        // 5. Column divider drag
                        if let Some(col_idx) = state.col_divider_at(bx, by) {
                            let ws = state.rendered_col_widths();
                            state.col_widths = ws.clone();
                            state.drag = DragKind::ColResize {
                                col: col_idx,
                                start_x: bx,
                                start_w: ws[col_idx],
                            };
                            continue;
                        }
                        // 5b. Header click sorts list pages
                        if let Some(ci) = state.header_col_at(bx, by) {
                            if state.toggle_sort(ci) {
                                dirty = true;
                            }
                            continue;
                        }
                        // 6. Scrollbar clicks
                        if let Some((grab_offset, jumped)) = state
                            .layout
                            .tree_vscroll
                            .and_then(|sb| sb.on_press(bx, by))
                        {
                            if let Some(j) = jumped {
                                state.tree_scroll_y = j;
                            }
                            state.drag = DragKind::TreeVScroll { grab_offset };
                            dirty = true;
                            continue;
                        }
                        if let Some((grab_offset, jumped)) = state
                            .layout
                            .table_vscroll
                            .and_then(|sb| sb.on_press(bx, by))
                        {
                            if let Some(j) = jumped {
                                state.table_scroll_y = j;
                            }
                            state.drag = DragKind::TableVScroll { grab_offset };
                            dirty = true;
                            continue;
                        }
                        if state.layout.table_hscroll.contains(bx, by) {
                            let th = state.layout.table_hscroll;
                            let total_w: i32 = state.rendered_col_widths().iter().sum();
                            let thumb = state.hscroll_thumb(th, total_w, state.layout.table_body.w, state.table_scroll_x);
                            let grab_offset = if bx >= thumb.x && bx < thumb.x + thumb.w {
                                bx - thumb.x
                            } else {
                                let grab = thumb.w / 2;
                                let max_s = (total_w - state.layout.table_body.w).max(1);
                                let travel = (th.w - thumb.w).max(1);
                                let pos = (bx - grab - th.x).clamp(0, travel);
                                state.table_scroll_x =
                                    ((pos as f64 / travel as f64) * max_s as f64).round() as i32;
                                grab
                            };
                            state.drag = DragKind::TableHScroll { grab_offset };
                            dirty = true;
                            continue;
                        }
                        // 7. Tree click
                        if state.layout.tree_inner.contains(bx, by) {
                            state.focus = FocusZone::Tree;
                            let row_h = state.tree_row_h();
                            let idx = ((by - state.layout.tree_inner.y + state.tree_scroll_y) / row_h) as usize;
                            let vis = state.visible_tree_nodes();
                            if let Some(&pid) = vis.get(idx) {
                                let has_ch = state.page(pid).has_children;
                                if state.tree_chevron_hit(pid, bx) {
                                    if state.expanded.contains(&pid) {
                                        state.expanded.remove(&pid);
                                    } else {
                                        state.expanded.insert(pid);
                                    }
                                } else {
                                    let is_dbl = state
                                        .last_tree_click
                                        .map(|(lp, t)| lp == pid && t.elapsed() < Duration::from_millis(400))
                                        .unwrap_or(false);
                                    state.last_tree_click = Some((pid, Instant::now()));
                                    if is_dbl && has_ch {
                                        if state.expanded.contains(&pid) {
                                            state.expanded.remove(&pid);
                                        } else {
                                            state.expanded.insert(pid);
                                        }
                                    }
                                    if state.current_page != pid {
                                        state.show_page(pid);
                                    }
                                }
                            }
                            dirty = true;
                            continue;
                        }
                        // 8. Inline row "Copy" pill button, else table row click (single = select, double = copy value)
                        if let Some((ri, r)) = state.layout.row_copy_btn {
                            if r.contains(bx, by) {
                                state.pressed_btn = HoverTarget::RowCopyBtn(ri);
                                dirty = true;
                                continue;
                            }
                        }
                        if state.layout.table_body.contains(bx, by) {
                            state.focus = FocusZone::Table;
                            let row_h = state.table_row_h();
                            let ri = ((by - state.layout.table_body.y + state.table_scroll_y) / row_h) as usize;
                            if ri < state.current_rows.len() {
                                let ctrl = b.state.contains(KeyButMask::CONTROL);
                                let shift = b.state.contains(KeyButMask::SHIFT);
                                if shift {
                                    let anc = state.anchor_row.unwrap_or(ri);
                                    let (lo, hi) = (anc.min(ri), anc.max(ri));
                                    if !ctrl {
                                        state.selected_rows.clear();
                                    }
                                    for r in lo..=hi {
                                        state.selected_rows.insert(r);
                                    }
                                    state.current_row = Some(ri);
                                } else if ctrl {
                                    if state.selected_rows.contains(&ri) {
                                        state.selected_rows.remove(&ri);
                                    } else {
                                        state.selected_rows.insert(ri);
                                    }
                                    state.current_row = Some(ri);
                                    state.anchor_row = Some(ri);
                                } else {
                                    let is_dbl = state
                                        .last_table_click
                                        .map(|(lr, t)| lr == ri && t.elapsed() < Duration::from_millis(400))
                                        .unwrap_or(false);
                                    state.last_table_click = Some((ri, Instant::now()));
                                    state.selected_rows.clear();
                                    state.selected_rows.insert(ri);
                                    state.current_row = Some(ri);
                                    state.anchor_row = Some(ri);
                                    if is_dbl {
                                        pending_action = Some("copy_value".to_string());
                                    }
                                }
                            }
                            dirty = true;
                            continue;
                        }
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let (bx, by) = (b.event_x as i32, b.event_y as i32);
                    match state.pressed_btn {
                        HoverTarget::CopyBtn if state.layout.btn_copy.contains(bx, by) => {
                            pending_action = Some("copy_header".to_string());
                        }
                        HoverTarget::ExportBtn if state.layout.btn_export.contains(bx, by) => {
                            pending_action = Some("export".to_string());
                        }
                        HoverTarget::RefreshBtn if state.layout.btn_refresh.contains(bx, by) => {
                            pending_action = Some("refresh".to_string());
                        }
                        HoverTarget::HeroCard(ci)
                            if state.layout.has_hero_cards
                                && state.layout.hero_cards[ci].contains(bx, by) =>
                        {
                            pending_action = Some(format!("copy_hero:{ci}"));
                        }
                        HoverTarget::FindBtn if state.layout.find_btn.contains(bx, by) => {
                            state.find_next();
                        }
                        HoverTarget::CloseFindBtn if state.layout.close_find_btn.contains(bx, by) => {
                            state.close_find();
                        }
                        HoverTarget::RowCopyBtn(ri)
                            if state
                                .layout
                                .row_copy_btn
                                .is_some_and(|(i, r)| i == ri && r.contains(bx, by)) =>
                        {
                            pending_action = Some(format!("copy_row:{ri}"));
                        }
                        _ => {}
                    }
                    state.pressed_btn = HoverTarget::None;
                    if matches!(state.drag, DragKind::FindSelect)
                        && state.find_sel_anchor == Some(state.find_cursor)
                    {
                        state.find_sel_anchor = None;
                    }
                    state.drag = DragKind::None;
                    dirty = true;
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let alt = k.state.contains(KeyButMask::MOD1);
                    let g0 = pkeys.group0_keysym(k.detail);
                    let ks = pkeys.shifted_keysym(k.detail, shift);

                    if alt && g0 == 0xffc1 {
                        // Alt+F4
                        running = false;
                        continue;
                    }
                    if ctrl && !alt {
                        let ch_low = char::from_u32(g0).map(|c| c.to_ascii_lowercase());
                        match ch_low {
                            Some('f') => {
                                state.open_find();
                                dirty = true;
                                continue;
                            }
                            Some('c') => {
                                pending_action = Some("copy".to_string());
                                continue;
                            }
                            Some('a') => {
                                pending_action = Some("selectall".to_string());
                                continue;
                            }
                            Some('x') if state.focus == FocusZone::FindEdit => {
                                let txt = state.copy_text();
                                if !txt.is_empty() {
                                    if let Some(ref mut cb) = clipboard {
                                        cb.set_text(&conn, zwin.window, txt);
                                    }
                                    state.find_delete_selection();
                                    dirty = true;
                                }
                                continue;
                            }
                            Some('v') if state.focus == FocusZone::FindEdit => {
                                if let Some(ref mut cb) = clipboard {
                                    if let Some(pasted) =
                                        cb.read_text(&conn, zwin.window, false, Duration::from_millis(200))
                                    {
                                        state.find_insert_str(&pasted);
                                        dirty = true;
                                    }
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }

                    if g0 == XK_F5 {
                        state.refresh();
                        dirty = true;
                        continue;
                    }

                    if g0 == XK_TAB {
                        state.focus = match state.focus {
                            FocusZone::Tree => FocusZone::Table,
                            FocusZone::Table => FocusZone::FindEdit,
                            FocusZone::FindEdit => FocusZone::Tree,
                        };
                        dirty = true;
                        continue;
                    }

                    match state.focus {
                        FocusZone::FindEdit => {
                            if ks == XK_ESCAPE {
                                state.close_find();
                                dirty = true;
                            } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                                state.find_next();
                                dirty = true;
                            } else if ks == XK_BACKSPACE {
                                if !state.find_delete_selection() && state.find_cursor > 0 {
                                    if let Some((prev, _)) = state.find_text[..state.find_cursor].char_indices().next_back() {
                                        state.find_text.replace_range(prev..state.find_cursor, "");
                                        state.find_cursor = prev;
                                        state.reset_find();
                                    }
                                }
                                dirty = true;
                            } else if ks == XK_DELETE {
                                if !state.find_delete_selection() && state.find_cursor < state.find_text.len() {
                                    if let Some(ch) = state.find_text[state.find_cursor..].chars().next() {
                                        state.find_text.replace_range(
                                            state.find_cursor..state.find_cursor + ch.len_utf8(),
                                            "",
                                        );
                                        state.reset_find();
                                    }
                                }
                                dirty = true;
                            } else if ks == XK_LEFT {
                                if shift {
                                    if state.find_sel_anchor.is_none() {
                                        state.find_sel_anchor = Some(state.find_cursor);
                                    }
                                } else {
                                    state.find_sel_anchor = None;
                                }
                                if let Some((prev, _)) = state.find_text[..state.find_cursor].char_indices().next_back() {
                                    state.find_cursor = prev;
                                }
                                dirty = true;
                            } else if ks == XK_RIGHT {
                                if shift {
                                    if state.find_sel_anchor.is_none() {
                                        state.find_sel_anchor = Some(state.find_cursor);
                                    }
                                } else {
                                    state.find_sel_anchor = None;
                                }
                                if let Some(ch) = state.find_text[state.find_cursor..].chars().next() {
                                    state.find_cursor += ch.len_utf8();
                                }
                                dirty = true;
                            } else if ks == XK_HOME {
                                if shift {
                                    if state.find_sel_anchor.is_none() {
                                        state.find_sel_anchor = Some(state.find_cursor);
                                    }
                                } else {
                                    state.find_sel_anchor = None;
                                }
                                state.find_cursor = 0;
                                dirty = true;
                            } else if ks == XK_END {
                                if shift {
                                    if state.find_sel_anchor.is_none() {
                                        state.find_sel_anchor = Some(state.find_cursor);
                                    }
                                } else {
                                    state.find_sel_anchor = None;
                                }
                                state.find_cursor = state.find_text.len();
                                dirty = true;
                            } else if !ctrl && !alt {
                                if let Some(ch) = ui::typed_char(&conn, k.detail, u16::from(k.state))
                                    .or_else(|| ui::keysym_to_char(ks))
                                {
                                    let mut buf = [0u8; 4];
                                    state.find_insert_str(ch.encode_utf8(&mut buf));
                                    dirty = true;
                                }
                            }
                        }
                        FocusZone::Tree => {
                            let vis = state.visible_tree_nodes();
                            let cur_idx = vis.iter().position(|&id| id == state.current_page).unwrap_or(0);
                            match ks {
                                XK_UP if cur_idx > 0 => {
                                    state.show_page(vis[cur_idx - 1]);
                                    dirty = true;
                                }
                                XK_DOWN if cur_idx + 1 < vis.len() => {
                                    state.show_page(vis[cur_idx + 1]);
                                    dirty = true;
                                }
                                XK_HOME if !vis.is_empty() => {
                                    state.show_page(vis[0]);
                                    dirty = true;
                                }
                                XK_END if !vis.is_empty() => {
                                    state.show_page(*vis.last().unwrap());
                                    dirty = true;
                                }
                                XK_RIGHT => {
                                    let pid = state.current_page;
                                    if state.page(pid).has_children {
                                        if !state.expanded.contains(&pid) {
                                            state.expanded.insert(pid);
                                        } else if cur_idx + 1 < vis.len() {
                                            state.show_page(vis[cur_idx + 1]);
                                        }
                                        dirty = true;
                                    }
                                }
                                XK_LEFT => {
                                    let pid = state.current_page;
                                    if state.page(pid).has_children && state.expanded.contains(&pid) {
                                        state.expanded.remove(&pid);
                                        dirty = true;
                                    } else if let Some(par) = state.page(pid).parent_id {
                                        state.show_page(par);
                                        dirty = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        FocusZone::Table => {
                            let n = state.current_rows.len();
                            if n > 0 {
                                let page_rows = (state.layout.table_body.h / state.table_row_h()).max(1) as usize;
                                let next_row = match ks {
                                    XK_UP => Some(state.current_row.unwrap_or(0).saturating_sub(1)),
                                    XK_DOWN => Some((state.current_row.map(|r| r + 1).unwrap_or(0)).min(n - 1)),
                                    XK_PAGE_UP => Some(state.current_row.unwrap_or(0).saturating_sub(page_rows)),
                                    XK_PAGE_DOWN => Some((state.current_row.unwrap_or(0) + page_rows).min(n - 1)),
                                    XK_HOME => Some(0),
                                    XK_END => Some(n - 1),
                                    _ => None,
                                };
                                if let Some(nr) = next_row {
                                    if !shift {
                                        state.selected_rows.clear();
                                        state.selected_rows.insert(nr);
                                        state.anchor_row = Some(nr);
                                    } else {
                                        let anc = state.anchor_row.unwrap_or(nr);
                                        state.selected_rows = (anc.min(nr)..=anc.max(nr)).collect();
                                    }
                                    state.current_row = Some(nr);
                                    state.ensure_table_row_visible(nr);
                                    dirty = true;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced resize
        if let Some((nw, nh)) = resize_to {
            cur_w = nw;
            cur_h = nh;
            surf.ensure_size(&conn, nw, nh);
            dirty = true;
        }

        // Apply coalesced motion
        if let Some((mx, my)) = last_motion {
            match state.drag {
                DragKind::Splitter => {
                    let logical = (mx as f32 / state.scale)
                        .clamp(150.0, (cur_w as f32 / state.scale - 260.0).max(150.0));
                    if (logical - state.tree_width_logical).abs() >= 0.5 {
                        state.tree_width_logical = logical;
                        dirty = true;
                    }
                }
                DragKind::ColResize { col, start_x, start_w } => {
                    let nw = (start_w + (mx - start_x)).max(state.px(60.0));
                    if let Some(slot) = state.col_widths.get_mut(col) {
                        if *slot != nw {
                            *slot = nw;
                            dirty = true;
                        }
                    }
                }
                DragKind::TreeVScroll { grab_offset } => {
                    if let Some(sb) = state.layout.tree_vscroll {
                        state.tree_scroll_y = sb.drag_scroll(my, grab_offset);
                        dirty = true;
                    }
                }
                DragKind::TableVScroll { grab_offset } => {
                    if let Some(sb) = state.layout.table_vscroll {
                        state.table_scroll_y = sb.drag_scroll(my, grab_offset);
                        dirty = true;
                    }
                }
                DragKind::TableHScroll { grab_offset } => {
                    let th = state.layout.table_hscroll;
                    let total_w: i32 = state.rendered_col_widths().iter().sum();
                    let thumb = state.hscroll_thumb(th, total_w, state.layout.table_body.w, state.table_scroll_x);
                    let max_s = (total_w - state.layout.table_body.w).max(1);
                    let travel = (th.w - thumb.w).max(1);
                    let pos = (mx - grab_offset - th.x).clamp(0, travel);
                    state.table_scroll_x =
                        ((pos as f64 / travel as f64) * max_s as f64).round() as i32;
                    dirty = true;
                }
                DragKind::FindSelect => {
                    let pos = find_char_index_at_x(&state, &mut text, mx);
                    if pos != state.find_cursor {
                        state.find_cursor = pos;
                        dirty = true;
                    }
                }
                DragKind::None => {
                    if state.update_hover(mx, my) {
                        dirty = true;
                    }
                }
            }
            cursors.set(&conn, zwin.window, state.cursor_for(mx, my));
        }

        // Execute menu / shortcut action
        if let Some(act) = pending_action {
            match act.as_str() {
                "close" => running = false,
                "copy" => {
                    let txt = state.copy_text();
                    if !txt.is_empty() {
                        if let Some(ref mut cb) = clipboard {
                            cb.set_text(&conn, zwin.window, txt);
                        }
                        state.set_toast(i18n::tr("Copied to clipboard"));
                        dirty = true;
                    }
                }
                "copy_header" => {
                    let mut txt = state.copy_text();
                    if txt.is_empty() {
                        txt = state.copy_page_summary();
                    }
                    if !txt.is_empty() {
                        if let Some(ref mut cb) = clipboard {
                            cb.set_text(&conn, zwin.window, txt);
                        }
                        state.set_toast(i18n::tr("Copied to clipboard"));
                        dirty = true;
                    }
                }
                "copy_value" => {
                    let txt = state.copy_selected_value();
                    if !txt.is_empty() {
                        if let Some(ref mut cb) = clipboard {
                            cb.set_text(&conn, zwin.window, txt);
                        }
                        state.set_toast(i18n::tr("Copied value"));
                        dirty = true;
                    }
                }
                "selectall" => {
                    state.select_all();
                    dirty = true;
                }
                "find" => {
                    state.open_find();
                    dirty = true;
                }
                "summary" => {
                    state.show_page(PageId::SystemSummary);
                    dirty = true;
                }
                "refresh" => {
                    state.refresh();
                    state.set_toast(i18n::tr("Refreshed"));
                    dirty = true;
                }
                "about" => {
                    state.show_about(
                        &conn,
                        screen_num,
                        zwin.window,
                        zwin.gc,
                        zwin.depth,
                        &surf,
                        &mut text,
                    );
                    dirty = true;
                }
                "export" => {
                    let def = paths::home_dir().join("msinfo.txt");
                    let def_str = def.to_string_lossy().into_owned();
                    let mut repaint = || {
                        let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                        let _ = conn.flush();
                    };
                    if let Some(dest) = ui::show_export_dialog(
                        &conn,
                        screen_num,
                        zwin.window,
                        &mut text,
                        state.scale,
                        state.light,
                        &state.accent,
                        &def_str,
                        &mut repaint,
                    ) {
                        let start = state.current_page_def().path.clone();
                        let report = info::export_text(&mut state.src, Some(&start));
                        match fs::write(&dest, report) {
                            Ok(()) => state.set_toast(i18n::tr("Report exported")),
                            Err(e) => {
                                eprintln!("{APP}: export to {} failed: {e}", dest.display());
                                let err_msg = if i18n::current_locale() == "en" {
                                    format!("Export failed: {e}")
                                } else {
                                    format!("{}: {e}", i18n::tr("Error"))
                                };
                                state.set_error_toast(err_msg);
                            }
                        }
                    }
                    dirty = true;
                }
                other => {
                    if let Some(pid) = other.strip_prefix("modules:") {
                        state.show_modules_for_pid(pid.to_string());
                        dirty = true;
                    } else if let Some(ri_s) = other.strip_prefix("copy_row:") {
                        if let Ok(ri) = ri_s.parse::<usize>() {
                            let txt = state.copy_single_row_text(ri);
                            if !txt.is_empty() {
                                state.selected_rows.clear();
                                state.selected_rows.insert(ri);
                                state.current_row = Some(ri);
                                state.anchor_row = Some(ri);
                                if let Some(ref mut cb) = clipboard {
                                    cb.set_text(&conn, zwin.window, txt);
                                }
                                state.set_toast(i18n::tr("Copied row"));
                                dirty = true;
                            }
                        }
                    } else if let Some(idx_s) = other.strip_prefix("copy_hero:") {
                        if let Ok(idx) = idx_s.parse::<usize>() {
                            let txt = state.hero_copy_text(idx);
                            if !txt.is_empty() {
                                if let Some(ref mut cb) = clipboard {
                                    cb.set_text(&conn, zwin.window, txt);
                                }
                                state.set_toast(if i18n::current_locale() == "en" {
                                    "Copied spec"
                                } else {
                                    i18n::tr("Copied")
                                });
                                dirty = true;
                            }
                        }
                    }
                }
            }
        }

        if state.expire_toast() {
            dirty = true;
        }

        if dirty {
            state.render(&mut surf, &mut text);
            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
            let _ = conn.flush();
            dirty = false;
            need_present = false;
        } else if need_present {
            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
            let _ = conn.flush();
            need_present = false;
        }

        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // An event x11rb already read off the socket (during render / clipboard replies) would
        // not make the fd readable again: handle it now instead of sleeping on it.
        stashed_ev = match conn.poll_for_event() {
            Ok(ev) => ev,
            Err(e) => {
                eprintln!("{APP}: X11 connection lost: {e}");
                break;
            }
        };
        let timeout = if stashed_ev.is_some() {
            0
        } else {
            idle_poll_ms(state.toast_remaining_ms())
        };

        // Wait on X11 + IPC + inotify + signal fds: no fixed tick, so an idle window costs
        // zero wakeups (the only timer is a visible toast's expiry).
        let mut pfds = Vec::with_capacity(7);
        pfds.push(libc::pollfd {
            fd: conn.stream().as_raw_fd(),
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
        if let Some(ref sp) = sig_pipe {
            pfds.push(libc::pollfd {
                fd: sp.rd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // SAFETY: `pfds` is a live Vec of initialized pollfd structs.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        if let Some(ref sp) = sig_pipe {
            sp.drain();
        }
        // X server gone (socket hung up with nothing left to read): exit instead of spinning.
        if rc > 0
            && pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            && pfds[0].revents & libc::POLLIN == 0
        {
            break;
        }
    }

    // Save window geometry & splitter state cleanly on exit
    if let Some(ref store) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, zwin.root, zwin.window) {
            let maxd = window_geom::is_maximized(&conn, zwin.window);
            let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }
    let right_logical = ((cur_w as f32 / scale) - state.tree_width_logical).max(160.0);
    save_splitter_width(state.tree_width_logical, right_logical);

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(zwin.window);
    let _ = conn.free_gc(zwin.gc);
    let _ = conn.flush();
    0
}

fn find_char_index_at_x(state: &AppState, text: &mut TextEngine, click_x: i32) -> usize {
    let base_x = state.find_text_origin_x();
    let rel = click_x - base_x;
    if rel <= 0 {
        return 0;
    }
    let mut best = 0usize;
    let mut best_dist = rel;
    for (idx, ch) in state.find_text.char_indices() {
        let end = idx + ch.len_utf8();
        let w = text.measure_width(&state.find_text[..end], FONT_LOGICAL_PX, state.scale, FontRole::UiRegular);
        let d = (rel - w).abs();
        if d <= best_dist {
            best_dist = d;
            best = end;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    struct TestLocaleGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev: String,
    }

    impl Drop for TestLocaleGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.prev);
        }
    }

    fn test_locale_guard(code: &str) -> TestLocaleGuard {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = i18n::active_locale();
        let _ = i18n::set_active_locale(code);
        TestLocaleGuard { _lock: lock, prev }
    }

    fn fake_root(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-msinfo-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_rel(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel.trim_start_matches('/'));
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(p, body).unwrap();
    }

    #[test]
    fn test_secrets_and_session_scrubbing() {
        let cases = [
            ("GITHUB_TOKEN", "x", true),
            ("DB_PASSWORD", "x", true),
            ("XAUTHORITY", "/run/x", true),
            ("AWS_SECRET_ACCESS_KEY", "x", true),
            ("KEYBOARD", "us", false),
            ("EDITOR", "vim", false),
            ("RANDOM", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", true),
            ("PATH", "/usr/bin:/bin:/usr/local/bin:/home/user/.local/bin", false),
            ("URL", "https://x/?token=1", true),
            ("HA", "~/.config/homeassistant/token", true),
            ("LANG", "en_US.UTF-8", false),
            ("SSH_AUTH_SOCK", "/run/ssh", true),
            ("CLAUDE_CODE_SESSION_ID", "e85df423-fb32", true),
            ("XDG_SESSION_ID", "2", true),
            ("SESSIONID", "abc", true),
            ("XDG_SESSION_TYPE", "x11", false),
            ("CLAUDE_CODE_USER_EMAIL", "someone@example.org", true),
            ("BAGGAGE", "a=b", true),
            ("INVOCATION_ID", "0123", true),
            ("APP_ACCOUNT_UUID", "x", true),
            ("NOTES", "mail me at someone@example.org", true),
            ("HDR", "env=prod,trace_id=ab12", true),
            ("MAIL", "/var/mail/user", false),
            ("UNIT", "getty@tty1.service", false),
            ("KEYMAP", "us", false),
            ("UUID_TOOL", "/usr/bin/uuidgen", true),
        ];
        for (k, v, want) in cases {
            assert_eq!(secrets::is_secret(k, v), want, "is_secret({k}, {v})");
        }

        assert!(secrets::session_var("CLAUDE_CODE_SESSION_ID"));
        assert!(secrets::session_var("CLAUDECODE"));
        assert!(secrets::session_var("claude_x"));
        assert!(secrets::session_var("ANTIGRAVITY_AGENT"));
        assert!(secrets::session_var("AGY_SESSION"));
        assert!(!secrets::session_var("XCLAUDE"));
        assert!(secrets::session_var("ANTHROPIC_API_KEY"));
        assert!(secrets::session_var("OPENAI_API_KEY"));
        assert!(secrets::session_var("GEMINI_CLI_IDE_PORT"));
        assert!(secrets::session_var("CODEX_SANDBOX"));
        assert!(!secrets::session_var("EDITOR"));

        let sid = "e85df423-fb32-4cdc-8f00-e1cf98d0a930";
        let mut env = BTreeMap::new();
        env.insert("APP_SESSION_ID".into(), sid.into());
        env.insert("APP_NOTES_DIR".into(), format!("/tmp/app/{sid}/started"));
        env.insert("XDG_SESSION_ID".into(), "2".into());
        env.insert("PATH".into(), "/usr/2/bin".into());
        env.insert("EDITOR".into(), "vim".into());
        let shown = secrets::hide_secrets(&env);
        assert_eq!(shown["APP_SESSION_ID"], secrets::HIDDEN);
        assert_eq!(shown["APP_NOTES_DIR"], "/tmp/app/(hidden)/started");
        assert_eq!(shown["XDG_SESSION_ID"], secrets::HIDDEN);
        assert_eq!(shown["PATH"], "/usr/2/bin");
        assert_eq!(shown["EDITOR"], "vim");

        let u1 = "e85df423-fb32-4cdc-8f00-e1cf98d0a930";
        let u2 = "22ffd2cb-fd7a-487a-85ff-c5bb97fb38c5";
        let u3 = "0a1b2c3d-1111-2222-3333-444455556666";
        assert_eq!(
            secrets::scrub_paths(&format!("/tmp/x-1000/-home-u-proj/{u1}/scratchpad/app")),
            "/tmp/x-1000/-home-u-proj/(hidden)/scratchpad/app"
        );
        assert_eq!(
            secrets::scrub_paths(&format!("~/.tool/brain/{u2}/scratch/probe and /var/tmp/run-{u3}.log")),
            "~/.tool/brain/(hidden)/scratch/probe and /var/tmp/run-(hidden).log"
        );
        for keep in [
            format!("/run/media/user/{u3}"),
            format!("/dev/disk/by-uuid/{u3}"),
            format!("/media/user/{u3}/x"),
            format!("root=UUID={u3} ro"),
            format!("/mnt/{u3}"),
            u3.to_string(),
        ] {
            assert_eq!(secrets::scrub_paths(&keep), keep);
        }
    }

    #[test]
    fn test_cpu_flags_and_x86_levels() {
        let old_laptop = "fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ss ht syscall nx rdtscp lm constant_tsc pni pclmulqdq monitor vmx est ssse3 cx16 pcid sse4_1 sse4_2 x2apic popcnt xsave avx f16c lahf_lm fsgsbase smep erms xsaveopt";
        let v3 = format!("{old_laptop} fma movbe abm bmi1 bmi2 avx2 aes sha_ni");
        let v4 = format!("{v3} avx512f avx512dq avx512cd avx512bw avx512vl avx512_vnni");

        let mk = |lines: &[&str]| -> String {
            lines
                .iter()
                .enumerate()
                .map(|(i, f)| format!("processor\t: {i}\nmodel name\t: Test CPU\nflags\t\t: {f}\n\n"))
                .collect()
        };

        let f2 = info::parse_cpu_flags(&mk(&[old_laptop, old_laptop])).unwrap();
        assert_eq!(info::x86_level(&f2), 2);
        let (have, miss, lvl) = info::cpu_features(Some(&f2));
        assert!(have.contains("SSE4.2") && have.contains("AVX") && !have.contains("AVX2"));
        assert_eq!(miss, "AVX2, FMA3, AVX-512");
        assert_eq!(
            lvl,
            "x86-64-v2: programs built for x86-64-v3 (AVX2) or newer will not start"
        );

        let f3 = info::parse_cpu_flags(&mk(&[&v3])).unwrap();
        let (have3, miss3, lvl3) = info::cpu_features(Some(&f3));
        assert_eq!(miss3, "AVX-512");
        assert_eq!(lvl3, "x86-64-v3");
        assert!(have3.contains("AVX2") && have3.contains("SHA") && have3.contains("AES-NI"));

        let f4 = info::parse_cpu_flags(&mk(&[&v4])).unwrap();
        let (have4, miss4, lvl4) = info::cpu_features(Some(&f4));
        assert_eq!(miss4, "None");
        assert_eq!(lvl4, "x86-64-v4");
        assert!(have4.ends_with("AVX-512 (F, CD, BW, DQ, VL, VNNI)"));

        // Intersection across CPUs
        let f_mix = info::parse_cpu_flags(&mk(&[&v3, old_laptop])).unwrap();
        assert_eq!(info::x86_level(&f_mix), 2);

        // Made-up flags without full baseline -> level 0 / Not Available
        let made_up: BTreeSet<String> = "lm cx16 lahf_lm popcnt pni sse4_1 sse4_2 ssse3"
            .split_whitespace()
            .map(ToString::to_string)
            .collect();
        assert_eq!(info::x86_level(&made_up), 0);
        assert_eq!(info::cpu_features(Some(&made_up)).2, secrets::NOT_AVAILABLE);

        // Non-x86 (no flags line)
        assert_eq!(
            info::cpu_features(info::parse_cpu_flags("processor\t: 0\nFeatures\t: fp asimd\n\n").as_ref()),
            (
                secrets::NOT_AVAILABLE.to_string(),
                secrets::NOT_AVAILABLE.to_string(),
                secrets::NOT_AVAILABLE.to_string()
            )
        );
    }

    #[test]
    fn test_tree_has_exact_39_unique_categories() {
        let flat = info::walk_tree(&info::tree());
        assert_eq!(flat.len(), 39);
        let unique: BTreeSet<&str> = flat.iter().map(|p| p.name).collect();
        assert_eq!(unique.len(), 39);
        assert_eq!(
            info::find_page_by_name("display").unwrap().path,
            vec!["System Summary", "Components", "Display"]
        );
        assert_eq!(
            info::find_page_by_name("System Summary > Components").unwrap().path,
            vec!["System Summary", "Components"]
        );
    }

    #[test]
    fn test_standin_machine_and_find_state() {
        let _locale_guard = test_locale_guard("en");
        let root = fake_root("standin");
        write_rel(&root, "/etc/os-release", "PRETTY_NAME=\"Testix 1.0 LTS\"\nNAME=\"Testix\"\nVERSION=\"1.0 LTS\"\nID=testix\n");
        write_rel(&root, "/etc/hostname", "test-pc\n");
        write_rel(&root, "/etc/timezone", "Europe/Kyiv\n");
        write_rel(&root, "/proc/sys/kernel/osrelease", "6.99.0-test\n");
        write_rel(&root, "/proc/sys/kernel/arch", "x86_64\n");
        write_rel(&root, "/proc/cmdline", "BOOT_IMAGE=/vmlinuz ro mitigations=off\n");
        write_rel(&root, "/proc/meminfo", "MemTotal: 65798144 kB\nMemAvailable: 50000000 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n");
        write_rel(&root, "/proc/cpuinfo", "processor\t: 0\nmodel name\t: Test CPU 3000\ncore id\t\t: 0\nphysical id\t: 0\ncpu MHz\t\t: 4000.0\nflags\t\t: fpu svm sse2\n\n");
        write_rel(&root, "/sys/devices/system/cpu/online", "0-2\n");
        write_rel(&root, "/sys/devices/system/cpu/smt/control", "notsupported\n");
        write_rel(&root, "/sys/class/dmi/id/sys_vendor", "Test Maker Inc.\n");
        write_rel(&root, "/sys/class/dmi/id/product_name", "TP-1000\n");
        write_rel(&root, "/sys/class/dmi/id/product_sku", "Default string\n");
        write_rel(&root, "/sys/class/dmi/id/bios_vendor", "Test BIOS Co.\n");
        write_rel(&root, "/sys/class/dmi/id/bios_version", "1.23\n");
        write_rel(&root, "/sys/class/dmi/id/bios_date", "09/09/2025\n");
        write_rel(&root, "/sys/class/dmi/id/chassis_type", "3\n");
        write_rel(&root, "/proc/interrupts", "           CPU0       CPU1\n  0:        100          0   IO-APIC   2-edge      timer\n  8:          1          0   IO-APIC   8-edge      rtc0\n 27:         50          0   PCI-MSI 32768-edge    PME, aerdrv\n");
        write_rel(&root, "/proc/dma", " 4: cascade\n");
        write_rel(&root, "/proc/iomem", "00000000-00000000 : System RAM\n");
        write_rel(&root, "/proc/modules", "testgpu 1048576 1 - Live 0x0\nr8169 65536 0 - Live 0x0\n");
        write_rel(&root, "/proc/net/tcp", "  sl  local_address rem_address   st\n   0: 0100007F:1F90 00000000:0000 0A\n");
        write_rel(&root, "/proc/4242/maps", "7f00-7f10 r-xp 0 08:01 1 /usr/lib/libtest.so.1\n7f10-7f20 r-xp 0 08:01 2 /usr/lib/libc.so.6\n");
        write_rel(&root, "/cmd/lsblk.txt", r#"{"blockdevices":[{"name":"nvme0n1","type":"disk","size":1000000000000,"model":"FASTDISK NVME 1TB","rm":false,"children":[{"name":"nvme0n1p1","type":"part","size":500000000000,"fstype":"ext4","mountpoint":"/","label":"root"}]}]}"#);
        write_rel(&root, "/cmd/coredumpctl.txt", "Mon 2026-11-16 09:00:00 EET 777 1000 1000 SIGSEGV present /usr/bin/crashy 1.2M\n");
        write_rel(&root, "/cmd/lpstat-jobs.txt", "Office_Laser-12 user 2048 Mon 16 Nov 2026 10:00:00\n");

        let mut src = Src::new(Some(&root));
        let sum = info::rows_of(&mut src, PageId::SystemSummary);
        let map: HashMap<String, String> = sum.into_iter().map(|r| (r[0].clone(), r[1].clone())).collect();
        assert_eq!(map["OS Name"], "Testix 1.0 LTS");
        assert_eq!(map["System Name"], "test-pc");
        assert_eq!(map["System SKU"], secrets::NOT_AVAILABLE);
        assert_eq!(map["BIOS Version/Date"], "Test BIOS Co. 1.23, 09/09/2025");

        assert_eq!(
            info::rows_of(&mut src, PageId::ConflictsSharing),
            vec![vec!["IRQ 27".to_string(), "PME | aerdrv".to_string()]]
        );
        assert_eq!(
            info::rows_of(&mut src, PageId::Dma),
            vec![vec!["Channel 4".to_string(), "cascade".to_string(), "OK".to_string()]]
        );
        assert_eq!(info::rows_of(&mut src, PageId::Memory)[0][0], secrets::NEEDS_ROOT);
        assert_eq!(info::rows_of(&mut src, PageId::SystemDrivers)[0][0], "r8169");
        assert!(info::rows_of(&mut src, PageId::NetworkConnections)
            .iter()
            .any(|r| r[0] == "TCP" && r[1] == "127.0.0.1:8080" && r[3] == "Listening"));
        assert_eq!(
            info::loaded_modules(&mut src, Some("4242"))
                .iter()
                .map(|r| r[0].as_str())
                .collect::<Vec<_>>(),
            vec!["libtest.so.1", "libc.so.6"]
        );

        let txt = info::export_text(&mut src, None);
        assert!(txt.contains("[System Summary]"));
        assert!(txt.contains("[Error Reporting]"));
        let js = info::export_json(&mut src, Some(&["System Summary", "Hardware Resources"]));
        assert!(js.contains("\"Conflicts/Sharing\""));

        // UI state machine: Find / Find Next / Close Find / Copy / Select All
        let mut app = AppState::new(Src::new(Some(&root)), 2.0, false, "#0078d7".into());
        app.find_text = "aerdrv".into();
        let h1 = app.find_next().unwrap();
        assert_eq!(h1.0, PageId::ConflictsSharing);
        assert_eq!(app.find_btn_label(), "Find Next");
        let h2 = app.find_next().unwrap();
        assert_eq!(h2.0, PageId::Irqs);
        assert!(app.find_next().is_none());

        app.find_only_names = true;
        app.find_text = "display".into();
        app.reset_find();
        assert_eq!(app.find_next(), Some((PageId::Display, None)));
        assert_eq!(app.find_next(), None);

        // Copy & Select All in Find box vs Table
        app.open_find();
        app.find_text = "hello".into();
        app.select_all();
        assert_eq!(app.copy_text(), "hello");
        app.close_find();
        assert!(!app.find_visible);
        assert!(app.find_text.is_empty());

        // Contrast checks (WCAG >= 4.5 in Dark & Light)
        for light in [false, true] {
            let pal = ui::Palette::for_mode(light, "#0078d7");
            let hex = |c: (u8, u8, u8)| format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2);
            assert!(theme::wcag_contrast(&hex(pal.table_text), &hex(pal.table)) >= 4.5);
            assert!(theme::wcag_contrast(&hex(pal.text), &hex(pal.window)) >= 4.5);
            assert!(theme::wcag_contrast(&hex(pal.text), &hex(pal.find_bar)) >= 4.5);
            assert!(theme::wcag_contrast(&hex(pal.field_text), &hex(pal.field)) >= 4.5);
            assert!(theme::wcag_contrast(&hex(pal.text_dim), &hex(pal.table)) >= 4.5);
            if light {
                assert!(theme::wcag_contrast(&hex(pal.row_sel_text), &hex(pal.row_sel)) >= 4.5);
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_find_next_reveals_row_on_page_with_hero_cards() {
        // Regression: Find Next switched to System Summary and scrolled with the previous
        // page's table height (no hero cards, no scrollbar), leaving the hit off screen.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let root = fake_root("reveal");
        write_rel(&root, "/etc/os-release", "PRETTY_NAME=\"Testix 1.0\"\n");
        write_rel(&root, "/proc/cmdline", "BOOT_IMAGE=/vmlinuz ro uniqueneedle=1\n");
        write_rel(&root, "/proc/meminfo", "MemTotal: 1000 kB\nMemAvailable: 500 kB\n");
        let mut app = AppState::new(Src::new(Some(&root)), 2.0, false, "#0078d7".into());
        let (w, h) = (1920, 1280);
        app.show_page(PageId::EnvironmentVariables);
        app.auto_fit_columns(&mut text);
        app.compute_layout(w, h, &mut text);
        app.open_find();
        app.find_text = "uniqueneedle".into();
        let hit = app.find_next().unwrap();
        assert_eq!(hit.0, PageId::SystemSummary);
        let row = hit.1.unwrap();
        app.auto_fit_columns(&mut text);
        app.compute_layout(w, h, &mut text);
        let rh = app.table_row_h();
        let top = row as i32 * rh;
        assert!(
            top >= app.table_scroll_y
                && top + rh <= app.table_scroll_y + app.layout.table_body.h,
            "row {row} at {top}..{} not inside {}..{}",
            top + rh,
            app.table_scroll_y,
            app.table_scroll_y + app.layout.table_body.h
        );
        // The tree keeps the selected category in view with the find bar open.
        let vis = app.visible_tree_nodes();
        let idx = vis.iter().position(|&id| id == PageId::SystemSummary).unwrap() as i32;
        let trh = app.tree_row_h();
        assert!(idx * trh >= app.tree_scroll_y);
        assert!(idx * trh + trh <= app.tree_scroll_y + app.layout.tree_inner.h);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_tiny_and_huge_windows_render_both_themes_without_panic() {
        // Chaos: every page family x Dark/Light x degenerate window sizes, with the find bar
        // open, a long query, an error toast and a scrolled table. Nothing may panic.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let root = fake_root("tiny");
        write_rel(&root, "/etc/os-release", "PRETTY_NAME=\"Testix 1.0\"\n");
        write_rel(&root, "/proc/meminfo", "MemTotal: 1000 kB\nMemAvailable: 500 kB\n");
        write_rel(&root, "/proc/cmdline", "ro quiet\n");
        let pages = [
            PageId::SystemSummary,
            PageId::EnvironmentVariables,
            PageId::RunningTasks,
            PageId::Services,
        ];
        let sizes = [(1u32, 1u32), (7, 3), (60, 40), (300, 180), (3840, 2160)];
        for light in [false, true] {
            for scale in [1.0f32, 2.0] {
                let mut app = AppState::new(Src::new(Some(&root)), scale, light, "#0078d7".into());
                for &pg in &pages {
                    app.show_page(pg);
                    app.open_find();
                    app.find_text = "\u{456}\u{457}\u{454}\u{491} long query ".repeat(8);
                    app.find_cursor = app.find_text.len();
                    app.set_error_toast("Could not write the export file");
                    app.table_scroll_y = 1_000_000;
                    app.table_scroll_x = 1_000_000;
                    app.tree_scroll_y = 1_000_000;
                    for &(w, h) in &sizes {
                        let mut surf = ShmSurface::new_offscreen(w, h);
                        app.render(&mut surf, &mut text);
                        assert!(app.table_scroll_y >= 0 && app.tree_scroll_y >= 0);
                        let _ = app.wheel_scroll(0, 0, 3, false);
                        let _ = app.wheel_scroll(w as i32 / 2, h as i32 / 2, -50, true);
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_find_field_types_active_layout_letters() {
        // Rows like a US + Ukrainian keymap: [g1 lower, g1 upper, g2 lower, g2 upper].
        let a_key = [0x61, 0x41, 0x6c6, 0x6e6]; // a A ф Ф
        let s_key = [0x73, 0x53, 0x6a6, 0x6b6]; // s S і І
        let g2: u16 = 1 << 13;
        assert_eq!(ui::decode_typed_row(&a_key, 0), Some('a'));
        assert_eq!(ui::decode_typed_row(&a_key, 1), Some('A'));
        assert_eq!(ui::decode_typed_row(&a_key, g2), Some('\u{444}'));
        assert_eq!(ui::decode_typed_row(&a_key, g2 | 1), Some('\u{424}'));
        assert_eq!(ui::decode_typed_row(&s_key, g2), Some('\u{456}'));
        assert_eq!(ui::decode_typed_row(&s_key, g2 | 2), Some('\u{406}'), "Caps Lock");
        assert_eq!(ui::decode_typed_row(&[0xff0d, 0, 0, 0], g2), None, "Return types nothing");
        assert_eq!(ui::decode_typed_row(&[], g2), None);
        assert_eq!(ui::decode_typed_row(&[0x61], 0xffff), Some('a'), "short row, all mods");
        // Legacy Ukrainian keysyms and Unicode keysyms decode; control points do not.
        assert_eq!(ui::keysym_to_char(0x06ad), Some('\u{491}'));
        assert_eq!(ui::keysym_to_char(0x0100_0457), Some('\u{457}'));
        assert_eq!(ui::keysym_to_char(0x0100_0007), None);

        // The Export path field accepts the decoded letters (fed back as keysyms).
        let mut e = ui::PathEdit::new("");
        for ch in "/tmp/\u{437}\u{432}\u{456}\u{442}.txt".chars() {
            e.key(xkb::char_to_keysym(ch), false);
        }
        assert_eq!(e.value, "/tmp/\u{437}\u{432}\u{456}\u{442}.txt");
        assert_eq!(e.cursor, e.value.len());
    }

    #[test]
    fn test_idle_loop_sleeps_until_event_or_toast_expiry() {
        assert_eq!(idle_poll_ms(None), -1, "idle window: no timer wakeups at all");
        assert_eq!(idle_poll_ms(Some(0)), 1, "an expired toast is cleared on the next pass");
        assert_eq!(idle_poll_ms(Some(1500)), 1500);
        assert_eq!(idle_poll_ms(Some(u64::MAX)), i32::MAX);

        let root = fake_root("toast");
        let mut app = AppState::new(Src::new(Some(&root)), 1.0, true, "#0078d7".into());
        assert_eq!(app.toast_remaining_ms(), None);
        app.set_toast("Copied");
        let left = app.toast_remaining_ms().unwrap();
        assert!(left > 1500 && left <= 2200, "{left}");
        app.set_error_toast("Failed");
        let left = app.toast_remaining_ms().unwrap();
        assert!(left > 3500 && left <= 4400, "{left}");
        assert!(!app.expire_toast());
        app.toast = Some(("old".into(), Instant::now() - Duration::from_secs(10)));
        assert_eq!(app.toast_remaining_ms(), Some(0));
        assert!(app.expire_toast());
        assert_eq!(app.toast_remaining_ms(), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_palette_contrast_dark_and_light() {
        use nfua_common_rs::theme::contrast_ratio_rgb as cr;
        for light in [false, true] {
            for accent in ["#0078d7", "#e81123", "#ffb900", "#00cc6a", "not-a-color", ""] {
                let p = ui::Palette::for_mode(light, accent);
                let m = if light { "light" } else { "dark" };
                assert!(cr(p.text, p.window) >= 7.0, "{m} {accent}: text/window");
                assert!(cr(p.table_text, p.table) >= 7.0, "{m} {accent}: text/table");
                assert!(cr(p.table_text, p.table_alt) >= 7.0, "{m} {accent}: text/alt rows");
                assert!(cr(p.row_sel_text, p.row_sel) >= 4.5, "{m} {accent}: selected row");
                assert!(cr(p.text, p.hover) >= 4.5, "{m} {accent}: hover row");
                assert!(cr(p.text_dim, p.table) >= 3.0, "{m} {accent}: dim text");
                assert!(cr(p.field_text, p.field) >= 7.0, "{m} {accent}: find field");
                assert!(cr(p.redacted_fg, p.redacted_bg) >= 4.5, "{m} {accent}: redacted pill");
            }
        }
    }

    #[test]
    fn test_wheel_scroll_moves_hover_with_content_and_clamps() {
        // Regression: after a wheel scroll the hover highlight stayed on the row that used to be
        // under the pointer, and the tree could scroll past its end until the next repaint.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let root = fake_root("wheel");
        let mut app = AppState::new(Src::new(Some(&root)), 2.0, false, "#0078d7".into());
        for id in [PageId::HardwareResources, PageId::Components, PageId::SoftwareEnvironment] {
            app.expanded.insert(id);
        }
        let (w, h) = (1920, 900);
        app.auto_fit_columns(&mut text);
        app.compute_layout(w, h, &mut text);
        let ti = app.layout.tree_inner;
        let rh = app.tree_row_h();
        let (x, y) = (ti.x + ti.w / 2, ti.y + 3 * rh + rh / 2);
        app.update_hover(x, y);
        assert_eq!(app.hover, HoverTarget::TreeRow(3));
        assert!(app.wheel_scroll(x, y, 1, false));
        assert_eq!(app.tree_scroll_y, rh);
        assert_eq!(app.hover, HoverTarget::TreeRow(4));
        for _ in 0..200 {
            app.wheel_scroll(x, y, 1, false);
        }
        let max = app.visible_tree_nodes().len() as i32 * rh - ti.h;
        assert_eq!(app.tree_scroll_y, max.max(0));
        assert!(!app.wheel_scroll(x, y, 1, false), "no movement past the end");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_header_click_sorts_list_pages_only() {
        use std::cmp::Ordering;
        assert_eq!(ui::sort_cmp("9", "10"), Ordering::Less);
        assert_eq!(ui::sort_cmp("-20", "0"), Ordering::Less);
        assert_eq!(ui::sort_cmp("20.00 KB", "14.14 MB"), Ordering::Less);
        assert_eq!(ui::sort_cmp("1500 kB", "2 MB"), Ordering::Less);
        assert_eq!(ui::sort_cmp("bash", "Xvfb"), Ordering::Less);
        assert_eq!(ui::sort_cmp("", "a"), Ordering::Greater);

        let root = fake_root("sort");
        write_rel(&root, "/proc/modules", "zeta 2048 0 - Live 0x0\nalpha 1048576 1 - Live 0x0\nmid 65536 0 - Live 0x0\n");
        let mut app = AppState::new(Src::new(Some(&root)), 1.0, false, "#0078d7".into());
        app.show_page(PageId::SystemDrivers);
        let names = |a: &AppState| a.current_rows.iter().map(|r| r[0].clone()).collect::<Vec<_>>();
        let report = names(&app);
        assert!(app.sortable());
        app.current_row = Some(0);
        let focused = app.current_rows[0].clone();
        assert!(app.toggle_sort(0));
        assert_eq!(names(&app), vec!["alpha", "mid", "zeta"]);
        // The focused row stays selected after the re-order.
        assert_eq!(app.current_row.map(|i| app.current_rows[i].clone()), Some(focused));
        assert!(app.toggle_sort(0));
        assert_eq!(names(&app), vec!["zeta", "mid", "alpha"]);
        assert!(app.toggle_sort(0));
        assert_eq!(app.sort, None);
        assert_eq!(names(&app), report);
        // Size column sorts by value, not by text.
        app.toggle_sort(1);
        assert_eq!(names(&app), vec!["zeta", "mid", "alpha"]);
        // A page switch resets the sort.
        app.show_page(PageId::SystemDrivers);
        assert_eq!(app.sort, None);
        // Item/Value pages keep the report order.
        app.show_page(PageId::SystemSummary);
        assert!(!app.sortable());
        assert!(!app.toggle_sort(0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_export_path_field_ctrl_chords_and_selection() {
        // Regression: Ctrl+A in the Export dialog inserted a literal "a", so
        // "<default>a/tmp/x.txt" was written to a missing folder and failed silently.
        use ui::{EditOutcome, PathEdit};
        let ch = |c: char| u32::from(c);
        let mut e = PathEdit::new("/home/u/msinfo.txt");
        assert!(e.all_selected, "default path starts selected");
        assert_eq!(e.key(ch('a'), true), EditOutcome::Redraw);
        assert!(e.all_selected);
        for c in "/tmp/x.txt".chars() {
            e.key(ch(c), false);
        }
        assert_eq!(e.value, "/tmp/x.txt");
        // Other control chords never insert letters.
        assert_eq!(e.key(ch('c'), true), EditOutcome::None);
        assert_eq!(e.key(ch('v'), true), EditOutcome::None);
        assert_eq!(e.value, "/tmp/x.txt");
        // Home / Delete / End / Backspace.
        e.key(0xff50, false);
        e.key(0xffff, false);
        assert_eq!(e.value, "tmp/x.txt");
        e.key(0xff57, false);
        e.key(0xff08, false);
        assert_eq!(e.value, "tmp/x.tx");
        // Select all + Backspace clears; Left ends the selection without deleting.
        e.key(ch('a'), true);
        e.key(0xff51, false);
        assert!(!e.all_selected);
        assert_eq!((e.value.as_str(), e.cursor), ("tmp/x.tx", 0));
        e.key(ch('A'), true);
        e.key(0xff08, false);
        assert_eq!(e.value, "");
        assert_eq!(e.chosen_path(), None);
        assert_eq!(e.key(0xff1b, false), EditOutcome::Cancel);
        assert_eq!(e.key(0xff0d, false), EditOutcome::Accept);
        let e = PathEdit::new("  /tmp/r.txt ");
        assert_eq!(e.chosen_path(), Some(PathBuf::from("/tmp/r.txt")));

        // A failed export is reported with an error toast that a later success clears.
        let root = fake_root("toast");
        let mut app = AppState::new(Src::new(Some(&root)), 1.0, false, "#0078d7".into());
        app.set_error_toast("Export failed: x");
        assert!(app.toast_error);
        app.set_toast("Report exported");
        assert!(!app.toast_error);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_real_machine_read_only_no_secrets_leaked() {
        let mut src = Src::new(Some(Path::new("/")));
        let txt = info::export_text(&mut src, Some(&["System Summary", "Software Environment", "Environment Variables"]));
        assert!(txt.contains("[Environment Variables]"));
        for (k, v) in env::vars() {
            if secrets::session_var(&k) {
                assert!(
                    !txt.lines().any(|ln| ln.starts_with(&format!("{k}\t"))),
                    "session var {k} leaked"
                );
            } else if secrets::is_secret(&k, &v) && v.len() >= secrets::EMBED_MIN {
                assert!(!txt.contains(&v), "secret value of {k} leaked");
            }
        }
        let sum = info::rows_of(&mut src, PageId::SystemSummary);
        assert!(sum.iter().any(|r| r[0] == "OS Name" && !r[1].is_empty()));
        assert!(sum.iter().any(|r| r[0] == "x86-64 Level" && r[1].starts_with("x86-64")));
    }

    #[test]
    fn test_warm_pastel_modern_colors_and_ui_style_contrast() {
        use nfua_common_rs::theme::{contrast_ratio_rgb as cr, UiStyle};
        use nfua_common_rs::themes_gallery;

        for preset_id in [
            "warm-cream",
            "latte-linen",
            "sakura-pastel",
            "sky-pastel",
            "amber-dusk",
        ] {
            let preset = themes_gallery::find_theme(preset_id).unwrap();
            let colors = preset.modern_colors_map();
            let tok = ui::resolve_tokens_with(
                preset.modern_palette_id(),
                !preset.dark_mode,
                preset.accent_hex,
                &colors,
                UiStyle::Modern,
            );
            let p = ui::Palette::for_tokens(tok, UiStyle::Modern);
            assert_eq!(p.window, preset.surface_bg, "{preset_id} window");
            assert_eq!(p.table, preset.card_bg, "{preset_id} card");
            assert!(cr(p.text, p.window) >= 7.0, "{preset_id} text/window");
            assert!(cr(p.table_text, p.table) >= 7.0, "{preset_id} text/table");
            assert!(cr(p.table_text, p.table_alt) >= 7.0, "{preset_id} text/table_alt");
            assert!(cr(p.spec_key_text, p.table_alt) >= 4.5, "{preset_id} spec_key/table_alt");
            assert!(cr(p.row_sel_text, p.row_sel) >= 4.5, "{preset_id} row_sel");
            assert!(cr(p.text, p.hover) >= 4.5, "{preset_id} text/hover");
            assert!(cr(p.text_dim, p.table) >= 4.5, "{preset_id} text_dim/table");
            assert!(cr(p.field_text, p.field) >= 7.0, "{preset_id} field");
            assert!(cr(p.redacted_fg, p.redacted_bg) >= 4.5, "{preset_id} redacted");
            assert!(p.rad(12, 200, 100, 2.0) > 0);
        }

        let classic = ui::Palette::for_mode_style(false, "#e53935", UiStyle::Classic);
        assert_eq!(classic.ui_style, UiStyle::Classic);
        assert_eq!(classic.tok.r_window, 0);
        assert_eq!(classic.tok.r_card, 0);
        assert_eq!(classic.tok.r_input, 0);
        assert_eq!(classic.tok.r_tile, 0);
        assert_eq!(classic.tok.r_pill, 0);
        assert_eq!(classic.rad(12, 300, 120, 2.0), 0);

        let dir = env::temp_dir().join(format!("nfua-msinfo-uistyle-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("theme.json");
        fs::write(&p, r#"{"corner_style":"sharp","app_ui_styles":{"msinfo":"classic"}}"#).unwrap();
        assert_eq!(ui::resolve_ui_style_from(&p), UiStyle::Classic);
        fs::write(&p, r#"{"corner_style":"rounded","app_ui_styles":{"msinfo":"modern"}}"#).unwrap();
        assert_eq!(ui::resolve_ui_style_from(&p), UiStyle::Modern);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_row_copy_pill_and_elevated_two_pane_render() {
        use nfua_common_rs::theme::UiStyle;

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let root = fake_root("rowcopy");
        write_rel(&root, "/etc/os-release", "PRETTY_NAME=\"Testix 1.0\"\n");
        write_rel(&root, "/proc/meminfo", "MemTotal: 1000 kB\nMemAvailable: 500 kB\n");
        write_rel(&root, "/proc/cmdline", "ro quiet\n");

        for style in [UiStyle::Modern, UiStyle::Classic] {
            let mut app = AppState::new_with_style(
                Src::new(Some(&root)),
                2.0,
                false,
                "#0078d7".into(),
                style,
            );
            let mut surf = ShmSurface::new_offscreen(1920, 1280);
            app.render(&mut surf, &mut text);
            assert!(app.layout.tree_card.w > 100 && app.layout.tree_card.h > 100);
            assert!(app.layout.tree_outer.contains(
                app.layout.tree_inner.x + 2,
                app.layout.tree_inner.y + 2,
            ));

            // Hover over row 0 in SystemSummary populates inline RowCopyBtn inside table_body
            let body = app.layout.table_body;
            let rh = app.table_row_h();
            app.update_hover(body.x + 40, body.y + rh / 2);
            let (ri, copy_r) = app.layout.row_copy_btn.expect("row copy pill present on hovered row");
            assert_eq!(ri, 0);
            assert!(body.contains(copy_r.x, copy_r.y));

            app.update_hover(copy_r.x + copy_r.w / 2, copy_r.y + copy_r.h / 2);
            assert_eq!(app.hover, HoverTarget::RowCopyBtn(0));
            assert!(!app.copy_single_row_text(0).is_empty());

            app.render(&mut surf, &mut text);
            // Redacted rows never expose secret strings when copied via copy_single_row_text
            app.current_rows = vec![vec!["API_TOKEN".into(), secrets::HIDDEN.into()]];
            app.render(&mut surf, &mut text);
            assert_eq!(
                app.copy_single_row_text(0),
                format!("API_TOKEN\t{}", secrets::HIDDEN)
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_i18n_ukrainian_render_and_buttons_fit() {
        let _locale_guard = test_locale_guard("uk");
        let root = fake_root("i18n_uk");
        write_rel(&root, "/etc/os-release", "PRETTY_NAME=\"Testix 1.0\"\n");
        write_rel(&root, "/proc/meminfo", "MemTotal: 1000 kB\nMemAvailable: 500 kB\n");
        let mut app = AppState::new(Src::new(Some(&root)), 2.0, false, "#0078d7".into());
        app.open_find();
        assert_eq!(app.find_btn_label(), "Знайти");
        assert_eq!(i18n::tr(TITLE), "Відомості про систему");
        assert!(matches!(
            &ui::AppState::more_menu_items()[0],
            nfua_common_rs::context_menu::MenuItem::Action { label, .. } if label == "Відомості про систему"
        ));
        if let Some(mut text) = TextEngine::new(None) {
            let mut surf = ShmSurface::new_offscreen(1920, 1280);
            app.render(&mut surf, &mut text);
            assert!(app.row_copy_btn_w > app.px(54.0));
            assert!(app.layout.btn_refresh.w > app.px(74.0));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_page_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut app = AppState::new(Src::new(None), 2.0, true, "#0067c0".into());
        app.show_page(PageId::Display);
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            app.scale = ch.new;
            let w = ((960.0 * ch.new).round() as u32).max(560);
            let h = ((640.0 * ch.new).round() as u32).max(380);
            let mut surf = ShmSurface::new_offscreen(w, h);
            app.render(&mut surf, &mut text);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(app.current_page, PageId::Display);
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, zwin.root, zwin.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }

    #[test]
    fn test_vscrollbars_thumb_drag_track_click_and_resize_clamp() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let root = fake_root("vsb");
        let mut app = AppState::new(Src::new(Some(&root)), 1.0, false, "#0078d7".into());
        for id in [PageId::HardwareResources, PageId::Components, PageId::SoftwareEnvironment] {
            app.expanded.insert(id);
        }
        app.show_page(PageId::EnvironmentVariables);
        app.current_rows = (0..60).map(|i| vec![format!("VAR_{i}"), format!("val_{i}")]).collect();
        app.auto_fit_columns(&mut text);
        app.compute_layout(960, 420, &mut text);

        let tree_sb = app.layout.tree_vscroll.expect("tree scrollbar");
        let tbl_sb = app.layout.table_vscroll.expect("table scrollbar");
        assert!(tree_sb.thumb_h >= nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(tree_sb.track_w, tree_sb.track_h));
        assert!(tbl_sb.thumb_h >= nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(tbl_sb.track_w, tbl_sb.track_h));
        assert!(tree_sb.hit_w >= 16 && tbl_sb.hit_w >= 16);

        // Thumb press starts drag without jumping, drag works off-track X
        let (grab, jumped) = tbl_sb.on_press(tbl_sb.track_x + 1, tbl_sb.thumb_y + 4).expect("thumb press");
        assert!(jumped.is_none());
        let dragged = tbl_sb.drag_scroll(tbl_sb.thumb_y + 4 + 80, grab);
        assert!(dragged > 0 && dragged <= tbl_sb.max_scroll);

        // Track click below thumb jumps
        let (_, jumped2) = tbl_sb.on_press(tbl_sb.track_x + 1, tbl_sb.track_y + tbl_sb.track_h - 4).expect("track click");
        assert!(jumped2.is_some_and(|v| v > 0));

        // Resize grow to no-overflow resets scroll_y to 0 via clamp_to_optional
        app.table_scroll_y = dragged;
        app.current_rows.truncate(2);
        app.compute_layout(960, 800, &mut text);
        assert!(app.layout.table_vscroll.is_none());
        assert_eq!(app.table_scroll_y, 0);
        let _ = fs::remove_dir_all(&root);
    }
}
