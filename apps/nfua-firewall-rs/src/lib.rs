//! NFUA Firewall (`nfua-firewall-rs`) — native X11 Rust 1:1 recreation of `nfua-firewall`
//! (`firewall.cpl` Control Panel + `wf.msc` Advanced Security MMC console) over `ufw` via
//! root D-Bus service `io.github.nfuaos.Firewall1` + polkit, with strict agent-session read-only gate.

mod guard_ui;
mod icons;
mod live;
mod model;
mod theme;
mod typing;
mod ui_adv;
mod ui_apps_guard;
mod ui_blocked;
mod ui_cpl;
mod ui_dialogs;
mod ui_draw;
mod ui_live;

// ---------------------------------------------------------------------------
// Main-loop wake pipe + clean SIGTERM / SIGINT / SIGHUP exit
// ---------------------------------------------------------------------------

/// Set by the termination signal handler; the main loop exits cleanly (geometry saved).
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Write end of the main loop's wake pipe (`-1` while no loop runs). Workers and the signal
/// handler write one byte so the loop can sleep in `poll(2)` with no timeout when idle.
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// Wake the main loop (async-signal-safe: only `write(2)` on a non-blocking pipe).
fn wake_main_loop() {
    let fd = WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = [1u8; 1];
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

extern "C" fn on_term_signal(sig: libc::c_int) {
    if STOP_REQUESTED.swap(true, Ordering::SeqCst) {
        // Second request while the first could not be served (e.g. an own modal dialog is
        // blocking in `wait_for_event`): fall back to the default action.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
        return;
    }
    nfua_common_rs::dialogs::request_dialog_abort();
    wake_main_loop();
}

fn install_term_signals() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            libc::signal(sig, on_term_signal as *const () as usize as libc::sighandler_t);
        }
    }
}

/// Non-blocking close-on-exec pipe; the write end is published to [`WAKE_FD`] until drop.
struct WakePipe {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
}

impl WakePipe {
    fn new() -> Option<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return None;
        }
        WAKE_FD.store(fds[1], Ordering::SeqCst);
        Some(WakePipe {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        WAKE_FD.store(-1, Ordering::SeqCst);
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// `poll(2)` timeout for the main loop: sleep forever when idle (workers and signals wake the
/// loop through the pipe), else until the debounced external-change reload is due.
fn idle_poll_timeout_ms(pending_reload: Option<Instant>, now: Instant) -> libc::c_int {
    match pending_reload {
        None => -1,
        Some(when) => {
            let ms = when.saturating_duration_since(now).as_millis();
            ms.min(i32::MAX as u128) as libc::c_int
        }
    }
}

/// The single action of `--do ACTION` (only `refresh` exists).
fn do_action_arg(args: &[String]) -> Result<&'static str, String> {
    match args.get(1..) {
        Some([a]) if a == "refresh" => Ok("refresh"),
        Some([a]) => Err(format!("unknown action {a} (known: refresh)")),
        _ => Err("usage: --do refresh".into()),
    }
}

/// Start a helper program detached from the UI and reap it in a background thread so it never
/// lingers as a zombie while the firewall window stays open.
fn spawn_reaped(cmd: &str) {
    if let Ok(mut child) = Command::new(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self as shell_theme, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore, ZeroFlickerWindow};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, EventMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons::FirewallIcons;
use crate::model::{
    allowed_apps, change_gate, export_rows_text, fallback_state, group_list, in_harness,
    listeners, log_change, network_info, parse_allow_port, read_state, result_message,
    rows_for_direction, scan_json, settings_path, stand_in_bus, summary_json, turn_on_plan,
    AllowPortSpec, FirewallState, FwClient, FwRule, ListeningSocket, LiveStatus, NetInfo, Settings,
    APP_NAME, FILES_APP,
};
use crate::theme::{px, Palette};
use crate::ui_adv::{AdvCursor, AdvHit, AdvNode, AdvView, ADV_TITLE, COLUMNS};
use crate::ui_cpl::{CplCursor, CplHit, CplPage, CplView};

const USAGE: &str = "\
NFUA Firewall (firewall.cpl and wf.msc) for this desktop.

    nfua-firewall                     the Control Panel item (status page)
    nfua-firewall --page PAGE         status | apps | onoff | notify | defaults | troubleshoot | advanced
                                      (advanced = wf.msc, NFUA Firewall with Advanced Security)
    nfua-firewall --node NODE         root | in | out | apps | monitoring | monitor_fw | live | blocked
                                      (for --page advanced; apps, live and blocked are App Guard)
    nfua-firewall [--page apps] --allow-port PROTO/PORT [--name NAME] [--program PATH]
                                      Allowed apps with \"Add an app\" filled in (PROTO tcp, udp or any;
                                      PORT 51413, 8000-8010 or 80,443). Nothing changes until Add + polkit.
    nfua-firewall --list [--json]     on / off, networks and their profiles, inbound and outbound rules,
                                      allowed apps, application profiles (read-only)
    nfua-firewall --scan [--json]     what listens on this PC and what the firewall does to it (read-only)
    nfua-firewall --status            JSON: running, windows, page, counts, theme fields
    nfua-firewall --get KEY | --set KEY=VALUE [KEY=VALUE...] | --do refresh | --keys [--json]
    nfua-firewall --quit              close the windows
    nfua-firewall --standalone        run an independent window without single-instance handover
    nfua-firewall --theme MODE        follow | dark | light (window override)";

/// Translate an English static template across all 13+ NFUA OS locales via
/// `nfua_common_rs::i18n::tr`, falling back to `uk_fallback` for Ukrainian until
/// the template is merged into the shared catalog.
#[inline]
fn tr_tpl(en: &'static str, uk_fallback: &'static str) -> &'static str {
    tr_tpl_in(i18n::current_locale(), en, uk_fallback)
}

/// [`tr_tpl`] for an explicit language, so layout tests can measure English and Ukrainian
/// without switching the process-wide locale.
fn tr_tpl_in(lang: &str, en: &'static str, uk_fallback: &'static str) -> &'static str {
    let cat = i18n::tr_locale(lang, en);
    if cat != en {
        return cat;
    }
    if i18n::resolve_locale(lang).code == "uk" {
        uk_fallback
    } else {
        en
    }
}

/// Group of the built-in rules (loopback, DHCP, mDNS…) the firewall always carries.
pub(crate) fn core_networking_label() -> &'static str {
    tr_tpl("Core Networking (built-in rules)", "Базова мережа (вбудовані правила)")
}

/// A rule group as the tables show it.
pub(crate) fn group_ui(group: &str) -> std::borrow::Cow<'_, str> {
    if group == crate::model::CORE_GROUP {
        std::borrow::Cow::Borrowed(core_networking_label())
    } else {
        i18n::tr_dyn(group)
    }
}

/// Headline of the live state: never "Off" when it could not be read.
pub(crate) fn status_title_in(lang: &str, s: LiveStatus) -> &'static str {
    match s {
        LiveStatus::Active => i18n::tr_locale(lang, "Firewall Active"),
        LiveStatus::Off => i18n::tr_locale(lang, "Firewall Off (Manual)"),
        LiveStatus::Unknown => i18n::tr_locale(lang, "Firewall Status Unknown"),
    }
}

/// Short form of [`status_title_in`] for badges and tree rows.
pub(crate) fn status_short_in(lang: &str, s: LiveStatus) -> &'static str {
    match s {
        LiveStatus::Active => i18n::tr_locale(lang, "Firewall Active"),
        LiveStatus::Off => i18n::tr_locale(lang, "Firewall Off"),
        LiveStatus::Unknown => i18n::tr_locale(lang, "Firewall Status Unknown"),
    }
}

/// Pill next to the headline.
pub(crate) fn status_badge_in(lang: &str, s: LiveStatus) -> &'static str {
    match s {
        LiveStatus::Active => i18n::tr_locale(lang, "ACTIVE"),
        LiveStatus::Off => i18n::tr_locale(lang, "OFF"),
        LiveStatus::Unknown => tr_tpl_in(lang, "UNKNOWN", "НЕВІДОМО"),
    }
}

/// The explanation under an unknown state: what is not known, and why when the read was refused.
pub(crate) fn unknown_detail_in(lang: &str, st: &FirewallState) -> String {
    let base = tr_tpl_in(
        lang,
        "The firewall state could not be read, so it is not known whether incoming connections are filtered.",
        "Не вдалося прочитати стан брандмауера, тож невідомо, чи фільтруються вхідні підключення.",
    );
    if st.read_denied() {
        let why = tr_tpl_in(
            lang,
            "Reading it was not permitted: open NFUA Firewall from your own desktop session.",
            "Читати його не дозволено: відкрийте Брандмауер NFUA зі свого сеансу робочого стола.",
        );
        format!("{base} {why}")
    } else {
        base.to_string()
    }
}

/// Longest search text (characters, not bytes: Cyrillic letters are two bytes each).
const SEARCH_MAX_CHARS: usize = 64;

const PAGES: &[&str] = &[
    "status",
    "apps",
    "onoff",
    "notify",
    "defaults",
    "troubleshoot",
    "advanced",
];

fn key_table() -> KeyTable {
    let mut kt = KeyTable::new();
    kt.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "View > Theme: follow the shell (apps key), or pin Dark / Light",
        ),
    );
    kt.insert("actions_pane", KeySpec::bool(true, "wf.msc View > Action Pane"));
    kt.insert(
        "notify_private",
        KeySpec::bool(
            true,
            "Notify me when NFUA Firewall blocks a new app (private networks)",
        ),
    );
    kt.insert(
        "notify_public",
        KeySpec::bool(
            true,
            "Notify me when NFUA Firewall blocks a new app (public networks)",
        ),
    );
    kt.insert(
        "refresh",
        KeySpec::Action {
            help: "read the firewall again (Refresh)".into(),
        },
    );
    kt
}

fn stopped_state() -> Map<String, Value> {
    let settings = Settings::load();
    let snap = shell_theme::current_theme();
    let eff = match settings.theme.as_str() {
        "dark" => "dark",
        "light" => "light",
        _ => snap.mode(ThemeTarget::Apps).as_str(),
    };
    let mut m = Map::new();
    m.insert("visible".into(), json!(false));
    m.insert("theme_mode".into(), json!(eff));
    m.insert("theme_setting".into(), json!(settings.theme));
    m.insert("accent".into(), json!(snap.accent));
    m.insert("has_light".into(), json!(true));
    m
}

fn run_list(as_json: bool) -> i32 {
    let client = FwClient::new();
    let (st, err) = read_state(&client);
    let s = summary_json(&st, err.as_deref());
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&s).unwrap_or_else(|_| "{}".into())
        );
        return 0;
    }
    println!(
        "NFUA Firewall: {} (live {}, logging {})",
        if st.enabled { "On" } else { "Off" },
        st.status,
        st.logging
    );
    println!(
        "Defaults: incoming {}, outgoing {}, routed {}",
        st.defaults.incoming, st.defaults.outgoing, st.defaults.routed
    );
    for n in &st.networks {
        let cat = if n.category == "private" {
            "Private"
        } else {
            "Public"
        };
        println!("Network {}: {}, {}", n.name, n.state, cat);
    }
    if !st.note.is_empty() {
        println!("Note: {}", st.note);
    }
    if st.rules.is_some() {
        for (title, dir) in [("Inbound Rules", "in"), ("Outbound Rules", "out")] {
            println!("{title}");
            for r in rows_for_direction(&st, dir) {
                println!(
                    "  {:<44} {:<7} {:<4} {:<20} {:<6} {:<14} {}",
                    trunc(&r.name, 44),
                    r.profile,
                    r.enabled,
                    r.action,
                    r.protocol,
                    trunc(&r.local_port, 14),
                    r.remote_address
                );
            }
        }
    }
    println!("Allowed apps");
    for a in allowed_apps(&st) {
        println!(
            "  {:<44} Private {:<3} Public {}",
            trunc(&a.name, 44),
            if a.private { "yes" } else { "no" },
            if a.public { "yes" } else { "no" }
        );
    }
    0
}

fn run_scan(as_json: bool) -> i32 {
    let client = FwClient::new();
    let (st, err) = read_state(&client);
    let settings = Settings::load();
    let out = scan_json(&st, err.as_deref(), &settings.trusted_hosts);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into())
        );
        return 0;
    }
    println!(
        "Listening sockets (firewall {}):",
        if st.enabled { "on" } else { "off" }
    );
    if let Some(arr) = out["if_turned_on"].as_array() {
        for v in arr {
            let proc_s = v["process"].as_str().unwrap_or("");
            let proto = v["proto"].as_str().unwrap_or("");
            let port = v["port"].as_u64().unwrap_or(0);
            let addr = v["address"].as_str().unwrap_or("");
            let verdict = v["verdict"].as_str().unwrap_or("");
            let why = v["why"].as_str().unwrap_or("");
            println!(
                "  {:<18} {:<4} {:<6} {:<16} when on: {} ({})",
                trunc(if proc_s.is_empty() { "?" } else { proc_s }, 18),
                proto,
                port,
                trunc(addr, 16),
                verdict,
                why
            );
        }
    }
    println!("Proposed allow rules before turning on:");
    if let Some(arr) = out["proposed"].as_array() {
        for p in arr {
            let on = p["on"].as_bool().unwrap_or(false);
            let title = p["title"].as_str().unwrap_or("");
            let exists = p["exists"].as_bool().unwrap_or(false);
            println!(
                "  [{}] {}{}",
                if on { "x" } else { " " },
                title,
                if exists { "  (already there)" } else { "" }
            );
        }
    }
    0
}

fn trunc(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

struct LaunchArgs {
    page: String,
    node: Option<AdvNode>,
    allow: Option<AllowPortSpec>,
    standalone: bool,
    theme_override: Option<String>,
    shot_path: Option<PathBuf>,
}

fn parse_launch_args(args: &[String]) -> Result<LaunchArgs, String> {
    let mut page: Option<String> = None;
    let mut node: Option<AdvNode> = None;
    let mut allow_port: Option<String> = None;
    let mut allow_name = String::new();
    let mut allow_prog = String::new();
    let mut standalone = false;
    let mut theme_override = None;
    let mut shot_path = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => {
                standalone = true;
                i += 1;
            }
            "--page" | "--node" | "--allow-port" | "--name" | "--program" | "--theme" | "--shot" => {
                let flag = args[i].as_str();
                if i + 1 >= args.len() {
                    return Err(format!("{flag} needs a value"));
                }
                let val = args[i + 1].clone();
                match flag {
                    "--page" => {
                        if page.is_some() {
                            return Err("--page given twice".into());
                        }
                        if !PAGES.contains(&val.as_str()) {
                            return Err(format!("--page needs one of {}", PAGES.join(", ")));
                        }
                        page = Some(val);
                    }
                    "--node" => {
                        node = Some(AdvNode::from_str(&val));
                    }
                    "--allow-port" => {
                        if allow_port.is_some() {
                            return Err("--allow-port given twice".into());
                        }
                        allow_port = Some(val);
                    }
                    "--name" => allow_name = val,
                    "--program" => allow_prog = val,
                    "--theme" => {
                        if !matches!(val.as_str(), "follow" | "dark" | "light") {
                            return Err("--theme needs follow, dark, or light".into());
                        }
                        theme_override = Some(val);
                    }
                    "--shot" => shot_path = Some(PathBuf::from(val)),
                    _ => {}
                }
                i += 2;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }

    let mut final_page = page.clone().unwrap_or_else(|| "status".into());
    let allow = if let Some(raw_port) = allow_port {
        if let Some(ref p) = page {
            if p != "apps" {
                return Err("--allow-port goes with --page apps".into());
            }
        }
        let spec = parse_allow_port(&raw_port, &allow_name, &allow_prog)?;
        final_page = "apps".into();
        Some(spec)
    } else {
        if !allow_name.is_empty() || !allow_prog.is_empty() {
            return Err("--name / --program go with --allow-port".into());
        }
        None
    };

    Ok(LaunchArgs {
        page: final_page,
        node,
        allow,
        standalone,
        theme_override,
        shot_path,
    })
}

// ---------------------------------------------------------------------------
// Background worker messages
// ---------------------------------------------------------------------------

#[allow(clippy::large_enum_variant)]
enum WorkerMsg {
    ReadDone {
        state: FirewallState,
        error: Option<String>,
        installed: bool,
        net_info: HashMap<String, NetInfo>,
        socks: Vec<ListeningSocket>,
    },
    ChangeDone {
        title: String,
        result: Result<Option<String>, (String, String)>,
        after_page: Option<CplPage>,
        ok_notice: Option<String>,
        undo: live::UndoBar,
    },
    /// App Guard live view session: the worker's session number and its reply.
    Live(u64, live::LiveMsg),
    /// `GetAppGuard` + `ListAppRules` (raw JSON, or the error text), numbered in request order.
    GuardRead {
        seq: u64,
        status: Result<String, String>,
        rules: Result<String, String>,
    },
}

struct ManagedWin {
    win: ZeroFlickerWindow,
    surf: ShmSurface,
    scale: f32,
    win_scale: WindowScale,
    min_logical: (i32, i32),
    width: u32,
    height: u32,
    dirty: bool,
    mapped: bool,
}

impl ManagedWin {
    #[allow(clippy::too_many_arguments)]
    fn create(
        conn: &RustConnection,
        screen_num: usize,
        store: Option<&WindowGeomStore>,
        geom_key: &str,
        title: &str,
        default_logical: (i32, i32),
        min_logical: (i32, i32),
        fallback_scale: f32,
        wm_proto: Atom,
        wm_del: Atom,
        net_wm_icon: Atom,
        icon_cardinals: &[u32],
    ) -> Result<Self, String> {
        let place_hint = store
            .and_then(|s| s.load(geom_key, fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
        let scale = WindowScale::guess(conn, screen_num, place_hint);
        let def_w = px(default_logical.0, scale);
        let def_h = px(default_logical.1, scale);
        let min_w = px(min_logical.0, scale).max(360);
        let min_h = px(min_logical.1, scale).max(280);
        let screen = &conn.setup().roots[screen_num];
        let sw = screen.width_in_pixels as i32;
        let sh = screen.height_in_pixels as i32;

        let g = store
            .and_then(|s| s.load(geom_key, scale))
            .unwrap_or_else(|| {
                SavedGeom::new(
                    (sw - def_w) / 2,
                    (sh - def_h) / 2,
                    def_w.max(1) as u32,
                    def_h.max(1) as u32,
                    false,
                    scale,
                )
            });
        let (x, y, w, h) = window_geom::clamp_client_to_workarea(
            conn,
            screen_num,
            g.x,
            g.y,
            g.w,
            g.h,
            min_w as u32,
            min_h as u32,
        );
        let win = window_geom::create_zero_flicker_window(
            conn,
            screen_num,
            x,
            y,
            w,
            h,
            min_w as u32,
            min_h as u32,
            None,
            EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::KEY_PRESS
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW
                | EventMask::FOCUS_CHANGE
                | EventMask::VISIBILITY_CHANGE,
        )?;
        window_geom::set_window_title(conn, win.window, title);
        window_geom::set_wm_class(conn, win.window, APP_NAME, APP_NAME);
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win.window,
            wm_proto,
            AtomEnum::ATOM,
            &[wm_del],
        );
        if !icon_cardinals.is_empty() {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win.window,
                net_wm_icon,
                AtomEnum::CARDINAL,
                icon_cardinals,
            );
        }
        let win_scale = WindowScale::attach(conn, win.root, win.window, scale);
        let surf = ShmSurface::new(conn);
        Ok(Self {
            win,
            surf,
            scale,
            win_scale,
            min_logical,
            width: w,
            height: h,
            dirty: true,
            mapped: false,
        })
    }

    fn save_and_destroy(
        mut self,
        conn: &RustConnection,
        store: Option<&WindowGeomStore>,
        geom_key: &str,
        scale: f32,
    ) {
        if let Some(st) = store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(conn, self.win.root, self.win.window)
            {
                let maxd = window_geom::is_maximized(conn, self.win.window);
                let _ = st.save(geom_key, SavedGeom::new(ox, oy, ow, oh, maxd, scale));
            }
        }
        self.surf.release(conn);
        let _ = conn.destroy_window(self.win.window);
        let _ = conn.flush();
    }
}

