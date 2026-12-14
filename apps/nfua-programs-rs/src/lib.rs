//! `nfua-programs-rs` — Native 1:1 Rust rewrite of `appwiz.cpl` ("Uninstall a program").
//!
//! Drop-in compatible with `nfua-programs`:
//! - Direct `/var/lib/dpkg/status` + `.desktop` + Flatpak + Snap + AppImage + Steam + Shell scan (`< 20 ms`)
//! - Zero-flicker MIT-SHM 24-bit TrueColor rendering at dynamic 100%–200% HiDPI
//! - Exact CLI & Unix socket contract (`--list [--json]`, `--simulate PKG`, `--select NAME`,
//!   `--status`, `--get`, `--set`, `--keys`, `--do refresh`, `--quit`, `--standalone`)
//! - Strict full-control safety: automation/read-only gate (`may_change`), simulation-first
//!   planning, red danger confirmation dialog, and polkit (`pkexec`) execution ONLY on explicit user click.

mod cpucheck;
mod dialogs_ui;
mod icons;
mod inventory;
mod keymap;
mod region;
mod strings;
mod theme;
mod ui;
mod uninstall;

use crate::icons::ProgramIcons;
use crate::inventory::{fmt_date, fmt_size, EnvCtx, Inventory, Protection};
use crate::theme::{CornerStyle, Palette};
use crate::ui::{
    AppUi, FocusArea, HitTarget, SourceFilter, ViewKind, DEFAULT_H_LOGICAL, DEFAULT_W_LOGICAL,
    MIN_H_LOGICAL, MIN_W_LOGICAL, PROG_COLUMNS,
};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE,
    XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self as shell_theme, ThemeCache, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, KeyButMask, Mapping, PropMode};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const APP: &str = "nfua-programs";
const FILES: &str = "programs";
const TITLE: &str = "Uninstall a program";
const ALSO_LIMIT_DEFAULT: i64 = 10;

const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F1: u32 = 0xffbe;
const XK_F3: u32 = 0xffc0;
const XK_F4: u32 = 0xffc1;
const XK_F5: u32 = 0xffc2;

fn build_keys() -> KeyTable {
    let mut kt = KeyTable::new();
    kt.insert(
        "show_tools",
        KeySpec::bool(
            false,
            "show the tools you installed by name that have no launcher (command-line and build tools)",
        ),
    )
    .insert(
        "show_system",
        KeySpec::bool(false, "show system components (libraries, base packages) in the list"),
    )
    .insert(
        "max_also_removed",
        KeySpec::int(
            ALSO_LIMIT_DEFAULT,
            0,
            25,
            "an uninstall that would remove more OTHER packages than this is refused",
        ),
    )
    .insert(
        "show_source",
        KeySpec::bool(true, "show the Source column (APT / Flatpak / Snap / AppImage / Steam)"),
    )
    .insert(
        "refresh",
        KeySpec::Action {
            help: "read the installed programs again".into(),
        },
    );
    kt
}

fn settings_file() -> PathBuf {
    if let Ok(over) = env::var(paths::env_name(APP, "CONFIG")) {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::config_dir(FILES)
        .map(|d| d.join("config.json"))
        .unwrap_or_else(|_| paths::safe_tmp_dir("programs").join("config.json"))
}

fn socket_path() -> PathBuf {
    ipc::socket_path(APP, false)
}

fn scan_with_protection(ctx: &EnvCtx, read_session: bool) -> (Inventory, Protection) {
    let (mut inv, info_idx) = inventory::scan_with_index(ctx, read_session);
    let mut prot = Protection::build(ctx, &inv);
    if read_session {
        if let Some(ref idx) = info_idx {
            prot.read_session(ctx, &inv, idx);
        }
    }
    prot.mark(ctx, &mut inv);
    let cpu = cpucheck::CpuChecker::new(ctx);
    for p in &mut inv.programs {
        if p.cpu_gap.is_none() {
            p.cpu_gap = cpu.gap_from_rules(p);
        }
    }
    (inv, prot)
}

fn stopped_state(ctx: &EnvCtx) -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    for (k, v) in shell_theme::status_fields(ThemeTarget::Apps) {
        st.insert(k, v);
    }
    let (inv, prot) = scan_with_protection(ctx, false);
    for (k, v) in inv.counts() {
        st.insert(k, v);
    }
    st.insert("protected_set".into(), prot.summary());
    st.insert("region".into(), region::status_json());
    st
}

fn print_help() {
    println!(
        "Uninstall a program (\"Uninstall or change a program\").\n\n\
         \x20   nfua-programs-rs                  open the window, or bring the open one to the front\n\
         \x20   nfua-programs-rs --select NAME    open with that program selected\n\
         \x20   nfua-programs-rs --list [--json] [--tools | --all]\n\
         \x20                                     print the installed programs\n\
         \x20   nfua-programs-rs --simulate NAME  print what uninstalling NAME would do (simulation only)\n\
         \x20   nfua-programs-rs --status         JSON: running or not, pid, counts by kind, protected count\n\
         \x20   nfua-programs-rs --get KEY | --set KEY VALUE | --keys [--json] | --do refresh\n\
         \x20   nfua-programs-rs --quit           close the open window\n\
         \x20   nfua-programs-rs --standalone     launch an independent window without IPC handoff"
    );
}

fn cmd_list(ctx: &EnvCtx, as_json: bool, tools_too: bool, everything: bool) -> i32 {
    let (inv, _prot) = scan_with_protection(ctx, false);
    let mut rows: Vec<&inventory::Program> = inv
        .programs
        .iter()
        .filter(|p| everything || !(p.system || (p.tool && !tools_too)))
        .collect();
    rows.sort_by_key(|a| a.name.to_lowercase());

    if as_json {
        let items: Vec<Value> = rows
            .iter()
            .map(|p| {
                json!({
                    "key": p.key,
                    "kind": p.kind,
                    "source": p.source_short(),
                    "name": p.name,
                    "publisher": p.publisher,
                    "installed": p.installed,
                    "size": p.size,
                    "version": p.version,
                    "tool": p.tool,
                    "system": p.system,
                    "protected": p.protected,
                    "packages": p.packages,
                    "homepage": p.homepage,
                    "summary": p.summary,
                    "cpu_gap": p.cpu_gap,
                })
            })
            .collect();
        let out = json!({
            "counts": Value::Object(inv.counts()),
            "programs": items,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into()));
        return 0;
    }

    for p in &rows {
        let name: String = p.name.chars().take(40).collect();
        let pub_s: String = p.publisher.chars().take(24).collect();
        let date_s = p.installed.map(fmt_date).unwrap_or_default();
        let size_s = p.size.map(fmt_size).unwrap_or_default();
        let ver_s: String = p.version.chars().take(28).collect();
        let mut flags = Vec::new();
        if p.tool {
            flags.push("tool");
        }
        if !p.protected.is_empty() {
            flags.push("protected");
        }
        println!(
            "{name:<40}  {pub_s:<24}  {date_s:<10}  {size_s:>10}  {ver_s:<28} {}",
            flags.join("  ")
        );
    }
    let c = inv.counts();
    let n_prog = c.get("programs").and_then(Value::as_u64).unwrap_or(0);
    let n_tools = c.get("tools").and_then(Value::as_u64).unwrap_or(0);
    let n_sys = c.get("system_components").and_then(Value::as_u64).unwrap_or(0);
    let t_str = if tools_too || everything {
        format!(", {n_tools} tools")
    } else {
        String::new()
    };
    let s_str = if everything {
        format!(" and {n_sys} system components")
    } else {
        String::new()
    };
    println!("{n_prog} programs{t_str}{s_str}");
    0
}

fn cmd_simulate(ctx: &EnvCtx, keys: &KeyTable, query: &str) -> i32 {
    let (inv, prot) = scan_with_protection(ctx, true);
    let Some(p) = inv.find(query) else {
        eprintln!("{APP}: no installed program matches {query:?}");
        return 1;
    };
    let eff = keys.effective(&config::read(&settings_file()));
    let limit = eff
        .get("max_also_removed")
        .and_then(Value::as_u64)
        .unwrap_or(ALSO_LIMIT_DEFAULT as u64) as usize;
    let pl = uninstall::plan_uninstall(ctx, p, &inv, &prot, limit);
    println!("{}  ({})", p.name, p.key);
    if let Some(ref sim) = pl.sim {
        println!("simulation: {}", sim.command.join(" "));
    }
    if !pl.ok() {
        println!("REFUSED");
        for (head, det) in &pl.refused {
            println!("  {head}");
            for d in det {
                println!("      {d}");
            }
        }
        return 0;
    }
    if let Some(ref h) = pl.handoff {
        println!("would be uninstalled by its own uninstaller: {}", h.join(" "));
    } else {
        println!("would be uninstalled");
    }
    for (n, v, s) in &pl.also {
        println!("  also removes: {n} {v} ({})", fmt_size(*s));
    }
    for (path, what) in &pl.trash {
        println!("  to the Trash: {path} ({what})");
    }
    for (path, why) in &pl.kept {
        println!("  stays: {path} ({why})");
    }
    if let Some(freed) = pl.freed.filter(|&b| b > 0) {
        println!("  space freed: {}", fmt_size(freed));
    }
    if !pl.orphans.is_empty() {
        println!(
            "  no longer needed afterwards (stay installed): {}",
            pl.orphans.join(" ")
        );
    }
    for note in &pl.notes {
        println!("  note: {note}");
    }
    0
}

// ---------------------------------------------------------------------------
// Async background enrichment (publishers + folder sizes)
// ---------------------------------------------------------------------------

enum EnrichMsg {
    Publishers(u64, HashMap<String, String>),
    FolderSize(u64, String, u64),
    CpuGaps(u64, HashMap<String, String>),
}

/// Sender for enrichment results that also wakes the main loop's idle `poll(2)`, so the loop
/// can sleep until something happens instead of waking every 50 ms to check the channel.
#[derive(Clone)]
struct EnrichTx {
    tx: mpsc::Sender<EnrichMsg>,
    /// Write end of the main loop's wake pipe (`None` if the pipe could not be created: the
    /// loop then falls back to a short poll timeout).
    wake: Option<Arc<OwnedFd>>,
}

impl EnrichTx {
    fn send(&self, msg: EnrichMsg) -> Result<(), ()> {
        self.tx.send(msg).map_err(|_| ())?;
        if let Some(ref w) = self.wake {
            wake_write(w.as_raw_fd());
        }
        Ok(())
    }
}

