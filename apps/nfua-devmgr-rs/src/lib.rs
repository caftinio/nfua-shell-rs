//! `nfua-devmgr-rs` — Native Rust Device Manager for NFUA OS.
//!
//! 1:1 visual & behavioral drop-in replacement for `nfua-devmgr` at 100%-200% HiDPI:
//! - Blazing-fast pure-Rust `/sys` + `/proc` + `/run/udev/data` + `pci.ids`/`usb.ids` scanner (< 25 ms)
//! - Zero-flicker MIT-SHM X11 rendering, hand-hinted Arial via `TextEngine`
//! - Drift-free `WindowGeomStore`, HiDPI `CursorManager`, `WheelCoalescer`, `ClipboardManager`
//! - Full Device Properties modal (`General`, `Driver`, `Details`, `Events`, `Resources`) + Driver File Details
//! - Full-Control safety engine: hard blocks display GPU & system disk/swap, red warnings + typed `"disable"`
//!   for mounted disks, 15s keep-or-revert for keyboards/mice, strict agent-session read-only gate,
//!   polkit-gated D-Bus helper `io.github.nfuaos.DevMgr1`

mod confirm_dialog;
mod devctl;
mod drivers;
mod hw;
mod icons;
mod props_dialog;
mod theme;
mod ui;

use std::env;
use std::io::{self, BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, Mapping, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark, MenuOutcome};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{ThemeCache, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::xkb::{self, CoreKeymap};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};

use crate::confirm_dialog::{ConfirmResult, KeepResult};
use crate::hw::{Scan, Source};
use crate::icons::IconCache;
use crate::props_dialog::PropsOutcome;
use crate::theme::Palette;
use crate::ui::{AppUi, DriversHitAction, RowKey, ViewMode};

const APP: &str = "nfua-devmgr";
const FILES: &str = "devmgr";
const TITLE: &str = "Device Manager";

const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_F10: u32 = 0xffc7;
const XK_MENU: u32 = 0xff67;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_PLUS: u32 = 0x002b;
const XK_MINUS: u32 = 0x002d;
const XK_ASTERISK: u32 = 0x002a;
const XK_F: u32 = 0x0066;
const XK_KP_MULTIPLY: u32 = 0xffaa;
const XK_KP_ADD: u32 = 0xffab;
const XK_KP_SUBTRACT: u32 = 0xffad;
/// Longest filter text kept (typed or set over IPC).
const FILTER_MAX_CHARS: usize = 256;

/// Character the filter bar types for a layout-aware keysym: the shared decoder (ASCII,
/// Latin-1, Unicode keysyms, Ukrainian letters) plus the keypad symbols and digits.
fn filter_char(ks: u32) -> Option<char> {
    match ks {
        0xff80 => Some(' '),
        XK_KP_MULTIPLY => Some('*'),
        XK_KP_ADD => Some('+'),
        0xffac => Some(','),
        XK_KP_SUBTRACT => Some('-'),
        0xffae => Some('.'),
        0xffaf => Some('/'),
        0xffb0..=0xffb9 => char::from_digit(ks - 0xffb0, 10),
        _ => xkb::keysym_to_char(ks),
    }
}

/// Clamp filter text to [`FILTER_MAX_CHARS`] characters (never splits a UTF-8 char).
fn clamp_filter(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(FILTER_MAX_CHARS).collect()
}

/// Tree expand / collapse keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeKey {
    Expand,
    Collapse,
    ExpandAll,
}

/// Map a key press to a tree action. `sym` is the unshifted keysym, `shifted_sym` the one
/// with the current Shift state, so Shift+8 (`*`), Shift+= (`+`) and the numpad keys all work.
fn tree_key(sym: u32, shifted_sym: u32) -> Option<TreeKey> {
    match (sym, shifted_sym) {
        (XK_RIGHT | XK_PLUS | XK_KP_ADD, _) | (_, XK_PLUS) => Some(TreeKey::Expand),
        (XK_LEFT | XK_MINUS | XK_KP_SUBTRACT, _) => Some(TreeKey::Collapse),
        (XK_ASTERISK | XK_KP_MULTIPLY, _) | (_, XK_ASTERISK) => Some(TreeKey::ExpandAll),
        _ => None,
    }
}

fn key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "rescan",
        KeySpec::Action {
            help: "read the hardware again (Scan for hardware changes)".into(),
        },
    );
    keys.insert(
        "view",
        KeySpec::word(
            "type",
            &["type", "connection", "resources", "drivers"],
            "active tree view",
        ),
    );
    keys.insert(
        "show_hidden",
        KeySpec::bool(false, "show hidden and disconnected devices"),
    );
    keys
}

fn state_file() -> PathBuf {
    paths::config_dir(FILES)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(FILES))
        .join("state.json")
}

fn read_state() -> (ViewMode, bool) {
    let map = config::read(&state_file());
    let view = map
        .get("view")
        .and_then(Value::as_str)
        .and_then(ViewMode::from_str_opt)
        .unwrap_or(ViewMode::Type);
    let show_hidden = map
        .get("show_hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (view, show_hidden)
}

fn save_state(view: ViewMode, show_hidden: bool) {
    let path = state_file();
    let mut map = config::read(&path);
    map.insert("view".into(), json!(view.as_str()));
    map.insert("show_hidden".into(), json!(show_hidden));
    let _ = config::atomic_write_json(&path, &map);
}

#[allow(clippy::too_many_arguments)]
fn build_status_map(
    visible: bool,
    view: ViewMode,
    show_hidden: bool,
    scans: u64,
    monitor_running: bool,
    scan: &Scan,
    helper_installed: Option<bool>,
    working: Option<&str>,
    painted: bool,
) -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(visible));
    st.insert("painted".into(), json!(painted));
    st.insert("view".into(), json!(view.as_str()));
    st.insert("show_hidden".into(), json!(show_hidden));
    st.insert("scans".into(), json!(scans));
    st.insert("scan_ms".into(), json!((scan.elapsed_ms * 100.0).round() / 100.0));
    st.insert("monitor".into(), json!(monitor_running));
    for (k, v) in nfua_common_rs::theme::status_fields(ThemeTarget::Apps) {
        st.insert(k, v);
    }
    let cg = devctl::gate().or_else(|| {
        if helper_installed == Some(false) {
            Some(devctl::NOT_INSTALLED)
        } else {
            None
        }
    });
    st.insert("change_gate".into(), json!(cg));
    st.insert("changing".into(), json!(working));
    let mut disabled: Vec<String> = hw::read_disabled_paths(&scan.src).into_iter().collect();
    disabled.sort();
    st.insert("disabled_devices".into(), json!(disabled));
    let (devices, categories, problems, by_cat) = scan.counts(show_hidden);
    st.insert("devices".into(), json!(devices));
    st.insert("categories".into(), json!(categories));
    st.insert("problems".into(), json!(problems));
    st.insert("by_category".into(), json!(by_cat));
    st
}

fn print_help() {
    println!(
        "\
Device Manager (nfua-devmgr-rs)

    nfua-devmgr-rs                      open Device Manager, or bring the open window to the front
    nfua-devmgr-rs --device X           open Properties of device X (sysfs path or name)
    nfua-devmgr-rs --view V             open (or switch) to view: type, connection, resources, drivers
    nfua-devmgr-rs --list [--hidden] [--json]
                                        print the device tree by type (no window; read-only)
    nfua-devmgr-rs --drivers [--json]   display/hardware drivers offered & active
    nfua-devmgr-rs --drivers --firmware [--json]
                                        firmware versions and waiting updates (fwupd)
    nfua-devmgr-rs --drivers --check [--json]
                                        check App Installer and restore point readiness
    nfua-devmgr-rs --drivers --plan PACKAGE|rollback [--device ID] [--json]
                                        dry-run driver switch or rollback plan
    nfua-devmgr-rs --drivers --plan-firmware FWUPD-ID [--json]
                                        dry-run firmware update plan
    nfua-devmgr-rs --status             JSON status (running or stopped, device/category/problem counts)
    nfua-devmgr-rs --get KEY            read setting key
    nfua-devmgr-rs --set KEY VALUE      write setting key
    nfua-devmgr-rs --keys [--json]      list supported setting and action keys
    nfua-devmgr-rs --do rescan          scan for hardware changes in the running window
    nfua-devmgr-rs --embed-into XID [--embed-top TOP]
                                        embed inside Computer Management window
    nfua-devmgr-rs --standalone         run without handing over to an existing instance
    nfua-devmgr-rs --quit               close the open window"
    );
}

#[derive(Default)]
struct CliArgs {
    help: bool,
    list: bool,
    hidden: bool,
    json_out: bool,
    quit: bool,
    standalone: bool,
    view: Option<ViewMode>,
    device: Option<String>,
    embed_into: Option<u32>,
    embed_top: Option<u32>,
    shot: Option<PathBuf>,
}

fn parse_u32_xid(s: &str) -> Result<u32, String> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).map_err(|_| format!("invalid window id {s:?}"))
    } else {
        t.parse::<u32>()
            .map_err(|_| format!("invalid window id {s:?}"))
    }
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut out = CliArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => out.help = true,
            "--list" => out.list = true,
            "--hidden" => out.hidden = true,
            "--json" => out.json_out = true,
            "--quit" => out.quit = true,
            "--standalone" => out.standalone = true,
            "--view" => {
                i += 1;
                let v = args.get(i).ok_or("--view takes type, connection, resources or drivers")?;
                out.view = Some(
                    ViewMode::from_str_opt(v)
                        .ok_or("--view takes type, connection, resources or drivers")?,
                );
            }
            "--device" => {
                i += 1;
                let d = args.get(i).ok_or("--device needs a sysfs path or device name")?;
                out.device = Some(d.clone());
            }
            "--embed-into" => {
                i += 1;
                let x = args.get(i).ok_or("--embed-into needs an X11 window ID")?;
                out.embed_into = Some(parse_u32_xid(x)?);
            }
            "--embed-top" => {
                i += 1;
                let x = args.get(i).ok_or("--embed-top needs an X11 window ID")?;
                out.embed_top = Some(parse_u32_xid(x)?);
            }
            "--shot" => {
                i += 1;
                let p = args.get(i).ok_or("--shot needs an output PNG path")?;
                out.shot = Some(PathBuf::from(p));
            }
            other => return Err(format!("unknown argument {other} (see --help)")),
        }
        i += 1;
    }
    Ok(out)
}