struct FirewallApp {
    conn: RustConnection,
    screen_num: usize,
    scale: f32,
    wm_proto: Atom,
    wm_del: Atom,
    net_wm_icon: Atom,
    text: TextEngine,
    icons: FirewallIcons,
    cursors: CursorManager,
    clipboard: ClipboardManager,
    keys: PhysicalKeys,
    geom_store: Option<WindowGeomStore>,
    settings: Settings,
    theme_override: Option<String>,
    pal: Palette,
    client: FwClient,
    state: FirewallState,
    read_error: Option<String>,
    installed: bool,
    net_info: HashMap<String, NetInfo>,
    socks: Vec<ListeningSocket>,
    reads: u64,
    busy_title: Option<String>,
    history: Vec<(String, String, String)>,
    outside_events: u64,
    last_read: Instant,
    cpl_win: Option<ManagedWin>,
    cpl_view: CplView,
    pressed_cpl_hit: Option<CplHit>,
    adv_win: Option<ManagedWin>,
    adv_view: AdvView,
    pressed_adv_hit: Option<AdvHit>,
    last_click_id: Option<(String, Instant)>,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    quit: bool,
    /// App Guard views: what the window shows, the 1 Hz clock, the open session.
    live: live::LiveState,
    clock: live::LiveClock,
    monitor: Option<live::MonitorWorker>,
    adv_obscured: bool,
    /// The Advanced window is mapped but not viewable (its frame is on another desktop).
    adv_offscreen: bool,
    /// Root `PropertyChange` is selected (only while the live clock polls).
    root_watch: bool,
    net_current_desktop: Atom,
    live_ticks: u64,
    /// Number of the last monitor session started (replies carry it).
    live_session: u64,
    /// Number of the last `GetAppGuard` read requested.
    guard_reads: u64,
    /// 1 Hz repaint of the countdown bars where the live clock does not tick.
    countdown: live::LiveClock,
}

impl FirewallApp {
    fn new(launch: &LaunchArgs) -> Result<Self, String> {
        i18n::reload_active_locale();
        shm_surface::configure_glibc_allocator();
        let (conn, screen_num) =
            RustConnection::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
        let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);

        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| e.to_string())?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| e.to_string())
        };
        let wm_proto = intern(b"WM_PROTOCOLS")?;
        let wm_del = intern(b"WM_DELETE_WINDOW")?;
        let net_wm_icon = intern(b"_NET_WM_ICON")?;
        let net_current_desktop = intern(b"_NET_CURRENT_DESKTOP")?;

        let mut text = TextEngine::new(None).ok_or_else(|| "TextEngine init failed".to_string())?;
        text.set_mode(TextMode::from(shell_theme::font_smoothing()));
        let icons = FirewallIcons::new();
        let cursors = CursorManager::new(&conn, screen_num, scale);
        let clipboard = ClipboardManager::new(&conn).map_err(|e| format!("clipboard: {e}"))?;
        let keys = PhysicalKeys::from_connection(&conn);
        // Key events must carry the active layout group, or Ukrainian can't be typed.
        typing::enable_xkb_group_reporting(&conn);
        let geom_store = WindowGeomStore::for_app(FILES_APP).ok();

        let settings = Settings::load();
        let effective_pin = launch
            .theme_override
            .as_deref()
            .unwrap_or(settings.theme.as_str());
        let pal = Palette::resolve(effective_pin);
        let client = FwClient::new();
        let installed = client.installed();
        let (state, read_error) = read_state(&client);
        let net_info = network_info();
        let socks = listeners();

        let mut adv_view = AdvView::new(settings.actions_pane);
        if let Some(n) = launch.node {
            adv_view.select_node(n);
        }

        let (tx, rx) = mpsc::channel();
        Ok(Self {
            conn,
            screen_num,
            scale,
            wm_proto,
            wm_del,
            net_wm_icon,
            text,
            icons,
            cursors,
            clipboard,
            keys,
            geom_store,
            settings,
            theme_override: launch.theme_override.clone(),
            pal,
            client,
            state,
            read_error,
            installed,
            net_info,
            socks,
            reads: 1,
            busy_title: None,
            history: Vec::new(),
            outside_events: 0,
            last_read: Instant::now(),
            cpl_win: None,
            cpl_view: CplView::new(CplPage::from_str(&launch.page)),
            pressed_cpl_hit: None,
            adv_win: None,
            adv_view,
            pressed_adv_hit: None,
            last_click_id: None,
            tx,
            rx,
            quit: false,
            live: live::LiveState::default(),
            clock: live::LiveClock::new(),
            monitor: None,
            adv_obscured: false,
            adv_offscreen: false,
            root_watch: false,
            net_current_desktop,
            live_ticks: 0,
            live_session: 0,
            guard_reads: 0,
            countdown: live::LiveClock::new(),
        })
    }

    fn effective_gate(&self) -> Option<String> {
        if let Some(g) = change_gate() {
            return Some(g);
        }
        if !self.installed {
            return Some(
                i18n::tr("The firewall service is not installed: re-run the NFUA OS system setup.")
                    .into(),
            );
        }
        None
    }

    fn refresh_palette(&mut self) {
        let pin = self
            .theme_override
            .as_deref()
            .unwrap_or(self.settings.theme.as_str());
        let next = Palette::resolve(pin);
        if next.is_light != self.pal.is_light
            || next.accent != self.pal.accent
            || next.corner_style != self.pal.corner_style
        {
            self.pal = next;
            self.icons.clear();
            self.mark_all_dirty();
        }
        self.text
            .set_mode(TextMode::from(shell_theme::font_smoothing()));
    }

    fn mark_all_dirty(&mut self) {
        if let Some(ref mut w) = self.cpl_win {
            w.dirty = true;
        }
        if let Some(ref mut w) = self.adv_win {
            w.dirty = true;
        }
    }

    fn open_cpl(&mut self, page: CplPage, remember: bool) -> Result<(), String> {
        self.cpl_view.show_page(page, remember);
        if let Some(ref mut cw) = self.cpl_win {
            window_geom::set_window_title(&self.conn, cw.win.window, self.cpl_view.page.title());
            cw.dirty = true;
            window_geom::raise_and_activate(&self.conn, cw.win.root, cw.win.window);
            return Ok(());
        }
        let icon_cards = self.icons.net_wm_icon(&self.pal);
        let cw = ManagedWin::create(
            &self.conn,
            self.screen_num,
            self.geom_store.as_ref(),
            "cpl",
            self.cpl_view.page.title(),
            (1020, 680),
            (700, 480),
            self.scale,
            self.wm_proto,
            self.wm_del,
            self.net_wm_icon,
            &icon_cards,
        )?;
        self.cpl_win = Some(cw);
        self.render_cpl();
        if let Some(ref mut cw) = self.cpl_win {
            let _ = self.conn.map_window(cw.win.window);
            cw.mapped = true;
            let _ = self.conn.flush();
        }
        Ok(())
    }

    fn open_advanced(&mut self) -> Result<(), String> {
        if let Some(ref mut aw) = self.adv_win {
            aw.dirty = true;
            window_geom::raise_and_activate(&self.conn, aw.win.root, aw.win.window);
            return Ok(());
        }
        let icon_cards = self.icons.net_wm_icon(&self.pal);
        let aw = ManagedWin::create(
            &self.conn,
            self.screen_num,
            self.geom_store.as_ref(),
            "advanced",
            i18n::tr(ADV_TITLE),
            (1220, 680),
            (760, 500),
            self.scale,
            self.wm_proto,
            self.wm_del,
            self.net_wm_icon,
            &icon_cards,
        )?;
        self.adv_win = Some(aw);
        self.render_adv();
        if let Some(ref mut aw) = self.adv_win {
            let _ = self.conn.map_window(aw.win.window);
            aw.mapped = true;
            let _ = self.conn.flush();
        }
        Ok(())
    }

    fn open_page_str(&mut self, page: &str) -> Result<(), String> {
        if page == "advanced" {
            self.open_advanced()
        } else {
            let was_open = self.cpl_win.is_some();
            self.open_cpl(CplPage::from_str(page), was_open)
        }
    }

    fn render_cpl(&mut self) {
        let gate = self.effective_gate();
        let Some(ref mut cw) = self.cpl_win else {
            return;
        };
        cw.surf.ensure_size(&self.conn, cw.width, cw.height);
        self.cpl_view.render(
            &mut cw.surf,
            &mut self.text,
            &mut self.icons,
            &self.state,
            &self.settings,
            &self.net_info,
            &self.socks,
            gate.as_deref(),
            self.read_error.as_deref(),
            self.busy_title.as_deref(),
            cw.scale,
            &self.pal,
        );
        let _ = cw.surf.present(&self.conn, cw.win.window, cw.win.gc, cw.win.depth);
        cw.dirty = false;
    }

    fn render_adv(&mut self) {
        let gate = self.effective_gate();
        let Some(ref mut aw) = self.adv_win else {
            return;
        };
        aw.surf.ensure_size(&self.conn, aw.width, aw.height);
        self.live.search = self.adv_view.search_query.clone();
        self.adv_view.guard.search_focused = self.adv_view.search_focused;
        self.adv_view.render(
            &mut aw.surf,
            &mut self.text,
            &mut self.icons,
            &self.state,
            &self.live,
            &self.settings,
            gate.as_deref(),
            self.busy_title.as_deref(),
            aw.scale,
            &self.pal,
        );
        let _ = aw.surf.present(&self.conn, aw.win.window, aw.win.gc, aw.win.depth);
        aw.dirty = false;
    }

    fn present_both_if_exposed(&self) {
        if let Some(ref cw) = self.cpl_win {
            let _ = cw.surf.present(&self.conn, cw.win.window, cw.win.gc, cw.win.depth);
        }
        if let Some(ref aw) = self.adv_win {
            let _ = aw.surf.present(&self.conn, aw.win.window, aw.win.gc, aw.win.depth);
        }
    }

    fn spawn_refresh(&mut self) {
        let client = self.client.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let inst = client.installed();
            let (st, err) = read_state(&client);
            let ni = network_info();
            let sk = listeners();
            let _ = tx.send(WorkerMsg::ReadDone {
                state: st,
                error: err,
                installed: inst,
                net_info: ni,
                socks: sk,
            });
            wake_main_loop();
        });
    }

    fn dispatch_change<F>(
        &mut self,
        title: impl Into<String>,
        after_page: Option<CplPage>,
        ok_notice: Option<String>,
        work: F,
    ) where
        F: FnOnce(&FwClient) -> Result<Option<String>, model::ServiceError> + Send + 'static,
    {
        let _ = self.start_change(title.into(), after_page, ok_notice, live::UndoBar::Keep, work);
    }

    /// Run one change on a worker (true when it started). Refused here (agent gate, another
    /// change running), nothing starts and nothing on screen changes; `undo` reaches the Undo
    /// bar only once the helper accepted the change.
    fn start_change<F>(
        &mut self,
        title: String,
        after_page: Option<CplPage>,
        ok_notice: Option<String>,
        undo: live::UndoBar,
        work: F,
    ) -> bool
    where
        F: FnOnce(&FwClient) -> Result<Option<String>, model::ServiceError> + Send + 'static,
    {
        if let Some(reason) = self.effective_gate() {
            self.history.push((title.clone(), "refused".into(), reason.clone()));
            log_change(&title, "refused", &reason);
            self.show_alert(i18n::tr("NFUA Firewall"), &format!("{title}\n\n{reason}"), "warning");
            return false;
        }
        if let Some(ref cur) = self.busy_title {
            let msg = tr_tpl(
                "Another change is still waiting: {0}",
                "Інша зміна ще виконується: {0}",
            )
            .replace("{0}", cur);
            self.show_alert(i18n::tr("NFUA Firewall"), &msg, "warning");
            return false;
        }
        self.busy_title = Some(title.clone());
        self.mark_all_dirty();
        let client = self.client.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = work(&client).map_err(|e| (e.kind, e.message));
            let _ = tx.send(WorkerMsg::ChangeDone {
                title,
                result: res,
                after_page,
                ok_notice,
                undo,
            });
            wake_main_loop();
        });
        true
    }

    fn active_parent_window(&self) -> Window {
        self.adv_win
            .as_ref()
            .or(self.cpl_win.as_ref())
            .map(|w| w.win.window)
            .unwrap_or(0)
    }

    fn show_alert(&mut self, title: &str, body: &str, icon: &str) {
        let parent = self.active_parent_window();
        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        ui_dialogs::show_message_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            &mut self.icons,
            title,
            body,
            icon,
            self.scale,
            &self.pal,
            &mut repaint,
        );
        self.mark_all_dirty();
    }

    fn confirm(&mut self, title: &str, heading: &str, body: &str, confirm_lbl: &str, danger: bool) -> bool {
        let parent = self.active_parent_window();
        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        let ok = dialogs::show_confirm_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            self.scale,
            self.pal.is_light,
            &ConfirmOpts {
                title,
                heading,
                body,
                confirm_label: confirm_lbl,
                cancel_label: i18n::tr("Cancel"),
                danger,
            },
            &mut repaint,
        );
        self.mark_all_dirty();
        ok
    }

    fn show_about(&mut self) {
        let parent = self.active_parent_window();
        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
                let about_bullet_0 = ui_draw::strip_legacy_applet_tags(i18n::tr(
                    "Control Panel overview (firewall.cpl) + Advanced Security console (wf.msc).",
                ));
                dialogs::show_about_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            self.scale,
            self.pal.is_light,
            &AboutInfo {
                app_name: i18n::tr("NFUA Firewall"),
                version: "1.0.0",
                summary: tr_tpl(
                    "Manage NFUA Firewall rules, profiles, and policies for this desktop.",
                    "Керуйте правилами, профілями та політиками Брандмауера NFUA для цієї системи.",
                ),
                bullets: &[
                    &about_bullet_0,
                    i18n::tr("Root D-Bus service io.github.nfuaos.Firewall1 with polkit authentication."),
                    i18n::tr("Strict read-only gate under automation / test-harness sessions."),
                ],
                shortcuts: &[
                    ("Enter", i18n::tr("Open Properties for selected rule")),
                    ("Delete", i18n::tr("Delete selected rule(s)")),
                    ("F5", i18n::tr("Refresh firewall state")),
                    ("Ctrl+C", i18n::tr("Copy selected rule(s)")),
                ],
                footer: "NFUA OS",
            },
            &mut repaint,
        );
        self.mark_all_dirty();
    }

    fn show_shortcuts(&mut self) {
        let parent = self.active_parent_window();
        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        let close_dlg_desc = tr_tpl("Close active dialog", "Закрити активне діалогове вікно");
        let adv_sec_hdr = ui_draw::strip_legacy_applet_tags(i18n::tr("Advanced Security (wf.msc)"));
        dialogs::show_shortcuts_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            self.scale,
            self.pal.is_light,
            i18n::tr("NFUA Firewall Keyboard Shortcuts"),
            &[
                (
                    i18n::tr("General"),
                    &[
                        ("F5", i18n::tr("Refresh firewall state")),
                        ("Alt+Left", i18n::tr("Back (Control Panel)")),
                        ("Esc", close_dlg_desc),
                    ],
                ),
                (
                    &adv_sec_hdr,
                    &[
                        ("Enter", i18n::tr("Open Properties for selected rule")),
                        ("Delete", i18n::tr("Delete selected rule(s)")),
                        ("Ctrl+C", i18n::tr("Copy selected rule(s) to clipboard")),
                        ("Up / Down", i18n::tr("Select rule row")),
                    ],
                ),
            ],
            &mut repaint,
        );
        self.mark_all_dirty();
    }

    fn confirm_disable_with_kill_switch(&mut self) -> Option<bool> {
        let ks_active = self.state.kill_switch.active;
        let (heading, msg) = if ks_active {
            (
                i18n::tr("VPN Kill Switch"),
                tr_tpl(
                    "Turning off NFUA Firewall will also turn off the VPN Kill Switch, allowing direct outbound traffic.",
                    "Вимкнення Брандмауера NFUA також вимкне блокування без VPN (Kill Switch), дозволивши прямий вихідний трафік.",
                ),
            )
        } else {
            (
                tr_tpl("Turn off NFUA Firewall?", "Вимкнути Брандмауер NFUA?"),
                tr_tpl(
                    "Turning off the firewall leaves incoming connections unfiltered on all network profiles.",
                    "Вимкнення брандмауера залишить вхідні з'єднання без фільтрації для всіх мережевих профілів.",
                ),
            )
        };
        if !self.confirm(
            i18n::tr("Turn off NFUA Firewall"),
            heading,
            msg,
            i18n::tr("Turn off NFUA Firewall"),
            true,
        ) {
            return None;
        }
        Some(ks_active)
    }

    fn run_turn_on_flow(
        &mut self,
        then_block: Vec<(String, bool)>,
        then_logging: Option<String>,
        back_to: Option<CplPage>,
    ) {
        let plan = turn_on_plan(&self.state, &self.settings.trusted_hosts, &self.net_info);
        let gate = self.effective_gate();
        let parent = self.active_parent_window();
        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        let chosen_rules = ui_dialogs::show_turn_on_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            &mut self.icons,
            &plan,
            gate.as_deref(),
            self.scale,
            &self.pal,
            &mut repaint,
        );
        self.mark_all_dirty();
        if let Some(rules) = chosen_rules {
            self.cpl_view.switch_pending = Some(true);
            self.dispatch_change(i18n::tr("Turn on NFUA Firewall"), back_to, None, move |c| {
                c.set_enabled(true, &rules)?;
                for (p, v) in then_block {
                    c.set_block_all(&p, v)?;
                }
                if let Some(lvl) = then_logging {
                    c.set_logging(&lvl)?;
                }
                Ok(None)
            });
        }
    }