/// Set by SIGTERM / SIGINT: the main loop saves the window geometry and exits cleanly.
static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the wake pipe for the signal handler (`-1` when not installed).
static SIG_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// Write one byte to a non-blocking wake pipe (async-signal-safe; a full pipe already wakes).
fn wake_write(fd: RawFd) {
    if fd >= 0 {
        let b = [1u8];
        // SAFETY: write(2) on a pipe fd with a valid 1-byte buffer; errors are irrelevant.
        unsafe {
            libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

/// Empty a non-blocking wake pipe.
fn drain_wake(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: read(2) into a valid local buffer on a non-blocking fd.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

/// Non-blocking close-on-exec pipe `(read, write)`.
fn wake_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as RawFd; 2];
    // SAFETY: pipe2 writes two fds into the valid 2-element array on success.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc != 0 {
        return None;
    }
    // SAFETY: both fds were just created by pipe2 and are owned by nobody else.
    Some(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

extern "C" fn on_stop_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    wake_write(SIG_WAKE_FD.load(Ordering::SeqCst));
}

/// SIGTERM / SIGINT end the main loop through [`STOP`] instead of killing the process mid-way.
fn install_stop_handlers() {
    // SAFETY: a zeroed sigaction with a plain handler and an empty mask is valid; the handler
    // only touches atomics and write(2).
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_stop_signal as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

/// Theme / region files are polled this often when inotify is unavailable.
const FILE_POLL_MS: i32 = 350;
/// Without a wake pipe the enrichment channel is checked this often.
const NO_WAKE_POLL_MS: i32 = 50;
/// While IPC clients are connected the loop wakes this often so idle ones time out.
const IPC_CLIENT_POLL_MS: i32 = 500;

/// `poll(2)` timeout for one main-loop pass: `-1` (sleep until an fd is ready) when every
/// source of work can wake the loop by itself, otherwise the shortest fallback interval.
fn loop_poll_ms(have_wake_pipe: bool, have_file_watcher: bool, ipc_clients: usize) -> i32 {
    let mut ms = -1;
    let mut cap = |v: i32| ms = if ms < 0 { v } else { ms.min(v) };
    if !have_wake_pipe {
        cap(NO_WAKE_POLL_MS);
    }
    if !have_file_watcher {
        cap(FILE_POLL_MS);
    }
    if ipc_clients > 0 {
        cap(IPC_CLIENT_POLL_MS);
    }
    ms
}

fn spawn_enrichment(
    gen: u64,
    ctx: EnvCtx,
    inv: &Inventory,
    want_system: bool,
    tx: EnrichTx,
) {
    let deb_pkgs: Vec<(String, String)> = inv
        .programs
        .iter()
        .filter(|p| p.kind == "deb" && (want_system || !p.system))
        .filter_map(|p| p.packages.first().map(|pkg| (p.key.clone(), pkg.clone())))
        .collect();
    let folders: Vec<(String, String)> = inv
        .programs
        .iter()
        .filter(|p| !p.system && (p.kind == "folder" || p.kind == "shell") && !p.path.is_empty())
        .map(|p| (p.key.clone(), p.path.clone()))
        .collect();
    let zero_debs: Vec<(String, String)> = inv
        .programs
        .iter()
        .filter(|p| !p.system && p.kind == "deb" && p.size.is_none())
        .filter_map(|p| p.packages.first().map(|pkg| (p.key.clone(), pkg.clone())))
        .collect();
    let cpu_candidates: Vec<inventory::Program> = inv
        .programs
        .iter()
        .filter(|p| !p.system && p.kind != "shell" && p.cpu_gap.is_none())
        .cloned()
        .collect();

    std::thread::spawn(move || {
        // 1. Folder sizes & zero-size deb file walks
        for (key, path) in folders {
            let sz = inventory::folder_size(Path::new(&path));
            if tx.send(EnrichMsg::FolderSize(gen, key, sz)).is_err() {
                return;
            }
        }
        for (key, pkg) in zero_debs {
            let sz = inventory::deb_files_size(&ctx, &pkg);
            if sz > 0 && tx.send(EnrichMsg::FolderSize(gen, key, sz)).is_err() {
                return;
            }
        }
        // 2. CPU x86-64 ISA compatibility checks (TOML rules + ELF ISA markers)
        let cpu = cpucheck::CpuChecker::new(&ctx);
        if cpu.flags.is_some() {
            let mut gaps = HashMap::new();
            for prog in &cpu_candidates {
                if let Some(gap) = cpu.gap(&ctx, prog) {
                    gaps.insert(prog.key.clone(), gap);
                }
            }
            if !gaps.is_empty() && tx.send(EnrichMsg::CpuGaps(gen, gaps)).is_err() {
                return;
            }
        }
        // 3. APT publishers
        let pkg_names: Vec<String> = deb_pkgs.iter().map(|(_, pkg)| pkg.clone()).collect();
        let pubs = inventory::fetch_publishers(&ctx, &pkg_names);
        if !pubs.is_empty() {
            let mut by_key = HashMap::new();
            for (key, pkg) in deb_pkgs {
                if let Some(o) = pubs.get(&pkg) {
                    by_key.insert(key, inventory::origin_text(o));
                }
            }
            let _ = tx.send(EnrichMsg::Publishers(gen, by_key));
        }
    });
}

// ---------------------------------------------------------------------------
// X11 GUI Application
// ---------------------------------------------------------------------------

use crate::keymap::{keysym_to_char, TextKeymap};

fn run_gui(
    ctx: EnvCtx,
    keys: KeyTable,
    initial_select: Option<String>,
    standalone: bool,
    shot_path: Option<PathBuf>,
) -> i32 {
    shm_surface::configure_glibc_allocator();

    let sock = socket_path();
    let cfg_path = settings_file();

    // Single-instance check unless --standalone or --shot
    let mut _lock_guard: Option<InstanceLock> = None;
    let mut server: Option<LineServer> = None;
    if !standalone && shot_path.is_none() {
        let msg = initial_select
            .as_deref()
            .map(|s| format!("SELECT\t{s}"))
            .unwrap_or_else(|| "SHOW".to_string());
        if let AskResult::Reply(r) = ipc::ask(&sock, &msg, Duration::from_millis(800)) {
            if !r.starts_with("BUSY") {
                if r.starts_with("ERR") {
                    eprintln!("{APP}: {}", r.trim_start_matches("ERR "));
                    return 1;
                }
                return 0;
            }
        }
        match InstanceLock::acquire_app(APP) {
            Ok(Some(lock)) => {
                _lock_guard = Some(lock);
                server = LineServer::bind(&sock).ok().flatten();
            }
            Ok(None) => {
                if let Some(r) = ipc::hand_over(&sock, &msg, Duration::from_secs(4), Duration::from_secs(2)) {
                    return if r.starts_with("ERR") { 1 } else { 0 };
                }
            }
            Err(_) => {}
        }
    } else if standalone && shot_path.is_none() {
        // Bind custom $NFUA_PROGRAMS_SERVER if set so tests can talk to standalone instance
        if env::var(paths::env_name(APP, "SERVER")).ok().filter(|s| !s.is_empty()).is_some() {
            server = LineServer::bind(&sock).ok().flatten();
        }
    }

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{APP}: cannot connect to X11 display");
        return 1;
    };
    let geom_store = WindowGeomStore::for_app(FILES).ok();
    let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
    let place_hint = geom_store
        .as_ref()
        .and_then(|st| st.load("main", fallback_scale))
        .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let mut theme_watcher = ThemeCache::new();
    let mut corner_style = CornerStyle::current("programs");
    let mut pal = Palette::current_with_corners(corner_style);
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: failed to initialize FreeType text engine");
        return 1;
    };
    text.set_mode(TextMode::from(shell_theme::font_smoothing()));
    let mut icons_mgr = ProgramIcons::new();
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    let xkb_event = keymap::enable_xkb_text_input(&conn);
    let mut tkeys = TextKeymap::from_connection(&conn);
    let mut l3mask = keymap::level3_mask(&conn, &tkeys);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = ClipboardManager::new(&conn).ok();

    let eff = keys.effective(&config::read(&cfg_path));
    let show_tools = eff.get("show_tools").and_then(Value::as_bool).unwrap_or(false);
    let show_system = eff.get("show_system").and_then(Value::as_bool).unwrap_or(false);
    let show_source = eff.get("show_source").and_then(Value::as_bool).unwrap_or(true);
    let max_also = eff
        .get("max_also_removed")
        .and_then(Value::as_u64)
        .unwrap_or(ALSO_LIMIT_DEFAULT as u64) as usize;

    // Fast synchronous scan (< 20 ms!) before first frame so window paints populated on frame 1!
    let (mut inv, mut prot) = scan_with_protection(&ctx, false);
    let mut ui_state = AppUi::new(show_tools, show_system, max_also, show_source);
    ui_state.can_leave_cp = find_settings_cmd(&ctx).is_some();
    ui_state.rebuild_filtered(&inv);

    if let Some(ref sel) = initial_select {
        let _ = ui_state.select_program_by_query(sel, &inv);
    }

    // Drift-free geometry restore
    let def_w = ((DEFAULT_W_LOGICAL as f32) * scale).round() as u32;
    let def_h = ((DEFAULT_H_LOGICAL as f32) * scale).round() as u32;
    let min_w = ((MIN_W_LOGICAL as f32) * scale).round() as u32;
    let min_h = ((MIN_H_LOGICAL as f32) * scale).round() as u32;
    let saved = geom_store
        .as_ref()
        .and_then(|st| st.load("main", scale))
        .unwrap_or(SavedGeom::new(120, 80, def_w, def_h, false, scale));
    let (wx, wy, ww, wh) =
        window_geom::clamp_to_workarea(&conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h);

    let event_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE;

    let zwin = match window_geom::create_zero_flicker_window(
        &conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, event_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: create window failed: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, zwin.window, i18n::tr(TITLE));
    window_geom::set_wm_class(&conn, zwin.window, APP, APP);
    let mut win_scale = WindowScale::attach(&conn, zwin.root, zwin.window, scale);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    ui_state.compute_layout(ww as i32, wh as i32, scale, &mut text, &ctx, &inv);
    if let Some(ri) = ui_state.selected_row_index(&inv) {
        ui_state.center_row(ri);
    }
    ui_state.render(&mut surf, &mut text, &mut icons_mgr, &pal, scale, &ctx, &inv);

    if let Some(ref sp) = shot_path {
        if let Err(e) = surf.save_png(sp) {
            eprintln!("{APP}: failed to save screenshot: {e}");
            return 1;
        }
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    // Zero-flicker map + present
    let _ = conn.map_window(zwin.window);
    let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);

    // Kick off async background enrichment
    let (enrich_raw_tx, enrich_rx) = mpsc::channel::<EnrichMsg>();
    // Wake pipe: enrichment results and SIGTERM / SIGINT break the idle poll(2) at once.
    let wake = wake_pipe();
    let wake_rd = wake.as_ref().map(|(r, _)| r.as_raw_fd());
    let wake_wr = wake.map(|(r, w)| (r, Arc::new(w)));
    let enrich_tx = EnrichTx {
        tx: enrich_raw_tx,
        wake: wake_wr.as_ref().map(|(_, w)| Arc::clone(w)),
    };
    if let Some((_, ref w)) = wake_wr {
        SIG_WAKE_FD.store(w.as_raw_fd(), Ordering::SeqCst);
    }
    install_stop_handlers();
    // inotify replaces the 350 ms stat polling of the theme, fonts, region, and locale files.
    let mut file_watcher = FileWatcher::new(&[
        shell_theme::theme_file(),
        shell_theme::fonts_file(),
        region::region_file(),
        i18n::locale_file(),
    ])
    .ok();
    // An event x11rb already read off the socket while the loop was about to sleep.
    let mut stashed_event: Option<Event> = None;
    let mut scan_gen = 1u64;
    let mut scans_count = 1u64;
    spawn_enrichment(scan_gen, ctx.clone(), &inv, ui_state.show_system, enrich_tx.clone());

    let x11_fd = conn.stream().as_raw_fd();
    let mut running = true;
    let mut last_click: Option<(Instant, HitTarget)> = None;
    let mut last_theme_check = Instant::now();
    let mut win_w = ww;
    let mut win_h = wh;

    while running {
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        if let Some(fd) = wake_rd {
            drain_wake(fd);
        }
        // 1. Drain background enrichment updates
        let mut enriched_any = false;
        while let Ok(msg) = enrich_rx.try_recv() {
            match msg {
                EnrichMsg::Publishers(g, map) if g == scan_gen => {
                    for (k, pub_name) in map {
                        if let Some(p) = inv.get_mut(&k) {
                            if p.publisher != pub_name {
                                p.publisher = pub_name;
                                enriched_any = true;
                            }
                        }
                    }
                    inv.publishers_for_system = ui_state.show_system;
                }
                EnrichMsg::FolderSize(g, key, sz) if g == scan_gen => {
                    if let Some(p) = inv.get_mut(&key) {
                        if p.size != Some(sz) {
                            p.size = Some(sz);
                            enriched_any = true;
                        }
                    }
                }
                EnrichMsg::CpuGaps(g, map) if g == scan_gen => {
                    for (k, gap) in map {
                        if let Some(p) = inv.get_mut(&k) {
                            if p.cpu_gap.as_deref() != Some(gap.as_str()) {
                                p.cpu_gap = Some(gap);
                                enriched_any = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if enriched_any {
            ui_state.rebuild_filtered(&inv);
        }

        // 2. Live theme & region reload: on inotify changes (or every 350 ms without inotify)
        let files_changed = match file_watcher.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_check.elapsed() >= Duration::from_millis(FILE_POLL_MS as u64),
        };
        if files_changed {
            last_theme_check = Instant::now();
            let prev_locale = i18n::active_locale();
            let next_locale = i18n::reload_active_locale();
            if next_locale != prev_locale {
                window_geom::set_window_title(&conn, zwin.window, i18n::tr(TITLE));
                ui_state.dirty = true;
            }
            let next_corners = CornerStyle::current("programs");
            let theme_changed = theme_watcher.refresh();
            if theme_changed || next_corners != corner_style {
                corner_style = next_corners;
                let snap = theme_watcher.snapshot();
                pal = Palette::for_mode_corners(snap.mode(ThemeTarget::Apps), &snap.accent, corner_style);
                text.set_mode(TextMode::from(snap.font_smoothing));
                ui_state.dirty = true;
            }
            if region::poll_changed() {
                ui_state.dirty = true;
            }
        }

        // 3. Poll IPC Unix socket commands
        if let Some(ref mut srv) = server {
            let mut need_reload = false;
            let mut need_quit = false;
            let mut need_raise = false;
            let mut pending_sel: Option<String> = None;
            let mut pending_sets: Vec<(String, Value)> = Vec::new();

            srv.poll_once(|line, _pid| {
                let mut state_fn = || -> Map<String, Value> {
                    let mut st = Map::new();
                    st.insert("visible".into(), json!(true));
                    st.insert("painted".into(), json!(true));
                    st.insert("view".into(), json!(ui_state.view.as_str()));
                    st.insert("scans".into(), json!(scans_count));
                    st.insert("loading".into(), json!(false));
                    st.insert("search".into(), json!(ui_state.search_text));
                    st.insert("show_tools".into(), json!(ui_state.show_tools));
                    st.insert("show_system".into(), json!(ui_state.show_system));
                    st.insert("show_source".into(), json!(ui_state.show_source_col));
                    st.insert("busy".into(), json!(false));
                    let (allowed, why) = uninstall::may_change(&ctx);
                    st.insert(
                        "read_only".into(),
                        if allowed { json!(false) } else { json!(why) },
                    );
                    for (k, v) in inv.counts() {
                        st.insert(k, v);
                    }
                    st.insert("shown".into(), json!(ui_state.filtered_prog_indices.len()));
                    st.insert(
                        "selected".into(),
                        match ui_state.selected_program(&inv) {
                            Some(p) => json!({
                                "key": p.key,
                                "name": p.name,
                                "protected": !p.reasons().is_empty(),
                            }),
                            None => Value::Null,
                        },
                    );
                    st.insert("protected_set".into(), prot.summary());
                    st.insert("region".into(), region::status_json());
                    for (k, v) in shell_theme::status_fields(ThemeTarget::Apps) {
                        st.insert(k, v);
                    }
                    st
                };

                let mut apply_fn = |k: &str, v: Value| -> Result<(), String> {
                    let mut m = Map::new();
                    m.insert(k.to_string(), v.clone());
                    let _ = config::merge_write(&cfg_path, &m, &[], true);
                    pending_sets.push((k.to_string(), v));
                    Ok(())
                };

                if let Some(rep) = cli::serve_hook(
                    line,
                    &keys,
                    || config::read(&cfg_path),
                    &mut apply_fn,
                    &mut state_fn,
                ) {
                    return Some(rep);
                }

                if line == "DO refresh" || line.starts_with("DO refresh ") {
                    need_reload = true;
                    return Some("OK".into());
                }

                if line == "SHOW" {
                    need_raise = true;
                    return Some("OK".into());
                }
                if let Some(rest) = line.strip_prefix("SELECT\t") {
                    need_raise = true;
                    pending_sel = Some(rest.to_string());
                    return Some(format!("OK {rest}"));
                }
                if line == "QUIT" {
                    need_quit = true;
                    return Some("OK".into());
                }
                None
            });

            for (k, v) in pending_sets {
                match k.as_str() {
                    "show_tools" => {
                        ui_state.show_tools = v.as_bool().unwrap_or(false);
                        ui_state.rebuild_filtered(&inv);
                    }
                    "show_system" => {
                        ui_state.show_system = v.as_bool().unwrap_or(false);
                        ui_state.rebuild_filtered(&inv);
                    }
                    "show_source" => {
                        ui_state.set_show_source_col(v.as_bool().unwrap_or(false));
                    }
                    "max_also_removed" => {
                        ui_state.max_also_removed = v.as_u64().unwrap_or(10) as usize;
                    }
                    _ => {}
                }
            }
            if need_reload {
                scan_gen += 1;
                scans_count += 1;
                let (ni, np) = scan_with_protection(&ctx, true);
                inv = ni;
                prot = np;
                ui_state.rebuild_filtered(&inv);
                spawn_enrichment(scan_gen, ctx.clone(), &inv, ui_state.show_system, enrich_tx.clone());
            }
            if let Some(sel) = pending_sel {
                let _ = ui_state.select_program_by_query(&sel, &inv);
            }
            if need_raise {
                window_geom::raise_and_activate(&conn, zwin.root, zwin.window);
            }
            if need_quit {
                break;
            }
        }

        // 4. Drain & coalesce X11 events
        let mut pending_motion: Option<(i32, i32)> = None;
        let mut pending_expose = false;
        let mut pending_resize: Option<(u32, u32)> = None;
        // Clicks, wheel and keys can scroll the list or close a popup menu without any pointer
        // motion: the hover highlight is then re-synced from the real pointer position.
        let mut need_hover_sync = false;

        while let Some(ev) = stashed_event.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new;
                icons_mgr.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                let min_w = ((MIN_W_LOGICAL as f32) * scale).round() as u32;
                let min_h = ((MIN_H_LOGICAL as f32) * scale).round() as u32;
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
                ui_state.scroll_px =
                    ((ui_state.scroll_px as f32) * ratio).round().max(0.0) as i32;
                ui_state.resizing_col = None;
                ui_state.dragging_scroll = None;
                ui_state.hover = HitTarget::None;
                ui_state.dirty = true;
            }
            match ev {
                Event::Expose(_) => {
                    pending_expose = true;
                }
                Event::ConfigureNotify(cfg) if cfg.window == zwin.window => {
                    let nw = cfg.width as u32;
                    let nh = cfg.height as u32;
                    if nw > 0 && nh > 0 && (nw != win_w || nh != win_h) {
                        pending_resize = Some((nw, nh));
                    }
                }
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    // Layout switched (setxkbmap, new keyboard): re-read both key tables.
                    pkeys = PhysicalKeys::from_connection(&conn);
                    tkeys = TextKeymap::from_connection(&conn);
                    l3mask = keymap::level3_mask(&conn, &tkeys);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    tkeys = TextKeymap::from_connection(&conn);
                    l3mask = keymap::level3_mask(&conn, &tkeys);
                }
                Event::FocusIn(_) => {
                    ui_state.window_active = true;
                    ui_state.dirty = true;
                }
                Event::FocusOut(_) => {
                    ui_state.window_active = false;
                    ui_state.dirty = true;
                }
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.type_ == zwin.wm_protocols
                        && cm.data.as_data32().first().copied() == Some(zwin.wm_delete_window)
                    {
                        running = false;
                        break;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref c) = clip {
                        c.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut c) = clip {
                        c.handle_selection_clear(&ev);
                    }
                }
                Event::LeaveNotify(_) => {
                    if ui_state.hover != HitTarget::None {
                        ui_state.hover = HitTarget::None;
                        ui_state.dirty = true;
                    }
                    cursors.set(&conn, zwin.window, CursorKind::Arrow);
                }
                Event::MotionNotify(m) => {
                    pending_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    ui_state.resizing_col = None;
                    ui_state.dragging_scroll = None;
                }
                Event::ButtonPress(bp) => {
                    need_hover_sync = true;
                    let x = bp.event_x as i32;
                    let y = bp.event_y as i32;
                    let root_x = bp.root_x as i32;
                    let root_y = bp.root_y as i32;

                    // Mouse wheel: one row per event (never coalesced)
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let step = ui_state.layout.row_h;
                        if dir > 0 {
                            ui_state.scroll_px -= step;
                        } else {
                            ui_state.scroll_px += step;
                        }
                        ui_state.clamp_scroll();
                        ui_state.dirty = true;
                        continue;
                    }

                    // Back / Forward mouse side buttons (8 / 9)
                    if bp.detail == 8 {
                        if ui_state.history.can_back() {
                            let v = ui_state.history.back();
                            ui_state.set_view(v, false, &inv);
                        }
                        continue;
                    }
                    if bp.detail == 9 {
                        if ui_state.history.can_forward() {
                            let v = ui_state.history.forward();
                            ui_state.set_view(v, false, &inv);
                        }
                        continue;
                    }

                    let hit = ui_state.hit_test(x, y, scale);

                    // Right click -> native context menu via show_context_menu_with_expose
                    if bp.detail == 3 {
                        match hit {
                            HitTarget::Row(ri) if ui_state.view == ViewKind::Programs => {
                                ui_state.select_row(ri, &inv);
                                ui_state.render(&mut surf, &mut text, &mut icons_mgr, &pal, scale, &ctx, &inv);
                                let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                                let repair_ok = ui_state
                                    .selected_program(&inv)
                                    .map(|p| uninstall::can_repair(&ctx, p, &inv))
                                    .unwrap_or(false);
                                let mut items = vec![MenuItem::action("uninstall", i18n::tr("Uninstall"))];
                                if repair_ok {
                                    items.push(MenuItem::action("repair", i18n::tr("Repair")));
                                }
                                items.push(MenuItem::action(
                                    "simulate",
                                    i18n::tr("Simulate Uninstall (Dry-Run)"),
                                ));
                                items.push(MenuItem::Separator);
                                items.push(
                                    MenuItem::action("copy_name", i18n::tr("Copy Name"))
                                        .with_shortcut("Ctrl+C"),
                                );
                                items.push(MenuItem::action(
                                    "copy_details",
                                    i18n::tr("Copy Details"),
                                ));
                                items.push(MenuItem::Separator);
                                items.push(
                                    MenuItem::action("refresh", i18n::tr("Refresh"))
                                        .with_shortcut("F5"),
                                );

                                let mut repaint = || {
                                    let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                                };
                                let picked = context_menu::show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons_mgr.loader,
                                    &items,
                                    root_x,
                                    root_y,
                                    scale,
                                    None,
                                    Some(pal.light),
                                    Some(&mut repaint),
                                );
                                let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                                if let Some(act) = picked {
                                    handle_row_menu_action(
                                        &act, &conn, screen_num, zwin.window, &mut surf, &mut text,
                                        &mut icons_mgr, &pal, scale, &ctx, &mut inv, &mut prot,
                                        &mut ui_state, &mut clip, &mut scan_gen, &mut scans_count,
                                        &enrich_tx, zwin.gc, zwin.depth,
                                    );
                                }
                            }
                            HitTarget::HeaderCol(_) | HitTarget::HeaderResize(_)
                                if ui_state.view == ViewKind::Programs =>
                            {
                                open_view_menu(
                                    &conn, screen_num, &mut text, &mut icons_mgr, &pal, scale,
                                    root_x, root_y, &mut ui_state, &cfg_path, &surf, zwin.window,
                                    zwin.gc, zwin.depth,
                                );
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if bp.detail != 1 {
                        continue;
                    }

                    // Double-click detection
                    let is_double = last_click
                        .as_ref()
                        .map(|(t, prev)| {
                            t.elapsed() < Duration::from_millis(400) && *prev == hit
                        })
                        .unwrap_or(false);
                    // A double click consumes the pair: a third click starts a new one instead of
                    // counting as a second double click (which re-opened the uninstall dialog).
                    last_click = if is_double { None } else { Some((Instant::now(), hit.clone())) };

                    // Clicking outside address bar exits address edit
                    if ui_state.focus == FocusArea::Address && hit != HitTarget::AddressBar {
                        ui_state.set_focus(FocusArea::List);
                    }

                    match hit {
                        HitTarget::NavBack => {
                            if ui_state.history.can_back() {
                                let v = ui_state.history.back();
                                ui_state.set_view(v, false, &inv);
                            }
                        }
                        HitTarget::NavForward => {
                            if ui_state.history.can_forward() {
                                let v = ui_state.history.forward();
                                ui_state.set_view(v, false, &inv);
                            }
                        }
                        HitTarget::NavRecent => {
                            if ui_state.history.items.len() > 1 {
                                let items: Vec<MenuItem> = ui_state
                                    .history
                                    .items
                                    .iter()
                                    .enumerate()
                                    .rev()
                                    .take(9)
                                    .map(|(i, v)| {
                                        let lbl = match v {
                                            ViewKind::Programs => i18n::tr("Uninstall a program"),
                                            ViewKind::Updates => i18n::tr("Installed Updates"),
                                        };
                                        MenuItem::action(format!("hist:{i}"), lbl).with_mark(
                                            if i == ui_state.history.idx {
                                                MenuMark::Check
                                            } else {
                                                MenuMark::None
                                            },
                                        )
                                    })
                                    .collect();
                                let anchor_x = root_x - x + ui_state.layout.nav_recent.x;
                                let anchor_y = root_y - y
                                    + ui_state.layout.nav_recent.y
                                    + ui_state.layout.nav_recent.h;
                                let mut repaint = || {
                                    let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                                };
                                if let Some(id) = context_menu::show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons_mgr.loader,
                                    &items,
                                    anchor_x,
                                    anchor_y,
                                    scale,
                                    None,
                                    Some(pal.light),
                                    Some(&mut repaint),
                                ) {
                                    if let Some(idx) =
                                        id.strip_prefix("hist:").and_then(|s| s.parse::<usize>().ok())
                                    {
                                        let v = ui_state.history.jump(idx);
                                        ui_state.set_view(v, false, &inv);
                                    }
                                }
                                let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                            }
                        }
                        HitTarget::NavUp => {
                            if ui_state.view == ViewKind::Updates {
                                ui_state.set_view(ViewKind::Programs, true, &inv);
                            } else {
                                launch_control_panel(&ctx, "programs");
                            }
                        }
                        HitTarget::AddressRefresh => {
                            scan_gen += 1;
                            scans_count += 1;
                            let (ni, np) = scan_with_protection(&ctx, true);
                            inv = ni;
                            prot = np;
                            ui_state.rebuild_filtered(&inv);
                            spawn_enrichment(
                                scan_gen,
                                ctx.clone(),
                                &inv,
                                ui_state.show_system,
                                enrich_tx.clone(),
                            );
                        }
                        HitTarget::AddressCrumb(place) => match place.as_str() {
                            "programs" if ui_state.view != ViewKind::Programs => {
                                ui_state.set_view(ViewKind::Programs, true, &inv);
                            }
                            "updates" if ui_state.view != ViewKind::Updates => {
                                ui_state.set_view(ViewKind::Updates, true, &inv);
                            }
                            "cp:home" => launch_control_panel(&ctx, "home"),
                            "cp:programs" => launch_control_panel(&ctx, "programs"),
                            _ => ui_state.start_address_edit(),
                        },
                        HitTarget::AddressChevron(place) => {
                            let items: Vec<MenuItem> = match place.as_str() {
                                "cp:home" => vec![
                                    MenuItem::action("cp:all", i18n::tr("All Control Panel Items")),
                                    MenuItem::action("cp:system", i18n::tr("System and Security")),
                                    MenuItem::action("cp:network", i18n::tr("Network and Internet")),
                                    MenuItem::action("cp:hardware", i18n::tr("Hardware and Sound")),
                                    MenuItem::action("cp:programs", i18n::tr("Programs")),
                                    MenuItem::action("cp:users", i18n::tr("User Accounts")),
                                    MenuItem::action(
                                        "cp:appearance",
                                        i18n::tr("Appearance and Personalization"),
                                    ),
                                ],
                                "cp:programs" => vec![
                                    MenuItem::action("programs", i18n::tr("Uninstall a program"))
                                        .with_mark(if ui_state.view == ViewKind::Programs {
                                            MenuMark::Check
                                        } else {
                                            MenuMark::None
                                        }),
                                    MenuItem::action("cp:item:defaults", i18n::tr("Default Programs")),
                                ],
                                _ => vec![MenuItem::action("updates", i18n::tr("Installed Updates"))
                                    .with_mark(if ui_state.view == ViewKind::Updates {
                                        MenuMark::Check
                                    } else {
                                        MenuMark::None
                                    })],
                            };
                            let mut repaint = || {
                                let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                            };
                            if let Some(picked) = context_menu::show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut icons_mgr.loader,
                                &items,
                                root_x,
                                root_y - y + ui_state.layout.address.y + ui_state.layout.address.h,
                                scale,
                                None,
                                Some(pal.light),
                                Some(&mut repaint),
                            ) {
                                match picked.as_str() {
                                    "programs" => ui_state.set_view(ViewKind::Programs, true, &inv),
                                    "updates" => ui_state.set_view(ViewKind::Updates, true, &inv),
                                    other if other.starts_with("cp:") => {
                                        launch_control_panel(&ctx, &other[3..]);
                                    }
                                    _ => {}
                                }
                            }
                            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                        }
                        HitTarget::AddressBar => {
                            ui_state.start_address_edit();
                        }
                        HitTarget::SearchBox => {
                            ui_state.set_focus(FocusArea::Search);
                        }
                        HitTarget::SearchClear => {
                            ui_state.search_text.clear();
                            ui_state.set_focus(FocusArea::List);
                            ui_state.rebuild_filtered(&inv);
                        }
                        HitTarget::LeftLinkHome => {
                            launch_control_panel(&ctx, "home");
                        }
                        HitTarget::LeftLinkPrograms => {
                            ui_state.set_view(ViewKind::Programs, true, &inv);
                        }
                        HitTarget::LeftLinkUpdates => {
                            ui_state.set_view(ViewKind::Updates, true, &inv);
                        }
                        HitTarget::CmdOrganize => {
                            let anchor_x = root_x - x + ui_state.layout.cmd_organize.x;
                            let anchor_y = root_y - y
                                + ui_state.layout.cmd_organize.y
                                + ui_state.layout.cmd_organize.h;
                            let src_items = vec![
                                MenuItem::action("src:all", SourceFilter::All.label()).with_mark(
                                    if ui_state.source_filter == SourceFilter::All {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                                MenuItem::action("src:deb", SourceFilter::Deb.label()).with_mark(
                                    if ui_state.source_filter == SourceFilter::Deb {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                                MenuItem::action("src:flatpak", SourceFilter::Flatpak.label())
                                    .with_mark(if ui_state.source_filter == SourceFilter::Flatpak {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    }),
                                MenuItem::action("src:snap", SourceFilter::Snap.label()).with_mark(
                                    if ui_state.source_filter == SourceFilter::Snap {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                                MenuItem::action(
                                    "src:appimage",
                                    SourceFilter::AppImageAndFolder.label(),
                                )
                                .with_mark(
                                    if ui_state.source_filter == SourceFilter::AppImageAndFolder {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                                MenuItem::action("src:steam", SourceFilter::Steam.label())
                                    .with_mark(if ui_state.source_filter == SourceFilter::Steam {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    }),
                                MenuItem::action("src:shell", SourceFilter::Shell.label())
                                    .with_mark(if ui_state.source_filter == SourceFilter::Shell {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    }),
                            ];
                            let items = vec![
                                MenuItem::action(
                                    "toggle_tools",
                                    i18n::tr("Show tools you installed"),
                                )
                                .with_mark(if ui_state.show_tools {
                                    MenuMark::Check
                                } else {
                                    MenuMark::None
                                }),
                                MenuItem::action(
                                    "toggle_system",
                                    i18n::tr("Show system components"),
                                )
                                .with_mark(if ui_state.show_system {
                                    MenuMark::Check
                                } else {
                                    MenuMark::None
                                }),
                                MenuItem::submenu(i18n::tr("Filter by source"), src_items),
                                MenuItem::action("refresh", i18n::tr("Refresh"))
                                    .with_shortcut("F5"),
                                MenuItem::Separator,
                                MenuItem::action(
                                    "open_logs",
                                    i18n::tr("Open the uninstall log folder"),
                                ),
                                MenuItem::action("about", i18n::tr("About Uninstall a program"))
                                    .with_shortcut("F1"),
                                MenuItem::Separator,
                                MenuItem::action("close", i18n::tr("Close"))
                                    .with_shortcut("Alt+F4"),
                            ];
                            let mut repaint = || {
                                let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                            };
                            if let Some(act) = context_menu::show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut icons_mgr.loader,
                                &items,
                                anchor_x,
                                anchor_y,
                                scale,
                                None,
                                Some(pal.light),
                                Some(&mut repaint),
                            ) {
                                let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                                match act.as_str() {
                                    "toggle_tools" => {
                                        ui_state.show_tools = !ui_state.show_tools;
                                        save_setting_bool(&cfg_path, "show_tools", ui_state.show_tools);
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "toggle_system" => {
                                        ui_state.show_system = !ui_state.show_system;
                                        save_setting_bool(&cfg_path, "show_system", ui_state.show_system);
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "src:all" => {
                                        ui_state.source_filter = SourceFilter::All;
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "src:deb" => {
                                        ui_state.source_filter = SourceFilter::Deb;
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "src:flatpak" => {
                                        ui_state.source_filter = SourceFilter::Flatpak;
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "src:snap" => {
                                        ui_state.source_filter = SourceFilter::Snap;
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "src:appimage" => {
                                        ui_state.source_filter = SourceFilter::AppImageAndFolder;
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "src:steam" => {
                                        ui_state.source_filter = SourceFilter::Steam;
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "src:shell" => {
                                        ui_state.source_filter = SourceFilter::Shell;
                                        ui_state.rebuild_filtered(&inv);
                                    }
                                    "refresh" => {
                                        scan_gen += 1;
                                        scans_count += 1;
                                        let (ni, np) = scan_with_protection(&ctx, true);
                                        inv = ni;
                                        prot = np;
                                        ui_state.rebuild_filtered(&inv);
                                        spawn_enrichment(
                                            scan_gen,
                                            ctx.clone(),
                                            &inv,
                                            ui_state.show_system,
                                            enrich_tx.clone(),
                                        );
                                    }
                                    "open_logs" => {
                                        let log_dir = PathBuf::from(&ctx.xdg_data_home)
                                            .join("nfua/programs/log");
                                        let _ = fs::create_dir_all(&log_dir);
                                        if let Some(op) = ctx.tool("xdg-open") {
                                            let _ = paths::spawn_reaped(
                                                Command::new(op)
                                                    .arg(&log_dir)
                                                    .stdin(Stdio::null())
                                                    .stdout(Stdio::null())
                                                    .stderr(Stdio::null()),
                                            );
                                        }
                                    }
                                    "about" => {
                                        show_about(
                                            &conn, screen_num, zwin.window, &mut text, scale,
                                            pal.light, &surf, zwin.gc, zwin.depth,
                                        );
                                    }
                                    "close" => {
                                        running = false;
                                    }
                                    _ => {}
                                }
                            } else {
                                let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                            }
                        }
                        HitTarget::CmdUninstall => {
                            trigger_uninstall_flow(
                                false, &conn, screen_num, zwin.window, &mut surf, &mut text,
                                &mut icons_mgr, &pal, scale, &ctx, &mut inv, &mut prot,
                                &mut ui_state, &mut scan_gen, &mut scans_count, &enrich_tx,
                                zwin.gc, zwin.depth,
                            );
                        }
                        HitTarget::CmdRepair => {
                            trigger_uninstall_flow(
                                true, &conn, screen_num, zwin.window, &mut surf, &mut text,
                                &mut icons_mgr, &pal, scale, &ctx, &mut inv, &mut prot,
                                &mut ui_state, &mut scan_gen, &mut scans_count, &enrich_tx,
                                zwin.gc, zwin.depth,
                            );
                        }
                        HitTarget::CmdSourceClear => {
                            ui_state.source_filter = SourceFilter::All;
                            ui_state.rebuild_filtered(&inv);
                        }
                        HitTarget::CmdView => {
                            // Right edge of the View button: the menu is right-aligned to it, so it
                            // never sticks out past the window's right edge.
                            let anchor_right =
                                root_x - x + ui_state.layout.cmd_view.x + ui_state.layout.cmd_view.w;
                            let anchor_y = root_y - y
                                + ui_state.layout.cmd_view.y
                                + ui_state.layout.cmd_view.h;
                            open_view_menu(
                                &conn, screen_num, &mut text, &mut icons_mgr, &pal, scale,
                                anchor_right, anchor_y, &mut ui_state, &cfg_path, &surf,
                                zwin.window, zwin.gc, zwin.depth,
                            );
                        }
                        HitTarget::HeaderResize(cidx) => {
                            let orig = match ui_state.view {
                                ViewKind::Programs => ui_state.prog_widths_dp[cidx],
                                ViewKind::Updates => ui_state.upd_widths_dp[cidx],
                            };
                            ui_state.resizing_col = Some((cidx, x, orig));
                        }
                        HitTarget::HeaderCol(cidx) => {
                            match ui_state.view {
                                ViewKind::Programs => {
                                    if ui_state.prog_sort_col == cidx {
                                        ui_state.prog_sort_asc = !ui_state.prog_sort_asc;
                                    } else {
                                        ui_state.prog_sort_col = cidx;
                                        ui_state.prog_sort_asc = true;
                                    }
                                }
                                ViewKind::Updates => {
                                    if ui_state.upd_sort_col == cidx {
                                        ui_state.upd_sort_asc = !ui_state.upd_sort_asc;
                                    } else {
                                        ui_state.upd_sort_col = cidx;
                                        ui_state.upd_sort_asc = true;
                                    }
                                }
                            }
                            ui_state.rebuild_filtered(&inv);
                        }
                        HitTarget::ScrollThumb => {
                            ui_state.dragging_scroll = Some((y, ui_state.scroll_px));
                        }
                        HitTarget::ScrollTrack => {
                            let page = ui_state.layout.table_body.h;
                            if y < ui_state.layout.scroll_thumb.y {
                                ui_state.scroll_px -= page;
                            } else {
                                ui_state.scroll_px += page;
                            }
                            ui_state.clamp_scroll();
                            ui_state.dirty = true;
                        }
                        HitTarget::Row(ri) => {
                            ui_state.set_focus(FocusArea::List);
                            ui_state.select_row(ri, &inv);
                            if is_double && ui_state.view == ViewKind::Programs {
                                trigger_uninstall_flow(
                                    false, &conn, screen_num, zwin.window, &mut surf, &mut text,
                                    &mut icons_mgr, &pal, scale, &ctx, &mut inv, &mut prot,
                                    &mut ui_state, &mut scan_gen, &mut scans_count, &enrich_tx,
                                    zwin.gc, zwin.depth,
                                );
                            }
                        }
                        HitTarget::DetailsLink => {
                            if let Some(p) = ui_state.selected_program(&inv) {
                                if p.homepage.starts_with("http://") || p.homepage.starts_with("https://") {
                                    if let Some(op) = ctx.tool("xdg-open") {
                                        let _ = paths::spawn_reaped(
                                            Command::new(op)
                                                .arg(&p.homepage)
                                                .stdin(Stdio::null())
                                                .stdout(Stdio::null())
                                                .stderr(Stdio::null()),
                                        );
                                    }
                                }
                            }
                        }
                        HitTarget::None => {
                            ui_state.set_focus(FocusArea::List);
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    need_hover_sync = true;
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let sym0 = pkeys.group0_keysym(kp.detail);
                    // Typed text follows the active layout (US / Ukrainian); shortcuts use sym0.
                    let sym_s = tkeys.lookup_with_level3(kp.detail, u16::from(kp.state), l3mask);

                    // Global shortcuts
                    if sym0 == XK_F1 {
                        show_about(
                            &conn, screen_num, zwin.window, &mut text, scale, pal.light, &surf,
                            zwin.gc, zwin.depth,
                        );
                        continue;
                    }
                    if sym0 == XK_F5 {
                        scan_gen += 1;
                        scans_count += 1;
                        let (ni, np) = scan_with_protection(&ctx, true);
                        inv = ni;
                        prot = np;
                        ui_state.rebuild_filtered(&inv);
                        spawn_enrichment(
                            scan_gen,
                            ctx.clone(),
                            &inv,
                            ui_state.show_system,
                            enrich_tx.clone(),
                        );
                        continue;
                    }
                    if alt && sym0 == XK_F4 {
                        running = false;
                        break;
                    }
                    if sym0 == XK_F3 || (ctrl && matches!(sym0, 0x0066 | 0x0065)) {
                        // F3 / Ctrl+F / Ctrl+E
                        ui_state.set_focus(FocusArea::Search);
                        continue;
                    }
                    if sym0 == XK_F4 || (alt && sym0 == 0x0064) || (ctrl && sym0 == 0x006c) {
                        // F4 / Alt+D / Ctrl+L
                        ui_state.start_address_edit();
                        continue;
                    }
                    if alt && sym0 == XK_LEFT {
                        if ui_state.history.can_back() {
                            let v = ui_state.history.back();
                            ui_state.set_view(v, false, &inv);
                        }
                        continue;
                    }
                    if alt && sym0 == XK_RIGHT {
                        if ui_state.history.can_forward() {
                            let v = ui_state.history.forward();
                            ui_state.set_view(v, false, &inv);
                        }
                        continue;
                    }
                    if alt && sym0 == XK_UP {
                        if ui_state.view == ViewKind::Updates {
                            ui_state.set_view(ViewKind::Programs, true, &inv);
                        } else {
                            launch_control_panel(&ctx, "programs");
                        }
                        continue;
                    }
                    if ctrl && sym0 == 0x0063 && ui_state.focus == FocusArea::List {
                        // Ctrl+C copy selected program name
                        if let Some(p) = ui_state.selected_program(&inv) {
                            if let Some(ref mut c) = clip {
                                c.set_text(&conn, zwin.window, p.name.clone());
                            }
                        }
                        continue;
                    }

                    match ui_state.focus {
                        FocusArea::Search => {
                            if sym0 == XK_ESCAPE {
                                ui_state.search_text.clear();
                                ui_state.set_focus(FocusArea::List);
                                ui_state.rebuild_filtered(&inv);
                            } else if sym0 == XK_RETURN || sym0 == XK_KP_ENTER {
                                if ui_state.selected_row_index(&inv).is_none()
                                    && ui_state.row_count() > 0
                                {
                                    ui_state.select_row(0, &inv);
                                }
                                ui_state.set_focus(FocusArea::List);
                            } else if sym0 == XK_BACKSPACE {
                                ui_state.search_backspace(ctrl, &inv);
                            } else if ctrl && sym0 == 0x0061 {
                                // Ctrl+A selects the whole search text; the next key replaces it.
                                ui_state.search_select_all();
                            } else if !ctrl && !alt {
                                if let Some(ch) = keysym_to_char(sym_s) {
                                    ui_state.search_type(ch, &inv);
                                }
                            }
                        }
                        FocusArea::Address => {
                            if sym0 == XK_ESCAPE {
                                ui_state.set_focus(FocusArea::List);
                            } else if sym0 == XK_RETURN || sym0 == XK_KP_ENTER {
                                let txt = ui_state.address_text.clone();
                                ui_state.set_focus(FocusArea::List);
                                match ui_state.resolve_address(&txt) {
                                    Some("programs") => {
                                        ui_state.set_view(ViewKind::Programs, true, &inv)
                                    }
                                    Some("updates") => {
                                        ui_state.set_view(ViewKind::Updates, true, &inv)
                                    }
                                    Some(cp) if cp.starts_with("cp:") => {
                                        launch_control_panel(&ctx, &cp[3..])
                                    }
                                    _ => {
                                        let msg = if i18n::current_locale() == "en" {
                                            format!("Cannot find \"{txt}\".")
                                        } else {
                                            format!("{}: \"{txt}\"", i18n::tr("Error"))
                                        };
                                        ui_state.warn_override = Some(msg);
                                    }
                                }
                            } else if sym0 == XK_BACKSPACE {
                                ui_state.address_backspace(ctrl);
                            } else if ctrl && sym0 == 0x0061 {
                                ui_state.address_all_selected = !ui_state.address_text.is_empty();
                                ui_state.dirty = true;
                            } else if !ctrl && !alt {
                                if let Some(ch) = keysym_to_char(sym_s) {
                                    ui_state.address_type(ch);
                                }
                            }
                        }
                        FocusArea::List => match sym0 {
                            XK_UP => ui_state.move_selection(-1, &inv),
                            XK_DOWN => ui_state.move_selection(1, &inv),
                            XK_PAGE_UP => {
                                let pg = ui_state.layout.visible_rows.max(1) as i32;
                                ui_state.move_selection(-pg, &inv);
                            }
                            XK_PAGE_DOWN => {
                                let pg = ui_state.layout.visible_rows.max(1) as i32;
                                ui_state.move_selection(pg, &inv);
                            }
                            XK_HOME => {
                                if ui_state.row_count() > 0 {
                                    ui_state.select_row(0, &inv);
                                }
                            }
                            XK_END => {
                                let c = ui_state.row_count();
                                if c > 0 {
                                    ui_state.select_row(c - 1, &inv);
                                }
                            }
                            XK_BACKSPACE => {
                                if ui_state.history.can_back() {
                                    let v = ui_state.history.back();
                                    ui_state.set_view(v, false, &inv);
                                }
                            }
                            XK_DELETE | XK_RETURN | XK_KP_ENTER
                                if ui_state.view == ViewKind::Programs =>
                            {
                                trigger_uninstall_flow(
                                    false, &conn, screen_num, zwin.window, &mut surf, &mut text,
                                    &mut icons_mgr, &pal, scale, &ctx, &mut inv, &mut prot,
                                    &mut ui_state, &mut scan_gen, &mut scans_count, &enrich_tx,
                                    zwin.gc, zwin.depth,
                                );
                            }
                            _ if !ctrl && !alt => {
                                if let Some(ch) = keysym_to_char(sym_s) {
                                    ui_state.handle_type_ahead(ch, &inv);
                                }
                            }
                            _ => {}
                        },
                    }
                }
                _ => {}
            }
        }

        if !running {
            break;
        }

        if need_hover_sync
            && pending_motion.is_none()
            && ui_state.resizing_col.is_none()
            && ui_state.dragging_scroll.is_none()
        {
            if let Ok(Ok(qp)) = conn.query_pointer(zwin.window).map(|c| c.reply()) {
                let (px_, py_) = (qp.win_x as i32, qp.win_y as i32);
                if qp.same_screen && px_ >= 0 && py_ >= 0 && px_ < win_w as i32 && py_ < win_h as i32 {
                    pending_motion = Some((px_, py_));
                } else if ui_state.hover != HitTarget::None {
                    ui_state.hover = HitTarget::None;
                    ui_state.dirty = true;
                }
            }
        }

        // Apply coalesced resize
        if let Some((nw, nh)) = pending_resize {
            win_w = nw;
            win_h = nh;
            surf.ensure_size(&conn, win_w, win_h);
            ui_state.dirty = true;
        }

        // Apply coalesced motion (drag resize, drag scrollbar, or hover/cursor update)
        if let Some((mx, my)) = pending_motion {
            if let Some((cidx, start_x, orig_dp)) = ui_state.resizing_col {
                let delta_dp = ((mx - start_x) as f32 / scale).round() as i32;
                let new_w = (orig_dp + delta_dp).clamp(48, 800);
                match ui_state.view {
                    ViewKind::Programs => ui_state.prog_widths_dp[cidx] = new_w,
                    ViewKind::Updates => ui_state.upd_widths_dp[cidx] = new_w,
                }
                ui_state.dirty = true;
            } else if let Some((start_y, start_scroll)) = ui_state.dragging_scroll {
                let travel = (ui_state.layout.scroll_track.h - ui_state.layout.scroll_thumb.h).max(1);
                let max_sc = ui_state.max_scroll_px().max(1);
                let dy = my - start_y;
                ui_state.scroll_px = start_scroll + ((dy as i64 * max_sc as i64) / travel as i64) as i32;
                ui_state.clamp_scroll();
                ui_state.dirty = true;
            } else {
                let new_hit = ui_state.hit_test(mx, my, scale);
                let ckind = match &new_hit {
                    HitTarget::HeaderResize(_) => CursorKind::ResizeEW,
                    HitTarget::SearchBox => CursorKind::Text,
                    HitTarget::AddressBar if ui_state.focus == FocusArea::Address => CursorKind::Text,
                    HitTarget::LeftLinkHome
                    | HitTarget::LeftLinkPrograms
                    | HitTarget::LeftLinkUpdates
                    | HitTarget::DetailsLink
                    | HitTarget::SearchClear
                    | HitTarget::CmdOrganize
                    | HitTarget::CmdUninstall
                    | HitTarget::CmdRepair
                    | HitTarget::CmdSourceClear
                    | HitTarget::CmdView
                    | HitTarget::AddressCrumb(_) => CursorKind::Pointer,
                    _ => CursorKind::Arrow,
                };
                cursors.set(&conn, zwin.window, ckind);
                if new_hit != ui_state.hover {
                    ui_state.hover = new_hit;
                    ui_state.dirty = true;
                }
            }
        }

        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // Repaint / re-present atomically
        if ui_state.dirty {
            ui_state.render(&mut surf, &mut text, &mut icons_mgr, &pal, scale, &ctx, &inv);
            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
        } else if pending_expose {
            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
        }

        // 5. Block in `poll(2)` on the X11 fd, the wake pipe, inotify and the IPC fds. Before
        // sleeping, make sure x11rb holds no already-read event (it would wait for the next one).
        let _ = conn.flush();
        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(Some(ev)) = conn.poll_for_event() {
            stashed_event = Some(ev);
            continue;
        }
        let mut pfds = Vec::with_capacity(10);
        pfds.push(libc::pollfd {
            fd: x11_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(fd) = wake_rd {
            pfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref w) = file_watcher {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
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
        let ipc_clients = server.as_ref().map_or(0, |srv| srv.client_fds().len());
        let timeout = loop_poll_ms(wake_rd.is_some(), file_watcher.is_some(), ipc_clients);
        // SAFETY: `pfds` is a valid, initialised array of `pfds.len()` pollfd entries.
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout);
        }
    }
    SIG_WAKE_FD.store(-1, Ordering::SeqCst);

    // Save outer geometry drift-free before closing
    if let Some(ref st) = geom_store {
        if let Some((ox, oy, ow, oh)) =
            window_geom::query_outer_geometry(&conn, zwin.root, zwin.window)
        {
            let _ = st.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(zwin.window);
    let _ = conn.flush();
    0
}

fn save_setting_bool(cfg_path: &Path, key: &str, val: bool) {
    let mut m = Map::new();
    m.insert(key.to_string(), json!(val));
    let _ = config::merge_write(cfg_path, &m, &[], true);
}

fn find_settings_cmd(ctx: &EnvCtx) -> Option<PathBuf> {
    let local = PathBuf::from(&ctx.home).join(".local/bin/nfua-settings");
    if local.is_file() {
        return Some(local);
    }
    if !ctx.is_sandbox() {
        for p in ["/usr/local/bin/nfua-settings", "/usr/bin/nfua-settings"] {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    None
}

fn launch_control_panel(ctx: &EnvCtx, place: &str) {
    let Some(exe) = find_settings_cmd(ctx) else {
        return;
    };
    let mut cmd = Command::new(exe);
    if let Some(item) = place.strip_prefix("item:") {
        cmd.args(["--control", "--item", item]);
    } else {
        cmd.args(["--control", place]);
    }
    // Reaped on a helper thread: a launched Control Panel never lingers as a zombie.
    let _ = paths::spawn_reaped(cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()));
}

#[allow(clippy::too_many_arguments)]
fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    surf: &ShmSurface,
    gc: u32,
    depth: u8,
) {
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };
    let bullets = [
        i18n::tr("Direct /var/lib/dpkg/status + Flatpak + Snap + .desktop inventory"),
        i18n::tr("Simulation-first uninstall checks & 4-layer protection shield"),
        i18n::tr("Zero-flicker MIT-SHM 200% HiDPI native rendering (Dark & Light)"),
    ];
    let shortcuts = [
        ("Ctrl+F / F3", i18n::tr("Focus search box")),
        ("F5", i18n::tr("Refresh installed programs")),
        (
            "Delete / Enter",
            i18n::tr("Simulate & uninstall selected program"),
        ),
        ("Alt+Left / Right", i18n::tr("Back / Forward")),
        ("Alt+D / Ctrl+L", i18n::tr("Edit address bar")),
        ("Ctrl+C", i18n::tr("Copy selected program name")),
        ("F1", i18n::tr("About Uninstall a program")),
    ];
    dialogs::show_about_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        &AboutInfo {
            app_name: i18n::tr(TITLE),
            version: env!("CARGO_PKG_VERSION"),
            summary: i18n::tr(
                "Installed APT, Flatpak, Snap, AppImage, Steam, and NFUA OS program manager.",
            ),
            bullets: &bullets,
            shortcuts: &shortcuts,
            footer: i18n::tr("NFUA OS — Programs and Features"),
        },
        &mut repaint,
    );
    let _ = surf.present(conn, win, gc, depth);
}

#[allow(clippy::too_many_arguments)]
fn open_view_menu(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons_mgr: &mut ProgramIcons,
    pal: &Palette,
    scale: f32,
    right_x: i32,
    root_y: i32,
    ui_state: &mut AppUi,
    cfg_path: &Path,
    surf: &ShmSurface,
    win: u32,
    gc: u32,
    depth: u8,
) {
    let mut items = vec![
        MenuItem::action("details", i18n::tr("Details")).with_mark(MenuMark::Check),
        MenuItem::Separator,
    ];
    for (i, &col_name) in PROG_COLUMNS.iter().enumerate().skip(1) {
        let shown = !ui_state.hidden_cols.contains(&i);
        items.push(
            MenuItem::action(format!("col:{i}"), i18n::tr(col_name)).with_mark(if shown {
                MenuMark::Check
            } else {
                MenuMark::None
            }),
        );
    }
    let menu_w = context_menu::measure_menu(&items, text, scale).width as i32;
    let root_x = view_menu_x(right_x, menu_w);
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };
    if let Some(id) = context_menu::show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        &mut icons_mgr.loader,
        &items,
        root_x,
        root_y,
        scale,
        None,
        Some(pal.light),
        Some(&mut repaint),
    ) {
        if let Some(ci) = id.strip_prefix("col:").and_then(|s| s.parse::<usize>().ok()) {
            ui_state.toggle_column(ci);
            if ci == 5 {
                save_setting_bool(cfg_path, "show_source", ui_state.show_source_col);
            }
        }
    }
    let _ = surf.present(conn, win, gc, depth);
}

/// Prefix the confirm dialog body with the read-only reason when `may_change` refuses changes.
fn with_read_only_note(body: &str, gate: &(bool, String)) -> String {
    match gate {
        (true, _) => body.to_string(),
        (false, why) => {
            if i18n::current_locale() == "en" {
                format!("Read-only: nothing will be changed ({why}).\n\n{body}")
            } else {
                format!("{}: {why}.\n\n{body}", i18n::tr("Read-only"))
            }
        }
    }
}

/// Left edge of a menu `menu_w` wide right-aligned to `right_x`, kept 4 px inside the screen.
fn view_menu_x(right_x: i32, menu_w: i32) -> i32 {
    (right_x - menu_w.max(0)).max(4)
}

#[allow(clippy::too_many_arguments)]
fn handle_row_menu_action(
    act: &str,
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_mgr: &mut ProgramIcons,
    pal: &Palette,
    scale: f32,
    ctx: &EnvCtx,
    inv: &mut Inventory,
    prot: &mut Protection,
    ui_state: &mut AppUi,
    clip: &mut Option<ClipboardManager>,
    scan_gen: &mut u64,
    scans_count: &mut u64,
    enrich_tx: &EnrichTx,
    gc: u32,
    depth: u8,
) {
    match act {
        "uninstall" => trigger_uninstall_flow(
            false, conn, screen_num, win, surf, text, icons_mgr, pal, scale, ctx, inv, prot,
            ui_state, scan_gen, scans_count, enrich_tx, gc, depth,
        ),
        "repair" => trigger_uninstall_flow(
            true, conn, screen_num, win, surf, text, icons_mgr, pal, scale, ctx, inv, prot,
            ui_state, scan_gen, scans_count, enrich_tx, gc, depth,
        ),
        "simulate" => {
            if let Some(p) = ui_state.selected_program(inv).cloned() {
                let pl = uninstall::plan_uninstall(ctx, &p, inv, prot, ui_state.max_also_removed);
                let body = pl.summary_body();
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                };
                let heading = if i18n::current_locale() == "en" {
                    format!("Simulation: {}", p.name)
                } else {
                    format!("{}: {}", i18n::tr("Simulation (Dry-Run)"), p.name)
                };
                let _ = dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    scale,
                    pal.light,
                    &ConfirmOpts {
                        title: i18n::tr("Simulation (Dry-Run)"),
                        heading: &heading,
                        body: &body,
                        confirm_label: i18n::tr("OK"),
                        cancel_label: i18n::tr("Close"),
                        danger: false,
                    },
                    &mut repaint,
                );
                let _ = surf.present(conn, win, gc, depth);
            }
        }
        "copy_name" => {
            if let Some(p) = ui_state.selected_program(inv) {
                if let Some(ref mut c) = clip {
                    c.set_text(conn, win, p.name.clone());
                }
            }
        }
        "copy_details" => {
            if let Some(p) = ui_state.selected_program(inv) {
                let txt = format!(
                    "{} | {} | {} | {}",
                    p.name,
                    p.publisher,
                    p.version,
                    p.source_short()
                );
                if let Some(ref mut c) = clip {
                    c.set_text(conn, win, txt);
                }
            }
        }
        "refresh" => {
            *scan_gen += 1;
            *scans_count += 1;
            let (ni, np) = scan_with_protection(ctx, true);
            *inv = ni;
            *prot = np;
            ui_state.rebuild_filtered(inv);
            spawn_enrichment(*scan_gen, ctx.clone(), inv, ui_state.show_system, enrich_tx.clone());
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn trigger_uninstall_flow(
    repair: bool,
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_mgr: &mut ProgramIcons,
    pal: &Palette,
    scale: f32,
    ctx: &EnvCtx,
    inv: &mut Inventory,
    prot: &mut Protection,
    ui_state: &mut AppUi,
    scan_gen: &mut u64,
    scans_count: &mut u64,
    enrich_tx: &EnrichTx,
    gc: u32,
    depth: u8,
) {
    let Some(p) = ui_state.selected_program(inv).cloned() else {
        return;
    };
    let pl = if repair {
        uninstall::plan_repair(ctx, &p, inv)
    } else {
        uninstall::plan_uninstall(ctx, &p, inv, prot, ui_state.max_also_removed)
    };
    let body = pl.summary_body();

    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };

    if !pl.ok() {
        let heading = if i18n::current_locale() == "en" {
            format!(
                "{} cannot be {} from here.",
                pl.title,
                if repair { "repaired" } else { "uninstalled" }
            )
        } else {
            format!(
                "{}: {}",
                pl.title,
                if repair {
                    i18n::tr("Repair")
                } else {
                    i18n::tr("Uninstall")
                }
            )
        };
        let _ = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win,
            text,
            scale,
            pal.light,
            &ConfirmOpts {
                title: i18n::tr(TITLE),
                heading: &heading,
                body: &body,
                confirm_label: i18n::tr("Close"),
                cancel_label: i18n::tr("Cancel"),
                danger: false,
            },
            &mut repaint,
        );
        let _ = surf.present(conn, win, gc, depth);
        return;
    }

    let heading = if i18n::current_locale() == "en" {
        if repair {
            format!("Repair {}?", pl.title)
        } else {
            format!("Are you sure you want to uninstall {}?", pl.title)
        }
    } else if repair {
        format!("{} {}?", i18n::tr("Repair"), pl.title)
    } else {
        format!("{} {}?", i18n::tr("Uninstall"), pl.title)
    };
    // Say up front when this run cannot change anything (the refusal used to show only after
    // the user had confirmed).
    let body = with_read_only_note(&body, &uninstall::may_change(ctx));
    let purge_label = if !repair && pl.can_purge {
        Some(i18n::tr_dyn(pl.purge_text.as_str()).into_owned())
    } else {
        None
    };
    let Some(purge) = dialogs_ui::show_uninstall_confirm_dialog(
        conn,
        screen_num,
        win,
        text,
        pal,
        scale,
        i18n::tr(TITLE),
        &heading,
        &body,
        if repair {
            i18n::tr("Repair")
        } else {
            i18n::tr("Uninstall")
        },
        purge_label.as_deref(),
        &mut repaint,
    ) else {
        let _ = surf.present(conn, win, gc, depth);
        return;
    };
    let _ = surf.present(conn, win, gc, depth);

    // Run uninstall/repair on a background worker streaming live output into the Progress modal
    let (exec_tx, exec_rx) = mpsc::channel::<uninstall::ExecEvent>();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let ctx_bg = ctx.clone();
    let pl_bg = pl.clone();
    let cancel_bg = Arc::clone(&cancel_flag);
    std::thread::spawn(move || {
        uninstall::execute_plan_streaming(&ctx_bg, &pl_bg, repair, purge, cancel_bg, exec_tx);
    });
    let prog_heading = if i18n::current_locale() == "en" {
        format!(
            "{} {}...",
            if repair { "Repairing" } else { "Uninstalling" },
            pl.title
        )
    } else {
        format!(
            "{}: {}...",
            if repair {
                i18n::tr("Repair")
            } else {
                i18n::tr("Uninstall")
            },
            pl.title
        )
    };
    let (ok, msg) = dialogs_ui::show_progress_dialog(
        conn,
        screen_num,
        win,
        text,
        pal,
        scale,
        i18n::tr(TITLE),
        &prog_heading,
        exec_rx,
        cancel_flag,
        &mut repaint,
    );

    if ok {
        ui_state.status_override = Some(msg);
        ui_state.warn_override = None;
        *scan_gen += 1;
        *scans_count += 1;
        let (ni, np) = scan_with_protection(ctx, true);
        *inv = ni;
        *prot = np;
        ui_state.rebuild_filtered(inv);
        spawn_enrichment(*scan_gen, ctx.clone(), inv, ui_state.show_system, enrich_tx.clone());
        ui_state.render(surf, text, icons_mgr, pal, scale, ctx, inv);
        let _ = surf.present(conn, win, gc, depth);

        // Post-uninstall leftover packages / unused runtimes check
        if !repair && (pl.kind == "deb" || pl.kind == "flatpak") {
            if let Some(leftovers) =
                uninstall::check_leftovers(ctx, &pl.kind, &pl.flatpak_inst, inv, prot)
            {
                let mut repaint_after = || {
                    let _ = surf.present(conn, win, gc, depth);
                };
                if dialogs_ui::show_leftovers_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    pal,
                    scale,
                    i18n::tr(TITLE),
                    &leftovers,
                    &mut repaint_after,
                ) {
                    let (ltx, lrx) = mpsc::channel::<uninstall::ExecEvent>();
                    let lcancel = Arc::new(AtomicBool::new(false));
                    let ctx_l = ctx.clone();
                    let argv_l = leftovers.remove_argv.clone();
                    let lcancel_bg = Arc::clone(&lcancel);
                    std::thread::spawn(move || {
                        uninstall::execute_argv_streaming(
                            &ctx_l,
                            i18n::tr("Removing leftover packages"),
                            argv_l,
                            lcancel_bg,
                            ltx,
                        );
                    });
                    let (lok, lmsg) = dialogs_ui::show_progress_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        pal,
                        scale,
                        i18n::tr(TITLE),
                        i18n::tr("Removing leftover packages..."),
                        lrx,
                        lcancel,
                        &mut repaint_after,
                    );
                    if lok {
                        ui_state.status_override = Some(lmsg);
                        *scan_gen += 1;
                        *scans_count += 1;
                        let (ni2, np2) = scan_with_protection(ctx, true);
                        *inv = ni2;
                        *prot = np2;
                        ui_state.rebuild_filtered(inv);
                        spawn_enrichment(
                            *scan_gen,
                            ctx.clone(),
                            inv,
                            ui_state.show_system,
                            enrich_tx.clone(),
                        );
                    } else {
                        ui_state.warn_override = Some(lmsg);
                        ui_state.dirty = true;
                    }
                }
            }
        }
    } else {
        ui_state.warn_override = Some(msg);
        ui_state.dirty = true;
    }
    ui_state.render(surf, text, icons_mgr, pal, scale, ctx, inv);
    let _ = surf.present(conn, win, gc, depth);
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::Termination::report(())
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()).is_some_and(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }

    let ctx = EnvCtx::from_env();
    let keys = build_keys();
    let cfg_path = settings_file();
    let sock = socket_path();

    // Standard CLI hooks (--status, --get, --set, --do, --keys, --version)
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    if let Some(code) = cli::run_hooks(
        &args,
        APP,
        &keys,
        Some(&sock),
        &cfg_path,
        true,
        || stopped_state(&ctx),
        || ipc::lock_pid(APP),
        &mut out,
        &mut err,
    ) {
        let _ = out.flush();
        let _ = err.flush();
        std::process::exit(code);
    }

    // --list [--json] [--tools] [--all]
    if args.first().map(|s| s.as_str()) == Some("--list") {
        let as_json = args.iter().any(|a| a == "--json");
        let tools_too = args.iter().any(|a| a == "--tools");
        let everything = args.iter().any(|a| a == "--all");
        std::process::exit(cmd_list(&ctx, as_json, tools_too, everything));
    }

    // --simulate NAME
    if args.first().map(|s| s.as_str()) == Some("--simulate") {
        if args.len() < 2 {
            eprintln!("{APP}: --simulate needs a program name");
            std::process::exit(2);
        }
        let target = args[1..].join(" ");
        std::process::exit(cmd_simulate(&ctx, &keys, &target));
    }

    // --quit
    if args.first().map(|s| s.as_str()) == Some("--quit") {
        if let AskResult::Reply(r) = ipc::ask(&sock, "QUIT", Duration::from_secs(3)) {
            if r.starts_with("ERR") {
                eprintln!("{APP}: {}", r.trim_start_matches("ERR "));
                std::process::exit(1);
            }
        }
        return;
    }

    // Parse remaining GUI args (--select, --standalone, --shot)
    let mut select: Option<String> = None;
    let mut standalone = false;
    let mut shot_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => {
                standalone = true;
                i += 1;
            }
            "--select" => {
                if i + 1 >= args.len() {
                    eprintln!("{APP}: --select needs a program name");
                    std::process::exit(2);
                }
                select = Some(args[i + 1].clone());
                i += 2;
            }
            "--shot" => {
                if i + 1 >= args.len() {
                    eprintln!("{APP}: --shot needs an output path");
                    std::process::exit(2);
                }
                shot_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                eprintln!("{APP}: unknown argument {other} (see --help)");
                std::process::exit(2);
            }
        }
    }

    let code = run_gui(ctx, keys, select, standalone, shot_path);
    std::process::exit(code);
}

#[cfg(test)]
pub(crate) fn test_locale_guard(code: &str) -> TestLocaleGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = i18n::active_locale();
    let _ = i18n::set_active_locale(code);
    TestLocaleGuard { _lock: lock, prev }
}

#[cfg(test)]
pub(crate) struct TestLocaleGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: String,
}

#[cfg(test)]
impl Drop for TestLocaleGuard {
    fn drop(&mut self) {
        let _ = i18n::set_active_locale(&self.prev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::{glob_match, maintainer_name, parse_dpkg_status_text};
    use crate::uninstall::{is_valid_flatpak_ref, is_valid_pkg_name, is_valid_snap_name, SimResult};

    #[test]
    fn confirm_body_names_the_read_only_gate() {
        let _guard = test_locale_guard("en");
        assert_eq!(with_read_only_note("Plan", &(true, String::new())), "Plan");
        let b = with_read_only_note("Plan", &(false, "test run".into()));
        assert!(b.starts_with("Read-only: nothing will be changed (test run)."));
        assert!(b.ends_with("\n\nPlan"));
    }

    #[test]
    fn view_menu_is_right_aligned_to_the_button() {
        assert_eq!(view_menu_x(1000, 440), 560);
        assert_eq!(view_menu_x(100, 440), 4);
        assert_eq!(view_menu_x(100, -5), 100);
    }

    #[test]
    fn idle_loop_sleeps_without_a_timeout_when_every_source_can_wake_it() {
        // Wake pipe + inotify + no IPC client: poll(2) sleeps until an fd is ready (0 wakeups).
        assert_eq!(loop_poll_ms(true, true, 0), -1);
        // Fallbacks only when a wake source is missing.
        assert_eq!(loop_poll_ms(false, true, 0), NO_WAKE_POLL_MS);
        assert_eq!(loop_poll_ms(true, false, 0), FILE_POLL_MS);
        assert_eq!(loop_poll_ms(true, true, 2), IPC_CLIENT_POLL_MS);
        assert_eq!(loop_poll_ms(false, false, 1), NO_WAKE_POLL_MS);
    }

    #[test]
    fn enrichment_send_wakes_the_loop_and_survives_a_closed_receiver() {
        let (rd, wr) = wake_pipe().expect("pipe");
        let (tx, rx) = mpsc::channel();
        let etx = EnrichTx { tx, wake: Some(Arc::new(wr)) };
        assert!(etx.send(EnrichMsg::FolderSize(1, "k".into(), 7)).is_ok());
        let mut pfd = libc::pollfd { fd: rd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert_eq!(n, 1, "wake pipe must be readable after a send");
        drain_wake(rd.as_raw_fd());
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0, "drained");
        assert!(matches!(rx.try_recv(), Ok(EnrichMsg::FolderSize(1, _, 7))));
        // Many sends never block on a full non-blocking pipe.
        for _ in 0..100_000 {
            let _ = etx.send(EnrichMsg::FolderSize(1, String::new(), 0));
        }
        drop(rx);
        assert!(etx.send(EnrichMsg::FolderSize(1, String::new(), 0)).is_err());
    }

    #[test]
    fn test_parse_dpkg_status_fast_and_accurate() {
        let sample = "\
Package: notes-app
Status: install ok installed
Priority: optional
Section: editors
Installed-Size: 5400
Maintainer: Ubuntu Developers <dev@ubuntu.example>
Architecture: amd64
Version: 2:4.5.1-0ubuntu2
Homepage: https://notes.example/help
Description: simple note taking
 Long description line.

Package: oldconf
Status: deinstall ok config-files
Priority: optional
Section: utils
Installed-Size: 10
Version: 0.1

Package: heldapp
Status: hold ok installed
Priority: optional
Section: utils
Installed-Size: 2000
Architecture: amd64
Version: 1.2.3
Description: held utility
";
        let pkgs = parse_dpkg_status_text(sample);
        assert_eq!(pkgs.len(), 2);
        assert!(!pkgs.contains_key("oldconf"));
        let notes = &pkgs["notes-app"];
        assert_eq!(notes.version, "2:4.5.1-0ubuntu2");
        assert_eq!(notes.size, 5400 * 1024);
        assert_eq!(maintainer_name(&notes.maintainer), "Ubuntu");
        assert!(!notes.hold);
        assert!(pkgs["heldapp"].hold);
    }

    #[test]
    fn test_glob_match_patterns() {
        assert!(glob_match("linux-image-*", "linux-image-7.0.0-43-generic"));
        assert!(glob_match("nvidia-*", "nvidia-driver-595-open"));
        assert!(!glob_match("nvidia-*", "notes-app"));
        assert!(glob_match("python3.*", "python3.14"));
        assert!(glob_match("libqt6core6*", "libqt6core6t64"));
    }

    #[test]
    fn test_sim_result_parser() {
        let out = "\
Reading package lists...
Building dependency tree...
The following packages were automatically installed and are no longer required:
  libmedia1 libunused2
The following packages will be REMOVED:
  media-player media-player-plugins
Remv media-player-plugins [0.41.0-2ubuntu4]
Remv media-player [0.41.0-2ubuntu4]
";
        let sim = SimResult::parse(0, out, "", vec!["apt-get".into(), "-s".into()]);
        assert_eq!(sim.remove.len(), 2);
        assert_eq!(sim.orphans, vec!["libmedia1", "libunused2"]);
        assert!(sim.install.is_empty());
        assert!(sim.errors.is_empty());
    }

    #[test]
    fn test_validators_and_formatting() {
        assert!(is_valid_pkg_name("media-player"));
        assert!(is_valid_pkg_name("libmulti1:i386"));
        assert!(!is_valid_pkg_name("-bad"));
        assert!(!is_valid_pkg_name("a;rm -rf /"));
        assert!(is_valid_snap_name("hello-snap"));
        assert!(!is_valid_snap_name("BAD_SNAP"));
        assert!(is_valid_flatpak_ref("app/org.example.Paint/x86_64/stable"));
        assert!(!is_valid_flatpak_ref("--unused"));

        let us = region::RegionFmt::from_parts("en_US", "en_US", "en_US", "en_US", "", "", "");
        assert_eq!(us.fmt_size(0), "0 bytes");
        assert_eq!(us.fmt_size(89), "89 bytes");
        assert_eq!(us.fmt_size(4096), "4.00 KB");
        assert_eq!(us.fmt_size(15_300_000), "14.5 MB");
        assert_eq!(us.fmt_num(12_345), "12,345");
        assert_eq!(us.fmt_date(1_793_000_000), "10/26/2026");

        let ua = region::RegionFmt::from_parts("uk_UA", "uk_UA", "uk_UA", "uk_UA", "", "", "");
        assert_eq!(ua.fmt_size(15_300_000), "14,5 MB");
        assert_eq!(ua.fmt_num(12_345), "12\u{00a0}345");
        assert_eq!(ua.fmt_date(1_793_000_000), "26.10.2026");

        let de = region::RegionFmt::from_parts("de_DE", "de_DE", "de_DE", "de_DE", "", "", "");
        assert_eq!(de.fmt_date(1_793_000_000), "26.10.2026");

        let gb = region::RegionFmt::from_parts("en_GB", "en_GB", "en_GB", "en_GB", "", "", "");
        assert_eq!(gb.fmt_date(1_793_000_000), "26/10/2026");

        let iso = region::RegionFmt::from_parts("C", "C", "C", "C", "", "", "");
        assert_eq!(iso.fmt_date(1_793_000_000), "2026-10-26");
    }

    #[test]
    fn test_system_locale_and_region_json_inheritance() {
        static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());

        let saved: Vec<(&str, Option<String>)> = [
            "LC_ALL",
            "LC_TIME",
            "LC_NUMERIC",
            "LANG",
            "NFUA_SHELL_REGION",
            "NFUA_SHELL_REGION_FILE",
        ]
        .iter()
        .map(|&k| (k, env::var(k).ok()))
        .collect();

        let base = env::temp_dir().join(format!("nfua-prog-region-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let reg_file = base.join("region.json");
        fs::write(&reg_file, r#"{"numbers": "system", "dates": "system"}"#).unwrap();

        env::remove_var("LC_ALL");
        env::remove_var("NFUA_SHELL_REGION");
        env::set_var("NFUA_SHELL_REGION_FILE", &reg_file);
        env::set_var("LANG", "en_US.UTF-8");

        // 1. LC_TIME=uk_UA.UTF-8 -> DD.MM.YYYY (never American!)
        env::set_var("LC_TIME", "uk_UA.UTF-8");
        env::set_var("LC_NUMERIC", "uk_UA.UTF-8");
        assert_eq!(fmt_date(1_793_000_000), "26.10.2026");
        assert_eq!(fmt_size(15_300_000), "14,5 MB");

        // 2. LC_TIME=de_DE.UTF-8 -> DD.MM.YYYY
        env::set_var("LC_TIME", "de_DE.UTF-8");
        assert_eq!(fmt_date(1_793_000_000), "26.10.2026");

        // 3. LC_TIME=en_GB.UTF-8 -> DD/MM/YYYY
        env::set_var("LC_TIME", "en_GB.UTF-8");
        assert_eq!(fmt_date(1_793_000_000), "26/10/2026");

        // 4. LC_TIME=en_US.UTF-8 -> MM/DD/YYYY
        env::set_var("LC_TIME", "en_US.UTF-8");
        env::set_var("LC_NUMERIC", "en_US.UTF-8");
        assert_eq!(fmt_date(1_793_000_000), "10/26/2026");
        assert_eq!(fmt_size(15_300_000), "14.5 MB");

        // 5. LC_TIME=C.UTF-8 -> clean ISO YYYY-MM-DD (never forced American)
        env::set_var("LC_TIME", "C.UTF-8");
        assert_eq!(fmt_date(1_793_000_000), "2026-10-26");

        // 6. Custom date_short override in region.json wins over LC_TIME
        fs::write(
            &reg_file,
            r#"{"numbers": "system", "dates": "system", "date_short": "%d-%m-%Y"}"#,
        )
        .unwrap();
        assert_eq!(fmt_date(1_793_000_000), "26-10-2026");

        // 7. NFUA_SHELL_REGION pin overrides region.json
        env::set_var("NFUA_SHELL_REGION", "en_US:uk_UA");
        assert_eq!(fmt_date(1_793_000_000), "26.10.2026");
        assert_eq!(fmt_size(15_300_000), "14.5 MB");

        // Restore environment cleanly
        for (k, v) in saved {
            match v {
                Some(val) => env::set_var(k, val),
                None => env::remove_var(k),
            }
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_antialiased_vector_chrome_glyphs() {
        for name in [
            "refresh", "search", "clear", "back", "forward", "up", "down", "right", "view",
            "sort_asc", "sort_desc",
        ] {
            let pix = icons::render_chrome_glyph(name, 32, (0xe6, 0xe6, 0xe6));
            assert_eq!(pix.w, 32);
            assert_eq!(pix.h, 32);
            let mut opaque = 0usize;
            let mut partial = 0usize;
            for px in pix.rgba.as_chunks::<4>().0 {
                if px[3] == 255 {
                    opaque += 1;
                } else if px[3] > 0 {
                    partial += 1;
                }
            }
            assert!(opaque > 0, "glyph {name} must render visible pixels");
            if name != "view" {
                assert!(
                    partial > 0,
                    "glyph {name} must have smooth anti-aliased edge pixels (found 0)"
                );
            }
        }
        // Verify refresh glyph bounding box is well-centered inside 32x32
        let ref_pix = icons::render_chrome_glyph("refresh", 32, (0xe6, 0xe6, 0xe6));
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (32usize, 0usize, 32usize, 0usize);
        for y in 0..32usize {
            for x in 0..32usize {
                if ref_pix.rgba[(y * 32 + x) * 4 + 3] > 16 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        let cx = (min_x + max_x) as f32 / 2.0;
        let cy = (min_y + max_y) as f32 / 2.0;
        assert!((cx - 16.0).abs() <= 2.0, "refresh glyph x-center off: {cx}");
        assert!((cy - 16.0).abs() <= 2.0, "refresh glyph y-center off: {cy}");

        // Verify 96px HiDPI app icon uses smooth anti-aliased vector drawing
        let app96 = icons::build_app_icon(96);
        assert_eq!(app96.w, 96);
        assert_eq!(app96.h, 96);
        let partial_96 = app96
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 0 && px[3] < 255)
            .count();
        assert!(partial_96 > 50, "96px app icon must be anti-aliased");
    }

    #[test]
    fn test_may_change_readonly_gate() {
        let ctx = EnvCtx {
            root: String::new(),
            bin: String::new(),
            home: "/tmp/nonexistent".into(),
            shell_dir: "/tmp/nonexistent/shell".into(),
            xdg_config_home: "/tmp/nonexistent/.config".into(),
            xdg_data_home: "/tmp/nonexistent/.local/share".into(),
        };
        env::set_var("NFUA_PROGRAMS_READONLY", "1");
        let (ok, why) = uninstall::may_change(&ctx);
        assert!(!ok);
        assert!(why.contains("read-only"));
        env::remove_var("NFUA_PROGRAMS_READONLY");
    }

    #[test]
    fn test_mock_dpkg_inventory_and_protection() {
        let base = env::temp_dir().join(format!("nfua-prog-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let home = base.join("home");
        fs::create_dir_all(root.join("var/lib/dpkg/info")).unwrap();
        fs::create_dir_all(root.join("usr/share/applications")).unwrap();
        fs::create_dir_all(root.join("var/log/apt")).unwrap();
        fs::create_dir_all(home.join(".config/nfua/programs")).unwrap();

        fs::write(
            root.join("var/lib/dpkg/status"),
            "\
Package: xfwm4
Status: install ok installed
Priority: optional
Section: xfce
Installed-Size: 3000
Maintainer: Ubuntu Developers <x@example>
Architecture: amd64
Version: 4.20.0-1
Description: window manager

Package: notes-app
Status: install ok installed
Priority: optional
Section: editors
Installed-Size: 5400
Maintainer: Example Team <team@example>
Architecture: amd64
Version: 2.0-1
Homepage: https://notes.example
Description: simple note taking
",
        )
        .unwrap();
        fs::write(
            root.join("var/lib/dpkg/info/notes-app.list"),
            "/usr/share/applications/notes-app.desktop\n/usr/bin/notes-app\n",
        )
        .unwrap();
        fs::write(
            root.join("usr/share/applications/notes-app.desktop"),
            "[Desktop Entry]\nType=Application\nName=Notes App\nExec=notes-app %F\nIcon=accessories-text-editor\n",
        )
        .unwrap();

        let ctx = EnvCtx {
            root: root.to_string_lossy().into_owned(),
            bin: String::new(),
            home: home.to_string_lossy().into_owned(),
            shell_dir: home.join("shell").to_string_lossy().into_owned(),
            xdg_config_home: home.join(".config").to_string_lossy().into_owned(),
            xdg_data_home: home.join(".local/share").to_string_lossy().into_owned(),
        };

        let (inv, prot) = scan_with_protection(&ctx, false);
        let notes = inv.find("notes-app").expect("notes-app found");
        assert_eq!(notes.name, "Notes App");
        assert!(!notes.system);
        assert!(notes.protected.is_empty());

        let xfwm = inv.find("xfwm4").expect("xfwm4 found");
        assert!(xfwm.system);
        assert!(!xfwm.protected.is_empty());
        assert!(prot.why("xfwm4").is_some());

        // UI filter & sort & address resolve checks
        let mut ui_state = AppUi::new(false, false, 10, false);
        ui_state.rebuild_filtered(&inv);
        assert_eq!(ui_state.filtered_prog_indices.len(), 1);
        assert_eq!(ui_state.resolve_address("Control Panel\\Programs\\Installed Updates"), Some("updates"));
        assert_eq!(ui_state.resolve_address("appwiz.cpl"), Some("programs"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_i18n_ukrainian_layout_and_render() {
        let _guard = test_locale_guard("uk");
        assert_eq!(i18n::tr(TITLE), "Видалити програму");
        assert_eq!(SourceFilter::All.label(), "Усі джерела");
        let inv = Inventory::new();
        let mut ui_state = AppUi::new(false, false, 10, true);
        ui_state.rebuild_filtered(&inv);
        assert_eq!(
            ui_state.empty_list_message(&inv),
            Some("Програми не встановлено.")
        );
        if let Some(mut text) = TextEngine::new(None) {
            let ctx = EnvCtx {
                root: String::new(),
                bin: String::new(),
                home: "/tmp/nonexistent".into(),
                shell_dir: "/tmp/nonexistent/shell".into(),
                xdg_config_home: "/tmp/nonexistent/.config".into(),
                xdg_data_home: "/tmp/nonexistent/.local/share".into(),
            };
            let mut icons_mgr = ProgramIcons::new();
            let pal = Palette::current_with_corners(CornerStyle::Rounded);
            let mut surf = ShmSurface::new_offscreen(1060, 660);
            ui_state.render(&mut surf, &mut text, &mut icons_mgr, &pal, 1.0, &ctx, &inv);
            assert!(ui_state.layout.cmd_uninstall.w > 60);
            assert!(ui_state.layout.cmd_organize.w > 60);
        }
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_selection() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let ctx = EnvCtx {
            root: "/tmp/nonexistent".into(),
            bin: String::new(),
            home: "/tmp/nonexistent".into(),
            shell_dir: "/tmp/nonexistent/shell".into(),
            xdg_config_home: "/tmp/nonexistent/.config".into(),
            xdg_data_home: "/tmp/nonexistent/.local/share".into(),
        };
        let (inv, _prot) = scan_with_protection(&ctx, false);
        let mut ui_state = AppUi::new(false, false, ALSO_LIMIT_DEFAULT as usize, true);
        ui_state.rebuild_filtered(&inv);
        ui_state.selected_key = Some("deb:demo".into());
        let mut icons_mgr = ProgramIcons::new();
        let pal = Palette::current_with_corners(CornerStyle::Rounded);
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons_mgr.clear();
            let w = ((DEFAULT_W_LOGICAL as f32) * ch.new).round() as u32;
            let h = ((DEFAULT_H_LOGICAL as f32) * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            ui_state.compute_layout(w as i32, h as i32, ch.new, &mut text, &ctx, &inv);
            ui_state.render(&mut surf, &mut text, &mut icons_mgr, &pal, ch.new, &ctx, &inv);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(ui_state.selected_key.as_deref(), Some("deb:demo"));
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, zwin.root, zwin.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }
}