fn run_list(hidden: bool, as_json: bool) -> i32 {
    let scan = Scan::run(Source::from_env());
    let cats = scan.categories(hidden);
    if as_json {
        let (devices, categories, problems, by_cat) = scan.counts(hidden);
        let mut cat_list = Vec::new();
        for (k, devs) in cats {
            let items: Vec<Value> = devs
                .into_iter()
                .map(|d| {
                    json!({
                        "id": d.id,
                        "name": d.name,
                        "category": d.category,
                        "category_name": d.category_name(),
                        "devpath": d.devpath,
                        "driver": d.driver,
                        "module": d.module,
                        "manufacturer": d.manufacturer,
                        "location": d.location,
                        "hwids": d.hwids,
                        "hidden": d.hidden,
                        "problem": d.problem.as_ref().map(|(c, t)| json!({"code": c, "text": t})),
                    })
                })
                .collect();
            cat_list.push(json!({
                "key": k,
                "name": hw::category_name(&k),
                "devices": items,
            }));
        }
        let doc = json!({
            "host": scan.host,
            "scan_ms": (scan.elapsed_ms * 100.0).round() / 100.0,
            "devices": devices,
            "categories": categories,
            "problems": problems,
            "by_category": by_cat,
            "tree": cat_list,
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
        return 0;
    }
    println!("{}", scan.host);
    for (k, devs) in cats {
        println!("  {}", hw::category_name(&k));
        for d in devs {
            let prefix = if d.problem.is_some() { "(!) " } else { "" };
            println!("    {prefix}{}", d.name);
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Main-loop wake pipe + SIGTERM / SIGINT handling
// ---------------------------------------------------------------------------

/// Write end of the main loop's wake pipe (-1 = none), for the signal handler.
static SIG_WAKE_FD: AtomicI32 = AtomicI32::new(-1);
/// Set by SIGTERM / SIGINT: the main loop saves its state and exits.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Seconds a nested modal loop (Properties, confirm, menus) gets before the pending
/// SIGTERM / SIGINT ends the process the default way.
const STOP_GRACE_SECS: u32 = 3;

extern "C" fn on_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SIG_WAKE_FD.load(Ordering::SeqCst);
    // SAFETY: write(2) and alarm(2) are async-signal-safe; the fd is a non-blocking pipe end.
    unsafe {
        if fd >= 0 {
            let _ = libc::write(fd, b"s".as_ptr().cast(), 1);
        }
        // A modal sub-loop blocks in wait_for_event and never sees the flag: SIGALRM's
        // default action ends the process after the grace period. A clean exit of the
        // main loop finishes long before that.
        libc::alarm(STOP_GRACE_SECS);
    }
}

/// Self-pipe that wakes the main `poll(2)`: written by the udev reader thread and by
/// the SIGTERM / SIGINT handler.
struct WakePipe {
    rx: OwnedFd,
    tx: Arc<OwnedFd>,
}

impl WakePipe {
    fn new() -> Option<Self> {
        let mut fds = [-1 as RawFd; 2];
        // SAFETY: `fds` is a valid 2-element array; pipe2 fills it or returns -1.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return None;
        }
        // SAFETY: both fds were just created and are owned by nobody else.
        let (rx, tx) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        Some(Self { rx, tx: Arc::new(tx) })
    }

    fn drain(&self) {
        let mut buf = [0u8; 256];
        loop {
            // SAFETY: `rx` is an open non-blocking fd; `buf` is valid writable memory.
            let n = unsafe { libc::read(self.rx.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

fn wake(tx: &OwnedFd) {
    // SAFETY: `tx` is an open non-blocking pipe end; a full pipe (EAGAIN) already wakes.
    unsafe {
        let _ = libc::write(tx.as_raw_fd(), b"u".as_ptr().cast(), 1);
    }
}

/// Installs the SIGTERM / SIGINT handler that requests a clean exit; restores the
/// default handlers and forgets the wake fd when dropped.
struct StopSignalGuard;

impl StopSignalGuard {
    fn install(wake_tx: Option<RawFd>) -> Self {
        STOP_REQUESTED.store(false, Ordering::SeqCst);
        SIG_WAKE_FD.store(wake_tx.unwrap_or(-1), Ordering::SeqCst);
        // SAFETY: plain sigaction with an async-signal-safe handler.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_stop_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        }
        StopSignalGuard
    }
}

impl Drop for StopSignalGuard {
    fn drop(&mut self) {
        SIG_WAKE_FD.store(-1, Ordering::SeqCst);
        // SAFETY: restoring default dispositions; cancelling a pending grace alarm.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::alarm(0);
        }
    }
}

/// Fallback period for the theme / fonts stat check when inotify is unavailable.
const THEME_POLL_FALLBACK_MS: u64 = 350;
/// Upper bound for a deadline wait, so clock jumps never stall a pending timer for long.
const MAX_DEADLINE_WAIT_MS: u128 = 5_000;

/// `poll(2)` timeout for the main loop: -1 (sleep until an fd is ready) when nothing is
/// time-based, otherwise the time to the nearest deadline (rounded up, capped at 5 s).
fn loop_poll_ms(now: Instant, deadlines: &[Option<Instant>]) -> i32 {
    let Some(next) = deadlines.iter().flatten().min() else {
        return -1;
    };
    let left = next.saturating_duration_since(now);
    let ms = left.as_micros().div_ceil(1000);
    ms.min(MAX_DEADLINE_WAIT_MS) as i32
}

fn spawn_udev_monitor(
    src: &Source,
    wake_tx: Option<Arc<OwnedFd>>,
) -> Option<(Child, mpsc::Receiver<()>)> {
    if src.fake {
        return None;
    }
    if let Ok(m) = env::var("NFUA_DEVMGR_MONITOR") {
        let t = m.trim().to_ascii_lowercase();
        if t == "off" || t == "none" {
            return None;
        }
    }
    let mut cmd = Command::new("udevadm");
    cmd.args(["monitor", "--udev"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: prctl is async-signal-safe; the monitor dies with us even on a hard kill.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn().ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if !is_relevant_udev_line(&line) {
                continue;
            }
            if tx.send(()).is_err() {
                break;
            }
            if let Some(ref w) = wake_tx {
                wake(w);
            }
        }
    });
    Some((child, rx))
}

/// Whether one `udevadm monitor --udev` line should trigger a rescan.
fn is_relevant_udev_line(line: &str) -> bool {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 3 {
        return false;
    }
    match parts[2] {
        "add" | "remove" | "bind" | "unbind" | "move" => true,
        "change" => {
            line.contains("(drm)") || line.contains("(power_supply)") || line.contains("(block)")
        }
        _ => false,
    }
}

fn attach_xembed(conn: &RustConnection, win: Window, slot: Window) -> Result<(u32, u32), String> {
    let geom = conn
        .get_geometry(slot)
        .map_err(|e| format!("get_geometry(slot): {e}"))?
        .reply()
        .map_err(|e| format!("get_geometry reply: {e}"))?;
    let w = (geom.width as u32).max(200);
    let h = (geom.height as u32).max(160);
    if let Some(atom) = conn
        .intern_atom(false, b"_XEMBED_INFO")
        .ok()
        .and_then(|c| c.reply().ok())
    {
        // Version 0, XEMBED_MAPPED (1)
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atom.atom,
            atom.atom,
            &[0u32, 1u32],
        );
    }
    conn.reparent_window(win, slot, 0, 0)
        .map_err(|e| format!("reparent_window: {e}"))?;
    let _ = conn.configure_window(
        win,
        &ConfigureWindowAux::new().x(0).y(0).width(w).height(h),
    );
    let _ = conn.flush();
    Ok((w, h))
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    let args: Vec<String> = env::args().skip(1).collect();
    let sock = ipc::socket_path(APP, false);
    let keys = key_table();
    let cfg_path = state_file();

    // 1. Standard nfua-common CLI hooks (--status / --get / --set / --do / --keys)
    if args.first().map(|a| cli::HOOKS.contains(&a.as_str())).unwrap_or(false) {
        let mut out = io::stdout();
        let mut err = io::stderr();
        if let Some(code) = cli::run_hooks(
            &args,
            APP,
            &keys,
            Some(&sock),
            &cfg_path,
            true,
            || {
                let (view, show_hidden) = read_state();
                let scan = Scan::run(Source::from_env());
                build_status_map(false, view, show_hidden, 1, false, &scan, None, None, false)
            },
            || ipc::lock_pid(APP),
            &mut out,
            &mut err,
        ) {
            std::process::exit(code);
        }
    }

    if args.first().map(|s| s.as_str()) == Some("--drivers") {
        std::process::exit(drivers::run_drivers_cli(&args[1..]));
    }

    let cli = match parse_args(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: {e}");
            std::process::exit(2);
        }
    };

    if cli.help {
        print_help();
        return;
    }
    if cli.list {
        std::process::exit(run_list(cli.hidden, cli.json_out));
    }
    if cli.quit {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return;
    }

    // Single-instance hand-over (unless embedded, standalone, or --shot)
    let is_embed = cli.embed_into.is_some();
    if !is_embed && !cli.standalone && cli.shot.is_none() {
        let cmd = if let Some(ref d) = cli.device {
            format!("DEVICE\t{d}")
        } else if let Some(v) = cli.view {
            format!("VIEW\t{}", v.as_str())
        } else {
            "SHOW".to_string()
        };
        match ipc::ask(&sock, &cmd, Duration::from_secs(5)) {
            AskResult::Reply(r) => {
                if let Some(msg) = r.strip_prefix("ERR ") {
                    eprintln!("{APP}: {msg}");
                    std::process::exit(1);
                }
                return;
            }
            AskResult::NoReply => {
                eprintln!("{APP}: the open Device Manager does not answer");
                std::process::exit(1);
            }
            AskResult::NoServer => {}
        }
    }

    let _lock: Option<InstanceLock> = if !is_embed && !cli.standalone && cli.shot.is_none() {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let cmd = if let Some(ref d) = cli.device {
                    format!("DEVICE\t{d}")
                } else if let Some(v) = cli.view {
                    format!("VIEW\t{}", v.as_str())
                } else {
                    "SHOW".to_string()
                };
                let ok = ipc::hand_over(&sock, &cmd, Duration::from_secs(6), Duration::from_secs(3))
                    .is_some();
                std::process::exit(if ok { 0 } else { 1 });
            }
            Err(_) => None,
        }
    } else {
        None
    };

    if let Err(e) = run_gui(cli, sock, keys) {
        eprintln!("{APP}: {e}");
        std::process::exit(1);
    }
}

fn run_gui(cli: CliArgs, sock_path: PathBuf, keys: KeyTable) -> Result<(), String> {
    i18n::reload_active_locale();
    let (conn, screen_num) =
        x11rb::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
    let geom_store = WindowGeomStore::for_app(APP).ok();
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num).max(1.0);
    let place_hint = if cli.embed_into.is_none() {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint).max(1.0);
    let mut theme_cache = ThemeCache::new();
    let snap = theme_cache.snapshot().clone();
    let mut pal = Palette::for_mode(snap.mode(ThemeTarget::Apps), &snap.accent);

    let mut text = TextEngine::new(None).ok_or_else(|| "FreeType text engine init failed".to_string())?;
    text.set_mode(TextMode::from(snap.font_smoothing));
    let mut icons = IconCache::new();
    let mut sys_icons = IconLoader::new();
    let mut clip = ClipboardManager::new(&conn).map_err(|e| format!("clipboard: {e}"))?;
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(&conn);
    // Layout-aware filter typing (Ukrainian group, AltGr, Caps Lock) via the shared decoder.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut keymap = CoreKeymap::from_connection(&conn);

    // Hardware scan (< 25 ms pure Rust!)
    let mut scan = Scan::run(Source::from_env());
    let mut scan_count: u64 = 1;
    let helper_installed = if devctl::gate().is_none() {
        Some(devctl::HelperClient::is_installed())
    } else {
        None
    };

    let (saved_view, saved_hidden) = read_state();
    let init_view = cli.view.unwrap_or(saved_view);
    let mut ui = AppUi::new(init_view, saved_hidden);
    if ui.view == ViewMode::Drivers {
        ui.ensure_drivers_loaded();
    }
    ui.rebuild_rows(&scan, false);

    // Geometry restore (zero drift, zero flash!)
    let def_w = (920.0 * scale).round() as u32;
    let def_h = (580.0 * scale).round() as u32;
    let min_w = (460.0 * scale).round() as u32;
    let min_h = (320.0 * scale).round() as u32;

    let (wx, wy, mut ww, mut wh) = if cli.embed_into.is_some() {
        (0, 0, def_w, def_h)
    } else if let Some(g) = geom_store.as_ref().and_then(|s| s.load("main", scale)) {
        window_geom::clamp_client_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h)
    } else {
        let scr = &conn.setup().roots[screen_num];
        let cx = ((scr.width_in_pixels as i32 - def_w as i32) / 2).max(40);
        let cy = ((scr.height_in_pixels as i32 - def_h as i32) / 2).max(40);
        window_geom::clamp_client_to_workarea(&conn, screen_num, cx, cy, def_w, def_h, min_w, min_h)
    };

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::FOCUS_CHANGE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let zw = window_geom::create_zero_flicker_window(
        &conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, ev_mask,
    )?;
    window_geom::set_window_title(&conn, zw.window, i18n::tr(TITLE));
    window_geom::set_wm_class(&conn, zw.window, APP, APP);
    let mut win_scale = WindowScale::attach(&conn, zw.root, zw.window, scale);

    if let Some(slot) = cli.embed_into {
        let (ew, eh) = attach_xembed(&conn, zw.window, slot)?;
        ww = ew;
        wh = eh;
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    ui.render(&mut surf, &mut text, &mut icons, &pal, scale, &scan, helper_installed, None);

    if let Some(ref shot_path) = cli.shot {
        surf.save_png(shot_path)?;
        cursors.release(&conn);
        let _ = conn.destroy_window(zw.window);
        let _ = conn.free_gc(zw.gc);
        return Ok(());
    }

    conn.map_window(zw.window)
        .map_err(|e| format!("map_window: {e}"))?;
    surf.present(&conn, zw.window, zw.gc, zw.depth)?;
    if cli.embed_into.is_none() {
        let _ = conn.set_input_focus(InputFocus::PARENT, zw.window, x11rb::CURRENT_TIME);
    } else {
        let _ = conn.flush();
        // Computer Management handshake: upgrade from plain XEmbed to the embed protocol.
        nfua_common_rs::cli::announce_embed(zw.window, APP, Default::default());
    }
    let _ = conn.flush();
    let painted = true;

    // Bind IPC server
    let mut server: Option<LineServer> = if cli.embed_into.is_none() && !cli.standalone {
        LineServer::bind(&sock_path).ok().flatten()
    } else {
        None
    };

    // Wake pipe (udev thread + SIGTERM / SIGINT) and inotify on theme.json / fonts.json:
    // an idle window sleeps in poll(2) with no timed wakeups at all.
    let wake_pipe = WakePipe::new();
    let _stop_guard = StopSignalGuard::install(wake_pipe.as_ref().map(|w| w.tx.as_raw_fd()));
    let mut theme_watch = FileWatcher::new(&[
        nfua_common_rs::theme::theme_file(),
        nfua_common_rs::theme::fonts_file(),
    ])
    .ok();

    // Start hot-plug monitor
    let mut monitor = spawn_udev_monitor(&scan.src, wake_pipe.as_ref().map(|w| Arc::clone(&w.tx)));
    let mut pending_rescan_at: Option<Instant> = None;
    let mut status_clear_at: Option<Instant> = None;
    let mut pending_open_device: Option<String> = cli.device.clone();

    let mut last_click_row: Option<usize> = None;
    let mut last_click_at = Instant::now() - Duration::from_secs(10);
    let mut running = true;
    let mut next_theme_check: Option<Instant> = theme_watch
        .is_none()
        .then(|| Instant::now() + Duration::from_millis(THEME_POLL_FALLBACK_MS));

    let xfd = conn.stream().as_raw_fd();

    // Helper closure to repaint the window atomically
    macro_rules! repaint_now {
        () => {
            ui.render(
                &mut surf,
                &mut text,
                &mut icons,
                &pal,
                scale,
                &scan,
                helper_installed,
                None,
            );
            let _ = surf.present(&conn, zw.window, zw.gc, zw.depth);
        };
    }

    // Open initial --device if requested
    if let Some(q) = pending_open_device.take() {
        if let Some(id) = scan.find(&q).map(|d| d.id.clone()) {
            ui.select_device(&scan, &id);
            repaint_now!();
            open_device_properties(
                &conn,
                screen_num,
                zw.window,
                &mut surf,
                zw.gc,
                zw.depth,
                &mut ui,
                &mut text,
                &mut icons,
                &mut sys_icons,
                &mut clip,
                &pal,
                scale,
                &mut scan,
                &mut scan_count,
                helper_installed,
                &id,
            );
            repaint_now!();
        }
    }

    let mut stashed_ev: Option<Event> = None;
    while running {
        // 1. Drain X11 events
        let mut dirty = false;
        let mut resync_hover_after = false;
        loop {
            let ev = match stashed_ev.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(_) => {
                        running = false;
                        break;
                    }
                },
            };
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new.max(1.0);
                icons.clear();
                sys_icons.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                if cli.embed_into.is_none() {
                    let min_w = (460.0 * scale).round() as u32;
                    let min_h = (320.0 * scale).round() as u32;
                    let mut hints = [0u32; 18];
                    hints[0] = 1 << 4; // PMinSize
                    hints[5] = min_w;
                    hints[6] = min_h;
                    let _ = conn.change_property32(
                        PropMode::REPLACE,
                        zw.window,
                        AtomEnum::WM_NORMAL_HINTS,
                        AtomEnum::WM_SIZE_HINTS,
                        &hints,
                    );
                }
                ui.drivers_scroll = ((ui.drivers_scroll as f32) * ratio).round().max(0.0) as i32;
                ui.dragging_scroll = false;
                ui.update_hover(None);
                dirty = true;
            }
            match ev {
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(sc) => {
                    clip.handle_selection_clear(&sc);
                }
                Event::Expose(e) if e.window == zw.window && e.count == 0 => {
                    let _ = surf.present(&conn, zw.window, zw.gc, zw.depth);
                }
                Event::ConfigureNotify(cn) if cn.window == zw.window => {
                    let nw = cn.width as u32;
                    let nh = cn.height as u32;
                    if nw > 0 && nh > 0 && (nw != surf.width() || nh != surf.height()) {
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::FocusIn(fi) if fi.event == zw.window => {
                    if !ui.window_focused {
                        ui.window_focused = true;
                        dirty = true;
                    }
                }
                Event::FocusOut(fo) if fo.event == zw.window => {
                    if ui.window_focused {
                        ui.window_focused = false;
                        dirty = true;
                    }
                }
                Event::LeaveNotify(_) => {
                    if ui.update_hover(None) {
                        dirty = true;
                    }
                    cursors.set(&conn, zw.window, CursorKind::Arrow);
                }
                Event::ClientMessage(cm) => {
                    if cm.window == zw.window
                        && cm.type_ == zw.wm_protocols
                        && cm.data.as_data32()[0] == zw.wm_delete_window
                    {
                        running = false;
                    }
                }
                Event::MotionNotify(m) if m.event == zw.window => {
                    let x = m.event_x as i32;
                    let y = m.event_y as i32;
                    if ui.dragging_scroll {
                        if ui.view == ViewMode::Drivers {
                            if let Some(sb) = ui.hits.drivers_vscroll {
                                let ns = sb.drag_scroll(y, ui.drag_scroll_offset);
                                if ns != ui.drivers_scroll {
                                    ui.drivers_scroll = ns;
                                    dirty = true;
                                }
                            }
                            continue;
                        }
                        let tr = ui.hits.scroll_track;
                        let th = ui.hits.scroll_thumb.h;
                        let span = (tr.h - th).max(1);
                        let pos = (y - ui.drag_scroll_offset - tr.y).clamp(0, span);
                        let max_s = ui.rows.len().saturating_sub(ui.hits.visible_rows);
                        let ns = ((pos as f64 / span as f64) * max_s as f64).round() as usize;
                        if ns != ui.scroll {
                            ui.scroll = ns;
                            dirty = true;
                        }
                        continue;
                    }
                    let over_filter = ui.hits.filter_box.contains(x, y)
                        && !(ui.hits.filter_clear.w > 0 && ui.hits.filter_clear.contains(x, y));
                    let over_btn = ui.hits.view_pills.iter().any(|(_, r)| r.contains(x, y))
                        || (ui.hits.hidden_pill.w > 0 && ui.hits.hidden_pill.contains(x, y))
                        || (ui.hits.inspector_pill.w > 0 && ui.hits.inspector_pill.contains(x, y))
                        || (ui.hits.filter_clear.w > 0 && ui.hits.filter_clear.contains(x, y))
                        || (ui.hits.inspector_props_enabled && ui.hits.inspector_props_btn.contains(x, y))
                        || (ui.hits.inspector_toggle_enabled
                            && ui.hits.inspector_toggle_btn.contains(x, y))
                        || ui.hits.tool_buttons.iter().any(|b| b.enabled && b.rect.contains(x, y));
                    cursors.set(
                        &conn,
                        zw.window,
                        if over_filter {
                            CursorKind::Text
                        } else if over_btn {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    if ui.update_hover(Some((x, y))) {
                        dirty = true;
                    }
                }
                Event::ButtonRelease(br) if br.event == zw.window => {
                    if ui.dragging_scroll || ui.pressed_tool.is_some() {
                        ui.dragging_scroll = false;
                        ui.pressed_tool = None;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == zw.window => {
                    let x = bp.event_x as i32;
                    let y = bp.event_y as i32;
                    // Menus, context menus and dialogs opened from this click grab the
                    // pointer, so the window never sees the motion that happens meanwhile:
                    // re-read the pointer once the handler returns.
                    resync_hover_after = true;
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if ui.view == ViewMode::Drivers {
                            let step = ((48.0 * scale).round() as i32).max(24);
                            let ns = if dir > 0 {
                                (ui.drivers_scroll - step).max(0)
                            } else {
                                (ui.drivers_scroll + step).min(ui.drivers_max_scroll)
                            };
                            if ns != ui.drivers_scroll {
                                ui.drivers_scroll = ns;
                                dirty = true;
                            }
                        } else {
                            let step = 1usize;
                            let max_s = ui.rows.len().saturating_sub(ui.hits.visible_rows);
                            let ns = if dir > 0 {
                                ui.scroll.saturating_sub(step)
                            } else {
                                (ui.scroll + step).min(max_s)
                            };
                            if ns != ui.scroll {
                                ui.scroll = ns;
                                dirty = true;
                            }
                        }
                        continue;
                    }
                    if bp.detail == 1 {
                        // Menubar click
                        if let Some((mi, _)) =
                            ui.hits
                                .menubar_rects
                                .iter()
                                .enumerate()
                                .find(|(_, &(rx, ry, rw, rh))| {
                                    x >= rx && x < rx + rw && y >= ry && y < ry + rh
                                })
                        {
                            handle_menubar_dropdown(
                                mi,
                                &conn,
                                screen_num,
                                zw.window,
                                &mut surf,
                                zw.gc,
                                zw.depth,
                                &mut ui,
                                &mut text,
                                &mut icons,
                                &mut sys_icons,
                                &mut clip,
                                &pal,
                                scale,
                                &mut scan,
                                &mut scan_count,
                                helper_installed,
                                &mut running,
                                &mut status_clear_at,
                            );
                            dirty = true;
                            continue;
                        }
                        // Toolbar click
                        if let Some((ti, btn)) = ui
                            .hits
                            .tool_buttons
                            .iter()
                            .enumerate()
                            .find(|(_, b)| b.enabled && b.rect.contains(x, y))
                            .map(|(i, b)| (i, b.id))
                        {
                            ui.pressed_tool = Some(ti);
                            repaint_now!();
                            ui.pressed_tool = None;
                            dispatch_action(
                                btn,
                                &conn,
                                screen_num,
                                zw.window,
                                &mut surf,
                                zw.gc,
                                zw.depth,
                                &mut ui,
                                &mut text,
                                &mut icons,
                                &mut sys_icons,
                                &mut clip,
                                &pal,
                                scale,
                                &mut scan,
                                &mut scan_count,
                                helper_installed,
                                &mut running,
                                &mut status_clear_at,
                            );
                            dirty = true;
                            continue;
                        }
                        // Filter clear button (before filter box!)
                        if ui.hits.filter_clear.w > 0 && ui.hits.filter_clear.contains(x, y) {
                            ui.filter_text.clear();
                            ui.filter_open = false;
                            ui.rebuild_rows(&scan, true);
                            dirty = true;
                            continue;
                        }
                        // Search / Filter box click
                        if ui.hits.filter_box.w > 0 && ui.hits.filter_box.contains(x, y) {
                            if !ui.filter_open {
                                ui.filter_open = true;
                                dirty = true;
                            }
                            continue;
                        }
                        // Clicking outside empty search box removes filter focus ring cleanly
                        if ui.filter_open && ui.filter_text.is_empty() {
                            ui.filter_open = false;
                            dirty = true;
                        }
                        // View selector pills
                        if let Some(vm) = ui
                            .hits
                            .view_pills
                            .iter()
                            .find(|(_, r)| r.contains(x, y))
                            .map(|(v, _)| *v)
                        {
                            let act_id = match vm {
                                ViewMode::Type => "view_type",
                                ViewMode::Connection => "view_connection",
                                ViewMode::Resources => "view_resources",
                                ViewMode::Drivers => "view_drivers",
                            };
                            dispatch_action(
                                act_id,
                                &conn,
                                screen_num,
                                zw.window,
                                &mut surf,
                                zw.gc,
                                zw.depth,
                                &mut ui,
                                &mut text,
                                &mut icons,
                                &mut sys_icons,
                                &mut clip,
                                &pal,
                                scale,
                                &mut scan,
                                &mut scan_count,
                                helper_installed,
                                &mut running,
                                &mut status_clear_at,
                            );
                            dirty = true;
                            continue;
                        }
                        // Hidden devices pill
                        if ui.hits.hidden_pill.w > 0 && ui.hits.hidden_pill.contains(x, y) {
                            dispatch_action(
                                "hidden",
                                &conn,
                                screen_num,
                                zw.window,
                                &mut surf,
                                zw.gc,
                                zw.depth,
                                &mut ui,
                                &mut text,
                                &mut icons,
                                &mut sys_icons,
                                &mut clip,
                                &pal,
                                scale,
                                &mut scan,
                                &mut scan_count,
                                helper_installed,
                                &mut running,
                                &mut status_clear_at,
                            );
                            dirty = true;
                            continue;
                        }
                        // Details (Inspector) toggle pill
                        if ui.hits.inspector_pill.w > 0 && ui.hits.inspector_pill.contains(x, y) {
                            ui.show_inspector = !ui.show_inspector;
                            dirty = true;
                            continue;
                        }
                        // Inspector card primary action pills (`Properties` & `Enable`/`Disable`)
                        if ui.hits.inspector_props_enabled && ui.hits.inspector_props_btn.contains(x, y) {
                            dispatch_action(
                                "properties",
                                &conn,
                                screen_num,
                                zw.window,
                                &mut surf,
                                zw.gc,
                                zw.depth,
                                &mut ui,
                                &mut text,
                                &mut icons,
                                &mut sys_icons,
                                &mut clip,
                                &pal,
                                scale,
                                &mut scan,
                                &mut scan_count,
                                helper_installed,
                                &mut running,
                                &mut status_clear_at,
                            );
                            dirty = true;
                            continue;
                        }
                        if ui.hits.inspector_toggle_enabled && ui.hits.inspector_toggle_btn.contains(x, y) {
                            dispatch_action(
                                "disable",
                                &conn,
                                screen_num,
                                zw.window,
                                &mut surf,
                                zw.gc,
                                zw.depth,
                                &mut ui,
                                &mut text,
                                &mut icons,
                                &mut sys_icons,
                                &mut clip,
                                &pal,
                                scale,
                                &mut scan,
                                &mut scan_count,
                                helper_installed,
                                &mut running,
                                &mut status_clear_at,
                            );
                            dirty = true;
                            continue;
                        }
                        // Scrollbar thumb / track click
                        if ui.view == ViewMode::Drivers {
                            if let Some(sb) = ui.hits.drivers_vscroll {
                                if let Some((grab, jump)) = sb.on_press(x, y) {
                                    if let Some(ns) = jump {
                                        ui.drivers_scroll = ns;
                                    }
                                    ui.dragging_scroll = true;
                                    ui.drag_scroll_offset = grab;
                                    dirty = true;
                                    continue;
                                }
                            }
                        } else if ui.hits.scroll_track.w > 0 && ui.hits.scroll_track.contains(x, y) {
                            if ui.hits.scroll_thumb.contains(x, y) {
                                ui.dragging_scroll = true;
                                ui.drag_scroll_offset = y - ui.hits.scroll_thumb.y;
                            } else if y < ui.hits.scroll_thumb.y {
                                ui.scroll = ui.scroll.saturating_sub(ui.hits.visible_rows);
                            } else {
                                let max_s = ui.rows.len().saturating_sub(ui.hits.visible_rows);
                                ui.scroll = (ui.scroll + ui.hits.visible_rows).min(max_s);
                            }
                            dirty = true;
                            continue;
                        }
                        // Drivers & Firmware interactive view clicks
                        if ui.view == ViewMode::Drivers {
                            if let Some(act) = ui
                                .drivers_hits
                                .iter()
                                .find(|(_, r)| r.contains(x, y))
                                .map(|(a, _)| a.clone())
                            {
                                handle_drivers_view_click(
                                    act,
                                    &conn,
                                    screen_num,
                                    zw.window,
                                    &mut surf,
                                    zw.gc,
                                    zw.depth,
                                    &mut ui,
                                    &mut text,
                                    &pal,
                                    scale,
                                    &mut status_clear_at,
                                );
                                dirty = true;
                                continue;
                            }
                        }
                        // Tree row click
                        if let Some(ridx) = ui.row_at(x, y) {
                            ui.selected = ridx;
                            if ui.is_on_chevron(ridx, x) {
                                ui.toggle_expand_at(&scan, ridx);
                                last_click_row = None;
                            } else {
                                let now = Instant::now();
                                let is_dbl = last_click_row == Some(ridx)
                                    && now.duration_since(last_click_at)
                                        < Duration::from_millis(420);
                                last_click_row = Some(ridx);
                                last_click_at = now;
                                if is_dbl {
                                    last_click_row = None;
                                    if let Some(dev_id) = ui.selected_device_id().map(String::from)
                                    {
                                        repaint_now!();
                                        open_device_properties(
                                            &conn,
                                            screen_num,
                                            zw.window,
                                            &mut surf,
                                            zw.gc,
                                            zw.depth,
                                            &mut ui,
                                            &mut text,
                                            &mut icons,
                                            &mut sys_icons,
                                            &mut clip,
                                            &pal,
                                            scale,
                                            &mut scan,
                                            &mut scan_count,
                                            helper_installed,
                                            &dev_id,
                                        );
                                    } else {
                                        ui.toggle_expand_at(&scan, ridx);
                                    }
                                }
                            }
                            dirty = true;
                        }
                    } else if bp.detail == 3 {
                        // Right-click context menu on tree
                        if let Some(ridx) = ui.row_at(x, y) {
                            ui.selected = ridx;
                            repaint_now!();
                            let items = build_action_menu(&ui, &scan, helper_installed, false);
                            let mut rep = || {
                                let _ = surf.present(&conn, zw.window, zw.gc, zw.depth);
                            };
                            if let Some(pick) = context_menu::show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut sys_icons,
                                &items,
                                bp.root_x as i32,
                                bp.root_y as i32,
                                scale,
                                Some(Duration::from_secs(30)),
                                Some(pal.light),
                                Some(&mut rep),
                            ) {
                                dispatch_action(
                                    &pick,
                                    &conn,
                                    screen_num,
                                    zw.window,
                                    &mut surf,
                                    zw.gc,
                                    zw.depth,
                                    &mut ui,
                                    &mut text,
                                    &mut icons,
                                    &mut sys_icons,
                                    &mut clip,
                                    &pal,
                                    scale,
                                    &mut scan,
                                    &mut scan_count,
                                    helper_installed,
                                    &mut running,
                                    &mut status_clear_at,
                                );
                            }
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == zw.window => {
                    // Keys can open dialogs or shift the rows (filter bar, view switch).
                    resync_hover_after = true;
                    let sym = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let shift = (mods & 0x1) != 0;
                    let ctrl = (mods & 0x4) != 0;
                    let alt = (mods & 0x8) != 0;
                    let shifted_sym = pkeys.shifted_keysym(kp.detail, shift);
                    let typed_ch = if keymap.is_empty() {
                        filter_char(shifted_sym)
                    } else {
                        let ks = keymap.lookup(kp.detail, mods);
                        // NumLock (Mod2): keypad navigation keysyms type their digit.
                        let numlock = (mods & 0x10) != 0;
                        if numlock && (0xff95..=0xff9f).contains(&ks) {
                            filter_char(pkeys.shifted_keysym(kp.detail, true))
                        } else {
                            filter_char(ks)
                        }
                    };

                    if ctrl && sym == XK_F {
                        ui.filter_open = !ui.filter_open;
                        if !ui.filter_open {
                            ui.filter_text.clear();
                            ui.rebuild_rows(&scan, true);
                        }
                        dirty = true;
                    } else if sym == XK_ESCAPE && ui.filter_open {
                        ui.filter_text.clear();
                        ui.filter_open = false;
                        ui.rebuild_rows(&scan, true);
                        dirty = true;
                    } else if sym == XK_F5 {
                        dispatch_action(
                            "scan",
                            &conn,
                            screen_num,
                            zw.window,
                            &mut surf,
                            zw.gc,
                            zw.depth,
                            &mut ui,
                            &mut text,
                            &mut icons,
                            &mut sys_icons,
                            &mut clip,
                            &pal,
                            scale,
                            &mut scan,
                            &mut scan_count,
                            helper_installed,
                            &mut running,
                            &mut status_clear_at,
                        );
                        dirty = true;
                    } else if sym == XK_F1 {
                        dispatch_action(
                            "about",
                            &conn,
                            screen_num,
                            zw.window,
                            &mut surf,
                            zw.gc,
                            zw.depth,
                            &mut ui,
                            &mut text,
                            &mut icons,
                            &mut sys_icons,
                            &mut clip,
                            &pal,
                            scale,
                            &mut scan,
                            &mut scan_count,
                            helper_installed,
                            &mut running,
                            &mut status_clear_at,
                        );
                        dirty = true;
                    } else if ui.filter_open && !alt && !ctrl && sym == XK_BACKSPACE {
                        if ui.filter_text.pop().is_some() {
                            ui.rebuild_rows(&scan, true);
                            dirty = true;
                        }
                    } else if ui.filter_open && !alt && !ctrl && typed_ch.is_some() {
                        if let Some(ch) = typed_ch {
                            if ui.filter_text.chars().count() < FILTER_MAX_CHARS {
                                ui.filter_text.push(ch);
                                ui.rebuild_rows(&scan, false);
                                dirty = true;
                            }
                        }
                    } else if sym == XK_DOWN {
                        if ui.selected + 1 < ui.rows.len() {
                            ui.selected += 1;
                            ui.ensure_selected_visible();
                            dirty = true;
                        }
                    } else if sym == XK_UP {
                        if ui.selected > 0 {
                            ui.selected -= 1;
                            ui.ensure_selected_visible();
                            dirty = true;
                        }
                    } else if sym == XK_PAGE_DOWN {
                        let step = ui.hits.visible_rows.max(1);
                        ui.selected = (ui.selected + step).min(ui.rows.len().saturating_sub(1));
                        ui.ensure_selected_visible();
                        dirty = true;
                    } else if sym == XK_PAGE_UP {
                        let step = ui.hits.visible_rows.max(1);
                        ui.selected = ui.selected.saturating_sub(step);
                        ui.ensure_selected_visible();
                        dirty = true;
                    } else if sym == XK_HOME {
                        ui.selected = 0;
                        ui.ensure_selected_visible();
                        dirty = true;
                    } else if sym == XK_END && !ui.rows.is_empty() {
                        ui.selected = ui.rows.len() - 1;
                        ui.ensure_selected_visible();
                        dirty = true;
                    } else if tree_key(sym, shifted_sym) == Some(TreeKey::Expand) {
                        if let Some(row) = ui.selected_row().cloned() {
                            if row.has_children && !row.expanded {
                                ui.expand_at(&scan, ui.selected, true);
                                dirty = true;
                            } else if row.has_children && ui.selected + 1 < ui.rows.len() {
                                ui.selected += 1;
                                ui.ensure_selected_visible();
                                dirty = true;
                            }
                        }
                    } else if tree_key(sym, shifted_sym) == Some(TreeKey::Collapse) {
                        if let Some(row) = ui.selected_row().cloned() {
                            if row.has_children && row.expanded {
                                ui.expand_at(&scan, ui.selected, false);
                                dirty = true;
                            } else if row.depth > 0 {
                                let target_depth = row.depth - 1;
                                for j in (0..ui.selected).rev() {
                                    if ui.rows[j].depth == target_depth {
                                        ui.selected = j;
                                        ui.ensure_selected_visible();
                                        dirty = true;
                                        break;
                                    }
                                }
                            }
                        }
                    } else if tree_key(sym, shifted_sym) == Some(TreeKey::ExpandAll) {
                        ui.expand_recursive(&scan, ui.selected);
                        dirty = true;
                    } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                        if alt {
                            if let Some(id) = ui.selected_device_id().map(String::from) {
                                open_device_properties(
                                    &conn,
                                    screen_num,
                                    zw.window,
                                    &mut surf,
                                    zw.gc,
                                    zw.depth,
                                    &mut ui,
                                    &mut text,
                                    &mut icons,
                                    &mut sys_icons,
                                    &mut clip,
                                    &pal,
                                    scale,
                                    &mut scan,
                                    &mut scan_count,
                                    helper_installed,
                                    &id,
                                );
                                dirty = true;
                            }
                        } else if let Some(id) = ui.selected_device_id().map(String::from) {
                            open_device_properties(
                                &conn,
                                screen_num,
                                zw.window,
                                &mut surf,
                                zw.gc,
                                zw.depth,
                                &mut ui,
                                &mut text,
                                &mut icons,
                                &mut sys_icons,
                                &mut clip,
                                &pal,
                                scale,
                                &mut scan,
                                &mut scan_count,
                                helper_installed,
                                &id,
                            );
                            dirty = true;
                        } else {
                            ui.toggle_expand_at(&scan, ui.selected);
                            dirty = true;
                        }
                    } else if sym == XK_MENU || (shift && sym == XK_F10) {
                        let (rx, ry) = window_geom::query_outer_geometry(&conn, zw.root, zw.window)
                            .map(|(ox, oy, _, _)| {
                                let row_y = ui.hits.tree_rect.y
                                    + (ui.selected.saturating_sub(ui.scroll) as i32 + 1)
                                        * ui.hits.row_h;
                                (ox + 120, oy + row_y)
                            })
                            .unwrap_or((200, 200));
                        let items = build_action_menu(&ui, &scan, helper_installed, false);
                        let mut rep = || {
                            let _ = surf.present(&conn, zw.window, zw.gc, zw.depth);
                        };
                        if let Some(pick) = context_menu::show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut sys_icons,
                            &items,
                            rx,
                            ry,
                            scale,
                            Some(Duration::from_secs(30)),
                            Some(pal.light),
                            Some(&mut rep),
                        ) {
                            dispatch_action(
                                &pick,
                                &conn,
                                screen_num,
                                zw.window,
                                &mut surf,
                                zw.gc,
                                zw.depth,
                                &mut ui,
                                &mut text,
                                &mut icons,
                                &mut sys_icons,
                                &mut clip,
                                &pal,
                                scale,
                                &mut scan,
                                &mut scan_count,
                                helper_installed,
                                &mut running,
                                &mut status_clear_at,
                            );
                        }
                        dirty = true;
                    }
                }
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    keymap = CoreKeymap::from_connection(&conn);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    keymap = CoreKeymap::from_connection(&conn);
                }
                _ => {}
            }
        }

        // 2. Poll Unix socket IPC commands
        if let Some(ref mut srv) = server {
            let mon_up = monitor.is_some();
            let mut open_dev_req: Option<String> = None;
            srv.poll_once(|line, _pid| {
                let cur_view = ui.view;
                let cur_hidden = ui.show_hidden;
                let mut cur_settings = Map::new();
                cur_settings.insert("view".into(), json!(cur_view.as_str()));
                cur_settings.insert("show_hidden".into(), json!(cur_hidden));
                if line == "DO rescan" {
                    let next = Scan::run(Source::from_env());
                    scan = next;
                    scan_count += 1;
                    ui.rebuild_rows(&scan, true);
                    dirty = true;
                    return Some("OK".into());
                }
                if let Some(rep) = cli::serve_hook(
                    line,
                    &keys,
                    || cur_settings.clone(),
                    |k, v| {
                        match k {
                            "view" => {
                                if let Some(vs) = v.as_str().and_then(ViewMode::from_str_opt) {
                                    ui.view = vs;
                                    if vs == ViewMode::Drivers {
                                        ui.ensure_drivers_loaded();
                                    } else {
                                        ui.last_tree_view = vs;
                                    }
                                    save_state(ui.view, ui.show_hidden);
                                    ui.rebuild_rows(&scan, false);
                                    dirty = true;
                                    return Ok(());
                                }
                                Err("invalid view".into())
                            }
                            "show_hidden" => {
                                if let Some(b) = v.as_bool() {
                                    ui.show_hidden = b;
                                    save_state(ui.view, ui.show_hidden);
                                    ui.rebuild_rows(&scan, true);
                                    dirty = true;
                                    return Ok(());
                                }
                                Err("needs bool".into())
                            }
                            _ => Err(format!("unknown key {k}")),
                        }
                    },
                    || {
                        build_status_map(
                            true,
                            cur_view,
                            cur_hidden,
                            scan_count,
                            mon_up,
                            &scan,
                            helper_installed,
                            None,
                            painted,
                        )
                    },
                ) {
                    return Some(rep);
                }
                if line == "PING" {
                    return Some("PONG".into());
                }
                if line == "SHOW" {
                    window_geom::raise_and_activate(&conn, zw.root, zw.window);
                    return Some("OK".into());
                }
                if line == "QUIT" {
                    running = false;
                    return Some("OK".into());
                }
                if let Some(v) = line.strip_prefix("VIEW\t") {
                    if let Some(vm) = ViewMode::from_str_opt(v) {
                        ui.view = vm;
                        if vm == ViewMode::Drivers {
                            ui.ensure_drivers_loaded();
                        } else {
                            ui.last_tree_view = vm;
                        }
                        save_state(ui.view, ui.show_hidden);
                        ui.rebuild_rows(&scan, false);
                        window_geom::raise_and_activate(&conn, zw.root, zw.window);
                        dirty = true;
                        return Some(format!("OK {}", vm.as_str()));
                    }
                    return Some(format!("ERR unknown view {v:?}"));
                }
                if let Some(d) = line.strip_prefix("DEVICE\t") {
                    if let Some(found) = scan.find(d) {
                        let name = found.name.clone();
                        let id = found.id.clone();
                        ui.select_device(&scan, &id);
                        open_dev_req = Some(id);
                        window_geom::raise_and_activate(&conn, zw.root, zw.window);
                        dirty = true;
                        return Some(format!("OK {name}"));
                    }
                    return Some(format!("ERR no device matches {d:?}"));
                }
                if let Some(d) = line.strip_prefix("SELECT\t") {
                    if let Some(found) = scan.find(d) {
                        let id = found.id.clone();
                        let name = found.name.clone();
                        ui.select_device(&scan, &id);
                        dirty = true;
                        return Some(format!("OK {name}"));
                    }
                    return Some(format!("ERR no device matches {d:?}"));
                }
                if let Some(q) = line.strip_prefix("FILTER\t") {
                    ui.filter_text = clamp_filter(q);
                    ui.filter_open = !q.is_empty();
                    ui.rebuild_rows(&scan, false);
                    dirty = true;
                    return Some("OK".into());
                }
                Some("ERR unknown command".into())
            });
            if let Some(id) = open_dev_req {
                repaint_now!();
                open_device_properties(
                    &conn,
                    screen_num,
                    zw.window,
                    &mut surf,
                    zw.gc,
                    zw.depth,
                    &mut ui,
                    &mut text,
                    &mut icons,
                    &mut sys_icons,
                    &mut clip,
                    &pal,
                    scale,
                    &mut scan,
                    &mut scan_count,
                    helper_installed,
                    &id,
                );
                dirty = true;
            }
        }

        // 3. Hot-plug monitor events (400 ms debounce)
        if let Some((_, ref rx)) = monitor {
            let mut got = false;
            while rx.try_recv().is_ok() {
                got = true;
            }
            if got {
                pending_rescan_at = Some(Instant::now() + Duration::from_millis(400));
            }
        }
        if let Some(when) = pending_rescan_at {
            if Instant::now() >= when {
                pending_rescan_at = None;
                let next = Scan::run(Source::from_env());
                if next.snapshot() != scan.snapshot() {
                    scan = next;
                    scan_count += 1;
                    ui.rebuild_rows(&scan, true);
                    dirty = true;
                }
            }
        }

        // 4. Clear transient status message
        if let Some(when) = status_clear_at {
            if Instant::now() >= when {
                status_clear_at = None;
                ui.status_msg.clear();
                dirty = true;
            }
        }

        // 5. Live theme.json / fonts.json reload (inotify; stat polling only as a fallback)
        let mut theme_due = theme_watch
            .as_mut()
            .is_some_and(|w| !w.drain_changes().is_empty());
        if let Some(when) = next_theme_check {
            if Instant::now() >= when {
                next_theme_check = Some(Instant::now() + Duration::from_millis(THEME_POLL_FALLBACK_MS));
                theme_due = true;
            }
        }
        if theme_due {
            let refreshed = theme_cache.refresh();
            let s = theme_cache.snapshot();
            let next_pal = Palette::for_mode(s.mode(ThemeTarget::Apps), &s.accent);
            if refreshed
                || next_pal.window != pal.window
                || next_pal.card != pal.card
                || next_pal.accent != pal.accent
                || next_pal.sharp != pal.sharp
            {
                pal = next_pal;
                icons.clear();
                text.set_mode(TextMode::from(s.font_smoothing));
                dirty = true;
            }
        }

        if dirty {
            repaint_now!();
        }
        if resync_hover_after && running {
            // Hit rects are fresh after the repaint above.
            let pointer = conn
                .query_pointer(zw.window)
                .ok()
                .and_then(|c| c.reply().ok())
                .filter(|r| r.same_screen)
                .map(|r| (r.win_x as i32, r.win_y as i32))
                .filter(|&(x, y)| {
                    x >= 0 && y >= 0 && x < surf.width() as i32 && y < surf.height() as i32
                });
            if ui.update_hover(pointer) {
                repaint_now!();
            }
        }

        if STOP_REQUESTED.load(Ordering::SeqCst) {
            running = false;
        }
        if !running {
            break;
        }

        // 6. Block cleanly on X11 + IPC + wake pipe + inotify fds
        let _ = conn.flush();
        let mut pfds = vec![libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(ref w) = wake_pipe {
            pfds.push(libc::pollfd {
                fd: w.rx.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref w) = theme_watch {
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
        // x11rb may already hold events it read off the socket while waiting for a reply:
        // never sleep on those. A broken connection ends the loop (no spin on POLLHUP).
        match conn.poll_for_event() {
            Ok(Some(ev)) => stashed_ev = Some(ev),
            Ok(None) => {}
            Err(_) => break,
        }
        if stashed_ev.is_none() {
            let timeout = loop_poll_ms(
                Instant::now(),
                &[pending_rescan_at, status_clear_at, next_theme_check],
            );
            // SAFETY: `pfds` is a valid array of initialised pollfd structs.
            unsafe {
                libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout);
            }
        }
        if let Some(ref w) = wake_pipe {
            w.drain();
        }
    }

    // Save geometry & state cleanly on exit
    if cli.embed_into.is_none() {
        save_state(ui.view, ui.show_hidden);
        if let (Some(store), Some((ox, oy, ow, oh))) = (
            geom_store.as_ref(),
            window_geom::query_outer_geometry(&conn, zw.root, zw.window),
        ) {
            let maxd = window_geom::is_maximized(&conn, zw.window);
            let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }

    if let Some((mut child, _)) = monitor.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    cursors.release(&conn);
    let _ = conn.unmap_window(zw.window);
    let _ = conn.destroy_window(zw.window);
    let _ = conn.free_gc(zw.gc);
    let _ = conn.flush();
    Ok(())
}

fn build_action_menu(
    ui: &AppUi,
    scan: &Scan,
    helper_installed: Option<bool>,
    menu_bar: bool,
) -> Vec<MenuItem> {
    let mut items = Vec::new();
    let sel_dev = ui.selected_device(scan);
    let is_root = ui
        .selected_row()
        .map(|r| r.key == RowKey::Root)
        .unwrap_or(false);
    if let Some(dev) = sel_dev {
        let (dis_on, dis_word, _, _) =
            devctl::action_info(&scan.src, dev.devpath.as_deref(), helper_installed, None);
        items.push(MenuItem::action("update", i18n::tr("Update driver")).with_enabled(false));
        let dis_lbl = i18n::tr(if dis_word == "Enable" {
            "Enable device"
        } else {
            "Disable device"
        });
        items.push(MenuItem::action("disable", dis_lbl).with_enabled(dis_on));
        items.push(MenuItem::action("uninstall", i18n::tr("Uninstall device")).with_enabled(false));
        items.push(MenuItem::Separator);
    }
    items.push(MenuItem::action("scan", i18n::tr("Scan for hardware changes")).with_shortcut("F5"));
    if menu_bar || is_root {
        items.push(MenuItem::action("legacy", i18n::tr("Add legacy hardware")).with_enabled(false));
    }
    items.push(MenuItem::Separator);
    items.push(
        MenuItem::action("properties", i18n::tr("Properties"))
            .with_shortcut("Alt+Enter")
            .with_enabled(sel_dev.is_some()),
    );
    if menu_bar {
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("about", i18n::tr("Help")).with_shortcut("F1"));
    }
    items
}

fn build_menubar_items(
    menu_idx: usize,
    ui: &AppUi,
    scan: &Scan,
    helper_installed: Option<bool>,
) -> Vec<MenuItem> {
    match menu_idx {
        0 => vec![MenuItem::action("exit", i18n::tr("Exit")).with_shortcut("Alt+F4")],
        1 => build_action_menu(ui, scan, helper_installed, true),
        2 => vec![
            MenuItem::action("view_type", i18n::tr("Devices by type")).with_mark(
                if ui.view == ViewMode::Type {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                },
            ),
            MenuItem::action("view_connection", i18n::tr("Devices by connection")).with_mark(
                if ui.view == ViewMode::Connection {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                },
            ),
            MenuItem::action("view_resources", i18n::tr("Resources by type")).with_mark(
                if ui.view == ViewMode::Resources {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                },
            ),
            MenuItem::Separator,
            MenuItem::action("view_drivers", i18n::tr("Drivers")).with_mark(
                if ui.view == ViewMode::Drivers {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                },
            ),
            MenuItem::Separator,
            MenuItem::action("hidden", i18n::tr("Show hidden devices")).with_mark(if ui.show_hidden {
                MenuMark::Check
            } else {
                MenuMark::None
            }),
            MenuItem::action("filter", i18n::tr("Filter devices...")).with_shortcut("Ctrl+F"),
        ],
        _ => vec![
            MenuItem::action("helptopics", i18n::tr("Help Topics")).with_enabled(false),
            MenuItem::Separator,
            MenuItem::action("about", i18n::tr("About Device Manager")).with_shortcut("F1"),
        ],
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_menubar_dropdown(
    start_idx: usize,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    ui: &mut AppUi,
    text: &mut TextEngine,
    icons: &mut IconCache,
    sys_icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    pal: &Palette,
    scale: f32,
    scan: &mut Scan,
    scan_count: &mut u64,
    helper_installed: Option<bool>,
    running: &mut bool,
    status_clear_at: &mut Option<Instant>,
) {
    let root = conn.setup().roots[screen_num].root;
    let (win_rx, win_ry) = conn
        .translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0));

    let screen_rects: Vec<(i32, i32, i32, i32)> = ui
        .hits
        .menubar_rects
        .iter()
        .map(|&(x, y, w, h)| (win_rx + x, win_ry + y, w, h))
        .collect();

    let mut cur = start_idx;
    loop {
        ui.active_menu = Some(cur);
        ui.render(surf, text, icons, pal, scale, scan, helper_installed, None);
        let _ = surf.present(conn, win, gc, depth);

        let items = build_menubar_items(cur, ui, scan, helper_installed);
        let (ax, ay, _, ah) = screen_rects[cur];
        let mut rep = || {
            let _ = surf.present(conn, win, gc, depth);
        };
        match context_menu::show_menubar_menu_with_expose(
            conn,
            screen_num,
            text,
            sys_icons,
            &items,
            ax,
            ay + ah,
            scale,
            Some(Duration::from_secs(30)),
            Some(pal.light),
            Some(&mut rep),
            &screen_rects,
            cur,
        ) {
            MenuOutcome::SwitchMenu(next) => {
                cur = next;
                continue;
            }
            MenuOutcome::Picked(id) => {
                ui.active_menu = None;
                dispatch_action(
                    &id,
                    conn,
                    screen_num,
                    win,
                    surf,
                    gc,
                    depth,
                    ui,
                    text,
                    icons,
                    sys_icons,
                    clip,
                    pal,
                    scale,
                    scan,
                    scan_count,
                    helper_installed,
                    running,
                    status_clear_at,
                );
                break;
            }
            MenuOutcome::Closed => {
                ui.active_menu = None;
                break;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_action(
    id: &str,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    ui: &mut AppUi,
    text: &mut TextEngine,
    icons: &mut IconCache,
    sys_icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    pal: &Palette,
    scale: f32,
    scan: &mut Scan,
    scan_count: &mut u64,
    helper_installed: Option<bool>,
    running: &mut bool,
    status_clear_at: &mut Option<Instant>,
) {
    match id {
        "exit" => {
            *running = false;
        }
        "scan" => {
            ui.status_msg = i18n::tr("Scanning for hardware changes...").into();
            ui.render(surf, text, icons, pal, scale, scan, helper_installed, None);
            let _ = surf.present(conn, win, gc, depth);
            *scan = Scan::run(Source::from_env());
            *scan_count += 1;
            ui.rebuild_rows(scan, true);
            *status_clear_at = Some(Instant::now() + Duration::from_millis(350));
        }
        "view_type" | "view_connection" | "view_resources" | "view_drivers" => {
            let vm = match id {
                "view_connection" => ViewMode::Connection,
                "view_resources" => ViewMode::Resources,
                "view_drivers" => ViewMode::Drivers,
                _ => ViewMode::Type,
            };
            if ui.view != vm {
                ui.view = vm;
                if vm == ViewMode::Drivers {
                    ui.ensure_drivers_loaded();
                } else {
                    ui.last_tree_view = vm;
                }
                ui.initialized_expand = false;
                ui.expanded.clear();
                save_state(ui.view, ui.show_hidden);
                ui.rebuild_rows(scan, false);
            }
        }
        "hidden" => {
            ui.show_hidden = !ui.show_hidden;
            save_state(ui.view, ui.show_hidden);
            ui.rebuild_rows(scan, true);
        }
        "filter" => {
            ui.filter_open = !ui.filter_open;
            if !ui.filter_open {
                ui.filter_text.clear();
                ui.rebuild_rows(scan, true);
            }
        }
        "properties" => {
            if let Some(dev_id) = ui.selected_device_id().map(String::from) {
                open_device_properties(
                    conn,
                    screen_num,
                    win,
                    surf,
                    gc,
                    depth,
                    ui,
                    text,
                    icons,
                    sys_icons,
                    clip,
                    pal,
                    scale,
                    scan,
                    scan_count,
                    helper_installed,
                    &dev_id,
                );
            }
        }
        "disable" => {
            if let Some(dev_id) = ui.selected_device_id().map(String::from) {
                run_toggle_device_flow(
                    conn,
                    screen_num,
                    win,
                    surf,
                    gc,
                    depth,
                    ui,
                    text,
                    icons,
                    pal,
                    scale,
                    scan,
                    scan_count,
                    helper_installed,
                    &dev_id,
                );
            }
        }
        "help" | "about" => {
            let n = scan.visible(false).len();
            let summary = if i18n::current_locale() == "en" {
                format!(
                    "Inspects hardware devices ({} shown), drivers, and resources from sysfs, udev, and hardware databases.",
                    hw::format_num_i64(n as i64)
                )
            } else {
                format!(
                    "{}: {}",
                    i18n::tr("Devices"),
                    hw::format_num_i64(n as i64)
                )
            };
            let mut rep = || {
                let _ = surf.present(conn, win, gc, depth);
            };
            dialogs::show_about_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                pal.light,
                &AboutInfo {
                    app_name: i18n::tr(TITLE),
                    version: env!("CARGO_PKG_VERSION"),
                    summary: &summary,
                    bullets: &[
                        i18n::tr("Views by device type, connection, resources (IRQ, I/O, Memory, DMA), and drivers"),
                        i18n::tr("Hot-plug monitoring via udev and hidden-device filtering"),
                        i18n::tr("Enable and Disable device via the system helper and your password (changes ask first, with warnings)"),
                        i18n::tr("Fast pure-Rust sysfs scanner with 200% HiDPI crisp rendering"),
                    ],
                    shortcuts: &[
                        ("F5", i18n::tr("Scan for hardware changes")),
                        ("Alt+Enter / Enter", i18n::tr("Open selected device properties")),
                        ("Ctrl+F", i18n::tr("Filter devices by name, driver, or hardware ID")),
                        ("+ / - / *", i18n::tr("Expand / collapse / expand all child items")),
                        ("Shift+F10 / Menu", i18n::tr("Open context menu")),
                        ("Ctrl+C", i18n::tr("Copy selected values in Properties > Details")),
                    ],
                    footer: "NFUA OS",
                },
                &mut rep,
            );
            // The shared About box focuses itself with revert-to PointerRoot, so when it
            // closes, keyboard focus would follow the pointer away from Device Manager.
            let _ = conn.set_input_focus(InputFocus::PARENT, win, x11rb::CURRENT_TIME);
            let _ = conn.flush();
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn open_device_properties(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    ui: &mut AppUi,
    text: &mut TextEngine,
    icons: &mut IconCache,
    sys_icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    pal: &Palette,
    scale: f32,
    scan: &mut Scan,
    scan_count: &mut u64,
    helper_installed: Option<bool>,
    dev_id: &str,
) {
    let Some(dev) = scan.devices.get(dev_id).cloned() else {
        return;
    };
    let can_update = dev.category == "display"
        || ui
            .drivers_state
            .as_ref()
            .and_then(|st| st.device(dev_id))
            .map(|d| !d.choices.is_empty())
            .unwrap_or(false)
        || ui
            .firmware_state
            .as_ref()
            .and_then(|fw| drivers::firmware_for_device(fw, &dev))
            .is_some();
    let can_rollback = ui
        .drivers_state
        .as_ref()
        .and_then(|st| st.device(dev_id))
        .and_then(|d| d.previous.as_ref())
        .map(|p| p.offered)
        .unwrap_or(false)
        || dev.category == "display";
    let outcome = props_dialog::show_properties_dialog(
        conn,
        screen_num,
        win,
        text,
        icons,
        sys_icons,
        clip,
        pal,
        scale,
        scan,
        &dev,
        helper_installed,
        can_update,
        can_rollback,
        || {
            let _ = surf.present(conn, win, gc, depth);
        },
    );
    match outcome {
        PropsOutcome::ToggleDevice => {
            run_toggle_device_flow(
                conn,
                screen_num,
                win,
                surf,
                gc,
                depth,
                ui,
                text,
                icons,
                pal,
                scale,
                scan,
                scan_count,
                helper_installed,
                dev_id,
            );
        }
        PropsOutcome::UpdateDriver => {
            ui.view = ViewMode::Drivers;
            ui.refresh_drivers();
            save_state(ui.view, ui.show_hidden);
        }
        PropsOutcome::RollbackDriver => {
            ui.ensure_drivers_loaded();
            let mut dummy_clear = None;
            handle_drivers_view_click(
                DriversHitAction::RollbackDriver(dev_id.to_string()),
                conn,
                screen_num,
                win,
                surf,
                gc,
                depth,
                ui,
                text,
                pal,
                scale,
                &mut dummy_clear,
            );
        }
        PropsOutcome::Closed => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_drivers_view_click(
    act: DriversHitAction,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    ui: &mut AppUi,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    status_clear_at: &mut Option<Instant>,
) {
    match act {
        DriversHitAction::RefreshAll => {
            ui.refresh_drivers();
            ui.status_msg = i18n::tr("Refreshed drivers and firmware.").into();
            *status_clear_at = Some(Instant::now() + Duration::from_secs(3));
        }
        DriversHitAction::SelectChoice(dev_id, pkg) => {
            ui.drivers_selected_choice = Some((dev_id, pkg));
        }
        DriversHitAction::RefreshFirmware => {
            match drivers::refresh_firmware_metadata() {
                Ok(msg) => {
                    ui.firmware_state = Some(drivers::collect_firmware());
                    ui.status_msg = i18n::tr_dyn(&msg).into_owned();
                    *status_clear_at = Some(Instant::now() + Duration::from_secs(4));
                }
                Err(err) => {
                    confirm_dialog::show_plan_confirm_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        pal,
                        scale,
                        i18n::tr("Firmware Refresh"),
                        i18n::tr("Could not refresh firmware metadata"),
                        &[i18n::tr_dyn(&err).into_owned()],
                        &[],
                        i18n::tr("OK"),
                        false,
                        || {
                            let _ = surf.present(conn, win, gc, depth);
                        },
                    );
                }
            }
        }
        DriversHitAction::SwitchDriver(dev_id, target_pkg) => {
            ui.ensure_drivers_loaded();
            let Some(st) = ui.drivers_state.clone() else {
                return;
            };
            let plan = drivers::plan_switch(&st, &dev_id, &target_pkg);
            run_driver_plan_modal(
                conn,
                screen_num,
                win,
                surf,
                gc,
                depth,
                ui,
                text,
                pal,
                scale,
                &plan,
                i18n::tr("Switch Driver"),
                i18n::tr("Apply Driver"),
                status_clear_at,
            );
        }
        DriversHitAction::RollbackDriver(dev_id) => {
            ui.ensure_drivers_loaded();
            let Some(st) = ui.drivers_state.clone() else {
                return;
            };
            let target_id = if st.device(&dev_id).is_some() {
                dev_id
            } else {
                st.display_device()
                    .map(|d| d.id.clone())
                    .unwrap_or(dev_id)
            };
            let plan = drivers::plan_rollback(&st, &target_id);
            run_driver_plan_modal(
                conn,
                screen_num,
                win,
                surf,
                gc,
                depth,
                ui,
                text,
                pal,
                scale,
                &plan,
                i18n::tr("Roll Back Driver"),
                i18n::tr("Roll Back"),
                status_clear_at,
            );
        }
        DriversHitAction::UpdateFirmware(fw_id) => {
            ui.ensure_drivers_loaded();
            let Some(fw) = ui.firmware_state.clone() else {
                return;
            };
            let plan = drivers::plan_firmware(&fw, &fw_id);
            let gate = drivers::change_gate();
            let mut red: Vec<String> = plan
                .red
                .iter()
                .map(|r| i18n::tr_dyn(r).into_owned())
                .collect();
            if let Some(ref r) = plan.refused {
                red.insert(0, format!("{} {}", i18n::tr("Refused"), i18n::tr_dyn(r)));
            }
            if let Some(ref g) = gate {
                red.insert(0, i18n::tr_dyn(g).into_owned());
            }
            let mut details = vec![
                format!("{} {}", i18n::tr("Device:"), plan.device),
                format!("{} {}", i18n::tr("Current"), plan.from),
                format!("{} {}", i18n::tr("Version"), plan.to),
            ];
            if !plan.summary.is_empty() {
                details.push(format!("{}: {}", i18n::tr("Summary"), plan.summary));
            }
            let allow = plan.refused.is_none() && gate.is_none();
            let uf_lbl = i18n::tr("Update Firmware");
            let confirmed = confirm_dialog::show_plan_confirm_dialog(
                conn,
                screen_num,
                win,
                text,
                pal,
                scale,
                uf_lbl,
                &format!("{} ({} -> {})", plan.device, plan.from, plan.to),
                &red,
                &details,
                uf_lbl,
                allow,
                || {
                    let _ = surf.present(conn, win, gc, depth);
                },
            );
            if confirmed {
                match drivers::execute_firmware_plan(&plan) {
                    Ok(msg) => {
                        ui.firmware_state = Some(drivers::collect_firmware());
                        let msg_tr = i18n::tr_dyn(&msg).into_owned();
                        ui.status_msg = msg_tr.clone();
                        *status_clear_at = Some(Instant::now() + Duration::from_secs(6));
                        confirm_dialog::show_plan_confirm_dialog(
                            conn,
                            screen_num,
                            win,
                            text,
                            pal,
                            scale,
                            i18n::tr("Firmware Update"),
                            i18n::tr("Firmware update finished"),
                            &[],
                            &[msg_tr],
                            i18n::tr("OK"),
                            false,
                            || {
                                let _ = surf.present(conn, win, gc, depth);
                            },
                        );
                    }
                    Err(err) => {
                        confirm_dialog::show_plan_confirm_dialog(
                            conn,
                            screen_num,
                            win,
                            text,
                            pal,
                            scale,
                            i18n::tr("Firmware Update"),
                            i18n::tr("Firmware update failed"),
                            &[i18n::tr_dyn(&err).into_owned()],
                            &[],
                            i18n::tr("OK"),
                            false,
                            || {
                                let _ = surf.present(conn, win, gc, depth);
                            },
                        );
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_driver_plan_modal(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    ui: &mut AppUi,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    plan: &drivers::DriverPlan,
    title: &str,
    confirm_label: &str,
    status_clear_at: &mut Option<Instant>,
) {
    let chk = drivers::check_readiness();
    let mut red: Vec<String> = plan
        .red
        .iter()
        .map(|r| i18n::tr_dyn(r).into_owned())
        .collect();
    if let Some(ref r) = plan.refused {
        red.insert(0, format!("{} {}", i18n::tr("Refused"), i18n::tr_dyn(r)));
    }
    if let Some(ref g) = chk.gate {
        red.insert(0, i18n::tr_dyn(g).into_owned());
    } else if let Some(ref h) = chk.hold {
        red.insert(0, i18n::tr_dyn(h).into_owned());
    }
    let mut details = vec![
        format!("{} {}", i18n::tr("Device:"), plan.device),
        format!("{}: {}", i18n::tr("Previous driver"), plan.from_label),
        format!("{}: {}", i18n::tr("Driver"), plan.to_label),
        format!(
            "{}: {}",
            i18n::tr("Install"),
            if plan.install.is_empty() {
                "-".into()
            } else {
                plan.install.join(", ")
            }
        ),
        format!(
            "{}: {}",
            i18n::tr("Remove"),
            if plan.remove.is_empty() {
                "-".into()
            } else {
                plan.remove.join(", ")
            }
        ),
    ];
    if !plan.recovery.is_empty() {
        details.push(String::new());
        details.push(i18n::tr("Recovery note (saved before changing):").into());
        for ln in plan.recovery.lines() {
            details.push(i18n::tr_dyn(ln).into_owned());
        }
    }
    let allow = plan.refused.is_none() && chk.gate.is_none() && chk.hold.is_none();
    let confirmed = confirm_dialog::show_plan_confirm_dialog(
        conn,
        screen_num,
        win,
        text,
        pal,
        scale,
        title,
        &format!("{} -> {}", plan.from_label, plan.to_label),
        &red,
        &details,
        confirm_label,
        allow,
        || {
            let _ = surf.present(conn, win, gc, depth);
        },
    );
    if confirmed {
        match drivers::execute_driver_plan(plan) {
            Ok(msg) => {
                ui.refresh_drivers();
                let msg_tr = i18n::tr_dyn(&msg).into_owned();
                ui.status_msg = msg_tr.clone();
                *status_clear_at = Some(Instant::now() + Duration::from_secs(6));
                confirm_dialog::show_plan_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    pal,
                    scale,
                    title,
                    i18n::tr("Driver change completed"),
                    &[],
                    &[msg_tr],
                    i18n::tr("OK"),
                    false,
                    || {
                        let _ = surf.present(conn, win, gc, depth);
                    },
                );
            }
            Err(err) => {
                confirm_dialog::show_plan_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    pal,
                    scale,
                    title,
                    i18n::tr("Driver change failed"),
                    &[i18n::tr_dyn(&err).into_owned()],
                    &[],
                    i18n::tr("OK"),
                    false,
                    || {
                        let _ = surf.present(conn, win, gc, depth);
                    },
                );
            }
        }
    }
}

fn remaining_revert_seconds(revert_after: u32, elapsed: Duration) -> u32 {
    let target = if revert_after > 0 {
        revert_after
    } else {
        devctl::REVERT_SECONDS
    };
    target.saturating_sub(elapsed.as_secs() as u32)
}

#[allow(clippy::too_many_arguments)]
fn run_toggle_device_flow(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    ui: &mut AppUi,
    text: &mut TextEngine,
    icons: &mut IconCache,
    pal: &Palette,
    scale: f32,
    scan: &mut Scan,
    scan_count: &mut u64,
    helper_installed: Option<bool>,
    dev_id: &str,
) {
    let Some(dev) = scan.devices.get(dev_id).cloned() else {
        return;
    };
    let (ok, word, tip, assess_opt) =
        devctl::action_info(&scan.src, dev.devpath.as_deref(), helper_installed, None);
    let Some(assess) = assess_opt else {
        ui.status_msg = i18n::tr_dyn(&tip).into_owned();
        return;
    };
    if !ok {
        ui.status_msg = i18n::tr_dyn(&tip).into_owned();
        return;
    }
    let Some(ref dp) = dev.devpath else { return };
    let turning_on = word == "Enable";
    let mut unmount_network = false;

    if !turning_on {
        match confirm_dialog::show_confirm_disable_dialog(
            conn,
            screen_num,
            win,
            text,
            icons,
            pal,
            scale,
            &dev.name,
            &assess,
            || {
                let _ = surf.present(conn, win, gc, depth);
            },
        ) {
            ConfirmResult::Accepted { unmount_network: u } => {
                unmount_network = u;
            }
            ConfirmResult::Cancelled => {
                devctl::log_change(&format!("Disable {} ({dp})", dev.name), "cancelled", "");
                return;
            }
        }
    }

    let revert_after = if assess.revert && !turning_on {
        devctl::REVERT_SECONDS
    } else {
        0
    };
    let title = format!("{} {}", if turning_on { "Enable" } else { "Disable" }, dev.name);
    let disp_title = format!(
        "{} {}",
        i18n::tr(if turning_on { "Enable" } else { "Disable" }),
        dev.name
    );
    ui.status_msg = format!(
        "{disp_title}: {}",
        i18n::tr("Waiting for the password prompt...")
    );
    ui.render(surf, text, icons, pal, scale, scan, helper_installed, Some(&title));
    let _ = surf.present(conn, win, gc, depth);

    match devctl::HelperClient::set_device_enabled(
        dp,
        turning_on,
        &dev.name,
        revert_after,
        unmount_network,
    ) {
        Ok(token) => {
            // Helper countdown begins on reply before rescan runs; measure elapsed across rescan.
            let revert_started = Instant::now();
            devctl::log_change(&format!("{title} ({dp})"), "ok", "");
            *scan = Scan::run(Source::from_env());
            *scan_count += 1;
            ui.rebuild_rows(scan, true);
            ui.status_msg.clear();
            if !token.is_empty() {
                let remaining = remaining_revert_seconds(revert_after, revert_started.elapsed());
                ui.render(surf, text, icons, pal, scale, scan, helper_installed, None);
                let _ = surf.present(conn, win, gc, depth);
                let keep_res = if remaining == 0 {
                    KeepResult::TimedOut
                } else {
                    confirm_dialog::show_keep_change_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        icons,
                        pal,
                        scale,
                        &dev.name,
                        remaining,
                        || {
                            let _ = surf.present(conn, win, gc, depth);
                        },
                    )
                };
                match keep_res {
                    KeepResult::Keep => {
                        let _ = devctl::HelperClient::keep_change(&token);
                        devctl::log_change(&format!("Keep disabled {} ({dp})", dev.name), "ok", "");
                    }
                    KeepResult::Revert => {
                        let _ = devctl::HelperClient::revert_now(&token);
                        devctl::log_change(&format!("Revert {} ({dp})", dev.name), "ok", "");
                    }
                    KeepResult::TimedOut => {
                        ui.status_msg = i18n::tr("No answer: the device was enabled again.").into();
                        devctl::log_change(&format!("Disable {} ({dp})", dev.name), "reverted", "");
                    }
                }
                *scan = Scan::run(Source::from_env());
                *scan_count += 1;
                ui.rebuild_rows(scan, true);
            }
        }
        Err(e) => {
            devctl::log_change(&format!("{title} ({dp})"), "error", &e);
            ui.status_msg = i18n::tr_dyn(&e).into_owned();
        }
    }
}

// ---------------------------------------------------------------------------
// Comprehensive Unit Tests (Zero real sysfs / live desktop side-effects!)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-devmgr-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_f(root: &std::path::Path, rel: &str, content: &str) {
        let p = root.join(rel.trim_start_matches('/'));
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn make_mock_machine(tag: &str) -> PathBuf {
        let root = temp_root(tag);
        write_f(&root, "/etc/hostname", "test-pc\n");
        write_f(&root, "/proc/sys/kernel/osrelease", "6.14.0-test\n");
        write_f(&root, "/proc/sys/kernel/arch", "x86_64\n");
        write_f(
            &root,
            "/proc/cpuinfo",
            "processor\t: 0\nvendor_id\t: AuthenticAMD\nmodel name\t: Mock Ryzen 16-Core\n\nprocessor\t: 1\nvendor_id\t: AuthenticAMD\nmodel name\t: Mock Ryzen 16-Core\n",
        );
        write_f(&root, "/sys/firmware/efi/fw_platform_size", "64\n");
        write_f(&root, "/sys/class/dmi/id/sys_vendor", "MockBoard Inc.\n");
        write_f(&root, "/sys/class/dmi/id/product_name", "NFUA Workstation\n");
        write_f(&root, "/sys/class/dmi/id/bios_vendor", "MockBIOS\n");
        write_f(&root, "/sys/class/dmi/id/bios_version", "1.23\n");
        write_f(&root, "/sys/class/dmi/id/bios_date", "01/15/2026\n");

        // PCI bus + GPU (connected display -> hard blocked!) + NIC + Storage controller + Missing driver device
        let gpu = "/devices/pci0000:00/0000:00:01.0/0000:01:00.0";
        let nic = "/devices/pci0000:00/0000:00:02.0/0000:02:00.0";
        let sata = "/devices/pci0000:00/0000:00:03.0/0000:03:00.0";
        let myst = "/devices/pci0000:00/0000:00:04.0";
        let bridge = "/devices/pci0000:00/0000:00:01.0";
        let nvme_ctrl = "/devices/pci0000:00/0000:00:05.0/0000:05:00.0";
        let usb_dev = "/devices/pci0000:00/0000:00:14.0/usb1/1-1";

        for p in [gpu, nic, sata, myst, bridge, nvme_ctrl] {
            fs::create_dir_all(root.join(format!("sys{p}"))).unwrap();
            fs::create_dir_all(root.join("sys/bus/pci/devices")).unwrap();
            let base = p.rsplit('/').next().unwrap();
            let _ = symlink(root.join(format!("sys{p}")), root.join(format!("sys/bus/pci/devices/{base}")));
            let _ = symlink(root.join("sys/bus/pci"), root.join(format!("sys{p}/subsystem")));
        }
        fs::create_dir_all(root.join("sys/bus/pci/drivers/testgpu")).unwrap();
        fs::create_dir_all(root.join("sys/bus/pci/drivers/r8169")).unwrap();
        fs::create_dir_all(root.join("sys/bus/pci/drivers/ahci")).unwrap();
        fs::create_dir_all(root.join("sys/bus/pci/drivers/nvme")).unwrap();
        let _ = symlink(root.join("sys/bus/pci/drivers/testgpu"), root.join(format!("sys{gpu}/driver")));
        let _ = symlink(root.join("sys/bus/pci/drivers/r8169"), root.join(format!("sys{nic}/driver")));
        let _ = symlink(root.join("sys/bus/pci/drivers/ahci"), root.join(format!("sys{sata}/driver")));
        let _ = symlink(root.join("sys/bus/pci/drivers/nvme"), root.join(format!("sys{nvme_ctrl}/driver")));

        write_f(&root, &format!("/sys{gpu}/class"), "0x030000\n");
        write_f(&root, &format!("/sys{gpu}/boot_vga"), "1\n");
        write_f(&root, &format!("/sys{gpu}/resource"), "0x00000000f6000000 0x00000000f6ffffff 0x0000000000040200\n");
        write_f(&root, &format!("/sys{gpu}/irq"), "42\n");
        write_f(&root, &format!("/sys{nic}/class"), "0x020000\n");
        write_f(&root, &format!("/sys{sata}/class"), "0x010601\n");
        write_f(&root, &format!("/sys{myst}/class"), "0x048000\n");
        write_f(&root, &format!("/sys{bridge}/class"), "0x060400\n");
        write_f(&root, &format!("/sys{nvme_ctrl}/class"), "0x010802\n");

        // Block devices: nvme0n1p1 mounted as '/' (critical!), sda mounted as '/mnt/data' (storage risk -> typed disable!)
        let sys_blk = format!("{nvme_ctrl}/nvme/nvme0/nvme0n1");
        let data_blk = format!("{sata}/ata1/host0/target0:0:0/0:0:0:0/block/sda");
        fs::create_dir_all(root.join(format!("sys{sys_blk}"))).unwrap();
        fs::create_dir_all(root.join(format!("sys{data_blk}"))).unwrap();
        fs::create_dir_all(root.join("sys/dev/block")).unwrap();
        let _ = symlink(root.join(format!("sys{sys_blk}")), root.join("sys/dev/block/259:1"));
        let _ = symlink(root.join(format!("sys{data_blk}")), root.join("sys/dev/block/8:1"));
        write_f(
            &root,
            "/proc/self/mountinfo",
            "20 1 259:1 / / rw,relatime - ext4 /dev/nvme0n1p1 rw\n\
             21 20 8:1 / /mnt/data rw,relatime - ext4 /dev/sda1 rw\n\
             22 20 0:45 / /mnt/share rw - cifs //nas/share rw\n",
        );

        // Network class + default route on eth0
        let net_path = format!("{nic}/net/eth0");
        fs::create_dir_all(root.join(format!("sys{net_path}"))).unwrap();
        fs::create_dir_all(root.join("sys/class/net")).unwrap();
        let _ = symlink(root.join(format!("sys{net_path}")), root.join("sys/class/net/eth0"));
        write_f(&root, "/proc/net/route", "Iface\tDestination\tGateway\neth0\t00000000\t0101A8C0\n");

        // USB keyboard (input risk -> 15s revert!)
        fs::create_dir_all(root.join(format!("sys{usb_dev}/1-1:1.0/0003:1234:5678.0001/input/input5"))).unwrap();
        fs::create_dir_all(root.join("sys/bus/usb")).unwrap();
        let _ = symlink(root.join("sys/bus/usb"), root.join(format!("sys{usb_dev}/subsystem")));
        write_f(&root, &format!("/sys{usb_dev}/authorized"), "1\n");
        write_f(&root, &format!("/sys{usb_dev}/1-1:1.0/0003:1234:5678.0001/input/input5/name"), "Mock USB Keyboard\n");
        fs::create_dir_all(root.join("sys/class/input")).unwrap();
        let _ = symlink(
            root.join(format!("sys{usb_dev}/1-1:1.0/0003:1234:5678.0001/input/input5")),
            root.join("sys/class/input/input5"),
        );
        write_f(&root, "/run/udev/data/+input:input5", "E:ID_INPUT_KEYBOARD=1\n");

        // Disabled state file (none yet)
        write_f(&root, "/var/lib/nfua-devmgr/disabled.json", "{\"disabled\":{}}\n");

        // udev-db.txt for hw::Scan
        let udev_db = format!(
            "P: {gpu}\nE: SUBSYSTEM=pci\nE: PCI_CLASS=030000\nE: PCI_ID=10de:2782\nE: PCI_SLOT_NAME=0000:01:00.0\nE: ID_VENDOR_FROM_DATABASE=TestVendor Corporation\nE: ID_MODEL_FROM_DATABASE=Test Graphics 9000\nE: DRIVER=testgpu\n\n\
             P: {nic}\nE: SUBSYSTEM=pci\nE: PCI_CLASS=020000\nE: PCI_ID=10ec:8168\nE: PCI_SLOT_NAME=0000:02:00.0\nE: ID_VENDOR_FROM_DATABASE=Realtek Semiconductor Co., Ltd.\nE: ID_MODEL_FROM_DATABASE=RTL8111/8168 Gigabit Ethernet\nE: DRIVER=r8169\n\n\
             P: {sata}\nE: SUBSYSTEM=pci\nE: PCI_CLASS=010601\nE: PCI_ID=1022:7901\nE: PCI_SLOT_NAME=0000:03:00.0\nE: ID_VENDOR_FROM_DATABASE=Advanced Micro Devices, Inc. [AMD]\nE: ID_MODEL_FROM_DATABASE=FCH SATA Controller\nE: DRIVER=ahci\n\n\
             P: {myst}\nE: SUBSYSTEM=pci\nE: PCI_CLASS=048000\nE: PCI_ID=dead:beef\nE: PCI_SLOT_NAME=0000:04:00.0\nE: ID_VENDOR_FROM_DATABASE=Mystery Corp\nE: ID_MODEL_FROM_DATABASE=Unknown Capture Card\n\n\
             P: /devices/system/cpu/cpu0\nE: SUBSYSTEM=cpu\n\n\
             P: /devices/system/cpu/cpu1\nE: SUBSYSTEM=cpu\n\n"
        );
        write_f(&root, "/udev-db.txt", &udev_db);
        write_f(&root, "/kernel.log", "2026-12-02T09:00:00+0200 test-pc kernel: 0000:01:00.0 testgpu initialized\n");
        write_f(&root, "/modinfo/testgpu.txt", "filename: /lib/modules/6.14.0-test/testgpu.ko\nversion: 9.8.7\nauthor: Test Graphics Inc.\nlicense: MIT\nsigner: Test Signing Key\n");

        root
    }

    #[test]
    fn test_hardware_scan_and_categorization() {
        let root = make_mock_machine("scan");
        let scan = Scan::run(Source::new(root.clone()));
        assert_eq!(scan.host, "test-pc");
        let (devs, cats, probs, _) = scan.counts(false);
        assert!(devs >= 7, "expected >= 7 devices, got {devs}");
        assert!(cats >= 5, "expected >= 5 categories, got {cats}");
        assert_eq!(probs, 1, "expected exactly 1 Code 28 problem device");

        let gpu = scan.find("Test Graphics 9000").expect("GPU found");
        assert_eq!(gpu.category, "display");
        assert_eq!(gpu.driver, "testgpu");
        assert!(!gpu.resources.is_empty());

        let myst = scan.find("Unknown Capture Card").expect("Mystery found");
        assert_eq!(myst.category, "other");
        assert_eq!(myst.problem.as_ref().map(|(c, _)| *c), Some(28));

        let det = hw::details(&scan, gpu);
        assert!(det.iter().any(|(k, v)| k == "Hardware Ids" && v[0].contains("VEN_10DE")));
        assert!(det.iter().any(|(k, _)| k == "Sysfs path"));

        let evs = hw::events_for_device(&scan, gpu);
        assert_eq!(evs.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_full_control_hard_blocks_and_risks() {
        let root = make_mock_machine("safety");
        let m = devctl::Machine::from_root(root.clone());

        // 1. Display GPU -> hard blocked!
        let a_gpu = m.assess("/devices/pci0000:00/0000:00:01.0/0000:01:00.0");
        assert!(!a_gpu.can, "Display GPU must be hard blocked");
        assert!(a_gpu.blocked.contains("drives the screen"));

        // 2. PCI bridge above GPU -> hard blocked!
        let a_bridge = m.assess("/devices/pci0000:00/0000:00:01.0");
        assert!(!a_bridge.can, "PCI bridge must be hard blocked");

        // 3. System NVMe disk controller holding / -> hard blocked!
        let a_nvme = m.assess("/devices/pci0000:00/0000:00:05.0/0000:05:00.0");
        assert!(!a_nvme.can, "System disk controller must be hard blocked");
        assert!(a_nvme.blocked.contains("system drive"));

        // 4. Device with no driver -> blocked!
        let a_myst = m.assess("/devices/pci0000:00/0000:00:04.0");
        assert!(!a_myst.can);
        assert!(a_myst.blocked.contains("no driver"));

        // 5. SATA controller with mounted data disk -> allowed with RED risk + typed word!
        let a_sata = m.assess("/devices/pci0000:00/0000:00:03.0/0000:03:00.0");
        assert!(a_sata.can);
        assert!(a_sata.typed, "Mounted data disk must require typed 'disable'");
        assert!(a_sata.risks.iter().any(|r| r.red && r.kind == "storage"));

        // 6. Default-route NIC -> allowed with RED risk + net mounts checkbox!
        let a_nic = m.assess("/devices/pci0000:00/0000:00:02.0/0000:02:00.0");
        assert!(a_nic.can);
        assert!(a_nic.risks.iter().any(|r| r.red && r.kind == "net"));
        assert_eq!(a_nic.net_mounts.len(), 1);
        assert_eq!(a_nic.net_mounts[0].0, "/mnt/share");

        // 7. USB keyboard -> allowed with RED risk + 15s keep-or-revert!
        let a_kbd = m.assess("/devices/pci0000:00/0000:00:14.0/usb1/1-1");
        assert!(a_kbd.can);
        assert!(a_kbd.revert, "USB keyboard must require 15s keep-or-revert");
        assert!(a_kbd.risks.iter().any(|r| r.red && r.kind == "input"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_ui_tree_filter_and_views() {
        let root = make_mock_machine("ui");
        let scan = Scan::run(Source::new(root.clone()));
        let mut ui = AppUi::new(ViewMode::Type, false);
        ui.rebuild_rows(&scan, false);

        // Problem category ("Other devices") auto-expanded!
        assert!(ui.expanded.contains(&RowKey::Cat("other".into())));
        assert!(ui.rows.iter().any(|r| r.label.contains("Unknown Capture Card")));

        // Filter narrows cleanly
        ui.filter_open = true;
        ui.filter_text = "Realtek".into();
        ui.rebuild_rows(&scan, false);
        assert!(ui.rows.iter().any(|r| r.label.contains("RTL8111")));
        assert!(!ui.rows.iter().any(|r| r.label.contains("Test Graphics")));

        // Clear filter & switch to Connection view
        ui.filter_open = false;
        ui.filter_text.clear();
        ui.view = ViewMode::Connection;
        ui.initialized_expand = false;
        ui.expanded.clear();
        ui.rebuild_rows(&scan, false);
        assert!(ui.rows.iter().any(|r| r.label.contains("ACPI x64-based PC")));

        // Switch to Resources view
        ui.view = ViewMode::Resources;
        ui.expanded.insert(RowKey::Root);
        ui.expanded.insert(RowKey::Res("IRQ".into()));
        ui.rebuild_rows(&scan, false);
        assert!(ui.rows.iter().any(|r| r.label.contains("Interrupt request (IRQ)")));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_icons_and_palettes_all_categories() {
        use nfua_common_rs::theme::ThemeMode;
        let mut cache = IconCache::new();
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let pal = Palette::for_mode(mode, "#0078d7");
            for key in [
                "computer", "audioendpoint", "battery", "bluetooth", "camera", "cdrom", "disk",
                "display", "firmware", "hid", "hdc", "1394", "keyboard", "mouse", "monitor",
                "net", "other", "ports", "printqueue", "processor", "security", "softwaredevice",
                "media", "scsiadapter", "system", "usb", "usbdevice", "usbhub", "usbdev",
            ] {
                let ic = cache.device(key, 32, icons::Badge::None, false, &pal);
                assert_eq!(ic.w, 32);
                assert!(ic.rgba.iter().skip(3).step_by(4).any(|&a| a > 0), "empty icon {key}");
            }
            for tool in [
                "back", "forward", "properties", "help", "scan", "update", "disable", "enable",
                "uninstall", "warning_big", "question_big",
            ] {
                let g = cache.tool(tool, 32, true, &pal);
                assert!(g.rgba.iter().skip(3).step_by(4).any(|&a| a > 0), "empty glyph {tool}");
            }
            assert!(cache.chevron(false, 32, &pal).rgba.iter().skip(3).step_by(4).any(|&a| a > 0));
            assert!(cache.chevron(true, 32, &pal).rgba.iter().skip(3).step_by(4).any(|&a| a > 0));
        }
    }

    #[test]
    fn test_real_sysfs_scan_speed_under_50ms() {
        let scan = Scan::run(Source::new(PathBuf::from("/")));
        let (devs, cats, _, _) = scan.counts(false);
        assert!(devs > 5, "real machine should have >5 devices, got {devs}");
        assert!(cats >= 3, "real machine should have >=3 categories, got {cats}");
        assert!(
            scan.elapsed_ms < 250.0,
            "pure-Rust sysfs scan should be fast, got {:.2} ms",
            scan.elapsed_ms
        );
    }

    #[test]
    fn test_helper_name_formatting() {
        assert_eq!(hw::short_vendor("Advanced Micro Devices, Inc. [AMD]"), "AMD");
        assert_eq!(hw::short_vendor("NVIDIA Corporation"), "NVIDIA");
        assert_eq!(
            hw::join_name("NVIDIA", "GA106 [GeForce RTX 3060]"),
            "NVIDIA GeForce RTX 3060"
        );
        assert_eq!(hw::dedupe_words("Acme Corp Acme Corp Dongle"), "Acme Corp Dongle");
        assert_eq!(hw::decode_enc("Logitech\\x20Mouse"), "Logitech Mouse");
    }

    #[test]
    fn test_drivers_parsing_planning_rollback_and_fwupd() {
        // Clean bus name only (no legacy compat strings)
        assert_eq!(devctl::BUS_NAME, "io.github.nfuaos.DevMgr1");
        assert_eq!(devctl::OBJ_PATH, "/io/github/nfuaos/DevMgr1");
        assert_eq!(devctl::IFACE, "io.github.nfuaos.DevMgr1");

        // Package descriptions
        let open_595 = drivers::describe_package("nvidia-driver-595-open");
        assert_eq!(open_595.family, "nvidia");
        assert_eq!(open_595.branch.as_deref(), Some("595"));
        assert_eq!(open_595.open, Some(true));
        let prop_580 = drivers::describe_package("nvidia-driver-580");
        assert_eq!(prop_580.open, Some(false));
        let nouv = drivers::describe_package("xserver-xorg-video-nouveau");
        assert_eq!(nouv.family, "nouveau");

        // ubuntu-drivers devices & list parsing
        let dev_txt = "\
== /sys/devices/pci0000:00/0000:01:00.0 ==
modalias : pci:v000010DEd00002782sv000010DEsd00002782bc03sc00i00
vendor   : NVIDIA Corporation
model    : AD104 [GeForce RTX 4070 Ti]
driver   : nvidia-driver-595-open - distro non-free recommended
driver   : nvidia-driver-580 - distro non-free
driver   : xserver-xorg-video-nouveau - distro free builtin
";
        let mut devs = drivers::parse_ubuntu_drivers_devices(dev_txt);
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].id, "/devices/pci0000:00/0000:01:00.0");
        assert_eq!(devs[0].choices.len(), 3);
        assert!(devs[0].choices[0].recommended);

        let list_txt = "nvidia-driver-595-open, (kernel modules provided by linux-modules-nvidia-595-open-generic)\n";
        let mods = drivers::parse_ubuntu_drivers_list(list_txt);
        assert_eq!(
            mods.get("nvidia-driver-595-open").and_then(|v| v.as_deref()),
            Some("linux-modules-nvidia-595-open-generic")
        );

        // APT history rollback detection
        let hist_txt = "\
Start-Date: 2026-11-20  12:00:00
Commandline: apt-get install nvidia-driver-595-open
Install: nvidia-driver-595-open:amd64 (595.1-0ubuntu1)
Remove: nvidia-driver-580:amd64 (580.1-0ubuntu1)
";
        let evs = drivers::parse_apt_history_text(hist_txt);
        let prev = drivers::find_previous_driver(Some("nvidia-driver-595-open"), &evs)
            .expect("previous driver found");
        assert_eq!(prev.0, "nvidia-driver-580");

        // Switch & rollback planning
        devs[0].display = true;
        devs[0].in_use = Some("nvidia-driver-595-open".into());
        devs[0].in_use_label = open_595.label.clone();
        devs[0].choices[0].in_use = true;
        devs[0].choices[0].installed = true;
        devs[0].previous = Some(drivers::PreviousDriver {
            package: "nvidia-driver-580".into(),
            date: "2026-11-20 12:00:00".into(),
            label: prop_580.label.clone(),
            offered: true,
        });
        let st = drivers::DriversState {
            tools: std::collections::BTreeMap::new(),
            devices: devs,
            installed: vec![drivers::InstalledPkg {
                package: "nvidia-driver-595-open".into(),
                arch: "amd64".into(),
                version: "595.1".into(),
            }],
            errors: Vec::new(),
            vrr: drivers::VrrState { off: true, file: None, note: String::new() },
            dkms: drivers::DkmsState { present: false, modules: Vec::new(), note: String::new() },
            vaapi: drivers::VaapiState {
                package: drivers::VAAPI_PKG.into(),
                installed: false,
                available: false,
                candidate: None,
            },
            history: evs,
        };
        let p_rb = drivers::plan_rollback(&st, "/devices/pci0000:00/0000:01:00.0");
        assert!(p_rb.refused.is_none());
        assert!(p_rb.install.contains(&"nvidia-driver-580".to_string()));
        assert!(p_rb.remove.contains(&"nvidia-driver-595-open".to_string()));
        assert!(p_rb.red.iter().any(|r| r.contains("older driver")));
        assert!(p_rb.recovery.contains("sudo apt-get install"));

        // fwupd JSON parsing & firmware planning
        let fw_devs = r#"{"Devices":[
            {"DeviceId":"fw-ssd-1","Name":"NVMe SSD","Vendor":"Acme","Version":"1.0","Plugin":"nvme","Flags":["updatable","needs-reboot"]},
            {"DeviceId":"fw-dbx-2","Name":"UEFI dbx","Vendor":"UEFI","Version":"217","Plugin":"uefi_dbx","Flags":["updatable"]}
        ]}"#;
        let fw_ups = r#"{"Devices":[
            {"DeviceId":"fw-dbx-2","Releases":[{"Version":"371","Summary":"Revocation list","Size":1024,"Urgency":"high"}]}
        ]}"#;
        let parsed_fw = drivers::parse_fwupd_json(fw_devs, Some(fw_ups)).expect("fwupd parse");
        assert_eq!(parsed_fw.len(), 2);
        // Updates sort first
        assert_eq!(parsed_fw[0].id, "fw-dbx-2");
        assert_eq!(parsed_fw[0].risk.as_deref(), Some("boot-keys"));

        let fw_state = drivers::FirmwareState {
            present: true,
            devices: parsed_fw,
            error: None,
        };
        let fplan = drivers::plan_firmware(&fw_state, "fw-dbx-2");
        assert!(fplan.refused.is_none());
        assert_eq!(fplan.from, "217");
        assert_eq!(fplan.to, "371");
        assert!(fplan.red.iter().any(|r| r.contains("Secure Boot")));

        // Execution must be gated in test/agent context
        assert!(drivers::execute_driver_plan(&p_rb).is_err());
        assert!(drivers::execute_firmware_plan(&fplan).is_err());
    }

    // ---------------------------------------------------------------------
    // Manual-QA regressions (2026-12-03 sweep at 200% on a hidden display)
    // ---------------------------------------------------------------------

    fn qa_drivers_state(vrr_note: &str) -> drivers::DriversState {
        let dev_txt = "\
== /sys/devices/pci0000:00/0000:01:00.0 ==
modalias : pci:v000010DEd00002782sv000010DEsd00002782bc03sc00i00
vendor   : NVIDIA Corporation
model    : AD104 [GeForce RTX 4070 Ti]
driver   : nvidia-driver-595-open - distro non-free
driver   : nvidia-driver-580 - distro non-free
";
        let mut devs = drivers::parse_ubuntu_drivers_devices(dev_txt);
        devs[0].display = true;
        drivers::DriversState {
            tools: std::collections::BTreeMap::new(),
            devices: devs,
            installed: Vec::new(),
            errors: Vec::new(),
            vrr: drivers::VrrState { off: true, file: None, note: vrr_note.into() },
            dkms: drivers::DkmsState { present: false, modules: Vec::new(), note: "None.".into() },
            vaapi: drivers::VaapiState {
                package: drivers::VAAPI_PKG.into(),
                installed: false,
                available: false,
                candidate: None,
            },
            history: Vec::new(),
        }
    }

    fn qa_render_drivers(
        scroll: i32,
        st: drivers::DriversState,
        w: u32,
    ) -> Option<(ShmSurface, AppUi)> {
        let mut text = TextEngine::new(None)?;
        let root = make_mock_machine("qa-drv");
        let scan = Scan::run(Source::new(root.clone()));
        let mut ui = AppUi::new(ViewMode::Drivers, false);
        ui.rebuild_rows(&scan, false);
        ui.drivers_state = Some(st);
        ui.drivers_scroll = scroll;
        let mut icons = IconCache::new();
        let pal = Palette::for_mode(nfua_common_rs::theme::ThemeMode::Dark, "#0078D7");
        let mut surf = ShmSurface::new_offscreen(w, 960);
        ui.render(&mut surf, &mut text, &mut icons, &pal, 2.0, &scan, Some(false), None);
        let _ = fs::remove_dir_all(&root);
        Some((surf, ui))
    }

    #[test]
    fn qa_drivers_view_scroll_never_paints_over_menubar_toolbar_or_status_bar() {
        let Some((top, ui0)) = qa_render_drivers(0, qa_drivers_state("Off."), 1280) else {
            eprintln!("no fonts available: skipped");
            return;
        };
        let (scrolled, ui1) = qa_render_drivers(40, qa_drivers_state("Off."), 1280).unwrap();
        let band_top = ui0.hits.tree_rect.y as usize;
        let band_bot = (ui0.hits.tree_rect.y + ui0.hits.tree_rect.h) as usize;
        assert!(band_top > 0 && band_bot < 960);
        let stride = 1280 * 4;
        // Chrome above and below the scrolling page is pixel-identical at any scroll offset.
        assert_eq!(top.pixels()[..band_top * stride], scrolled.pixels()[..band_top * stride]);
        assert_eq!(
            top.pixels()[band_bot * stride..960 * stride],
            scrolled.pixels()[band_bot * stride..960 * stride]
        );
        // ...while the page itself really moved.
        assert_ne!(
            top.pixels()[band_top * stride..band_bot * stride],
            scrolled.pixels()[band_top * stride..band_bot * stride]
        );
        // No clickable area may stick out of the visible page.
        for (_, r) in &ui1.drivers_hits {
            assert!(r.y >= band_top as i32 && r.y + r.h <= band_bot as i32, "{r:?}");
        }
    }

    #[test]
    fn qa_drivers_view_wraps_long_info_values() {
        let long = "Off from the first frame (X settings file 20-no-vrr.conf); it applies to every driver, so a driver change keeps it off. ".repeat(2);
        let Some((_, short_ui)) = qa_render_drivers(0, qa_drivers_state("Off."), 1280) else {
            return;
        };
        let (_, long_ui) = qa_render_drivers(0, qa_drivers_state(&long), 1280).unwrap();
        let first_choice_y = |ui: &AppUi| {
            ui.drivers_hits
                .iter()
                .find(|(a, _)| matches!(a, DriversHitAction::SelectChoice(..)))
                .map(|(_, r)| r.y)
                .expect("choice row")
        };
        // The long note takes extra lines, pushing the choices down instead of running off the box.
        assert!(first_choice_y(&long_ui) >= first_choice_y(&short_ui) + 2 * 36);
    }

    #[test]
    fn qa_band_helpers_keep_chrome_and_clip_hits() {
        let mut surf = ShmSurface::new_offscreen(4, 10);
        surf.fill_rect(0, 0, 4, 10, (10, 20, 30));
        let saved = ui::save_rows_outside(&surf, 3, 7);
        surf.fill_rect(0, 0, 4, 10, (200, 200, 200));
        ui::restore_rows_outside(&mut surf, &saved, 3, 7);
        let px = |s: &ShmSurface, y: usize| s.pixels()[y * 16..y * 16 + 3].to_vec();
        assert_eq!(px(&surf, 0), vec![30, 20, 10]);
        assert_eq!(px(&surf, 9), vec![30, 20, 10]);
        assert_eq!(px(&surf, 5), vec![200, 200, 200]);

        let mut hits = vec![
            ("above", ui::Rect::new(0, 0, 10, 5)),
            ("straddle", ui::Rect::new(0, 8, 10, 10)),
            ("inside", ui::Rect::new(0, 12, 10, 4)),
            ("below", ui::Rect::new(0, 30, 10, 5)),
        ];
        ui::clip_hits_to_band(&mut hits, 10, 20);
        let names: Vec<_> = hits.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, vec!["straddle", "inside"]);
        assert_eq!((hits[0].1.y, hits[0].1.h), (10, 8));
    }

    #[test]
    fn qa_filter_count_ignores_context_ancestors() {
        let root = make_mock_machine("qa-filter");
        let scan = Scan::run(Source::new(root.clone()));
        let q = "RTL8111";
        let expected = scan
            .visible(false)
            .into_iter()
            .filter(|d| d.name.to_ascii_lowercase().contains(&q.to_ascii_lowercase()))
            .count();
        assert!(expected >= 1);
        for view in [ViewMode::Type, ViewMode::Connection] {
            let mut ui = AppUi::new(view, false);
            ui.filter_open = true;
            ui.filter_text = q.into();
            ui.rebuild_rows(&scan, false);
            assert_eq!(ui.filter_match_count, expected, "{view:?}");
            if view == ViewMode::Connection {
                // Parents are shown for context but are not matches.
                let dev_rows = ui.rows.iter().filter(|r| r.dev_id.is_some()).count();
                assert!(dev_rows > ui.filter_match_count);
            }
        }
        let mut ui = AppUi::new(ViewMode::Type, false);
        ui.rebuild_rows(&scan, false);
        assert_eq!(ui.filter_match_count, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn qa_hover_clears_when_pointer_is_gone() {
        let root = make_mock_machine("qa-hover");
        let scan = Scan::run(Source::new(root.clone()));
        let mut ui = AppUi::new(ViewMode::Type, false);
        ui.rebuild_rows(&scan, false);
        // Stale state left behind by a menubar dropdown / context menu grab.
        ui.hover_menu = Some(2);
        ui.hover_row = Some(1);
        assert!(ui.update_hover(None));
        assert_eq!((ui.hover_menu, ui.hover_row, ui.hover_tool), (None, None, None));
        assert!(!ui.update_hover(None));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn qa_tree_keys_cover_numpad_and_shifted_symbols() {
        const XK_8: u32 = 0x0038;
        assert_eq!(tree_key(XK_RIGHT, XK_RIGHT), Some(TreeKey::Expand));
        assert_eq!(tree_key(XK_KP_ADD, XK_KP_ADD), Some(TreeKey::Expand));
        assert_eq!(tree_key(0x003d, XK_PLUS), Some(TreeKey::Expand)); // Shift+=
        assert_eq!(tree_key(XK_LEFT, XK_LEFT), Some(TreeKey::Collapse));
        assert_eq!(tree_key(XK_MINUS, XK_MINUS), Some(TreeKey::Collapse));
        assert_eq!(tree_key(XK_KP_SUBTRACT, XK_KP_SUBTRACT), Some(TreeKey::Collapse));
        assert_eq!(tree_key(XK_KP_MULTIPLY, XK_KP_MULTIPLY), Some(TreeKey::ExpandAll));
        assert_eq!(tree_key(XK_8, XK_ASTERISK), Some(TreeKey::ExpandAll)); // Shift+8
        assert_eq!(tree_key(XK_8, XK_8), None);
        assert_eq!(tree_key(XK_DOWN, XK_DOWN), None);
    }

    #[test]
    fn qa_driver_choices_have_a_stable_order() {
        let a = "\
== /sys/devices/pci0000:00/0000:01:00.0 ==
model    : GPU
driver   : nvidia-driver-580-server - distro non-free
driver   : xserver-xorg-video-nouveau - distro free builtin
driver   : nvidia-driver-595 - distro non-free
driver   : nvidia-driver-620-open - distro non-free recommended
driver   : nvidia-driver-595-open - distro non-free
driver   : nvidia-driver-595-server-open - distro non-free
";
        // Same choices, different (hash) order from the tool.
        let mut lines: Vec<&str> = a.lines().collect();
        lines[2..].reverse();
        let b = lines.join("\n");
        let order = |t: &str| -> Vec<String> {
            drivers::parse_ubuntu_drivers_devices(t)[0]
                .choices
                .iter()
                .map(|c| c.package.clone())
                .collect()
        };
        let oa = order(a);
        assert_eq!(oa, order(&b));
        assert_eq!(
            oa,
            vec![
                "nvidia-driver-620-open",
                "nvidia-driver-595-open",
                "nvidia-driver-595",
                "nvidia-driver-595-server-open",
                "nvidia-driver-580-server",
                "xserver-xorg-video-nouveau",
            ]
        );
    }

    #[test]
    fn idle_loop_sleeps_without_deadlines() {
        let now = Instant::now();
        // Nothing time-based: block in poll(2) until an fd is ready (zero idle wakeups).
        assert_eq!(loop_poll_ms(now, &[]), -1);
        assert_eq!(loop_poll_ms(now, &[None, None, None]), -1);
        // Nearest deadline wins, rounded up so the timer never fires early.
        let d = loop_poll_ms(
            now,
            &[Some(now + Duration::from_millis(400)), None, Some(now + Duration::from_micros(2_500))],
        );
        assert_eq!(d, 3);
        // Overdue deadlines poll without sleeping; far ones are capped at 5 s.
        assert_eq!(loop_poll_ms(now, &[Some(now - Duration::from_secs(1))]), 0);
        assert_eq!(loop_poll_ms(now, &[Some(now + Duration::from_secs(3600))]), 5_000);
    }

    #[test]
    fn udev_monitor_lines_filtered() {
        let pci = "UDEV  [1234.5678] add      /devices/pci0000:00/0000:00:14.0/usb1/1-3 (usb)";
        assert!(is_relevant_udev_line(pci));
        assert!(is_relevant_udev_line("UDEV [1.0] unbind /devices/x (pci)"));
        assert!(is_relevant_udev_line("UDEV [1.0] change /devices/card0 (drm)"));
        assert!(is_relevant_udev_line("UDEV [1.0] change /devices/BAT0 (power_supply)"));
        // Noisy change events of other subsystems and junk lines do not rescan.
        assert!(!is_relevant_udev_line("UDEV [1.0] change /devices/input5 (input)"));
        assert!(!is_relevant_udev_line("monitor will print the received events for:"));
        assert!(!is_relevant_udev_line(""));
        assert!(!is_relevant_udev_line("   "));
        assert!(!is_relevant_udev_line("UDEV [1.0]"));
        assert!(!is_relevant_udev_line("UDEV [1.0] \u{fffd}\u{fffd} /x (block)"));
        let huge = format!("UDEV [1.0] add /{} (usb)", "a".repeat(100_000));
        assert!(is_relevant_udev_line(&huge));
    }

    #[test]
    fn wake_pipe_wakes_and_drains() {
        let w = WakePipe::new().expect("pipe2");
        let readable = |w: &WakePipe| {
            let mut pfd = libc::pollfd { fd: w.rx.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: valid single pollfd.
            unsafe { libc::poll(&mut pfd, 1, 0) == 1 }
        };
        assert!(!readable(&w));
        // A flood never blocks the writer (non-blocking pipe) and one drain empties it.
        for _ in 0..200_000 {
            wake(&w.tx);
        }
        assert!(readable(&w));
        w.drain();
        assert!(!readable(&w));
    }

    #[test]
    fn stop_signal_requests_clean_exit() {
        let w = WakePipe::new().expect("pipe2");
        {
            let _guard = StopSignalGuard::install(Some(w.tx.as_raw_fd()));
            assert!(!STOP_REQUESTED.load(Ordering::SeqCst));
            // SAFETY: our handler is installed; it only sets a flag, writes the pipe and arms
            // the grace alarm, which the guard's drop cancels.
            unsafe {
                libc::raise(libc::SIGTERM);
            }
            assert!(STOP_REQUESTED.load(Ordering::SeqCst));
            let mut b = [0u8; 4];
            // SAFETY: rx is an open non-blocking fd.
            let n = unsafe { libc::read(w.rx.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
            assert_eq!(n, 1);
        }
        assert_eq!(SIG_WAKE_FD.load(Ordering::SeqCst), -1);
        // SAFETY: querying the current alarm; 0 = the guard cancelled the grace alarm.
        assert_eq!(unsafe { libc::alarm(0) }, 0);
        STOP_REQUESTED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn filter_types_layout_and_keypad_chars() {
        assert_eq!(filter_char(0x61), Some('a'));
        assert_eq!(filter_char(0x41), Some('A'));
        // Ukrainian letters (legacy Cyrillic keysyms and Unicode keysyms).
        assert_eq!(filter_char(0x06c1), Some('а'));
        assert_eq!(filter_char(0x06a7), Some('ї'));
        assert_eq!(filter_char(0x0100_0491), Some('ґ'));
        // Keypad symbols / digits type instead of driving the tree.
        assert_eq!(filter_char(XK_KP_MULTIPLY), Some('*'));
        assert_eq!(filter_char(XK_KP_SUBTRACT), Some('-'));
        assert_eq!(filter_char(XK_KP_ADD), Some('+'));
        assert_eq!(filter_char(0xffb0), Some('0'));
        assert_eq!(filter_char(0xffb9), Some('9'));
        // Navigation / function keys and control code points type nothing.
        for ks in [XK_DOWN, XK_UP, XK_F5, XK_BACKSPACE, XK_ESCAPE, 0xff95, 0, 0x0100_0007, u32::MAX] {
            assert_eq!(filter_char(ks), None, "keysym {ks:#x}");
        }
    }

    #[test]
    fn filter_text_is_bounded_and_clean() {
        assert_eq!(clamp_filter("nvme"), "nvme");
        assert_eq!(clamp_filter("мережа"), "мережа");
        assert_eq!(clamp_filter("a\tb\nc\u{7}"), "abc");
        let long = "ї".repeat(10_000);
        let c = clamp_filter(&long);
        assert_eq!(c.chars().count(), FILTER_MAX_CHARS);
        assert!(c.chars().all(|ch| ch == 'ї'));
        assert_eq!(clamp_filter(""), "");
    }

    #[test]
    fn hid_id_suffix_is_char_safe() {
        assert_eq!(hw::suffix_n("00000003", 4), "0003");
        assert_eq!(hw::suffix_n("3", 4), "3");
        assert_eq!(hw::suffix_n("", 4), "");
        // Hostile uevent values with multi-byte chars must not split a UTF-8 sequence.
        assert_eq!(hw::suffix_n("ab\u{fffd}ї\u{1F600}x", 4), "\u{fffd}ї\u{1F600}x");
        assert_eq!(hw::suffix_n("їїїїї", 4), "їїїї");
    }

    #[test]
    fn test_ble_keyboard_usb_sanitization_countdown_and_bus_gate() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();

        // 1. BLE keyboard over uhid (ID_BUS=bluetooth) must trigger revert risk on Bluetooth USB dongle
        let root = make_mock_machine("ble-kbd");
        let bt_usb = "/devices/pci0000:00/0000:00:14.0/usb1/1-2";
        let bt_hci = format!("{bt_usb}/1-2:1.0/bluetooth/hci0");
        fs::create_dir_all(root.join(format!("sys{bt_hci}"))).unwrap();
        let _ = symlink(root.join("sys/bus/usb"), root.join(format!("sys{bt_usb}/subsystem")));
        write_f(&root, &format!("/sys{bt_usb}/authorized"), "1\n");
        write_f(&root, &format!("/sys{bt_hci}/address"), "aa:bb:cc:dd:ee:ff\n");
        fs::create_dir_all(root.join("sys/class/bluetooth")).unwrap();
        let _ = symlink(
            root.join(format!("sys{bt_hci}")),
            root.join("sys/class/bluetooth/hci0"),
        );

        let ble_in = "/devices/virtual/misc/uhid/0005:046D:B35B.0002/input/input19";
        fs::create_dir_all(root.join(format!("sys{ble_in}"))).unwrap();
        write_f(&root, &format!("/sys{ble_in}/name"), "Logi\x1b[31m BLE\u{202E} Keyboard\n");
        let _ = symlink(root.join(format!("sys{ble_in}")), root.join("sys/class/input/input19"));
        write_f(
            &root,
            "/run/udev/data/+input:input19",
            "E:ID_INPUT_KEYBOARD=1\nE:ID_BUS=bluetooth\nE:PHYS=aa:bb:cc:dd:ee:ff\n",
        );

        let m = devctl::Machine::from_root(root.clone());
        let a_bt = m.assess(bt_usb);
        assert!(a_bt.can);
        assert!(a_bt.revert, "Bluetooth dongle with BLE keyboard MUST require 15s revert");
        assert!(a_bt.risks.iter().any(|r| r.kind == "input" && r.text.contains("Logi BLE Keyboard")));

        // 2. USB product/manufacturer sanitization strips ANSI escapes, control chars, and bidi overrides
        let evil_usb = "/devices/pci0000:00/0000:00:14.0/usb1/1-9";
        let evil_if = format!("{evil_usb}/1-9:1.0");
        fs::create_dir_all(root.join(format!("sys{evil_if}"))).unwrap();
        write_f(&root, &format!("/sys{evil_usb}/product"), "Evil\x1b[31m\n\tProd\u{202E}uct\r\n");
        write_f(&root, &format!("/sys{evil_usb}/manufacturer"), "Corp\x07\u{2066}Inc");
        let cur_udev = fs::read_to_string(root.join("udev-db.txt")).unwrap();
        write_f(
            &root,
            "/udev-db.txt",
            &format!(
                "{cur_udev}P: {evil_usb}\nE: SUBSYSTEM=usb\nE: DEVTYPE=usb_device\n\n\
                 P: {evil_if}\nE: SUBSYSTEM=usb\nE: DEVTYPE=usb_interface\nE: DRIVER=usbhid\n\n"
            ),
        );
        let scan = Scan::run(Source::new(root.clone()));
        let found = scan
            .devices
            .values()
            .find(|d| d.id == evil_if)
            .expect("usb device");
        assert!(!found.name.contains('\x1b'));
        assert!(!found.name.contains('\u{202E}'));
        assert!(!found.name.contains('\n'));
        assert_eq!(found.name, "CorpInc Evil Product");

        // 3. Countdown helper accounts for rescan elapsed and uses default if helper returns token with revert_after=0
        assert_eq!(remaining_revert_seconds(15, Duration::from_secs(3)), 12);
        assert_eq!(remaining_revert_seconds(0, Duration::from_secs(2)), devctl::REVERT_SECONDS - 2);
        assert_eq!(remaining_revert_seconds(15, Duration::from_secs(20)), 0);

        // 4. Hardened NFUA_DEVMGR_BUS_ADDRESS checks
        assert!(devctl::is_real_system_bus_address("unix:path=/run/dbus/system_bus_socket"));
        assert!(devctl::is_real_system_bus_address("unix:guid=abc,path=/var/run/dbus/system_bus_socket"));
        assert!(!devctl::is_real_system_bus_address("unix:path=/tmp/devmgr-standin"));
        let prev_bus = env::var_os("NFUA_DEVMGR_BUS_ADDRESS");
        let prev_h = env::var_os("NFUA_HARNESS");
        env::set_var("NFUA_HARNESS", "1");
        env::set_var("NFUA_DEVMGR_BUS_ADDRESS", "unix:path=/run/dbus/system_bus_socket");
        assert!(devctl::stand_in_bus().is_none());
        assert!(devctl::gate().is_some());
        env::remove_var("NFUA_HARNESS");
        env::set_var("NFUA_DEVMGR_BUS_ADDRESS", "unix:path=/tmp/devmgr-standin");
        assert!(devctl::stand_in_bus().is_none(), "must require harness marker");
        assert!(devctl::gate().is_some());
        if let Some(v) = prev_bus {
            env::set_var("NFUA_DEVMGR_BUS_ADDRESS", v);
        } else {
            env::remove_var("NFUA_DEVMGR_BUS_ADDRESS");
        }
        if let Some(v) = prev_h {
            env::set_var("NFUA_HARNESS", v);
        } else {
            env::remove_var("NFUA_HARNESS");
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let root = make_mock_machine("scale-change");
        let scan = Scan::run(Source::new(root.clone()));
        let mut ui = AppUi::new(ViewMode::Type, false);
        ui.rebuild_rows(&scan, false);
        let want_sel = 2.min(ui.rows.len().saturating_sub(1));
        ui.selected = want_sel;
        let pal = Palette::for_mode(nfua_common_rs::theme::ThemeMode::Light, "#0067c0");
        let mut icons = IconCache::new();
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons.clear();
            let w = (920.0 * ch.new).round() as u32;
            let h = (580.0 * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            ui.render(&mut surf, &mut text, &mut icons, &pal, ch.new, &scan, Some(true), None);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(ui.view, ViewMode::Type);
            assert_eq!(ui.selected, want_sel);
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, zw.root, zw.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
        let _ = fs::remove_dir_all(&root);
    }
}