fn pick_policy_file(save: bool, title: &str, default_name: &str, fallback: PathBuf) -> Option<PathBuf> {
    let dir = fallback
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| nfua_common_rs::paths::home_dir().to_string_lossy().to_string());
    let mode = if save { "--save" } else { "--open" };
    let json_filter = format!(
        "{} (*.json)|*.json",
        tr_tpl("Firewall policy", "Політика брандмауера")
    );
    let all_filter = format!("{}|*", i18n::tr("All files"));
    let mut cmd = Command::new("nfua-filedialog");
    cmd.args([
        mode,
        "--title",
        title,
        "--dir",
        &dir,
        "--filter",
        &json_filter,
        "--filter",
        &all_filter,
    ]);
    if save && !default_name.is_empty() {
        cmd.args(["--name", default_name]);
    }
    match cmd.stdin(Stdio::null()).stderr(Stdio::null()).output() {
        Ok(out) => {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Some(PathBuf::from(p));
                }
            }
            // User explicitly cancelled the native file dialog.
            None
        }
        Err(_) => {
            // Fall back to zenity if installed, else default ~/firewall-policy.json.
            let mut z = Command::new("zenity");
            z.arg("--file-selection").arg(format!("--title={title}"));
            if save {
                z.arg("--save").arg("--confirm-overwrite");
            }
            z.arg(format!("--filename={}", fallback.display()));
            match z.stdin(Stdio::null()).stderr(Stdio::null()).output() {
                Ok(out) => {
                    if out.status.success() {
                        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        if !p.is_empty() {
                            return Some(PathBuf::from(p));
                        }
                    }
                    None
                }
                Err(_) => Some(fallback),
            }
        }
    }
}

    fn run_add_app_dialog(&mut self, prefill: Option<AllowPortSpec>) {
        let _ = self.open_cpl(CplPage::Apps, self.cpl_win.is_some());
        let gate = self.effective_gate();
        let parent = self
            .cpl_win
            .as_ref()
            .map(|w| w.win.window)
            .unwrap_or_else(|| self.active_parent_window());
        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        let res = ui_dialogs::show_add_app_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            &mut self.icons,
            &self.state,
            prefill.as_ref(),
            gate.as_deref(),
            self.scale,
            &self.pal,
            &mut repaint,
        );
        self.mark_all_dirty();
        if let Some(fields) = res {
            let name = fields["name"].as_str().unwrap_or("app").to_string();
            let allow_lbl = i18n::tr("Allow");
            if let Some(app_key) = fields.get("app_key").and_then(Value::as_str) {
                let key = app_key.to_string();
                let want_priv = fields["private"].as_bool().unwrap_or(false);
                let want_pub = fields["public"].as_bool().unwrap_or(false);
                let cur = allowed_apps(&self.state)
                    .into_iter()
                    .find(|a| a.key == key);
                let pv = want_priv || cur.as_ref().map(|a| a.private).unwrap_or(false);
                let pb = want_pub || cur.as_ref().map(|a| a.public).unwrap_or(false);
                self.dispatch_change(format!("{allow_lbl} {name}"), None, None, move |c| {
                    c.set_allowed_app(&key, pv, pb)?;
                    Ok(None)
                });
            } else {
                self.dispatch_change(format!("{allow_lbl} {name}"), None, None, move |c| {
                    c.add_rule(&fields)?;
                    Ok(None)
                });
            }
        }
    }

    fn run_allow_port_dialog(&mut self, prefill: Option<AllowPortSpec>) {
        let _ = self.open_cpl(CplPage::Apps, self.cpl_win.is_some());
        let gate = self.effective_gate();
        let parent = self
            .cpl_win
            .as_ref()
            .map(|w| w.win.window)
            .unwrap_or_else(|| self.active_parent_window());
        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        let res = ui_dialogs::show_rule_editor_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            &mut self.icons,
            &self.state,
            None,
            "in",
            prefill.as_ref(),
            gate.as_deref(),
            self.scale,
            &self.pal,
            &mut repaint,
        );
        self.mark_all_dirty();
        if let Some(fields) = res {
            let name = fields["name"].as_str().unwrap_or("app").to_string();
            let allow_lbl = i18n::tr("Allow");
            if let Some(app_key) = fields.get("app_key").and_then(Value::as_str) {
                let key = app_key.to_string();
                let want_priv = fields["private"].as_bool().unwrap_or(false);
                let want_pub = fields["public"].as_bool().unwrap_or(false);
                let cur = allowed_apps(&self.state)
                    .into_iter()
                    .find(|a| a.key == key);
                let pv = want_priv || cur.as_ref().map(|a| a.private).unwrap_or(false);
                let pb = want_pub || cur.as_ref().map(|a| a.public).unwrap_or(false);
                self.dispatch_change(format!("{allow_lbl} {name}"), None, None, move |c| {
                    c.set_allowed_app(&key, pv, pb)?;
                    Ok(None)
                });
            } else {
                self.dispatch_change(format!("{allow_lbl} {name}"), None, None, move |c| {
                    c.add_rule(&fields)?;
                    Ok(None)
                });
            }
        }
    }

    fn handle_cpl_hit(&mut self, hit: CplHit) {
        if !matches!(hit, CplHit::AppsSearchBox) {
            self.cpl_view.apps_search_focused = false;
        }
        match hit {
            CplHit::Back => {
                self.cpl_view.go_back();
                if let Some(ref cw) = self.cpl_win {
                    window_geom::set_window_title(&self.conn, cw.win.window, self.cpl_view.page.title());
                }
            }
            CplHit::Refresh => self.spawn_refresh(),
            CplHit::Nav(href) | CplHit::QuickTile(href) => match href.as_str() {
                "adv_in" => {
                    self.adv_view.select_node(AdvNode::Inbound);
                    let _ = self.open_advanced();
                }
                "adv_out" => {
                    self.adv_view.select_node(AdvNode::Outbound);
                    let _ = self.open_advanced();
                }
                "adv_apps" => {
                    self.adv_view.select_node(AdvNode::AppAccess);
                    self.spawn_guard_refresh();
                    let _ = self.open_advanced();
                }
                other => {
                    let _ = self.open_page_str(other);
                }
            },
            CplHit::AddRule => {
                let gate = self.effective_gate();
                let parent = self
                    .cpl_win
                    .as_ref()
                    .map(|w| w.win.window)
                    .unwrap_or_else(|| self.active_parent_window());
                let conn = &self.conn;
                let cpl_ref = self.cpl_win.as_ref();
                let adv_ref = self.adv_win.as_ref();
                let mut repaint = || {
                    if let Some(cw) = cpl_ref {
                        let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
                    }
                    if let Some(aw) = adv_ref {
                        let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
                    }
                };
                let res = ui_dialogs::show_rule_editor_dialog(
                    &self.conn,
                    self.screen_num,
                    parent,
                    &mut self.text,
                    &mut self.icons,
                    &self.state,
                    None,
                    "in",
                    None,
                    gate.as_deref(),
                    self.scale,
                    &self.pal,
                    &mut repaint,
                );
                if let Some(fields) = res {
                    let name = fields["name"]
                        .as_str()
                        .unwrap_or_else(|| i18n::tr("Rule"))
                        .to_string();
                    let new_prefix = i18n::tr("New Rule...").trim_end_matches("...");
                    self.dispatch_change(format!("{new_prefix} \u{201c}{name}\u{201d}"), None, None, move |c| {
                        c.add_rule(&fields)?;
                        Ok(None)
                    });
                }
            }
            CplHit::OpenFwProps => {
                self.handle_adv_action("fw_properties", None);
            }
            CplHit::AppsSearchBox => {
                self.cpl_view.apps_search_focused = true;
            }
            CplHit::AppsSearchClear => {
                self.cpl_view.apps_search.clear();
                self.cpl_view.apps_scroll_y = 0;
            }
            CplHit::AppsFilterChip(f) => {
                self.cpl_view.apps_filter = f;
                self.cpl_view.apps_scroll_y = 0;
            }
            CplHit::Launch(cmd) => {
                if !in_harness() {
                    spawn_reaped(&cmd);
                }
            }
            CplHit::ToggleSwitch => {
                if self.effective_gate().is_some() || self.busy_title.is_some() {
                    return;
                }
                if self.state.enabled {
                    let Some(_ks_active) = self.confirm_disable_with_kill_switch() else {
                        return;
                    };
                    self.cpl_view.switch_pending = Some(false);
                    self.dispatch_change(i18n::tr("Turn off NFUA Firewall"), None, None, move |c| {
                        // Firewall1.SetEnabled(false) atomically clears Kill Switch rules and state.
                        c.set_enabled(false, &[])?;
                        Ok(None)
                    });
                } else if self
                    .state
                    .rules
                    .as_ref()
                    .map(|r| !r.is_empty())
                    .unwrap_or(false)
                {
                    self.cpl_view.switch_pending = Some(true);
                    self.dispatch_change(i18n::tr("Turn on NFUA Firewall"), None, None, |c| {
                        c.set_enabled(true, &[])?;
                        Ok(None)
                    });
                } else {
                    self.run_turn_on_flow(Vec::new(), None, None);
                }
            }
            CplHit::KillSwitchOff => {
                if self.effective_gate().is_some() || self.busy_title.is_some() {
                    return;
                }
                let msg = tr_tpl(
                    "Turning off the VPN Kill Switch allows direct outbound traffic whenever the VPN disconnects.",
                    "Вимкнення блокування без VPN (Kill Switch) дозволить прямий вихідний трафік у разі розриву VPN-з'єднання.",
                );
                if !self.confirm(
                    i18n::tr("Turn off Kill Switch"),
                    i18n::tr("VPN Kill Switch"),
                    msg,
                    i18n::tr("Turn off Kill Switch"),
                    true,
                ) {
                    return;
                }
                self.dispatch_change(i18n::tr("Turn off Kill Switch"), None, None, |c| {
                    c.set_vpn_kill_switch(false)?;
                    Ok(None)
                });
            }
            CplHit::NetLink(iface) => {
                let cur_cat = self
                    .state
                    .categories
                    .get(&iface)
                    .cloned()
                    .unwrap_or_else(|| "public".into());
                let gate = self.effective_gate();
                let parent = self.active_parent_window();
                let conn = &self.conn;
                let cpl_ref = self.cpl_win.as_ref();
                let adv_ref = self.adv_win.as_ref();
                let mut repaint = || {
                    if let Some(cw) = cpl_ref {
                        let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
                    }
                    if let Some(aw) = adv_ref {
                        let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
                    }
                };
                let picked = ui_dialogs::show_network_category_dialog(
                    &self.conn,
                    self.screen_num,
                    parent,
                    &mut self.text,
                    &mut self.icons,
                    &iface,
                    &cur_cat,
                    gate.as_deref(),
                    self.scale,
                    &self.pal,
                    &mut repaint,
                );
                if let Some(cat) = picked {
                    if cat != cur_cat {
                        let ifc = iface.clone();
                        let chg_title = tr_tpl(
                            "Network profile of {0}",
                            "Профіль мережі {0}",
                        )
                        .replace("{0}", &iface);
                        self.dispatch_change(
                            chg_title,
                            None,
                            None,
                            move |c| {
                                c.set_network_category(&ifc, &cat)?;
                                Ok(None)
                            },
                        );
                    }
                }
            }
            CplHit::NetExpand(prof) => {
                let has_active = self.state.networks.iter().any(|n| {
                    let cat = self
                        .state
                        .categories
                        .get(&n.name)
                        .map(String::as_str)
                        .unwrap_or(n.category.as_str());
                    cat == prof && n.state == "up"
                });
                let was = self.cpl_view.is_net_expanded(&prof, &self.state, has_active);
                self.cpl_view.toggle_net_expand(&prof, was);
            }
            CplHit::ChangeSettings => {
                if self.effective_gate().is_none() {
                    self.cpl_view.editing = true;
                }
            }
            CplHit::RisksLink => {
                let body = tr_tpl(
                    "An allowed app's ports accept connections from other computers. Allow only apps you know, and on Private networks only when you can. The firewall allows ports, not programs: any program that listens on an allowed port is reachable.",
                    "Порти дозволеної програми приймають підключення з інших комп’ютерів. Дозволяйте лише відомі вам програми й у приватних мережах, коли це можливо. Брандмауер відкриває порти, а не окремі програми: будь-яка програма, що слухає дозволений порт, буде доступною.",
                );
                self.show_alert(i18n::tr("Allowing apps"), body, "info");
            }
            CplHit::AppRow(key) => {
                self.cpl_view.selected_app_key = Some(key);
            }
            CplHit::AppCheck(key, is_priv) => {
                if !self.cpl_view.editing {
                    return;
                }
                let apps = allowed_apps(&self.state);
                if let Some(a) = apps.iter().find(|r| r.key == key) {
                    let (pv, pb) = self
                        .cpl_view
                        .edits
                        .get(&key)
                        .copied()
                        .unwrap_or((a.private, a.public));
                    let next = if is_priv { (!pv, pb) } else { (pv, !pb) };
                    self.cpl_view.edits.insert(key, next);
                }
            }
            CplHit::AppDetails => {
                if let Some(ref key) = self.cpl_view.selected_app_key.clone() {
                    if let Some(a) = allowed_apps(&self.state).into_iter().find(|r| &r.key == key) {
                        let parent = self.active_parent_window();
                        let conn = &self.conn;
                        let cpl_ref = self.cpl_win.as_ref();
                        let adv_ref = self.adv_win.as_ref();
                        let mut repaint = || {
                            if let Some(cw) = cpl_ref {
                                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
                            }
                            if let Some(aw) = adv_ref {
                                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
                            }
                        };
                        ui_dialogs::show_app_details_dialog(
                            &self.conn,
                            self.screen_num,
                            parent,
                            &mut self.text,
                            &mut self.icons,
                            &a,
                            self.scale,
                            &self.pal,
                            &mut repaint,
                        );
                    }
                }
            }
            CplHit::AppRemove => {
                if let Some(ref key) = self.cpl_view.selected_app_key.clone() {
                    if let Some(a) = allowed_apps(&self.state).into_iter().find(|r| &r.key == key) {
                        if a.rules.is_empty() {
                            return;
                        }
                        let app_disp = i18n::tr_dyn(&a.name);
                        let msg = tr_tpl(
                            "Are you sure you want to remove the rules for \u{201c}{0}\u{201d}?",
                            "Ви справді хочете вилучити правила для «{0}»?",
                        )
                        .replace("{0}", &app_disp);
                        if self.confirm(
                            i18n::tr("Remove an app"),
                            i18n::tr("Remove allowed app?"),
                            &msg,
                            i18n::tr("Remove"),
                            true,
                        ) {
                            let ids = a.rules;
                            self.dispatch_change(format!("{} {app_disp}", i18n::tr("Remove")), None, None, move |c| {
                                c.delete_rules(&ids)?;
                                Ok(None)
                            });
                        }
                    }
                }
            }
            CplHit::AllowAnother => {
                self.run_add_app_dialog(None);
            }
            CplHit::AppsOk => {
                let todo = self.cpl_view.changed_apps(&self.state);
                if todo.is_empty() {
                    let _ = self.open_cpl(CplPage::Status, false);
                    return;
                }
                let names: Vec<String> = todo.iter().map(|t| t.3.clone()).collect();
                self.dispatch_change(
                    format!("{} ({})", i18n::tr("Allowed apps"), names.join(", ")),
                    Some(CplPage::Status),
                    None,
                    move |c| {
                        for (k, pv, pb, _) in todo {
                            c.set_allowed_app(&k, pv, pb)?;
                        }
                        Ok(None)
                    },
                );
            }
            CplHit::AppsCancel | CplHit::OnOffCancel | CplHit::RestoreCancel => {
                let _ = self.open_cpl(CplPage::Status, false);
            }
            CplHit::OnOffRadio(on) => {
                if let Some(ref mut d) = self.cpl_view.onoff_draft {
                    d.on = on;
                }
            }
            CplHit::OnOffBlock(prof) => {
                if let Some(ref mut d) = self.cpl_view.onoff_draft {
                    if prof == "private" {
                        d.block_private = !d.block_private;
                    } else {
                        d.block_public = !d.block_public;
                    }
                }
            }
            CplHit::OnOffNotify(prof) => {
                if let Some(ref mut d) = self.cpl_view.onoff_draft {
                    if prof == "private" {
                        d.notify_private = !d.notify_private;
                    } else {
                        d.notify_public = !d.notify_public;
                    }
                }
            }
            CplHit::OnOffOk => {
                let Some(d) = self.cpl_view.onoff_draft.clone() else {
                    return;
                };
                if d.notify_private != self.settings.notify_private
                    || d.notify_public != self.settings.notify_public
                {
                    self.settings.notify_private = d.notify_private;
                    self.settings.notify_public = d.notify_public;
                    self.settings.save();
                }
                let mut steps = Vec::new();
                if d.on && d.block_private != self.state.block_all.private {
                    steps.push(("private".to_string(), d.block_private));
                }
                if d.on && d.block_public != self.state.block_all.public {
                    steps.push(("public".to_string(), d.block_public));
                }
                if d.on && !self.state.enabled {
                    self.run_turn_on_flow(steps, None, Some(CplPage::Status));
                } else if !d.on && self.state.enabled {
                    let Some(_ks_active) = self.confirm_disable_with_kill_switch() else {
                        return;
                    };
                    self.cpl_view.switch_pending = Some(false);
                    self.dispatch_change(
                        i18n::tr("Turn off NFUA Firewall"),
                        Some(CplPage::Status),
                        None,
                        move |c| {
                            // Firewall1.SetEnabled(false) atomically clears Kill Switch rules and state.
                            c.set_enabled(false, &[])?;
                            Ok(None)
                        },
                    );
                } else if !steps.is_empty() {
                    self.dispatch_change(
                        i18n::tr("Block all incoming connections, including allowed apps"),
                        Some(CplPage::Status),
                        None,
                        move |c| {
                            for (p, v) in steps {
                                c.set_block_all(&p, v)?;
                            }
                            Ok(None)
                        },
                    );
                } else {
                    let _ = self.open_cpl(CplPage::Status, false);
                }
            }
            CplHit::RestoreDefaults => {
                if self.confirm_disable_with_kill_switch().is_none() {
                    return;
                }
                if self.confirm(
                    i18n::tr("Restore Defaults Confirmation"),
                    i18n::tr("Restore default settings?"),
                    tr_tpl(
                        "Are you sure you want to restore your NFUA Firewall default settings? Every rule will be removed and the firewall will be turned off.",
                        "Справді відновити типові параметри Брандмауера NFUA? Усі правила буде видалено, а брандмауер — вимкнено.",
                    ),
                    i18n::tr("Restore defaults"),
                    true,
                ) {
                    self.dispatch_change(
                        i18n::tr("Restore defaults"),
                        Some(CplPage::Status),
                        Some(i18n::tr("Default settings restored.").into()),
                        |c| Ok(Some(c.restore_defaults()?)),
                    );
                }
            }
            CplHit::ListenColDivider(_) => {}
        }
        self.mark_all_dirty();
    }

    fn handle_adv_action(&mut self, key: &str, anchor: Option<(i32, i32)>) {
        match key {
            "exit" => {
                if let Some(aw) = self.adv_win.take() {
                    aw.save_and_destroy(&self.conn, self.geom_store.as_ref(), "advanced", self.scale);
                }
                if self.cpl_win.is_none() {
                    self.quit = true;
                }
            }
            "refresh" => self.spawn_refresh(),
            k if k.starts_with("ag_") => self.handle_guard_action(k),
            "tree" => {
                self.adv_view.show_tree = !self.adv_view.show_tree;
            }
            "pane" => {
                self.adv_view.show_actions = !self.adv_view.show_actions;
                self.settings.actions_pane = self.adv_view.show_actions;
                self.settings.save();
            }
            "theme_follow" => {
                self.theme_override = None;
                self.settings.theme = "follow".into();
                self.settings.save();
                self.refresh_palette();
            }
            "theme_dark" => {
                self.theme_override = None;
                self.settings.theme = "dark".into();
                self.settings.save();
                self.refresh_palette();
            }
            "theme_light" => {
                self.theme_override = None;
                self.settings.theme = "light".into();
                self.settings.save();
                self.refresh_palette();
            }
            "help" | "about" => self.show_about(),
            "shortcuts" => self.show_shortcuts(),
            "new" => {
                let dir = if self.adv_view.node == AdvNode::Outbound {
                    "out"
                } else {
                    "in"
                };
                let gate = self.effective_gate();
                let parent = self.active_parent_window();
                let conn = &self.conn;
                let cpl_ref = self.cpl_win.as_ref();
                let adv_ref = self.adv_win.as_ref();
                let mut repaint = || {
                    if let Some(cw) = cpl_ref {
                        let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
                    }
                    if let Some(aw) = adv_ref {
                        let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
                    }
                };
                let res = ui_dialogs::show_rule_editor_dialog(
                    &self.conn,
                    self.screen_num,
                    parent,
                    &mut self.text,
                    &mut self.icons,
                    &self.state,
                    None,
                    dir,
                    None,
                    gate.as_deref(),
                    self.scale,
                    &self.pal,
                    &mut repaint,
                );
                if let Some(fields) = res {
                    let name = fields["name"]
                        .as_str()
                        .unwrap_or_else(|| i18n::tr("Rule"))
                        .to_string();
                    let new_prefix = i18n::tr("New Rule...").trim_end_matches("...");
                    self.dispatch_change(format!("{new_prefix} \u{201c}{name}\u{201d}"), None, None, move |c| {
                        c.add_rule(&fields)?;
                        Ok(None)
                    });
                }
            }
            "enable" | "disable" => {
                let on = key == "enable";
                let sel: Vec<(String, String)> = self
                    .adv_view
                    .selected_rows()
                    .into_iter()
                    .filter(|r| !r.readonly)
                    .map(|r| (r.id.clone(), r.name.clone()))
                    .collect();
                if sel.is_empty() {
                    return;
                }
                let verb = if on { i18n::tr("Enable") } else { i18n::tr("Disable") };
                let title = if sel.len() == 1 {
                    format!("{verb} {}", sel[0].1)
                } else {
                    tr_tpl("{0} {1} rules", "{0} ({1})")
                        .replace("{0}", verb)
                        .replace("{1}", &sel.len().to_string())
                };
                let ids: Vec<String> = sel.into_iter().map(|(id, _)| id).collect();
                self.dispatch_change(title, None, None, move |c| {
                    c.set_rules_enabled(&ids, on)?;
                    Ok(None)
                });
            }
            "delete" => {
                let sel: Vec<(String, String)> = self
                    .adv_view
                    .selected_rows()
                    .into_iter()
                    .filter(|r| !r.readonly)
                    .map(|r| (r.id.clone(), r.name.clone()))
                    .collect();
                if sel.is_empty() {
                    return;
                }
                let (head, desc) = if sel.len() == 1 {
                    let d = tr_tpl(
                        "Are you sure you want to delete the rule \u{201c}{0}\u{201d}?",
                        "Ви справді хочете видалити правило «{0}»?",
                    )
                    .replace("{0}", &sel[0].1);
                    (i18n::tr("Delete selected rule?"), d)
                } else {
                    let d = tr_tpl(
                        "Are you sure you want to delete these {0} rules?",
                        "Ви справді хочете видалити вибрані правила ({0})?",
                    )
                    .replace("{0}", &sel.len().to_string());
                    (i18n::tr("Delete selected rule(s)?"), d)
                };
                if self.confirm(i18n::tr("Delete Rule"), head, &desc, i18n::tr("Delete"), true) {
                    let del_lbl = i18n::tr("Delete");
                    let title = if sel.len() == 1 {
                        format!("{del_lbl} {}", sel[0].1)
                    } else {
                        tr_tpl("{0} {1} rules", "{0} ({1})")
                            .replace("{0}", del_lbl)
                            .replace("{1}", &sel.len().to_string())
                    };
                    let ids: Vec<String> = sel.into_iter().map(|(id, _)| id).collect();
                    self.dispatch_change(title, None, None, move |c| {
                        c.delete_rules(&ids)?;
                        Ok(None)
                    });
                }
            }
            "properties" => {
                if self.adv_view.node == AdvNode::Root {
                    self.handle_adv_action("fw_properties", None);
                    return;
                }
                let sel = self.adv_view.selected_rows();
                if sel.len() != 1 {
                    return;
                }
                let rid = sel[0].id.clone();
                let rule_obj: Option<FwRule> = self
                    .state
                    .rules
                    .as_deref()
                    .and_then(|rs| rs.iter().find(|r| r.id == rid).cloned())
                    .or_else(|| {
                        self.state.builtin.iter().find(|b| format!("builtin:{}", b.name) == rid).map(|b| FwRule {
                            id: rid.clone(),
                            name: b.name.clone(),
                            group: core_networking_label().into(),
                            description: tr_tpl(
                                "Always allowed by {0}:\n{1}",
                                "Завжди дозволено в {0}:\n{1}",
                            )
                            .replace("{0}", &b.file)
                            .replace("{1}", &b.raw),
                            direction: "in".into(),
                            action: "allow".into(),
                            protocol: b.protocol.clone(),
                            local_ports: b.local_ports.clone(),
                            remote_ports: b.remote_ports.clone(),
                            local_addresses: Vec::new(),
                            remote_addresses: Vec::new(),
                            profiles: vec!["private".into(), "public".into()],
                            app: String::new(),
                            program: i18n::tr("System").into(),
                            interface: String::new(),
                            origin: "builtin".into(),
                            enabled: true,
                            status: "active".into(),
                            route: false,
                        })
                    });
                if let Some(r) = rule_obj {
                    let gate = self.effective_gate();
                    let parent = self.active_parent_window();
                    let conn = &self.conn;
                    let cpl_ref = self.cpl_win.as_ref();
                    let adv_ref = self.adv_win.as_ref();
                    let mut repaint = || {
                        if let Some(cw) = cpl_ref {
                            let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
                        }
                        if let Some(aw) = adv_ref {
                            let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
                        }
                    };
                    let edited = ui_dialogs::show_rule_editor_dialog(
                        &self.conn,
                        self.screen_num,
                        parent,
                        &mut self.text,
                        &mut self.icons,
                        &self.state,
                        Some(&r),
                        &r.direction,
                        None,
                        gate.as_deref(),
                        self.scale,
                        &self.pal,
                        &mut repaint,
                    );
                    if self.adv_win.is_some() {
                        if let Some(fields) = edited {
                            let name = fields["name"].as_str().unwrap_or(&r.name).to_string();
                            let chg = tr_tpl("Change \u{201c}{0}\u{201d}", "Змінити «{0}»")
                                .replace("{0}", &name);
                            self.dispatch_change(chg, None, None, move |c| {
                                c.update_rule(&rid, &fields)?;
                                Ok(None)
                            });
                        }
                    } else if let Some(fields) = edited {
                        let name = fields["name"].as_str().unwrap_or(&r.name).to_string();
                        let chg = tr_tpl("Change \u{201c}{0}\u{201d}", "Змінити «{0}»")
                            .replace("{0}", &name);
                        self.dispatch_change(chg, None, None, move |c| {
                            c.update_rule(&rid, &fields)?;
                            Ok(None)
                        });
                    }
                }
            }
            "fw_properties" => {
                let gate = self.effective_gate();
                let parent = self.active_parent_window();
                let conn = &self.conn;
                let cpl_ref = self.cpl_win.as_ref();
                let adv_ref = self.adv_win.as_ref();
                let mut repaint = || {
                    if let Some(cw) = cpl_ref {
                        let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
                    }
                    if let Some(aw) = adv_ref {
                        let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
                    }
                };
                let res = ui_dialogs::show_fw_properties_dialog(
                    &self.conn,
                    self.screen_num,
                    parent,
                    &mut self.text,
                    &mut self.icons,
                    &self.state,
                    gate.as_deref(),
                    self.scale,
                    &self.pal,
                    &mut repaint,
                );
                if let Some(want) = res {
                    let mut block = Vec::new();
                    if want.block_private != self.state.block_all.private {
                        block.push(("private".to_string(), want.block_private));
                    }
                    if want.block_public != self.state.block_all.public {
                        block.push(("public".to_string(), want.block_public));
                    }
                    let log = if want.logging != self.state.logging {
                        Some(want.logging)
                    } else {
                        None
                    };
                    if want.enabled && !self.state.enabled {
                        self.run_turn_on_flow(block, log, None);
                    } else if !want.enabled && self.state.enabled {
                        let Some(_ks_active) = self.confirm_disable_with_kill_switch() else {
                            return;
                        };
                        self.cpl_view.switch_pending = Some(false);
                        self.dispatch_change(i18n::tr("Turn off NFUA Firewall"), None, None, move |c| {
                            // Firewall1.SetEnabled(false) atomically clears Kill Switch rules and state.
                            c.set_enabled(false, &[])?;
                            if let Some(l) = log {
                                c.set_logging(&l)?;
                            }
                            Ok(None)
                        });
                    } else if !block.is_empty() || log.is_some() {
                        self.dispatch_change(i18n::tr("Firewall Properties"), None, None, move |c| {
                            for (p, v) in block {
                                c.set_block_all(&p, v)?;
                            }
                            if let Some(l) = log {
                                c.set_logging(&l)?;
                            }
                            Ok(None)
                        });
                    }
                }
            }
            "ruleset" => {
                let content = match self.client.get_ruleset() {
                    Ok(txt) => txt,
                    Err(e) => tr_tpl(
                        "Could not read the ruleset: {0}",
                        "Не вдалося прочитати набір правил: {0}",
                    )
                    .replace("{0}", &e.message),
                };
                let parent = self.active_parent_window();
                let conn = &self.conn;
                let cpl_ref = self.cpl_win.as_ref();
                let adv_ref = self.adv_win.as_ref();
                let mut repaint = || {
                    if let Some(cw) = cpl_ref {
                        let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
                    }
                    if let Some(aw) = adv_ref {
                        let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
                    }
                };
                ui_dialogs::show_text_view_dialog(
                    &self.conn,
                    self.screen_num,
                    parent,
                    &mut self.text,
                    &mut self.icons,
                    &mut self.clipboard,
                    i18n::tr("Current ruleset"),
                    &content,
                    self.scale,
                    &self.pal,
                    &mut repaint,
                );
            }
            "export_list" => {
                let cols: Vec<&str> = COLUMNS.iter().map(|c| i18n::tr(c.1)).collect();
                let rows: Vec<Vec<String>> = self
                    .adv_view
                    .visible_row_cache
                    .iter()
                    .map(|r| {
                        vec![
                            r.name.clone(),
                            r.group.clone(),
                            r.profile.clone(),
                            r.enabled.clone(),
                            r.action.clone(),
                            r.program.clone(),
                            r.local_address.clone(),
                            r.remote_address.clone(),
                            r.protocol.clone(),
                            r.local_port.clone(),
                            r.remote_port.clone(),
                            r.interface.clone(),
                        ]
                    })
                    .collect();
                let txt = export_rows_text(&cols, &rows, false);
                let out_path = nfua_common_rs::paths::home_dir().join(format!(
                    "{}.txt",
                    match self.adv_view.node {
                        AdvNode::Inbound => "Inbound Rules",
                        AdvNode::Outbound => "Outbound Rules",
                        _ => "Firewall",
                    }
                ));
                match fs::write(&out_path, txt) {
                    Ok(()) => {
                        let msg = tr_tpl(
                            "Exported {0} rules to {1}.",
                            "Експортовано {0} правил до {1}.",
                        )
                        .replace("{0}", &rows.len().to_string())
                        .replace("{1}", &out_path.display().to_string());
                        self.show_alert(i18n::tr("Export List"), &msg, "info");
                    }
                    Err(e) => {
                        let msg = tr_tpl(
                            "Could not write file: {0}",
                            "Не вдалося записати файл: {0}",
                        )
                        .replace("{0}", &e.to_string());
                        self.show_alert(i18n::tr("Export List"), &msg, "error");
                    }
                }
            }
            "export_policy" => match self.client.export_policy() {
                Ok(txt) => {
                    let fallback = nfua_common_rs::paths::home_dir().join("firewall-policy.json");
                    let Some(out_path) = Self::pick_policy_file(
                        true,
                        i18n::tr("Export Firewall Policy"),
                        "firewall-policy.json",
                        fallback,
                    ) else {
                        return;
                    };
                    match fs::write(&out_path, txt) {
                        Ok(()) => {
                            let msg = tr_tpl(
                                "Policy successfully exported to {0}.",
                                "Політику успішно експортовано до {0}.",
                            )
                            .replace("{0}", &out_path.display().to_string());
                            self.show_alert(i18n::tr("Export Policy"), &msg, "info");
                        }
                        Err(e) => {
                            let msg = tr_tpl("Write failed: {0}", "Помилка запису: {0}")
                                .replace("{0}", &e.to_string());
                            self.show_alert(i18n::tr("Export Policy"), &msg, "error");
                        }
                    }
                }
                Err(e) => {
                    let msg = tr_tpl(
                        "Could not export: {0}",
                        "Не вдалося експортувати: {0}",
                    )
                    .replace("{0}", &e.message);
                    self.show_alert(i18n::tr("Export Policy"), &msg, "error");
                }
            },
            "import_policy" => {
                let fallback = nfua_common_rs::paths::home_dir().join("firewall-policy.json");
                let Some(path) = Self::pick_policy_file(
                    false,
                    i18n::tr("Import Firewall Policy"),
                    "firewall-policy.json",
                    fallback,
                ) else {
                    return;
                };
                match model::read_text_capped(&path, model::POLICY_MAX_BYTES) {
                    Ok(txt) => match serde_json::from_str::<Value>(&txt) {
                        Ok(pol) => {
                            let n = pol["rules"].as_array().map(|a| a.len()).unwrap_or(0);
                            let msg = tr_tpl(
                                "Importing {0} will overwrite all current firewall rules ({1} rules; current rules are exported first). Continue?",
                                "Імпорт {0} перезапише всі поточні правила брандмауера ({1} правил; поточні правила спочатку експортуються). Продовжити?",
                            )
                            .replace("{0}", &path.display().to_string())
                            .replace("{1}", &n.to_string());
                            if self.confirm_disable_with_kill_switch().is_none() {
                                return;
                            }
                            if self.confirm(
                                i18n::tr(ADV_TITLE),
                                i18n::tr("Import Firewall Policy?"),
                                &msg,
                                i18n::tr("Import"),
                                true,
                            ) {
                                self.dispatch_change(i18n::tr("Import Policy"), None, None, move |c| {
                                    Ok(Some(c.import_policy(&txt)?))
                                });
                            }
                        }
                        Err(e) => {
                            let msg = tr_tpl(
                                "Not a valid policy file: {0}",
                                "Некоректний файл політики: {0}",
                            )
                            .replace("{0}", &e.to_string());
                            self.show_alert(i18n::tr("Import Policy"), &msg, "error");
                        }
                    },
                    Err(e) => {
                        let msg = tr_tpl(
                            "Could not read {0}: {1}",
                            "Не вдалося прочитати {0}: {1}",
                        )
                        .replace("{0}", &path.display().to_string())
                        .replace("{1}", &e.to_string());
                        self.show_alert(i18n::tr("Import Policy"), &msg, "error");
                    }
                }
            }
            "restore" => {
                if self.confirm_disable_with_kill_switch().is_none() {
                    return;
                }
                if self.confirm(
                    i18n::tr(ADV_TITLE),
                    i18n::tr("Restore Default Policy?"),
                    tr_tpl(
                        "Restoring the default policy will remove every firewall rule and turn the firewall off. An export of the rules is saved first. Are you sure?",
                        "Відновлення типової політики видалить усі правила брандмауера та вимкне його. Спершу буде збережено експорт правил. Продовжити?",
                    ),
                    i18n::tr("Restore"),
                    true,
                ) {
                    self.dispatch_change(i18n::tr("Restore Default Policy"), None, None, |c| {
                        Ok(Some(c.restore_defaults()?))
                    });
                }
            }
            "filter_profile" | "filter_state" | "filter_group" => {
                self.open_filter_menu(&key[7..], anchor);
            }
            _ => {}
        }
        self.mark_all_dirty();
    }

    fn open_filter_menu(&mut self, which: &str, anchor: Option<(i32, i32)>) {
        let Some(ref aw) = self.adv_win else { return };
        let (ax, ay) = anchor.unwrap_or((aw.width as i32 - px(200, self.scale), px(120, self.scale)));
        let (rx, ry) = window_to_root(&self.conn, aw.win.root, aw.win.window, ax, ay);
        let mut items: Vec<MenuItem> = Vec::new();
        match which {
            "profile" => {
                let p = self.settings.filters.profile.as_str();
                let priv_lbl = if p == "private" {
                    i18n::tr("✓ Filter by Private Profile").to_string()
                } else {
                    i18n::tr("Filter by Private Profile").to_string()
                };
                let pub_base = tr_tpl("Filter by Public Profile", "Фільтр: публічний профіль");
                let pub_lbl = if p == "public" {
                    format!("\u{2713} {pub_base}")
                } else {
                    pub_base.to_string()
                };
                items.push(MenuItem::action("private", priv_lbl));
                items.push(MenuItem::action("public", pub_lbl));
            }
            "state" => {
                let s = self.settings.filters.state.as_str();
                items.push(MenuItem::action(
                    "enabled",
                    if s == "enabled" {
                        i18n::tr("✓ Filter by Enabled")
                    } else {
                        i18n::tr("Filter by Enabled")
                    },
                ));
                items.push(MenuItem::action(
                    "disabled",
                    if s == "disabled" {
                        i18n::tr("✓ Filter by Disabled")
                    } else {
                        i18n::tr("Filter by Disabled")
                    },
                ));
            }
            _ => {
                let dir = if self.adv_view.node == AdvNode::Outbound { "out" } else { "in" };
                let groups = group_list(&rows_for_direction(&self.state, dir));
                let cur = self.settings.filters.group.as_str();
                let grp_prefix = i18n::tr("Filter by Group");
                for g in groups {
                    let g_disp = i18n::tr_dyn(&g);
                    let lbl = if cur == g {
                        if i18n::current_locale() == "en" {
                            format!("\u{2713} Filter by {g_disp}")
                        } else {
                            format!("\u{2713} {grp_prefix}: {g_disp}")
                        }
                    } else if i18n::current_locale() == "en" {
                        format!("Filter by {g_disp}")
                    } else {
                        format!("{grp_prefix}: {g_disp}")
                    };
                    items.push(MenuItem::action(format!("grp:{g}"), lbl));
                }
            }
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("clear", i18n::tr("Clear All Filters")));

        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        let picked = show_context_menu_with_expose(
            &self.conn,
            self.screen_num,
            &mut self.text,
            self.icons.icon_loader_mut(),
            &items,
            rx,
            ry,
            self.scale,
            None,
            Some(self.pal.is_light),
            Some(&mut repaint),
        );
        if let Some(id) = picked {
            if id == "clear" {
                self.settings.filters = Default::default();
            } else if which == "profile" {
                self.settings.filters.profile = id;
            } else if which == "state" {
                self.settings.filters.state = id;
            } else if let Some(g) = id.strip_prefix("grp:") {
                self.settings.filters.group = g.to_string();
            }
            self.settings.save();
            self.mark_all_dirty();
        }
    }

    fn open_adv_menubar(&mut self, mut idx: usize) {
        loop {
            let Some(ref aw) = self.adv_win else { return };
            let Some(&(mx, my, _mw, mh)) = self.adv_view.menubar_rects.get(idx) else {
                return;
            };
            let (rx, ry) = window_to_root(&self.conn, aw.win.root, aw.win.window, mx, my + mh);
            let root_rects: Vec<(i32, i32, i32, i32)> = self
                .adv_view
                .menubar_rects
                .iter()
                .map(|&(x, y, w, h)| {
                    let (gx, gy) = window_to_root(&self.conn, aw.win.root, aw.win.window, x, y);
                    (gx, gy, w, h)
                })
                .collect();

            let gate_none = self.effective_gate().is_none();
            let rules_ok = self.state.rules.is_some();
            let sel = self.adv_view.selected_rows();
            let editable = sel.iter().any(|r| !r.readonly);
            let items: Vec<MenuItem> = match idx {
                0 => vec![MenuItem::action("exit", i18n::tr("Exit")).with_shortcut("Alt+F4")],
                1 => {
                    let mut v = Vec::new();
                    if matches!(self.adv_view.node, AdvNode::Inbound | AdvNode::Outbound) {
                        v.push(MenuItem::action("new", i18n::tr("New Rule...")).with_enabled(gate_none && rules_ok));
                        v.push(MenuItem::Separator);
                        v.push(MenuItem::action("enable", i18n::tr("Enable Rule")).with_enabled(editable && gate_none));
                        v.push(MenuItem::action("disable", i18n::tr("Disable Rule")).with_enabled(editable && gate_none));
                        v.push(MenuItem::action("delete", i18n::tr("Delete")).with_shortcut("Del").with_enabled(editable && gate_none));
                        v.push(MenuItem::Separator);
                    }
                    if self.adv_view.node == AdvNode::Root {
                        v.push(MenuItem::action("import_policy", i18n::tr("Import Policy...")).with_enabled(gate_none));
                        v.push(MenuItem::action("export_policy", i18n::tr("Export Policy...")).with_enabled(rules_ok));
                        v.push(MenuItem::action("restore", i18n::tr("Restore Default Policy")).with_enabled(gate_none));
                        v.push(MenuItem::Separator);
                    }
                    v.push(MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"));
                    v.push(MenuItem::action("export_list", i18n::tr("Export List...")));
                    v.push(MenuItem::Separator);
                    v.push(
                        MenuItem::action("properties", i18n::tr("Properties"))
                            .with_shortcut("Enter")
                            .with_enabled(self.adv_view.node == AdvNode::Root || sel.len() == 1),
                    );
                    v.push(MenuItem::action("help", i18n::tr("Help")));
                    v
                }
                2 => {
                    let cur = self.settings.theme.as_str();
                    let theme_sub = vec![
                        MenuItem::action(
                            "theme_follow",
                            if cur == "follow" {
                                format!("\u{2713} {}", i18n::tr("Follow the Shell"))
                            } else {
                                i18n::tr("Follow the Shell").into()
                            },
                        ),
                        MenuItem::action(
                            "theme_dark",
                            if cur == "dark" {
                                format!("\u{2713} {}", i18n::tr("Dark"))
                            } else {
                                i18n::tr("Dark").into()
                            },
                        ),
                        MenuItem::action(
                            "theme_light",
                            if cur == "light" {
                                format!("\u{2713} {}", i18n::tr("Light"))
                            } else {
                                i18n::tr("Light").into()
                            },
                        ),
                    ];
                    vec![
                        MenuItem::action(
                            "pane",
                            if self.adv_view.show_actions {
                                format!("\u{2713} {}", i18n::tr("Action Pane"))
                            } else {
                                i18n::tr("Action Pane").into()
                            },
                        ),
                        MenuItem::action(
                            "tree",
                            if self.adv_view.show_tree {
                                format!("\u{2713} {}", i18n::tr("Show/Hide Console Tree"))
                            } else {
                                i18n::tr("Show/Hide Console Tree").into()
                            },
                        ),
                        MenuItem::submenu(i18n::tr("Theme"), theme_sub),
                        MenuItem::Separator,
                        MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
                    ]
                }
                _ => vec![
                    MenuItem::action("shortcuts", i18n::tr("Keyboard Shortcuts")),
                    MenuItem::Separator,
                    MenuItem::action("about", i18n::tr("About NFUA Firewall")),
                ],
            };

            let conn = &self.conn;
            let cpl_ref = self.cpl_win.as_ref();
            let adv_ref = self.adv_win.as_ref();
            let mut repaint = || {
                if let Some(cw) = cpl_ref {
                    let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
                }
                if let Some(aw) = adv_ref {
                    let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
                }
            };
            match show_menubar_menu_with_expose(
                &self.conn,
                self.screen_num,
                &mut self.text,
                self.icons.icon_loader_mut(),
                &items,
                rx,
                ry,
                self.scale,
                None,
                Some(self.pal.is_light),
                Some(&mut repaint),
                &root_rects,
                idx,
            ) {
                MenuOutcome::Picked(action) => {
                    self.handle_adv_action(&action, None);
                    break;
                }
                MenuOutcome::SwitchMenu(next) => idx = next,
                MenuOutcome::Closed => break,
            }
        }
        self.mark_all_dirty();
    }

    fn open_rules_context_menu(&mut self, wx: i32, wy: i32) {
        let Some(ref aw) = self.adv_win else { return };
        let (rx, ry) = window_to_root(&self.conn, aw.win.root, aw.win.window, wx, wy);
        let gate_none = self.effective_gate().is_none();
        let rules_ok = self.state.rules.is_some();
        let sel = self.adv_view.selected_rows();
        let editable = sel.iter().any(|r| !r.readonly);
        let mut items = Vec::new();
        if matches!(self.adv_view.node, AdvNode::Inbound | AdvNode::Outbound) {
            items.push(MenuItem::action("new", i18n::tr("New Rule...")).with_enabled(gate_none && rules_ok));
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("enable", i18n::tr("Enable Rule")).with_enabled(editable && gate_none));
            items.push(MenuItem::action("disable", i18n::tr("Disable Rule")).with_enabled(editable && gate_none));
            items.push(MenuItem::action("delete", i18n::tr("Delete")).with_shortcut("Del").with_enabled(editable && gate_none));
            items.push(MenuItem::Separator);
        }
        items.push(MenuItem::action("copy", i18n::tr("Copy")).with_shortcut("Ctrl+C").with_enabled(!sel.is_empty()));
        items.push(MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"));
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("properties", i18n::tr("Properties")).with_shortcut("Enter").with_enabled(sel.len() == 1));
        items.push(MenuItem::action("help", i18n::tr("Help")));

        let conn = &self.conn;
        let cpl_ref = self.cpl_win.as_ref();
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(cw) = cpl_ref {
                let _ = cw.surf.present(conn, cw.win.window, cw.win.gc, cw.win.depth);
            }
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        if let Some(act) = show_context_menu_with_expose(
            &self.conn,
            self.screen_num,
            &mut self.text,
            self.icons.icon_loader_mut(),
            &items,
            rx,
            ry,
            self.scale,
            None,
            Some(self.pal.is_light),
            Some(&mut repaint),
        ) {
            if act == "copy" {
                self.copy_selected_rules();
            } else {
                self.handle_adv_action(&act, None);
            }
        }
    }

    fn copy_selected_rules(&mut self) {
        let Some(ref aw) = self.adv_win else { return };
        let rows: Vec<String> = self
            .adv_view
            .selected_rows()
            .iter()
            .map(|r| {
                format!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    r.name, r.group, r.profile, r.enabled, r.action, r.protocol, r.local_port
                )
            })
            .collect();
        if !rows.is_empty() {
            self.clipboard
                .set_text(&self.conn, aw.win.window, rows.join("\n"));
        }
    }

    fn handle_event(&mut self, ev: Event) {
        struct ScaleUpdate {
            win: Window,
            old: f32,
            new: f32,
            min_log: (i32, i32),
            is_adv: bool,
        }
        let mut scale_changed: Option<ScaleUpdate> = None;
        if let Some(ref mut cw) = self.cpl_win {
            if let Some(ch) = cw.win_scale.on_event(&self.conn, &ev) {
                cw.scale = ch.new;
                cw.dirty = true;
                scale_changed = Some(ScaleUpdate {
                    win: cw.win.window,
                    old: ch.old,
                    new: ch.new,
                    min_log: cw.min_logical,
                    is_adv: false,
                });
            }
        }
        if let Some(ref mut aw) = self.adv_win {
            if let Some(ch) = aw.win_scale.on_event(&self.conn, &ev) {
                aw.scale = ch.new;
                aw.dirty = true;
                scale_changed = Some(ScaleUpdate {
                    win: aw.win.window,
                    old: ch.old,
                    new: ch.new,
                    min_log: aw.min_logical,
                    is_adv: true,
                });
            }
        }
        if let Some(ScaleUpdate {
            win: w,
            old: old_s,
            new: new_s,
            min_log,
            is_adv,
        }) = scale_changed
        {
            let ratio = if old_s > 0.0 { new_s / old_s } else { 1.0 };
            self.scale = new_s;
            self.icons.clear();
            self.cursors.release(&self.conn);
            self.cursors = CursorManager::new(&self.conn, self.screen_num, new_s);
            let min_w = px(min_log.0, new_s).max(360) as u32;
            let min_h = px(min_log.1, new_s).max(280) as u32;
            let mut hints = [0u32; 18];
            hints[0] = 1 << 4; // PMinSize
            hints[5] = min_w;
            hints[6] = min_h;
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &hints,
            );
            if is_adv {
                self.adv_view.scroll_y =
                    ((self.adv_view.scroll_y as f32) * ratio).round().max(0.0) as i32;
                self.adv_view.scroll_x =
                    ((self.adv_view.scroll_x as f32) * ratio).round().max(0.0) as i32;
                self.pressed_adv_hit = None;
            } else {
                self.cpl_view.scroll_y =
                    ((self.cpl_view.scroll_y as f32) * ratio).round().max(0.0) as i32;
                self.pressed_cpl_hit = None;
            }
        }
        let cpl_id = self.cpl_win.as_ref().map(|w| w.win.window);
        let adv_id = self.adv_win.as_ref().map(|w| w.win.window);
        match ev {
            Event::SelectionRequest(req) => {
                self.clipboard.handle_selection_request(&self.conn, &req);
            }
            Event::SelectionClear(ev) => {
                self.clipboard.handle_selection_clear(&ev);
            }
            Event::ClientMessage(cm) if cm.type_ == self.wm_proto => {
                if cm.data.as_data32()[0] == self.wm_del {
                    if Some(cm.window) == cpl_id {
                        if let Some(cw) = self.cpl_win.take() {
                            cw.save_and_destroy(&self.conn, self.geom_store.as_ref(), "cpl", self.scale);
                        }
                    } else if Some(cm.window) == adv_id {
                        if let Some(aw) = self.adv_win.take() {
                            aw.save_and_destroy(&self.conn, self.geom_store.as_ref(), "advanced", self.scale);
                        }
                    }
                    if self.cpl_win.is_none() && self.adv_win.is_none() {
                        self.quit = true;
                    }
                }
            }
            Event::Expose(e) if e.count == 0 => {
                if Some(e.window) == cpl_id || Some(e.window) == adv_id {
                    self.present_both_if_exposed();
                }
            }
            Event::VisibilityNotify(v) if Some(v.window) == adv_id => {
                self.adv_obscured = v.state == x11rb::protocol::xproto::Visibility::FULLY_OBSCURED;
                // Visibility is only reported for viewable windows.
                self.adv_offscreen = false;
            }
            Event::PropertyNotify(p) if p.atom == self.net_current_desktop => {
                // A desktop switch unmaps the frame, not our window: no Unmap or Visibility
                // event reaches us, so ask whether the window is still viewable.
                self.adv_offscreen = self.adv_win.as_ref().is_some_and(|aw| {
                    self.conn
                        .get_window_attributes(aw.win.window)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .is_some_and(|a| a.map_state != x11rb::protocol::xproto::MapState::VIEWABLE)
                });
            }
            Event::UnmapNotify(u) if Some(u.window) == adv_id => {
                if let Some(ref mut aw) = self.adv_win {
                    aw.mapped = false;
                }
            }
            Event::MapNotify(m) if Some(m.window) == adv_id => {
                if let Some(ref mut aw) = self.adv_win {
                    aw.mapped = true;
                    aw.dirty = true;
                }
            }
            Event::FocusIn(fi) => {
                if (Some(fi.event) == cpl_id || Some(fi.event) == adv_id)
                    && self.last_read.elapsed() > Duration::from_secs(2)
                    && self.busy_title.is_none()
                {
                    self.spawn_refresh();
                }
            }
            Event::ConfigureNotify(cn) => {
                if Some(cn.window) == cpl_id {
                    if let Some(ref mut cw) = self.cpl_win {
                        if cw.width != cn.width as u32 || cw.height != cn.height as u32 {
                            cw.width = cn.width as u32;
                            cw.height = cn.height as u32;
                            cw.dirty = true;
                        }
                    }
                } else if Some(cn.window) == adv_id {
                    if let Some(ref mut aw) = self.adv_win {
                        if aw.width != cn.width as u32 || aw.height != cn.height as u32 {
                            aw.width = cn.width as u32;
                            aw.height = cn.height as u32;
                            aw.dirty = true;
                        }
                    }
                }
            }
            Event::LeaveNotify(ln) => {
                if Some(ln.event) == cpl_id {
                    self.cpl_view.hover_x = -1;
                    self.cpl_view.hover_y = -1;
                    if let Some(ref mut cw) = self.cpl_win {
                        cw.dirty = true;
                    }
                } else if Some(ln.event) == adv_id {
                    self.adv_view.hover_x = -1;
                    self.adv_view.hover_y = -1;
                    if let Some(ref mut aw) = self.adv_win {
                        aw.dirty = true;
                    }
                }
            }
            Event::MotionNotify(m) => {
                if Some(m.event) == cpl_id {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    self.cpl_view.hover_x = mx;
                    self.cpl_view.hover_y = my;
                    let _ = self.cpl_view.update_drag(mx, my, self.scale);
                    let ck = match self.cpl_view.cursor_at(mx, my) {
                        CplCursor::Pointer => CursorKind::Pointer,
                        CplCursor::ResizeEW => CursorKind::ResizeEW,
                        CplCursor::Text => CursorKind::Text,
                        CplCursor::Arrow => CursorKind::Arrow,
                    };
                    self.cursors.set(&self.conn, m.event, ck);
                    if let Some(ref mut cw) = self.cpl_win {
                        cw.dirty = true;
                    }
                } else if Some(m.event) == adv_id {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    self.adv_view.hover_x = mx;
                    self.adv_view.hover_y = my;
                    if let Some(split_idx) = self.adv_view.dragging_splitter {
                        let win_w = self.adv_win.as_ref().map(|w| w.width as i32).unwrap_or(1220);
                        if split_idx == 0 {
                            self.adv_view.tree_w_logical =
                                ((mx as f32 / self.scale).round() as i32).clamp(150, 480);
                        } else {
                            self.adv_view.actions_w_logical =
                                (((win_w - mx) as f32 / self.scale).round() as i32).clamp(160, 420);
                        }
                    } else {
                        let _ = self.adv_view.update_drag(mx, my, self.scale);
                    }
                    let ck = match self.adv_view.cursor_at(mx, my) {
                        AdvCursor::Pointer => CursorKind::Pointer,
                        AdvCursor::ResizeEW => CursorKind::ResizeEW,
                        AdvCursor::Text => CursorKind::Text,
                        AdvCursor::Arrow => CursorKind::Arrow,
                    };
                    self.cursors.set(&self.conn, m.event, ck);
                    if let Some(ref mut aw) = self.adv_win {
                        aw.dirty = true;
                    }
                }
            }
            Event::ButtonPress(b) => {
                if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                    let step = px(18, self.scale);
                    let is_horiz = matches!(b.detail, 6 | 7);
                    if Some(b.event) == cpl_id {
                        self.cpl_view
                            .scroll_by(-dir * step, b.event_x as i32, b.event_y as i32);
                        if let Some(ref mut cw) = self.cpl_win {
                            cw.dirty = true;
                        }
                    } else if Some(b.event) == adv_id {
                        let shift = u16::from(b.state) & 1 != 0;
                        if shift || is_horiz {
                            let dx = if is_horiz { dir } else { -dir };
                            self.adv_view.scroll_by(0, dx * step);
                        } else {
                            self.adv_view.scroll_by(-dir * step, 0);
                        }
                        if let Some(ref mut aw) = self.adv_win {
                            aw.dirty = true;
                        }
                    }
                    return;
                }
                if Some(b.event) == cpl_id && b.detail == 1 {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if self.cpl_view.begin_drag(mx, my) {
                        self.pressed_cpl_hit = None;
                        if let Some(ref mut cw) = self.cpl_win {
                            cw.dirty = true;
                        }
                    } else {
                        self.pressed_cpl_hit =
                            self.cpl_view.hit_test(mx, my).map(|h| h.hit.clone());
                    }
                } else if Some(b.event) == adv_id && b.detail == 1 {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if self.adv_view.begin_drag(mx, my) {
                        self.pressed_adv_hit = None;
                        if let Some(ref mut aw) = self.adv_win {
                            aw.dirty = true;
                        }
                        return;
                    }
                    let hit = self.adv_view.hit_test(mx, my).map(|h| h.hit.clone());
                    match hit {
                        Some(AdvHit::Splitter(idx)) => {
                            self.pressed_adv_hit = None;
                            self.adv_view.dragging_splitter = Some(idx);
                        }
                        Some(AdvHit::Menu(idx)) => {
                            self.pressed_adv_hit = None;
                            self.open_adv_menubar(idx);
                        }
                        other => {
                            self.pressed_adv_hit = other;
                        }
                    }
                } else if Some(b.event) == adv_id && b.detail == 3 {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if self.adv_view.table_rect.contains(mx, my) {
                        if let Some(AdvHit::RuleRow(id, idx)) =
                            self.adv_view.hit_test(mx, my).map(|h| h.hit.clone())
                        {
                            if !self.adv_view.selected_ids.contains(&id) {
                                self.adv_view.selected_ids.clear();
                                self.adv_view.selected_ids.insert(id);
                                self.adv_view.last_clicked_idx = Some(idx);
                                self.render_adv();
                            }
                        }
                        self.open_rules_context_menu(mx, my);
                    }
                }
            }
            Event::ButtonRelease(b) => {
                if b.detail != 1 {
                    return;
                }
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                if Some(b.event) == cpl_id {
                    let pressed = self.pressed_cpl_hit.take();
                    if self.cpl_view.end_drag() {
                        if let Some(ref mut cw) = self.cpl_win {
                            cw.dirty = true;
                        }
                        return;
                    }
                    let now_hit = self.cpl_view.hit_test(mx, my).map(|h| h.hit.clone());
                    if let Some(hit) = now_hit {
                        if pressed.as_ref() == Some(&hit) {
                            self.handle_cpl_hit(hit);
                        }
                    } else if pressed.is_none() && self.cpl_view.apps_search_focused {
                        self.cpl_view.apps_search_focused = false;
                        self.mark_all_dirty();
                    }
                } else if Some(b.event) == adv_id {
                    let pressed = self.pressed_adv_hit.take();
                    if self.adv_view.end_drag() {
                        if let Some(ref mut aw) = self.adv_win {
                            aw.dirty = true;
                        }
                        return;
                    }
                    let now_hit = self.adv_view.hit_test(mx, my).map(|h| h.hit.clone());
                    if let Some(hit) = now_hit {
                        if pressed.as_ref() != Some(&hit) {
                            return;
                        }
                        if !matches!(hit, AdvHit::SearchBox) {
                            self.adv_view.search_focused = false;
                        }
                        match hit {
                            AdvHit::Toolbar(key) => self.handle_adv_action(&key, None),
                            AdvHit::TreeNode(node) => {
                                self.adv_view.select_node(node);
                                if node.is_guard() {
                                    self.adv_view.search_query = self.live.search.clone();
                                    self.spawn_guard_refresh();
                                }
                                self.mark_all_dirty();
                            }
                            AdvHit::Guard(g) => {
                                self.handle_guard_hit(g);
                                self.mark_all_dirty();
                            }
                            AdvHit::SearchBox => {
                                self.adv_view.search_focused = true;
                            }
                            AdvHit::SearchClear => {
                                self.adv_view.search_query.clear();
                                self.adv_view.scroll_y = 0;
                            }
                            AdvHit::QuickFilter(qf) => {
                                self.adv_view.quick_filter = qf;
                                self.adv_view.scroll_y = 0;
                            }
                            AdvHit::InlineToggle(id, target_on) => {
                                let name = self
                                    .adv_view
                                    .visible_row_cache
                                    .iter()
                                    .find(|r| r.id == id)
                                    .map(|r| r.name.clone())
                                    .unwrap_or_else(|| id.clone());
                                let title = format!(
                                    "{} {}",
                                    if target_on { i18n::tr("Enable") } else { i18n::tr("Disable") },
                                    name
                                );
                                self.dispatch_change(title, None, None, move |c| {
                                    c.set_rules_enabled(&[id], target_on)?;
                                    Ok(None)
                                });
                            }
                            AdvHit::InlineDelete(id) => {
                                let name = self
                                    .adv_view
                                    .visible_row_cache
                                    .iter()
                                    .find(|r| r.id == id)
                                    .map(|r| r.name.clone())
                                    .unwrap_or_else(|| id.clone());
                                let desc = tr_tpl(
                                    "Are you sure you want to delete the rule \u{201c}{0}\u{201d}?",
                                    "Ви справді хочете видалити правило «{0}»?",
                                )
                                .replace("{0}", &name);
                                if self.confirm(
                                    i18n::tr("Delete Rule"),
                                    i18n::tr("Delete selected rule?"),
                                    &desc,
                                    i18n::tr("Delete"),
                                    true,
                                ) {
                                    let del_lbl = i18n::tr("Delete");
                                    self.dispatch_change(format!("{del_lbl} {name}"), None, None, move |c| {
                                        c.delete_rules(&[id])?;
                                        Ok(None)
                                    });
                                }
                            }
                            AdvHit::ColHeader(ci) => {
                                if self.adv_view.sort_col == ci {
                                    self.adv_view.sort_asc = !self.adv_view.sort_asc;
                                } else {
                                    self.adv_view.sort_col = ci;
                                    self.adv_view.sort_asc = true;
                                }
                                self.mark_all_dirty();
                            }
                            AdvHit::RuleRow(id, idx) => {
                                let ctrl = u16::from(b.state) & 4 != 0;
                                let shift = u16::from(b.state) & 1 != 0;
                                let now = Instant::now();
                                let is_double = self
                                    .last_click_id
                                    .as_ref()
                                    .map(|(prev, t)| prev == &id && now.duration_since(*t) < Duration::from_millis(400))
                                    .unwrap_or(false);
                                if shift {
                                    if let Some(anchor) = self.adv_view.last_clicked_idx {
                                        let lo = anchor.min(idx);
                                        let hi = anchor.max(idx);
                                        self.adv_view.selected_ids.clear();
                                        for r in self.adv_view.visible_row_cache.get(lo..=hi).unwrap_or(&[]) {
                                            self.adv_view.selected_ids.insert(r.id.clone());
                                        }
                                    }
                                } else if ctrl {
                                    if !self.adv_view.selected_ids.remove(&id) {
                                        self.adv_view.selected_ids.insert(id.clone());
                                    }
                                    self.adv_view.last_clicked_idx = Some(idx);
                                } else {
                                    self.adv_view.selected_ids.clear();
                                    self.adv_view.selected_ids.insert(id.clone());
                                    self.adv_view.last_clicked_idx = Some(idx);
                                }
                                self.last_click_id = Some((id, now));
                                self.mark_all_dirty();
                                if is_double {
                                    self.handle_adv_action("properties", None);
                                }
                            }
                            AdvHit::OverviewLink(key) => match key.as_str() {
                                "in" => self.adv_view.select_node(AdvNode::Inbound),
                                "out" => self.adv_view.select_node(AdvNode::Outbound),
                                "monitoring" => self.adv_view.select_node(AdvNode::Monitoring),
                                other => self.handle_adv_action(other, None),
                            },
                            AdvHit::ActionSection(title) => {
                                if !self.adv_view.collapsed_sections.remove(&title) {
                                    self.adv_view.collapsed_sections.insert(title);
                                }
                            }
                            AdvHit::ActionItem(key, rect) => {
                                self.handle_adv_action(&key, Some((rect.x, rect.bottom())));
                            }
                            AdvHit::Menu(_) | AdvHit::Splitter(_) | AdvHit::ColDivider(_) => {}
                        }
                        self.mark_all_dirty();
                    } else if self.adv_view.search_focused {
                        self.adv_view.search_focused = false;
                        self.mark_all_dirty();
                    }
                }
            }
            Event::KeyPress(k) => {
                let kc = k.detail;
                let state = u16::from(k.state);
                let ctrl = state & 4 != 0;
                let alt = state & 8 != 0;
                if kc == self.keys.code_for_keysym(0xffc2).unwrap_or(0) {
                    // F5
                    self.spawn_refresh();
                } else if Some(k.event) == cpl_id {
                    if ctrl && self.keys.group0_keysym(kc) == b'f' as u32 && self.cpl_view.page == CplPage::Apps {
                        self.cpl_view.apps_search_focused = true;
                        self.mark_all_dirty();
                    } else if self.cpl_view.page == CplPage::Apps && self.cpl_view.apps_search_focused {
                        if self.keys.is_keycode(kc, shm_surface::XK_ESCAPE) {
                            if !self.cpl_view.apps_search.is_empty() {
                                self.cpl_view.apps_search.clear();
                                self.cpl_view.apps_scroll_y = 0;
                            } else {
                                self.cpl_view.apps_search_focused = false;
                            }
                            self.mark_all_dirty();
                        } else if self.keys.is_keycode(kc, 0xff08) {
                            self.cpl_view.apps_search.pop();
                            self.cpl_view.apps_scroll_y = 0;
                            self.mark_all_dirty();
                        } else if !ctrl && !alt {
                            if let Some(ch) = typing::typed_char(&self.conn, kc, k.state) {
                                if typing::push_char(&mut self.cpl_view.apps_search, ch, SEARCH_MAX_CHARS) {
                                    self.cpl_view.apps_scroll_y = 0;
                                    self.mark_all_dirty();
                                }
                            }
                        }
                    } else if alt && self.keys.is_keycode(kc, shm_surface::XK_LEFT) {
                        self.cpl_view.go_back();
                        if let Some(ref cw) = self.cpl_win {
                            window_geom::set_window_title(
                                &self.conn,
                                cw.win.window,
                                self.cpl_view.page.title(),
                            );
                        }
                        self.mark_all_dirty();
                    }
                } else if Some(k.event) == adv_id {
                    if ctrl
                        && self.keys.group0_keysym(kc) == b'f' as u32
                        && matches!(self.adv_view.node, AdvNode::Inbound | AdvNode::Outbound | AdvNode::MonitorFw)
                    {
                        self.adv_view.search_focused = true;
                        self.mark_all_dirty();
                    } else if self.adv_view.search_focused {
                        if self.keys.is_keycode(kc, shm_surface::XK_ESCAPE) {
                            if !self.adv_view.search_query.is_empty() {
                                self.adv_view.search_query.clear();
                                self.adv_view.scroll_y = 0;
                            } else {
                                self.adv_view.search_focused = false;
                            }
                            self.mark_all_dirty();
                        } else if self.keys.is_keycode(kc, 0xff08) {
                            self.adv_view.search_query.pop();
                            self.adv_view.scroll_y = 0;
                            self.mark_all_dirty();
                        } else if !ctrl && !alt {
                            if let Some(ch) = typing::typed_char(&self.conn, kc, k.state) {
                                if typing::push_char(&mut self.adv_view.search_query, ch, SEARCH_MAX_CHARS) {
                                    self.adv_view.scroll_y = 0;
                                    self.mark_all_dirty();
                                }
                            }
                        }
                    } else if self.keys.is_keycode(kc, shm_surface::XK_RETURN) {
                        self.handle_adv_action("properties", None);
                    } else if self.keys.is_keycode(kc, shm_surface::XK_DELETE) {
                        self.handle_adv_action("delete", None);
                    } else if ctrl && self.keys.group0_keysym(kc) == b'c' as u32 {
                        self.copy_selected_rules();
                    } else if self.keys.is_keycode(kc, shm_surface::XK_DOWN)
                        || self.keys.is_keycode(kc, shm_surface::XK_UP)
                    {
                        let len = self.adv_view.visible_row_cache.len();
                        if len > 0 {
                            let cur = self.adv_view.last_clicked_idx.unwrap_or(0);
                            let next = if self.keys.is_keycode(kc, shm_surface::XK_DOWN) {
                                (cur + 1).min(len - 1)
                            } else {
                                cur.saturating_sub(1)
                            };
                            if let Some(r) = self.adv_view.visible_row_cache.get(next) {
                                self.adv_view.selected_ids.clear();
                                self.adv_view.selected_ids.insert(r.id.clone());
                                self.adv_view.last_clicked_idx = Some(next);
                                self.adv_view.ensure_row_visible(next, self.scale);
                                self.mark_all_dirty();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn drain_worker(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::Live(session, msg) => self.on_live_msg(session, msg),
                WorkerMsg::GuardRead { seq, status, rules } => {
                    if !self.live.accept_guard_read(seq) {
                        continue;
                    }
                    match status {
                        Ok(t) => {
                            self.live.status = live::parse_status(&t);
                            if !matches!(&self.live.error, Some(e) if e.starts_with('!')) {
                                self.live.error = None;
                            }
                        }
                        Err(e) => self.live.error = Some(e),
                    }
                    if let Ok(t) = rules {
                        self.live.rules = live::parse_rules(&t);
                    }
                    self.mark_all_dirty();
                }
                WorkerMsg::ReadDone {
                    state,
                    error,
                    installed,
                    net_info,
                    socks,
                } => {
                    self.state = state;
                    self.read_error = error;
                    self.installed = installed;
                    self.net_info = net_info;
                    self.socks = socks;
                    self.reads += 1;
                    self.last_read = Instant::now();
                    self.cpl_view.switch_pending = None;
                    self.mark_all_dirty();
                }
                WorkerMsg::ChangeDone {
                    title,
                    result,
                    after_page,
                    ok_notice,
                    undo,
                } => {
                    self.busy_title = None;
                    self.live.settle_undo(undo, &title, result.is_ok());
                    if self.adv_view.node.is_guard() {
                        self.spawn_guard_refresh();
                    }
                    self.cpl_view.switch_pending = None;
                    match result {
                        Ok(val) => {
                            self.history.push((title.clone(), "ok".into(), String::new()));
                            log_change(&title, "done", "");
                            if let Some(page) = after_page {
                                self.cpl_view.edits.clear();
                                self.cpl_view.editing = false;
                                let _ = self.open_cpl(page, false);
                            }
                            if let Some(notice) = ok_notice {
                                let msg = if let Some(path) = val {
                                    tr_tpl(
                                        "{0} The old rules were saved in {1}.",
                                        "{0} Попередні правила збережено в {1}.",
                                    )
                                    .replace("{0}", &notice)
                                    .replace("{1}", &path)
                                } else {
                                    notice
                                };
                                self.show_alert(i18n::tr("NFUA Firewall"), &msg, "info");
                            }
                        }
                        Err((kind, raw)) => {
                            self.history.push((title.clone(), kind.clone(), raw.clone()));
                            let log_res = match kind.as_str() {
                                "NotAuthorized" => "denied",
                                "Dismissed" => "cancelled",
                                _ => "failed",
                            };
                            log_change(&title, log_res, &raw);
                            if kind != "Dismissed" {
                                let raw_text = result_message(&kind, &raw);
                                let text = i18n::tr_dyn(&raw_text);
                                let icon = if matches!(kind.as_str(), "Failed" | "Invalid" | "Bus" | "NoReply") {
                                    "error"
                                } else {
                                    "warning"
                                };
                                self.show_alert(i18n::tr("NFUA Firewall"), &format!("{title}\n\n{text}"), icon);
                            }
                        }
                    }
                    self.spawn_refresh();
                    self.mark_all_dirty();
                }
            }
        }
    }

    fn status_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        let cpl_vis = self.cpl_win.as_ref().map(|w| w.mapped).unwrap_or(false);
        let adv_vis = self.adv_win.as_ref().map(|w| w.mapped).unwrap_or(false);
        m.insert("visible".into(), json!(cpl_vis || adv_vis));
        let mut wins = Map::new();
        if self.cpl_win.is_some() {
            wins.insert("cpl".into(), json!(cpl_vis));
        }
        if self.adv_win.is_some() {
            wins.insert("advanced".into(), json!(adv_vis));
        }
        m.insert("windows".into(), Value::Object(wins));
        m.insert(
            "page".into(),
            if self.cpl_win.is_some() {
                json!(self.cpl_view.page.as_str())
            } else {
                Value::Null
            },
        );
        m.insert(
            "node".into(),
            if self.adv_win.is_some() {
                json!(self.adv_view.node.as_str())
            } else {
                Value::Null
            },
        );
        m.insert("enabled".into(), json!(self.state.enabled));
        m.insert("firewall_status".into(), json!(self.state.status));
        m.insert(
            "rules".into(),
            match &self.state.rules {
                Some(rs) => json!(rs.len()),
                None => Value::Null,
            },
        );
        m.insert("service".into(), json!(self.state.service));
        m.insert("installed".into(), json!(self.installed));
        m.insert("error".into(), json!(self.read_error));
        m.insert("reads".into(), json!(self.reads));
        let gate = self.effective_gate();
        m.insert("changes_allowed".into(), json!(gate.is_none()));
        m.insert("gate".into(), json!(gate));
        m.insert("busy".into(), json!(self.busy_title));
        m.insert("outside_events".into(), json!(self.outside_events));
        m.insert(
            "theme_mode".into(),
            json!(if self.pal.is_light { "light" } else { "dark" }),
        );
        m.insert("theme_setting".into(), json!(self.settings.theme));
        m.insert("has_light".into(), json!(true));
        if self.adv_win.is_some() {
            m.insert(
                "advanced".into(),
                json!({
                    "node": self.adv_view.node.as_str(),
                    "rows": self.adv_view.visible_row_cache.len(),
                    "selected": self.adv_view.selected_ids.iter().cloned().collect::<Vec<_>>(),
                    "filters": {
                        "profile": self.settings.filters.profile,
                        "state": self.settings.filters.state,
                        "group": self.settings.filters.group,
                    },
                    "actions_pane": self.adv_view.show_actions,
                }),
            );
        }
        m
    }

    fn handle_ipc(&mut self, line: &str, keys: &KeyTable) -> Option<String> {
        let mut applied_setting: Option<(String, Value)> = None;
        let cur_map = self.settings.to_map();
        let st_map = self.status_map();
        let hook_reply = cli::serve_hook(
            line,
            keys,
            || cur_map.clone(),
            |k, v| {
                applied_setting = Some((k.to_string(), v));
                Ok(())
            },
            || st_map.clone(),
        );
        if let Some((k, v)) = applied_setting {
            self.apply_setting(&k, &v);
        }
        if hook_reply.is_some() {
            return hook_reply;
        }
        if let Some(rest) = line.strip_prefix("DO ") {
            if rest.trim() == "refresh" {
                self.spawn_refresh();
                return Some("OK".into());
            }
            return Some(format!("ERR unknown action {}", rest.trim()));
        }
        if line == "SHOW" {
            let p = self.cpl_view.page;
            let _ = self.open_cpl(p, false);
            return Some("OK".into());
        }
        if let Some(p) = line.strip_prefix("PAGE\t") {
            if !PAGES.contains(&p) {
                return Some(format!("ERR no page {p}"));
            }
            let _ = self.open_page_str(p);
            return Some("OK".into());
        }
        if let Some(raw) = line.strip_prefix("ALLOW\t") {
            match serde_json::from_str::<AllowPortSpec>(raw) {
                Ok(spec) => {
                    self.run_allow_port_dialog(Some(spec));
                    return Some("OK".into());
                }
                Err(e) => return Some(format!("ERR {e}")),
            }
        }
        if line == "PING" {
            return Some("OK".into());
        }
        if line == "QUIT" {
            self.quit = true;
            return Some("OK".into());
        }
        None
    }

    fn apply_setting(&mut self, key: &str, val: &Value) {
        match key {
            "theme" => {
                if let Some(s) = val.as_str() {
                    self.theme_override = None;
                    self.settings.theme = s.to_string();
                    self.settings.save();
                    self.refresh_palette();
                }
            }
            "actions_pane" => {
                if let Some(b) = val.as_bool() {
                    self.settings.actions_pane = b;
                    self.adv_view.show_actions = b;
                    self.settings.save();
                    self.mark_all_dirty();
                }
            }
            "notify_private" => {
                if let Some(b) = val.as_bool() {
                    self.settings.notify_private = b;
                    self.settings.save();
                    self.mark_all_dirty();
                }
            }
            "notify_public" => {
                if let Some(b) = val.as_bool() {
                    self.settings.notify_public = b;
                    self.settings.save();
                    self.mark_all_dirty();
                }
            }
            _ => {}
        }
    }

    fn save_shot(&mut self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        if self.adv_win.is_some() {
            self.render_adv();
            if let Some(ref aw) = self.adv_win {
                return aw.surf.save_png(path);
            }
        }
        if self.cpl_win.is_some() {
            self.render_cpl();
            if let Some(ref cw) = self.cpl_win {
                return cw.surf.save_png(path);
            }
        }
        Err("no window open to capture".into())
    }

    fn cleanup(mut self) {
        self.cursors.release(&self.conn);
        if let Some(cw) = self.cpl_win.take() {
            cw.save_and_destroy(&self.conn, self.geom_store.as_ref(), "cpl", self.scale);
        }
        if let Some(aw) = self.adv_win.take() {
            aw.save_and_destroy(&self.conn, self.geom_store.as_ref(), "advanced", self.scale);
        }
    }
}

fn window_to_root(conn: &RustConnection, root: Window, win: Window, x: i32, y: i32) -> (i32, i32) {
    conn.translate_coordinates(win, root, x as i16, y as i16)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((x, y))
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{USAGE}");
        return ExitCode::from(0);
    }

    let keys = key_table();
    let sock = ipc::socket_path(APP_NAME, false);
    let cfg_path = settings_path();

    if let Some(first) = args.first().map(String::as_str) {
        // `--do ACTION`: the running window serves `DO ACTION` itself (the shared hook runner
        // has no generic `--do`, so it would always refuse).
        if first == "--do" {
            let action = match do_action_arg(&args) {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("{APP_NAME}: {e}");
                    return ExitCode::from(2);
                }
            };
            return match ipc::ask(&sock, &format!("DO {action}"), Duration::from_secs(5)) {
                AskResult::Reply(r) if r.starts_with("OK") => ExitCode::from(0),
                AskResult::Reply(r) => {
                    eprintln!("{APP_NAME}: {}", r.trim().strip_prefix("ERR ").unwrap_or(r.trim()));
                    ExitCode::from(1)
                }
                AskResult::NoReply => {
                    eprintln!("{APP_NAME}: the open NFUA Firewall window does not answer");
                    ExitCode::from(1)
                }
                AskResult::NoServer => {
                    eprintln!("{APP_NAME}: NFUA Firewall is not running");
                    ExitCode::from(1)
                }
            };
        }
        if cli::HOOKS.contains(&first) {
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            if let Some(code) = cli::run_hooks(
                &args,
                APP_NAME,
                &keys,
                Some(&sock),
                &cfg_path,
                true,
                stopped_state,
                || ipc::lock_pid(APP_NAME),
                &mut out,
                &mut err,
            ) {
                return ExitCode::from(code as u8);
            }
        }
        if matches!(first, "--list" | "--scan") {
            let bad = args.iter().skip(1).find(|a| a.as_str() != "--json");
            if let Some(b) = bad {
                eprintln!("{APP_NAME}: unknown option {b} for {first}");
                return ExitCode::from(2);
            }
            let as_json = args.iter().skip(1).any(|a| a == "--json");
            let code = if first == "--list" {
                run_list(as_json)
            } else {
                run_scan(as_json)
            };
            return ExitCode::from(code as u8);
        }
        if first == "--update-app-profile" {
            if args.len() != 3 {
                eprintln!("{APP_NAME}: usage: --update-app-profile NAME PORTS");
                return ExitCode::from(2);
            }
            if let Some(why) = change_gate() {
                eprintln!("{APP_NAME}: {why}");
                return ExitCode::from(1);
            }
            let client = FwClient::new();
            match client.update_app_profile(&args[1], &args[2]) {
                Ok(()) => return ExitCode::from(0),
                Err(e) => {
                    eprintln!("{APP_NAME}: {}", e.message);
                    return ExitCode::from(1);
                }
            }
        }
        if first == "--quit" {
            let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
            return ExitCode::from(0);
        }
    }

    let launch = match parse_launch_args(&args) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{APP_NAME}: {e} (see --help)");
            return ExitCode::from(2);
        }
    };

    // Single-instance handover unless --standalone or --shot
    let mut _lock: Option<InstanceLock> = None;
    let mut server: Option<LineServer> = None;
    if !launch.standalone && launch.shot_path.is_none() {
        let hand_line = if let Some(ref allow) = launch.allow {
            format!(
                "ALLOW\t{}",
                serde_json::to_string(allow).unwrap_or_else(|_| "{}".into())
            )
        } else {
            format!("PAGE\t{}", launch.page)
        };
        match ipc::ask(&sock, &hand_line, Duration::from_secs(5)) {
            AskResult::Reply(r) => {
                if let Some(err_txt) = r.strip_prefix("ERR ") {
                    eprintln!("{APP_NAME}: {err_txt}");
                    return ExitCode::from(1);
                }
                return ExitCode::from(0);
            }
            AskResult::NoReply => {
                eprintln!("{APP_NAME}: the open NFUA Firewall window does not answer");
                return ExitCode::from(1);
            }
            AskResult::NoServer => {}
        }
        match InstanceLock::acquire_at(&ipc::lock_path(APP_NAME), Duration::from_millis(100)) {
            Ok(Some(lk)) => _lock = Some(lk),
            Ok(None) => {
                if let AskResult::Reply(_) = ipc::ask(&sock, &hand_line, Duration::from_secs(5)) {
                    return ExitCode::from(0);
                }
                return ExitCode::from(1);
            }
            Err(_) => {}
        }
        if let Ok(Some(srv)) = LineServer::bind(&sock) {
            server = Some(srv);
        }
    }

    let mut app = match FirewallApp::new(&launch) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{APP_NAME}: {e}");
            return ExitCode::from(1);
        }
    };

    if let Err(e) = app.open_page_str(&launch.page) {
        eprintln!("{APP_NAME}: {e}");
        app.cleanup();
        return ExitCode::from(1);
    }

    if let Some(ref shot) = launch.shot_path {
        // The App Guard views fill from the worker normally; a still picture needs them now.
        if app.adv_view.node.is_guard() {
            if let Ok(t) = app.client.get_app_guard() {
                app.live.status = live::parse_status(&t);
            }
            if let Ok(t) = app.client.list_app_rules() {
                app.live.rules = live::parse_rules(&t);
            }
            if live::mock_live() {
                app.live.apply(live::demo_mock_live());
                app.live.expanded.insert("/usr/lib/browser/browser".into());
            }
        }
        let code = match app.save_shot(shot) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{APP_NAME}: shot failed: {e}");
                1
            }
        };
        app.cleanup();
        return ExitCode::from(code);
    }

    if let Some(allow_spec) = launch.allow.clone() {
        app.run_allow_port_dialog(Some(allow_spec));
    }

    // Watch theme.json + fonts.json + /etc/ufw/ufw.conf (when not in harness)
    let mut watch_files = vec![shell_theme::theme_file(), shell_theme::fonts_file()];
    if !in_harness() && stand_in_bus().is_none() {
        watch_files.push(PathBuf::from("/etc/ufw/ufw.conf"));
        watch_files.push(PathBuf::from("/etc/default/ufw"));
    }
    let mut watcher = FileWatcher::new(&watch_files).ok();
    let mut pending_ufw_reload: Option<Instant> = None;

    let x_fd = app.conn.stream().as_raw_fd();
    let wake = WakePipe::new();
    install_term_signals();

    while !app.quit {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        // 1. Drain X11 events
        while let Ok(Some(ev)) = app.conn.poll_for_event() {
            app.handle_event(ev);
        }
        // 2. Drain worker results
        app.drain_worker();
        // 3. Poll IPC socket
        if let Some(ref mut srv) = server {
            let keys_ref = &keys;
            srv.poll_once(|line, _pid| app.handle_ipc(line, keys_ref));
        }
        // 4. Check file watcher (theme + external ufw changes)
        if let Some(ref mut fw) = watcher {
            let changes = fw.drain_changes();
            if !changes.is_empty() {
                for p in changes {
                    if p == shell_theme::theme_file() || p == shell_theme::fonts_file() {
                        app.refresh_palette();
                    } else {
                        app.outside_events += 1;
                        pending_ufw_reload = Some(Instant::now() + Duration::from_millis(250));
                    }
                }
            }
        }
        if let Some(when) = pending_ufw_reload {
            if Instant::now() >= when {
                pending_ufw_reload = None;
                app.spawn_refresh();
            }
        }

        // 5. Render dirty windows
        if app.cpl_win.as_ref().map(|w| w.dirty).unwrap_or(false) {
            app.render_cpl();
        }
        if app.adv_win.as_ref().map(|w| w.dirty).unwrap_or(false) {
            app.render_adv();
        }
        let _ = app.conn.flush();

        if app.quit {
            break;
        }
        // Rendering may have read replies off the socket and queued events behind them;
        // those would not raise POLLIN, so serve them before sleeping.
        if let Ok(Some(ev)) = app.conn.poll_for_event() {
            app.handle_event(ev);
            continue;
        }

        // 6. Sleep cleanly in poll(2) until X11 / IPC / inotify / 50ms worker tick
        let mut pfds = vec![libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        }];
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
        if let Some(ref fw) = watcher {
            pfds.push(libc::pollfd {
                fd: fw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref wp) = wake {
            pfds.push(libc::pollfd {
                fd: wp.read_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // App Guard live view: armed only while the view is really on screen.
        app.update_clock();
        for fd in [app.clock.fd(), app.countdown.fd()].into_iter().flatten() {
            pfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // Without a wake pipe (pipe2 failed) keep a slow tick so worker results still land.
        let timeout_ms = match (&wake, idle_poll_timeout_ms(pending_ufw_reload, Instant::now())) {
            (None, t) if !(0..=100).contains(&t) => 100,
            (_, t) => t,
        };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
        if let Some(ref wp) = wake {
            wp.drain();
        }
        if app.clock.fired() {
            app.on_clock_tick();
        }
        if app.countdown.fired() {
            app.on_countdown_tick();
        }
    }

    // Touch fallback_state / ThemeMode only so no unused-import warnings
    let _ = (fallback_state, ThemeMode::Dark);
    app.cleanup();
    ExitCode::from(0)
}

#[cfg(test)]
mod tests {

    fn st(status: &str, note: &str) -> FirewallState {
        FirewallState { status: status.into(), note: note.into(), ..FirewallState::default() }
    }

    #[test]
    fn a_state_that_could_not_be_read_is_unknown_never_off() {
        assert_eq!(st("active", "").live_status(), LiveStatus::Active);
        assert_eq!(st("inactive", "").live_status(), LiveStatus::Off);
        for s in ["unknown", "unknown: nft: Operation not permitted", "", "garbage"] {
            assert_eq!(st(s, "").live_status(), LiveStatus::Unknown, "{s:?}");
        }
        // The fallback after a refused D-Bus call (an app outside the session).
        let denied = fallback_state("Rejected send message (Denied)");
        assert_eq!(denied.live_status(), LiveStatus::Unknown);
        assert!(denied.read_denied());
        assert!(!fallback_state("the firewall service is not installed (NotInstalled)").read_denied());
        assert!(st("unknown: Permission denied", "").read_denied());
        assert!(!st("inactive", "Permission denied").read_denied(), "a real Off is never 'denied'");
        for lang in ["en", "uk"] {
            let title = status_title_in(lang, LiveStatus::Unknown);
            let detail = unknown_detail_in(lang, &denied);
            assert_ne!(title, status_title_in(lang, LiveStatus::Off), "{lang}");
            assert!(!detail.contains("let in") && !detail.contains("пропуска"), "{lang}: {detail}");
        }
        assert_eq!(status_title_in("uk", LiveStatus::Unknown), "Стан брандмауера невідомий");
        assert_eq!(status_badge_in("uk", LiveStatus::Unknown), "НЕВІДОМО");
        assert!(unknown_detail_in("uk", &denied).contains("невідомо, чи фільтруються"));
        assert!(unknown_detail_in("en", &denied).contains("not permitted"));
        assert!(!unknown_detail_in("en", &st("unknown", "")).contains("not permitted"));
    }

    #[test]
    fn no_ufw_branding_in_shown_text() {
        assert_eq!(group_ui(crate::model::CORE_GROUP), core_networking_label());
        for (name, src) in [
            ("lib.rs", include_str!("lib.rs")),
            ("ui_cpl.rs", include_str!("ui_cpl.rs")),
            ("ui_adv.rs", include_str!("ui_adv.rs")),
            ("ui_dialogs.rs", include_str!("ui_dialogs.rs")),
        ] {
            for call in ["tr(\"", "tr_tpl(\n", "tr_tpl(\""] {
                for (i, _) in src.match_indices(call) {
                    let lit = &src[i + call.len()..];
                    let lit = lit.trim_start().trim_start_matches('"');
                    let end = lit.find('"').unwrap_or(0);
                    let lit = &lit[..end];
                    assert!(!lit.to_ascii_lowercase().contains("ufw"), "{name}: {lit}");
                }
            }
            assert!(!src.contains(concat!("\"UFW", " Protection\"")), "{name}");
            assert!(!src.contains(concat!("[UFW", " BLOCK]")), "{name}");
        }
    }
    #[test]
    fn no_russian_letters_anywhere_in_the_sources() {
        // Four letters that exist in Russian but never in Ukrainian (both cases), written as
        // escapes so this file passes its own check.
        let bad = ['\u{44b}', '\u{44d}', '\u{451}', '\u{44a}', '\u{42b}', '\u{42d}', '\u{401}', '\u{42a}'];
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            for (n, line) in text.lines().enumerate() {
                assert!(!line.chars().any(|c| bad.contains(&c)), "{}:{}: {line}", e.file_name().to_string_lossy(), n + 1);
            }
        }
    }

    #[test]
    fn ukrainian_fallbacks_are_real_translations() {
        // Every `tr_tpl("en", "uk")` pair: the Ukrainian side is set and differs, except for
        // names and protocols that read the same in both languages.
        let same_ok = ["TCP", "UDP", "PID"];
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut bad = Vec::new();
        let mut checked = 0;
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            let mut rest = text.as_str();
            while let Some(i) = rest.find("tr_tpl") {
                rest = &rest[i + 6..];
                let Some(open) = rest.find('"') else { break };
                // Only direct calls: `tr_tpl(` or `tr_tpl_in(lang, `, also over several lines.
                let head: String = rest[..open].split_whitespace().collect();
                if !(head == "(" || head.starts_with("_in(") && head.ends_with(',') && head.len() < 16) {
                    continue;
                }
                let lits: Vec<&str> = rest[open..].splitn(5, '"').collect();
                if lits.len() < 5 || !lits[2].trim_start().starts_with(',') {
                    continue;
                }
                let (en, uk) = (lits[1], lits[3]);
                checked += 1;
                if uk.trim().is_empty() || (uk == en && !same_ok.contains(&en)) {
                    bad.push(format!("{}: {en}", e.file_name().to_string_lossy()));
                }
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
        assert!(checked > 100, "only {checked} pairs found: the scan no longer matches the calls");
    }

    use super::*;

    #[test]
    fn test_parse_launch_args_pages_and_standalone() {
        let l = parse_launch_args(&["--page".into(), "advanced".into(), "--standalone".into()]).unwrap();
        assert_eq!(l.page, "advanced");
        assert!(l.standalone);
        assert!(l.allow.is_none());

        let l2 = parse_launch_args(&[
            "--page".into(),
            "apps".into(),
            "--allow-port".into(),
            "any/1714-1764".into(),
            "--name".into(),
            "Phone Link".into(),
        ])
        .unwrap();
        assert_eq!(l2.page, "apps");
        let a = l2.allow.unwrap();
        assert_eq!(a.proto, "any");
        assert_eq!(a.port, "1714:1764");
        assert_eq!(a.name, "Phone Link");

        assert!(parse_launch_args(&["--page".into(), "bogus".into()]).is_err());
        assert!(parse_launch_args(&["--name".into(), "orphan".into()]).is_err());
        assert!(parse_launch_args(&[
            "--page".into(),
            "advanced".into(),
            "--allow-port".into(),
            "tcp/80".into()
        ])
        .is_err());
    }

    #[test]
    fn test_key_table_contract() {
        let kt = key_table();
        assert_eq!(
            kt.setting_names(),
            vec!["theme", "actions_pane", "notify_private", "notify_public"]
        );
        assert_eq!(kt.action_names(), vec!["refresh"]);
        assert_eq!(kt.parse("theme", &json!("light")).unwrap(), json!("light"));
        assert!(kt.parse("theme", &json!("sepia")).is_err());
    }

    #[test]
    fn test_agent_read_only_gate_enforced() {
        // Verify that mutating FwClient calls refuse when gated (never touches real ufw or system bus!)
        if env::var("NFUA_FIREWALL_BUS_ADDRESS").is_err() {
            assert!(
                change_gate().is_some()
                    || (!in_harness() && !model::in_agent_or_automation_env())
            );
            if change_gate().is_some() {
                let c = FwClient::new();
                let err = c.set_enabled(true, &[]).unwrap_err();
                assert_eq!(err.kind, "AutomationSession");
                let err2 = c.restore_defaults().unwrap_err();
                assert_eq!(err2.kind, "AutomationSession");
            }
        }
    }

    #[test]
    fn test_cpl_view_navigation_and_allowed_apps_edits() {
        let st = model::demo_mock_state(false);
        let mut view = CplView::new(CplPage::Status);
        assert_eq!(view.page, CplPage::Status);
        // Connected public network when firewall is off auto-expands
        assert!(view.is_net_expanded("public", &st, true));
        assert!(!view.is_net_expanded("private", &st, false));
        view.toggle_net_expand("public", true);
        assert!(!view.is_net_expanded("public", &st, true));

        view.show_page(CplPage::Apps, true);
        assert_eq!(view.page, CplPage::Apps);
        assert_eq!(view.history, vec![CplPage::Status]);
        view.edits.insert("app:NFUA Phone Link".into(), (true, false));
        let changed = view.changed_apps(&st);
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].0, "app:NFUA Phone Link");
        assert!(changed[0].1);

        view.go_back();
        assert_eq!(view.page, CplPage::Status);
        assert!(view.edits.is_empty());
    }

    #[test]
    fn test_adv_view_filters_and_sorting() {
        let st = model::demo_mock_state(true);
        let mut settings = Settings::default();
        let mut adv = AdvView::new(true);
        adv.select_node(AdvNode::Inbound);

        let all_rows = adv.visible_rows_for(&st, &settings);
        assert!(all_rows.len() >= 10);

        // Filter by state = disabled -> only NFUA Phone Link
        settings.filters.state = "disabled".into();
        let dis_rows = adv.visible_rows_for(&st, &settings);
        assert_eq!(dis_rows.len(), 1);
        assert_eq!(dis_rows[0].name, "NFUA Phone Link");
        assert!(adv.filter_suffix(&settings).contains("Disabled"));

        // Filter by group = Network discovery
        settings.filters = Default::default();
        settings.filters.group = "Network discovery".into();
        let grp_rows = adv.visible_rows_for(&st, &settings);
        assert_eq!(grp_rows.len(), 1);
        assert_eq!(grp_rows[0].name, "UPnP discovery replies");

        // Sort descending by name
        settings.filters = Default::default();
        adv.sort_col = 0;
        adv.sort_asc = false;
        let desc = adv.visible_rows_for(&st, &settings);
        assert!(desc.first().unwrap().name.to_lowercase() >= desc.last().unwrap().name.to_lowercase());
    }

    #[test]
    fn test_turn_on_plan_and_network_info_parsing() {
        let st = model::demo_mock_state(true);
        let mut info = HashMap::new();
        info.insert(
            "enp1s0".into(),
            NetInfo {
                name: "enp1s0".into(),
                networks: vec!["10.1.2.0/24".into()],
                addresses: vec!["10.1.2.50".into()],
                state: "UP".into(),
                gateway: "10.1.2.1".into(),
            },
        );
        let plan = turn_on_plan(&st, &[("Media Server".into(), "10.1.2.20".into())], &info);
        assert!(plan.iter().any(|p| p.key == "torrent"));
        assert!(plan.iter().any(|p| p.key == "upnp"));
        assert!(plan.iter().any(|p| p.key == "host:10.1.2.20"));
        assert!(plan.iter().any(|p| p.key == "gamestore"));
        assert!(plan.iter().any(|p| p.key == "lsd"));
    }

    fn make_listening_sockets(count: usize) -> Vec<ListeningSocket> {
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let (proto, port, addr, proc_name) = match i {
                0 => ("tcp", 22, "0.0.0.0", ""),
                1 => ("udp", 1716, "0.0.0.0", "python3"),
                2 => ("tcp", 1716, "0.0.0.0", "python3"),
                3 => ("udp", 3702, "10.1.2.50", "python3"),
                4 => ("udp", 3702, "239.255.255.250", "python3"),
                5 => ("udp", 5353, "224.0.0.251", "chrome"),
                6 => ("udp", 5353, "224.0.0.251", "steamwebhelper"),
                7 => ("udp", 5353, "0.0.0.0", ""),
                8 => ("tcp", 8766, "0.0.0.0", "python3"),
                9 => ("udp", 27036, "*", "steam"),
                10 => ("tcp", 27036, "0.0.0.0", "steam"),
                11 => ("udp", 36281, "0.0.0.0", "python3"),
                12 => ("udp", 40543, "*", "python3"),
                _ => ("tcp", 41000 + i as u16, "0.0.0.0", "service-worker"),
            };
            out.push(ListeningSocket {
                proto: proto.into(),
                address: addr.into(),
                port,
                process: proc_name.into(),
                pid: Some(1000 + i as u32),
                scope: "network".into(),
            });
        }
        out
    }

    #[test]
    fn test_table_geom_exact_invariants_across_scales() {
        use crate::ui_draw::{TableGeom, UiRect};
        for scale in [1.0f32, 2.0f32] {
            let bt = px(1, scale).max(1);
            let hdr_h = px(22, scale);
            let row_h = px(21, scale);
            let table_h = hdr_h + 13 * row_h + 3 * bt;
            let sb_w = px(14, scale);
            let outer = UiRect::new(px(100, scale), px(80, scale), px(640, scale), table_h);
            let g = TableGeom::compute(outer, hdr_h, bt, bt, sb_w, 0);

            assert_eq!(g.header.y, outer.y + bt);
            assert_eq!(g.header.h, hdr_h);
            assert_eq!(g.header_sep_y, g.header.bottom());
            assert_eq!(g.body.y, g.header_sep_y + bt);
            assert_eq!(g.body.h, 13 * row_h);
            assert_eq!(g.body.bottom(), outer.bottom() - bt);
            assert_eq!(g.body.right() + sb_w, outer.right() - bt);
            assert_eq!(g.vscroll.y, g.body.y);
            assert_eq!(g.vscroll.bottom(), g.body.bottom());
            assert_eq!(g.vscroll.right(), outer.right() - bt);
        }
    }

    #[test]
    fn test_listening_table_zero_overflow_below_border_and_scrollbar_at_1x_and_2x() {
        use crate::ui_draw::{MemSurface, PixelTarget};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = FirewallIcons::new();
        let st = model::demo_mock_state(false);
        let settings = Settings::default();
        let net_info = HashMap::new();
        let socks = make_listening_sockets(18);

        for (scale, is_light) in [(1.0f32, false), (2.0f32, false), (2.0f32, true)] {
            let pal = Palette::from_mode(is_light, "#0078d7");
            let mut surf = MemSurface::new(px(980, scale) as u32, px(720, scale) as u32);
            let mut view = CplView::new(CplPage::Troubleshoot);

            // Render at scroll=0, fractional mid-row scroll, and max scroll!
            let row_h = px(21, scale);
            for step in 0..3 {
                view.render(
                    &mut surf,
                    &mut text,
                    &mut icons,
                    &st,
                    &settings,
                    &net_info,
                    &socks,
                    None,
                    None,
                    None,
                    scale,
                    &pal,
                );
                let g = view.apps_table_geom;
                assert!(view.apps_max_scroll_y > 0, "18 rows must require scrolling");
                assert_eq!(g.vscroll.y, g.body.y);
                assert_eq!(g.vscroll.bottom(), g.body.bottom());

                // 1. ZERO pixels below bottom table border may be drawn by table rows!
                let check_y0 = g.outer.bottom();
                let check_y1 = (g.outer.bottom() + row_h * 2).min(surf.height() as i32);
                for py in check_y0..check_y1 {
                    for px_x in g.outer.x..g.outer.right() {
                        assert_eq!(
                            surf.pixel_rgb(px_x, py),
                            pal.cp_page,
                            "row overflow pixel detected below table bottom at ({px_x}, {py}), scale={scale}, step={step}, scroll={}",
                            view.apps_scroll_y
                        );
                    }
                }

                // 2. Bottom table border must be 100% intact across full width!
                let border_y = g.outer.bottom() - 1;
                for px_x in g.outer.x..g.outer.right() {
                    assert_eq!(
                        surf.pixel_rgb(px_x, border_y),
                        pal.border,
                        "table bottom border corrupted at ({px_x}, {border_y}), scale={scale}, step={step}"
                    );
                }

                // 3. Scrollbar track must contain ONLY track or thumb colors (zero text bleed!)
                for py in g.vscroll.y..g.vscroll.bottom() {
                    for px_x in g.vscroll.x..g.vscroll.right() {
                        let col = surf.pixel_rgb(px_x, py);
                        assert!(
                            col == pal.scroll_track
                                || col == pal.scroll_thumb
                                || col == pal.scroll_thumb_hover,
                            "non-scrollbar pixel {col:?} bled into scrollbar at ({px_x}, {py}), scale={scale}, step={step}"
                        );
                    }
                }

                if step == 0 {
                    view.apps_scroll_y = (row_h / 2).min(view.apps_max_scroll_y);
                } else if step == 1 {
                    view.apps_scroll_y = view.apps_max_scroll_y;
                }
            }
        }
    }

    #[test]
    fn test_allowed_apps_table_clipping_and_hit_bounds() {
        use crate::ui_draw::MemSurface;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = FirewallIcons::new();
        let mut st = model::demo_mock_state(true);
        // Add extra rules so Allowed apps has 18+ rows and scrolls
        if let Some(ref mut rules) = st.rules {
            for i in 0..14 {
                rules.push(FwRule {
                    id: format!("extra-{i}"),
                    name: format!("Extra Allowed Service {i:02} With Very Long Descriptive Title"),
                    group: "Allowed apps".into(),
                    description: String::new(),
                    direction: "in".into(),
                    action: "allow".into(),
                    protocol: "tcp".into(),
                    local_ports: format!("{}", 9000 + i),
                    remote_ports: String::new(),
                    local_addresses: Vec::new(),
                    remote_addresses: Vec::new(),
                    profiles: vec!["private".into()],
                    app: String::new(),
                    program: String::new(),
                    interface: String::new(),
                    origin: "rule".into(),
                    enabled: true,
                    status: "active".into(),
                    route: false,
                });
            }
        }
        let settings = Settings::default();
        let net_info = HashMap::new();
        let scale = 2.0f32;
        let pal = Palette::from_mode(false, "#0078d7");
        let mut surf = MemSurface::new(px(980, scale) as u32, px(720, scale) as u32);
        let mut view = CplView::new(CplPage::Apps);
        view.editing = true;

        let row_h = px(22, scale);
        for scroll in [0, row_h / 2, 10_000] {
            view.apps_scroll_y = scroll;
            view.render(
                &mut surf,
                &mut text,
                &mut icons,
                &st,
                &settings,
                &net_info,
                &[],
                None,
                None,
                None,
                scale,
                &pal,
            );
            let g = view.apps_table_geom;
            assert!(view.apps_max_scroll_y > 0);

            // Every AppRow / AppCheck HitEntry MUST stay strictly inside `[g.body.y, g.body.bottom())`
            let mut row_hits = 0usize;
            for h in &view.hits {
                if matches!(h.hit, CplHit::AppRow(_) | CplHit::AppCheck(_, _)) {
                    row_hits += 1;
                    assert!(
                        h.rect.y >= g.body.y
                            && h.rect.bottom() <= g.body.bottom()
                            && h.rect.x >= g.body.x
                            && h.rect.right() <= g.body.right(),
                        "App hit rect {:?} escaped table body {:?} at scroll={}",
                        h.rect,
                        g.body,
                        view.apps_scroll_y
                    );
                }
            }
            assert!(row_hits > 0);
        }
    }

    #[test]
    fn test_adv_rules_table_strict_clipping_hit_bounds_and_horizontal_scroll() {
        use crate::ui_draw::MemSurface;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = FirewallIcons::new();
        let mut st = model::demo_mock_state(true);
        if let Some(ref mut rules) = st.rules {
            for i in 0..24 {
                rules.push(FwRule {
                    id: format!("adv-extra-{i}"),
                    name: format!("Inbound Service Rule {i:02} — Extended Description"),
                    group: "Custom Services".into(),
                    description: String::new(),
                    direction: "in".into(),
                    action: if i % 3 == 0 { "deny".into() } else { "allow".into() },
                    protocol: "tcp".into(),
                    local_ports: format!("{}", 10000 + i),
                    remote_ports: String::new(),
                    local_addresses: Vec::new(),
                    remote_addresses: Vec::new(),
                    profiles: vec!["private".into(), "public".into()],
                    app: String::new(),
                    program: "/usr/bin/service".into(),
                    interface: String::new(),
                    origin: "rule".into(),
                    enabled: true,
                    status: "active".into(),
                    route: false,
                });
            }
        }
        let settings = Settings::default();
        let scale = 2.0f32;
        let pal = Palette::from_mode(false, "#0078d7");
        let mut surf = MemSurface::new(px(1200, scale) as u32, px(640, scale) as u32);
        let mut adv = AdvView::new(true);
        adv.select_node(AdvNode::Inbound);

        let row_h = px(21, scale);
        for (sy, sx) in [(0, 0), (row_h / 2, 120), (10_000, 300)] {
            adv.scroll_y = sy;
            adv.scroll_x = sx;
            adv.render(
                &mut surf,
                &mut text,
                &mut icons,
                &st,
                &live::LiveState::default(),
                &settings,
                None,
                None,
                scale,
                &pal,
            );
            let g = adv.table_geom;
            assert!(adv.max_scroll_y > 0, "expected vertical scrolling with 30+ rules");
            assert!(adv.max_scroll_x > 0, "expected horizontal scrolling across 12 columns");

            // 1. Every RuleRow hit rect MUST stay strictly inside `[g.body.y, g.body.bottom())`
            let mut row_hits = 0usize;
            for h in &adv.hits {
                if matches!(h.hit, AdvHit::RuleRow(_, _)) {
                    row_hits += 1;
                    assert!(
                        h.rect.y >= g.body.y
                            && h.rect.bottom() <= g.body.bottom()
                            && h.rect.x >= g.body.x
                            && h.rect.right() <= g.body.right(),
                        "RuleRow hit {:?} escaped table body {:?} at scroll=({},{})",
                        h.rect,
                        g.body,
                        adv.scroll_x,
                        adv.scroll_y
                    );
                }
            }
            assert!(row_hits > 0);

            // 2. Horizontal scrollbar track must contain ONLY scrollbar colors (zero bottom-row overflow!)
            for py in g.hscroll.y..g.hscroll.bottom() {
                for px_x in g.hscroll.x..g.hscroll.right() {
                    let col = surf.pixel_rgb(px_x, py);
                    assert!(
                        col == pal.scroll_track
                            || col == pal.scroll_thumb
                            || col == pal.scroll_thumb_hover,
                        "row pixel {col:?} leaked into horizontal scrollbar at ({px_x}, {py}), scroll=({},{})",
                        adv.scroll_x,
                        adv.scroll_y
                    );
                }
            }

            // 3. Vertical scrollbar track must contain ONLY scrollbar colors (zero right-edge text bleed!)
            for py in g.vscroll.y..g.vscroll.bottom() {
                for px_x in g.vscroll.x..g.vscroll.right() {
                    let col = surf.pixel_rgb(px_x, py);
                    assert!(
                        col == pal.scroll_track
                            || col == pal.scroll_thumb
                            || col == pal.scroll_thumb_hover,
                        "row pixel {col:?} leaked into vertical scrollbar at ({px_x}, {py}), scroll=({},{})",
                        adv.scroll_x,
                        adv.scroll_y
                    );
                }
            }

            // 4. Splitter column immediately left of middle pane must stay `pal.line` (zero left bleed!)
            let split_x = adv.middle_rect.x - 1;
            for py in g.body.y..g.body.bottom() {
                assert_eq!(
                    surf.pixel_rgb(split_x, py),
                    pal.line,
                    "horizontally scrolled row bled left across splitter at ({split_x}, {py}), sx={sx}"
                );
            }
        }
    }

    #[test]
    fn test_adv_quick_filters_and_live_search() {
        use crate::ui_adv::AdvQuickFilter;
        let st = model::demo_mock_state(true);
        let settings = Settings::default();
        let mut adv = AdvView::new(true);
        adv.select_node(AdvNode::Inbound);

        let all_n = adv.visible_rows_for(&st, &settings).len();
        assert!(all_n >= 10);

        adv.quick_filter = AdvQuickFilter::Tcp;
        let tcp_rows = adv.visible_rows_for(&st, &settings);
        assert!(!tcp_rows.is_empty());
        assert!(tcp_rows.iter().all(|r| r.protocol.to_ascii_uppercase().contains("TCP")));

        adv.quick_filter = AdvQuickFilter::All;
        adv.search_query = "upnp".into();
        let search_rows = adv.visible_rows_for(&st, &settings);
        assert!(!search_rows.is_empty());
        assert!(search_rows
            .iter()
            .all(|r| r.name.to_ascii_lowercase().contains("upnp")));
    }

    /// Regression (manual QA 2026-12-04): rule search and the Allowed apps search lower-cased
    /// only ASCII, so an upper-case Ukrainian query ("ВЕБ") never found "Веб-сервер".
    #[test]
    fn test_adv_search_and_sort_are_case_insensitive_for_ukrainian() {
        let mut st = model::demo_mock_state(true);
        let mut rules = st.rules.clone().unwrap_or_default();
        let base = rules[0].clone();
        for (id, name) in [("u1", "Веб-сервер розробки"), ("u2", "Ґанок"), ("u3", "абонент")] {
            let mut r = base.clone();
            r.id = id.into();
            r.name = name.into();
            r.direction = "in".into();
            rules.push(r);
        }
        st.rules = Some(rules);
        let settings = Settings::default();
        let mut adv = AdvView::new(true);
        adv.select_node(AdvNode::Inbound);

        for q in ["ВЕБ", "веб", "Веб-СЕРВЕР"] {
            adv.search_query = q.into();
            let rows = adv.visible_rows_for(&st, &settings);
            assert_eq!(rows.len(), 1, "query {q:?}");
            assert_eq!(rows[0].name, "Веб-сервер розробки");
        }
        adv.search_query = "ґАНОК".into();
        assert_eq!(adv.visible_rows_for(&st, &settings).len(), 1);

        // Name sort must ignore case for Cyrillic too: "абонент" sorts before "Веб..." and "Ґанок".
        adv.search_query.clear();
        let names: Vec<String> = model::sorted_rule_rows(adv.visible_rows_for(&st, &settings), 0, true)
            .into_iter()
            .map(|r| r.name)
            .filter(|n| !n.is_ascii())
            .collect();
        assert_eq!(names, ["абонент", "Веб-сервер розробки", "Ґанок"]);
    }

    /// Regression (manual QA 2026-12-04): the Allowed apps filter lower-cased only ASCII.
    #[test]
    fn test_allowed_apps_search_matches_ukrainian_any_case() {
        let mut st = model::demo_mock_state(true);
        for p in st.profiles.iter_mut() {
            if p.name == "Torrent Client" {
                p.description = "Вхідні з'єднання торент-клієнта".into();
            }
        }
        let rows = |q: &str| -> Vec<String> {
            let q_low = q.trim().to_lowercase();
            model::allowed_apps(&st)
                .into_iter()
                .filter(|a| ui_cpl::app_matches_query(a, &q_low))
                .map(|a| a.name)
                .collect()
        };
        assert_eq!(rows("ТОРЕНТ"), ["Torrent Client"]);
        assert_eq!(rows("торент"), ["Torrent Client"]);
        assert!(rows("STREAM").iter().any(|n| n == "Game Store Streaming"));
    }

    #[test]
    fn test_c6_overview_renders_cleanly_at_100_150_200_scales() {
        use crate::ui_draw::MemSurface;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = FirewallIcons::new();
        let st_on = model::demo_mock_state(true);
        let st_off = model::demo_mock_state(false);
        let settings = Settings::default();
        let net_info = HashMap::new();

        for &(w, h, scale, is_light) in &[
            (1020, 680, 1.0f32, false),
            (1280, 720, 1.5f32, false),
            (1920, 1080, 2.0f32, true),
        ] {
            let pal = Palette::from_mode(is_light, "#3898ff");
            let mut surf = MemSurface::new(px(w, scale) as u32, px(h, scale) as u32);
            let mut view = CplView::new(CplPage::Status);
            for st in [&st_on, &st_off] {
                view.render(
                    &mut surf,
                    &mut text,
                    &mut icons,
                    st,
                    &settings,
                    &net_info,
                    &[],
                    None,
                    None,
                    None,
                    scale,
                    &pal,
                );
                assert!(view.hits.iter().any(|h| matches!(h.hit, CplHit::ToggleSwitch)));
                assert!(view.hits.iter().any(|h| matches!(h.hit, CplHit::AddRule)));
            }
        }
    }

    #[test]
    fn test_idle_poll_timeout_sleeps_forever_without_pending_reload() {
        let now = Instant::now();
        assert_eq!(idle_poll_timeout_ms(None, now), -1, "idle loop must not tick");
        assert_eq!(idle_poll_timeout_ms(Some(now), now), 0);
        assert_eq!(idle_poll_timeout_ms(Some(now - Duration::from_secs(1)), now), 0, "overdue = now");
        let t = idle_poll_timeout_ms(Some(now + Duration::from_millis(250)), now);
        assert!((249..=250).contains(&t), "debounce wait {t}");
    }

    #[test]
    fn test_wake_pipe_wakes_poll_and_drains() {
        let wp = WakePipe::new().expect("pipe2");
        wake_main_loop();
        wake_main_loop();
        let mut pfd = libc::pollfd { fd: wp.read_fd, events: libc::POLLIN, revents: 0 };
        let n = unsafe { libc::poll(&mut pfd, 1, 1000) };
        assert_eq!(n, 1, "a worker wake must end the poll");
        wp.drain();
        pfd.revents = 0;
        let n = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert_eq!(n, 0, "drained pipe is quiet again");
        drop(wp);
        assert_eq!(WAKE_FD.load(Ordering::SeqCst), -1);
        wake_main_loop(); // no loop: harmless no-op
    }

    #[test]
    fn test_spawn_reaped_leaves_no_zombie_and_missing_tool_is_harmless() {
        spawn_reaped("/nonexistent/nfua-firewall-helper");
        // `true` exits at once; the reaper thread must collect it.
        let before = zombie_children();
        spawn_reaped("true");
        let deadline = Instant::now() + Duration::from_secs(5);
        while zombie_children() > before && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(100));
        assert!(zombie_children() <= before, "launched helper left a zombie");
    }

    fn zombie_children() -> usize {
        let me = std::process::id().to_string();
        let Ok(rd) = fs::read_dir("/proc") else { return 0 };
        rd.flatten()
            .filter_map(|e| fs::read_to_string(e.path().join("stat")).ok())
            .filter(|st| {
                let Some(close) = st.rfind(')') else { return false };
                let mut f = st[close + 1..].split_whitespace();
                let state = f.next();
                let ppid = f.next();
                state == Some("Z") && ppid == Some(me.as_str())
            })
            .count()
    }

    #[test]
    fn test_port_badge_truncates_by_characters_not_bytes() {
        use crate::ui_cpl::short_port_badge;
        assert_eq!(short_port_badge("80/tcp|443/tcp"), "80/tcp, 443/tcp");
        // A non-ASCII profile used to panic: byte 21 fell inside a two-byte letter.
        let cyr = "порт|порт|порт|порт|порт|порт";
        let s = short_port_badge(cyr);
        assert_eq!(s.chars().count(), 22);
        assert!(s.ends_with('\u{2026}'));
        let exact: String = "x".repeat(22);
        assert_eq!(short_port_badge(&exact), exact, "22 characters fit without an ellipsis");
        assert_eq!(short_port_badge(""), "");
    }

    #[test]
    fn test_adv_three_pane_layout_survives_tiny_windows() {
        use nfua_common_rs::scrollbar::clamp_len;
        // These used to be `.clamp(px(150), w / 2)`, which panics once w / 2 < 150 px.
        for w in [0, 1, 50, 120, 299, 300, 640, 3840] {
            for scale in [1.0f32, 2.0] {
                let left = clamp_len(px(220, scale), px(150, scale), w / 2);
                let right = clamp_len(px(260, scale), px(160, scale), w / 3);
                assert!(left >= 1 && right >= 1);
                if w / 2 >= px(150, scale) {
                    assert!(left >= px(150, scale) && left <= w / 2);
                }
            }
        }
    }

    #[test]
    fn test_do_action_arg_accepts_only_refresh() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(do_action_arg(&v(&["--do", "refresh"])), Ok("refresh"));
        assert!(do_action_arg(&v(&["--do"])).is_err());
        assert!(do_action_arg(&v(&["--do", "refresh", "x"])).is_err());
        assert!(do_action_arg(&v(&["--do", "reset\nQUIT"])).is_err(), "no IPC line injection");
    }

    #[test]
    fn test_corner_style_rounded_and_sharp_hero_and_apps() {
        use crate::theme::CornerStyle;
        use crate::ui_draw::MemSurface;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = FirewallIcons::new();
        let st_on = model::demo_mock_state(true);
        let st_off = model::demo_mock_state(false);
        let settings = Settings::default();
        let net_info = HashMap::new();

        for is_light in [false, true] {
            for corners in [CornerStyle::Rounded, CornerStyle::Sharp] {
                let pal = Palette::from_mode_with_corners(is_light, "#3898ff", corners);
                assert_eq!(pal.corner_style, corners);
                if corners == CornerStyle::Sharp {
                    assert_eq!(pal.tok.r_card, 0);
                    assert_eq!(pal.tok.r_pill, 0);
                } else {
                    assert!(pal.tok.r_card > 0);
                }
                let scale = 2.0f32;
                let mut surf = MemSurface::new(px(1020, scale) as u32, px(680, scale) as u32);
                let mut view = CplView::new(CplPage::Status);
                for st in [&st_on, &st_off] {
                    view.render(
                        &mut surf,
                        &mut text,
                        &mut icons,
                        st,
                        &settings,
                        &net_info,
                        &[],
                        None,
                        None,
                        None,
                        scale,
                        &pal,
                    );
                    assert!(view.hits.iter().any(|h| matches!(h.hit, CplHit::ToggleSwitch)));
                    assert!(view.hits.iter().any(|h| matches!(h.hit, CplHit::AddRule)));
                    // Hero card top-left corner pixel: Sharp paints border, Rounded leaves cp_page
                    let nav_w = view.content_rect.x;
                    let hero_x = nav_w + px(24, scale);
                    let hero_y = px(18, scale) + px(32, scale) + px(14, scale);
                    let corner_px = surf.pixel_rgb(hero_x, hero_y);
                    if corners == CornerStyle::Sharp {
                        assert_ne!(corner_px, pal.cp_page, "sharp hero card corner must be drawn");
                    } else {
                        assert_eq!(corner_px, pal.cp_page, "rounded hero card outer corner must remain canvas");
                    }
                }

                let mut apps_view = CplView::new(CplPage::Apps);
                apps_view.editing = true;
                apps_view.render(
                    &mut surf,
                    &mut text,
                    &mut icons,
                    &st_on,
                    &settings,
                    &net_info,
                    &[],
                    None,
                    None,
                    None,
                    scale,
                    &pal,
                );
                assert!(apps_view.hits.iter().any(|h| matches!(h.hit, CplHit::AppsOk)));
                assert!(apps_view.hits.iter().any(|h| matches!(h.hit, CplHit::AppsCancel)));
                assert!(apps_view.hits.iter().any(|h| matches!(h.hit, CplHit::AppRow(_))));
            }
        }
    }

    #[test]
    fn test_adv_card_wrapped_rules_table_badges_and_bottom_actions() {
        use crate::theme::CornerStyle;
        use crate::ui_draw::MemSurface;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = FirewallIcons::new();
        let st = model::demo_mock_state(true);
        let settings = Settings::default();
        let scale = 2.0f32;

        for corners in [CornerStyle::Rounded, CornerStyle::Sharp] {
            let pal = Palette::from_mode_with_corners(false, "#3898ff", corners);
            let mut surf = MemSurface::new(px(1220, scale) as u32, px(680, scale) as u32);
            let mut adv = AdvView::new(true);
            adv.select_node(AdvNode::Inbound);
            adv.render(&mut surf, &mut text, &mut icons, &st, &live::LiveState::default(), &settings, None, None, scale, &pal);

            let first_id = adv
                .visible_row_cache
                .iter()
                .find(|r| !r.readonly)
                .expect("at least one editable rule")
                .id
                .clone();
            adv.selected_ids.insert(first_id);
            adv.render(&mut surf, &mut text, &mut icons, &st, &live::LiveState::default(), &settings, None, None, scale, &pal);

            assert!(adv.hits.iter().any(|h| matches!(&h.hit, AdvHit::Toolbar(k) if k == "new")));
            assert!(adv.hits.iter().any(|h| matches!(&h.hit, AdvHit::Toolbar(k) if k == "delete")));
            assert!(adv.hits.iter().any(|h| matches!(&h.hit, AdvHit::Toolbar(k) if k == "export_list")));
            assert!(adv.hits.iter().any(|h| matches!(&h.hit, AdvHit::Toolbar(k) if k == "properties")));

            adv.select_node(AdvNode::MonitorFw);
            adv.render(&mut surf, &mut text, &mut icons, &st, &live::LiveState::default(), &settings, None, None, scale, &pal);
            assert!(!adv.visible_row_cache.is_empty());
        }
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_node_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = FirewallIcons::new();
        let pal = Palette::resolve("light");
        let settings = Settings::default();
        let st = fallback_state("test");
        let mut adv = AdvView::new(true);
        adv.select_node(AdvNode::Outbound);
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons.clear();
            let w = px(1220, ch.new) as u32;
            let h = px(680, ch.new) as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            adv.render(
                &mut surf,
                &mut text,
                &mut icons,
                &st,
                &live::LiveState::default(),
                &settings,
                None,
                None,
                ch.new,
                &pal,
            );
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(adv.node, AdvNode::Outbound);
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(conn, win.root, win.window, scale)"));
        assert!(code.contains("win_scale.on_event(&self.conn, &ev)"));
    }
}

