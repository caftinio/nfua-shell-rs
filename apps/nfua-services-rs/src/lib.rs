//! `nfua-services-rs`: Modern native Rust Service Manager for NFUA OS.
//!
//! Features:
//! - Sleek dark/light card & pill UI (`#181a1f` canvas, `#22252a` cards, `#14161b` chrome,
//!   `#32363e` hairlines in dark mode; `#f5f6f8` / `#ffffff` / `#dfe3e8` in light mode)
//! - Modern top chrome bar with live count summary pills (`Running`, `Failed`, `Stopped`),
//!   rounded live search (`Ctrl+F`), scope & status filter pills (`All | Running | Failed |
//!   Stopped | System | User`), and crisp `Refresh` (`F5`)
//! - Sleek `34 lpx` service table + rich right-hand inspector drawer (`~320 lpx`) with PID,
//!   memory usage, prominent action pills (`Start`, `Stop`, `Restart`, `Properties`), Startup
//!   Type segmented selector, and monospace dark Recent Journal Logs preview (`journalctl -n 8`)
//! - Native `zbus` systemd D-Bus client (`org.freedesktop.systemd1`, system + user scopes,
//!   polkit `ALLOW_INTERACTIVE_AUTHORIZATION`, live signal subscriptions)
//! - Modernized 4-tab Service Properties modal (`General`, `Log On`, editable `Recovery`, `Dependencies`)
//! - Full-control safety model: hard blocks ONLY for instant session-breakers (`lightdm`, `dbus`,
//!   `logind`, `polkit`, `user@uid`, unguarded `nfua-power`), red danger warnings + typed name
//!   confirmation for critical services, strict read-only gate in agent sessions
//! - Computer Management `--embed-into SLOT [--embed-top TOP]` X11 embedding
//! - Zero-flicker MIT-SHM, drift-free `WindowGeomStore`, `CursorManager`, `WheelCoalescer`,
//!   `ClipboardManager`, `F1` About via `dialogs::show_about_dialog` (strict 90° 3×3 NFUA emblem).

mod draw;
mod embed;
mod icons;
mod model;
mod palette;
mod props_dialog;
mod protect;
mod sysbus;
mod ui;
mod wake;

use std::cell::Cell;
use std::env;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config::{self, ConfigStore};
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::protected;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gravity,
    KeyButMask, PropMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::embed::{parse_embed_args, EmbedMsg, EmbedSpec, EmbedWire};
use crate::icons::{Glyph, IconCache};
use crate::model::{
    changes_log_path, current_username, export_services_to_file, fill_packages, match_service,
    read_journal_tail, running_dependents, scan, ChangeExtra, Changes, ScanResult, Service,
    APP_NAME, FILES_DIR,
};
use crate::palette::Palette;
use crate::props_dialog::{
    show_message_modal, show_properties_modal, MessageModalOpts, MessageOutcome, PropsAction,
};
use crate::protect::{change_gate, Scope};
use crate::sysbus::Manager;
use crate::ui::{
    render_main_window, tr_text, visible_selection, visible_services, FocusPane, FrameLayout,
    HitTarget, ScopeFilter, StatusFilter, UiState, ViewMode, ROW_H_LOGICAL,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;

const HELP_TEXT: &str = r#"Services for this desktop (the Run box command `services` opens it).

    nfua-services                   open Services, or bring the open window to the front
    nfua-services --select SERVICE  open it on a service (unit name, with or without .service,
                                    or its display name)
    nfua-services --list [--json] [--system | --user]
                                    every service with Name, Description, Status, Startup Type,
                                    Log On As, protection and allowed actions (read-only)
    nfua-services --status          JSON: running, pid, visible, counts, theme fields
    nfua-services --get KEY | --set KEY=VALUE | --keys | --do refresh
    nfua-services --quit            close the open window
    nfua-services --standalone      open without single-instance hand-over
    nfua-services --embed-into XID [--embed-top XID]

Exit codes: 0 done, 1 refused / nothing matches / not readable, 2 usage.
Read-only from the command line: a service is started, stopped, paused or changed only when the
user clicks in the window; every change is written to ~/.local/share/nfua/services/changes.log."#;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    wake::signal_wake();
}

/// True once SIGTERM / SIGINT asked the app to quit (modal dialogs close at once too).
pub(crate) fn stop_requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

type BgTx = wake::WakingSender<BgEvent>;

fn build_key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "Theme: follow the shell (apps key), or pin Dark / Light",
        ),
    );
    keys.insert(
        "actions_pane",
        KeySpec::bool(true, "Inspector drawer on the right"),
    );
    keys.insert(
        "view",
        KeySpec::word(
            "extended",
            &["extended", "standard"],
            "View density (extended or standard)",
        ),
    );
    keys.insert(
        "refresh",
        KeySpec::Action {
            help: "read every service again (Refresh)".into(),
        },
    );
    keys
}

fn settings_path() -> PathBuf {
    paths::config_dir(FILES_DIR)
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join("settings.json")
}

fn socket_path() -> PathBuf {
    ipc::socket_path(APP_NAME, false)
}

fn default_settings_map() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("theme".into(), json!("follow"));
    m.insert("actions_pane".into(), json!(true));
    m.insert("view".into(), json!("extended"));
    m
}

fn theme_status_fields(setting: &str) -> Map<String, Value> {
    let snap = theme::current_theme();
    let effective = match setting {
        "dark" => "dark",
        "light" => "light",
        _ => snap.apps_mode.as_str(),
    };
    let mut m = Map::new();
    m.insert("theme".into(), json!(effective));
    m.insert("theme_setting".into(), json!(setting));
    m.insert("accent".into(), json!(snap.accent));
    m.insert("has_light".into(), json!(true));
    m.insert("shell_theme".into(), json!(snap.shell_mode.as_str()));
    m.insert("apps_theme".into(), json!(snap.apps_mode.as_str()));
    m
}

fn effective_is_light(setting: &str, override_opt: Option<&str>) -> (bool, String) {
    let snap = theme::current_theme();
    let mode_str = override_opt.unwrap_or(setting);
    let light = match mode_str {
        "light" => true,
        "dark" => false,
        _ => snap.apps_mode == ThemeMode::Light,
    };
    (light, snap.accent)
}

fn run_list_cli(args: &[String]) -> i32 {
    let mut want_json = false;
    let mut want_sys = false;
    let mut want_usr = false;
    for a in args {
        match a.as_str() {
            "--json" => want_json = true,
            "--system" => want_sys = true,
            "--user" => want_usr = true,
            other => {
                eprintln!("{APP_NAME}: unknown option {other} for --list");
                return 2;
            }
        }
    }
    if !want_sys && !want_usr {
        want_sys = true;
        want_usr = true;
    }

    let sys_mgr = Manager::new(Scope::System);
    let usr_mgr = Manager::new(Scope::User);
    let sc = scan(&sys_mgr, &usr_mgr, true);

    let keep_scope = |s: Scope| match s {
        Scope::System => want_sys,
        Scope::User => want_usr,
    };
    let filtered: Vec<&Service> = sc.services.iter().filter(|s| keep_scope(s.scope)).collect();
    let mut errors = Map::new();
    for (k, v) in &sc.errors {
        if (k == "system" && want_sys) || (k == "user" && want_usr) {
            errors.insert(k.clone(), json!(v));
        }
    }

    if want_json {
        let out = json!({
            "counts": sc.counts(),
            "errors": errors,
            "took": (sc.took_secs * 1000.0).round() / 1000.0,
            "services": filtered.iter().map(|s| s.as_json()).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        for (scope, heading) in [
            (Scope::System, "Services (Local)".to_string()),
            (Scope::User, format!("Services (User: {})", current_username())),
        ] {
            if !keep_scope(scope) {
                continue;
            }
            println!("{heading}");
            for s in filtered.iter().filter(|x| x.scope == scope) {
                let mut tags = String::new();
                if s.protected.is_some() {
                    tags.push_str("  [warning]");
                }
                if !s.blocks.is_empty() {
                    let ks: Vec<&str> = s.blocks.keys().map(|k| k.as_str()).collect();
                    tags.push_str(&format!("  [blocked: {}]", ks.join(",")));
                }
                let disp: String = s.display.chars().take(44).collect();
                let lo: String = s.logon().chars().take(18).collect();
                println!(
                    "  {:<44} {:<8} {:<26} {:<18} {}{}",
                    disp,
                    s.status(),
                    s.startup(),
                    lo,
                    s.name,
                    tags
                );
            }
        }
        for (k, v) in &errors {
            eprintln!("error ({k}): {}", v.as_str().unwrap_or(""));
        }
    }

    let wanted_scopes = (want_sys as usize) + (want_usr as usize);
    if errors.len() == wanted_scopes {
        1
    } else {
        0
    }
}

struct LaunchOpts {
    select: Option<String>,
    standalone: bool,
    theme_override: Option<String>,
    embed: Option<EmbedSpec>,
    open_props: bool,
    props_tab: usize,
}

fn parse_launch(raw_args: &[String]) -> Result<LaunchOpts, (i32, Option<String>)> {
    let (embed, args) =
        parse_embed_args(raw_args).map_err(|e| (2, Some(format!("{APP_NAME}: {e}"))))?;

    if matches!(args.first().map(|s| s.as_str()), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return Err((0, None));
    }

    let keys = build_key_table();
    let cfg_path = settings_path();
    let sock = socket_path();

    if let Some(first) = args.first().map(|s| s.as_str()) {
        if cli::HOOKS.contains(&first) || first == "--version" || first == "-V" {
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            if let Some(code) = cli::run_hooks(
                &args,
                APP_NAME,
                &keys,
                Some(sock.as_path()),
                &cfg_path,
                true,
                || {
                    let mut st = Map::new();
                    st.insert("visible".into(), json!(false));
                    let data = config::read(&cfg_path);
                    let setting = data
                        .get("theme")
                        .and_then(|v| v.as_str())
                        .unwrap_or("follow");
                    for (k, v) in theme_status_fields(setting) {
                        st.insert(k, v);
                    }
                    st
                },
                || ipc::lock_pid(APP_NAME),
                &mut stdout,
                &mut stderr,
            ) {
                return Err((code, None));
            }
        }
        if first == "--list" {
            let code = run_list_cli(&args[1..]);
            return Err((code, None));
        }
        if first == "--quit" {
            let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
            return Err((0, None));
        }
    }

    let mut opts = LaunchOpts {
        select: None,
        standalone: false,
        theme_override: None,
        embed,
        open_props: false,
        props_tab: 0,
    };

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => opts.standalone = true,
            "--select" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((
                        2,
                        Some(format!("{APP_NAME}: --select needs a service name")),
                    ));
                };
                opts.select = Some(val.clone());
                i += 1;
            }
            "--theme" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((
                        2,
                        Some(format!("{APP_NAME}: --theme needs dark|light|follow")),
                    ));
                };
                opts.theme_override = Some(val.to_ascii_lowercase());
                i += 1;
            }
            "--properties" => {
                opts.open_props = true;
            }
            "--props-tab" => {
                if let Some(val) = args.get(i + 1) {
                    opts.props_tab = val.parse().unwrap_or(0);
                    i += 1;
                }
            }
            other => {
                return Err((
                    2,
                    Some(format!("{APP_NAME}: unknown argument {other} (see --help)")),
                ));
            }
        }
        i += 1;
    }

    Ok(opts)
}

#[derive(Debug)]
enum BgEvent {
    BusSignal(Scope),
    ScanDone(ScanResult),
    PackagesFilled(Vec<(String, String, String)>),
    JournalLoaded {
        unit_id: String,
        dry_run: bool,
        lines: Vec<String>,
    },
}

fn spawn_bus_watcher(mgr: Arc<Manager>, tx: BgTx) {
    if env::var("NFUA_SERVICES_NO_WATCH")
        .ok()
        .is_some_and(|v| !v.is_empty())
    {
        return;
    }
    thread::spawn(move || {
        let Ok(conn) = mgr.connect() else {
            return;
        };
        let _ = mgr.subscribe();
        // Only systemd's own signals. A bare "type=signal" rule received every broadcast on
        // the bus (NetworkManager, UPower, … PropertiesChanged) and rescanned all services
        // about 4×/s on an idle desktop.
        let Ok(rule) = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(sysbus::DEST)
            .and_then(|b| b.path_namespace(sysbus::PATH))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, None) else {
            return;
        };
        for msg in iter {
            if STOP.load(Ordering::Relaxed) {
                break;
            }
            let Ok(m) = msg else { break };
            let hdr = m.header();
            let member = hdr.member().map(|n| n.as_str()).unwrap_or_default();
            let path = hdr.path().map(|p| p.as_str()).unwrap_or_default();
            let unit_arg = match member {
                "UnitNew" | "UnitRemoved" | "JobRemoved" => {
                    signal_unit_name(&m, member).unwrap_or_default()
                }
                _ => String::new(),
            };
            if bus_signal_wants_rescan(member, path, &unit_arg)
                && tx.send(BgEvent::BusSignal(mgr.scope)).is_err()
            {
                break;
            }
        }
    });
}

/// Unit name carried by `UnitNew` / `UnitRemoved` (`so`) or `JobRemoved` (`uoss`).
fn signal_unit_name(m: &zbus::Message, member: &str) -> Option<String> {
    let body = m.body();
    match member {
        "UnitNew" | "UnitRemoved" => body
            .deserialize::<(String, zbus::zvariant::OwnedObjectPath)>()
            .ok()
            .map(|t| t.0),
        "JobRemoved" => body
            .deserialize::<(u32, zbus::zvariant::OwnedObjectPath, String, String)>()
            .ok()
            .map(|t| t.2),
        _ => None,
    }
}

/// Does a systemd signal change what the Services list shows? Only `.service` units count:
/// timers, scopes, mounts and devices change often on a busy desktop and are never listed.
/// An unknown / undecodable unit name counts (a needless rescan beats a stale list).
fn bus_signal_wants_rescan(member: &str, path: &str, unit: &str) -> bool {
    match member {
        "UnitFilesChanged" | "Reloading" => true,
        "UnitNew" | "UnitRemoved" | "JobRemoved" => unit.is_empty() || unit.ends_with(".service"),
        // Unit object paths escape '.' as `_2e`: …/unit/cups_2eservice
        "PropertiesChanged" => path.ends_with("_2eservice"),
        _ => false,
    }
}

fn spawn_journal_fetch(
    unit_id: String,
    scope: Scope,
    unit_name: String,
    is_fake: bool,
    tx: BgTx,
) {
    thread::spawn(move || {
        // Always answer (even if the read panics), or the one-at-a-time gate would stay shut.
        let (dry_run, lines) = std::panic::catch_unwind(|| {
            read_journal_tail(scope, &unit_name, 8, is_fake)
        })
        .unwrap_or((false, Vec::new()));
        let _ = tx.send(BgEvent::JournalLoaded {
            unit_id,
            dry_run,
            lines,
        });
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragState {
    None,
    SplitInspector,
    VScroll { grab_off: i32 },
    LogVScroll { grab_off: i32 },
}

fn build_overflow_menu(ui: &UiState, theme_setting: &str) -> Vec<MenuItem> {
    vec![
        MenuItem::action("toggle_pane", i18n::tr("Inspector Drawer")).with_mark(
            if ui.show_inspector {
                MenuMark::Check
            } else {
                MenuMark::None
            },
        ),
        MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
        MenuItem::action("export", i18n::tr("Export List...")),
        MenuItem::Separator,
        MenuItem::submenu(
            i18n::tr("Theme"),
            vec![
                MenuItem::action("theme_follow", i18n::tr("Follow the Shell")).with_mark(
                    if theme_setting == "follow" {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::action("theme_dark", i18n::tr("Dark")).with_mark(
                    if theme_setting == "dark" {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::action("theme_light", i18n::tr("Light")).with_mark(
                    if theme_setting == "light" {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                ),
            ],
        ),
        MenuItem::Separator,
        MenuItem::action("about", i18n::tr("About Services")).with_shortcut("F1"),
        MenuItem::action("exit", i18n::tr("Exit")).with_shortcut("Ctrl+Q"),
    ]
}

fn build_row_context_menu(sel: &Service) -> Vec<MenuItem> {
    let al = sel.allowed();
    vec![
        MenuItem::action("start", i18n::tr("Start")).with_enabled(al["start"].0),
        MenuItem::action("stop", i18n::tr("Stop")).with_enabled(al["stop"].0),
        MenuItem::action("pause", i18n::tr("Pause")).with_enabled(al["pause"].0),
        MenuItem::action("resume", i18n::tr("Resume")).with_enabled(al["resume"].0),
        MenuItem::action("restart", i18n::tr("Restart")).with_enabled(al["restart"].0),
        MenuItem::Separator,
        MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
        MenuItem::Separator,
        MenuItem::action("properties", i18n::tr("Properties / Recovery")).with_shortcut("Enter"),
        MenuItem::Separator,
        MenuItem::action("copy_unit", i18n::tr("Copy Unit Name")).with_shortcut("Ctrl+C"),
        MenuItem::action("help", i18n::tr("Help")).with_shortcut("F1"),
    ]
}

fn window_root_origin(conn: &RustConnection, win: Window, root: Window) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}

fn keysym_to_char(ks: u32) -> Option<char> {
    if (0x20..=0x7e).contains(&ks) {
        char::from_u32(ks)
    } else {
        None
    }
}

struct AppCtx {
    sys_mgr: Arc<Manager>,
    usr_mgr: Arc<Manager>,
    changes: Changes,
    scan_res: ScanResult,
    scans: u64,
    events: u64,
    scanning: bool,
    cfg: ConfigStore,
    keys: KeyTable,
    theme_override: Option<String>,
    ui: UiState,
    layout: FrameLayout,
    /// At most one `journalctl` runs at a time; a newer request waits here (latest wins), so
    /// holding Down over 300 rows never forks 300 processes at once.
    journal_gate: JournalGate,
}

/// One journal tail request: (unit id, scope, unit name, stand-in manager).
type JournalReq = (String, Scope, String, bool);

#[derive(Debug, Default)]
struct JournalGate {
    in_flight: bool,
    pending: Option<JournalReq>,
}

impl JournalGate {
    /// Returns the request to start now, or `None` if it was queued behind a running one.
    fn request(&mut self, req: JournalReq) -> Option<JournalReq> {
        if self.in_flight {
            self.pending = Some(req);
            None
        } else {
            self.in_flight = true;
            Some(req)
        }
    }

    /// A fetch finished: returns the queued request to start next, if any.
    fn finished(&mut self) -> Option<JournalReq> {
        self.in_flight = false;
        let next = self.pending.take()?;
        self.in_flight = true;
        Some(next)
    }
}

impl AppCtx {
    fn current_service(&self) -> Option<&Service> {
        visible_selection(&self.scan_res.services, &self.ui)
    }

    fn theme_setting(&self) -> String {
        self.cfg
            .data
            .get("theme")
            .and_then(|v| v.as_str())
            .unwrap_or("follow")
            .to_string()
    }

    fn palette(&self) -> Palette {
        let (light, accent) =
            effective_is_light(&self.theme_setting(), self.theme_override.as_deref());
        Palette::for_mode(light, &accent)
    }

    fn scope_error(&self) -> Option<&str> {
        match self.ui.scope_filter {
            ScopeFilter::System => self.scan_res.errors.get("system").map(|s| s.as_str()),
            ScopeFilter::User | ScopeFilter::Shell => {
                self.scan_res.errors.get("user").map(|s| s.as_str())
            }
            ScopeFilter::All => self
                .scan_res
                .errors
                .get("system")
                .or_else(|| self.scan_res.errors.get("user"))
                .map(|s| s.as_str()),
        }
    }

    fn status_map(&self, visible: bool, watching: bool) -> Map<String, Value> {
        let mut st = Map::new();
        st.insert("visible".into(), json!(visible));
        st.insert("scans".into(), json!(self.scans));
        st.insert("events".into(), json!(self.events));
        st.insert("node".into(), json!(self.ui.scope_filter.as_node_str()));
        st.insert("selected".into(), json!(self.ui.selected_id));
        st.insert("counts".into(), self.scan_res.counts());
        st.insert("errors".into(), json!(self.scan_res.errors));
        st.insert("view".into(), json!(self.ui.view.as_str()));
        st.insert("actions_pane".into(), json!(self.ui.show_inspector));
        st.insert("watching".into(), json!(watching));
        st.insert(
            "changes_allowed".into(),
            json!({
                "system": change_gate(self.sys_mgr.is_fake()).is_none(),
                "user": change_gate(self.usr_mgr.is_fake()).is_none(),
            }),
        );
        // Verify PID 1 protection status via shared `nfua_common_rs::protected`
        st.insert(
            "protected_pid1".into(),
            json!(protected::is_protected(1)),
        );
        for (k, v) in theme_status_fields(&self.theme_setting()) {
            st.insert(k, v);
        }
        st
    }

    fn select_by_query(&mut self, query: &str) -> Option<String> {
        let matched = match_service(&self.scan_res.services, query)?.clone();
        self.ui.status_filter = StatusFilter::All;
        match (self.ui.scope_filter, matched.scope) {
            (ScopeFilter::System, Scope::User) => self.ui.scope_filter = ScopeFilter::User,
            (ScopeFilter::User, Scope::System) => self.ui.scope_filter = ScopeFilter::System,
            (ScopeFilter::Shell, _) if !matched.is_shell => {
                self.ui.scope_filter = ScopeFilter::All;
            }
            _ => {}
        }
        self.ui.selected_id = Some(matched.id());
        if visible_selection(&self.scan_res.services, &self.ui).is_none() {
            // The live search hides the requested service: clear it so the selection shows.
            self.ui.search_query.clear();
        }
        Some(matched.id())
    }

    fn ensure_selection_visible(&mut self, scale: f32) {
        let rows = visible_services(&self.scan_res.services, &self.ui);
        let Some(ref id) = self.ui.selected_id else {
            return;
        };
        let Some(idx) = rows.iter().position(|s| s.id() == *id) else {
            return;
        };
        let row_h = ((ROW_H_LOGICAL as f32) * scale).round() as i32;
        let row_h = row_h.max(28);
        let vp_h = self.layout.table_body_rect.h.max(row_h);
        let y_top = idx as i32 * row_h;
        let y_bot = y_top + row_h;
        if y_top < self.ui.scroll_y {
            self.ui.scroll_y = y_top;
        } else if y_bot > self.ui.scroll_y + vp_h {
            self.ui.scroll_y = (y_bot - vp_h).max(0);
        }
    }

    fn request_journal_for_selected(&mut self, tx: &BgTx, force: bool) {
        let Some(sv) = self.current_service().cloned() else {
            self.ui.journal.unit_id.clear();
            self.ui.journal.lines.clear();
            self.ui.journal.loading = false;
            return;
        };
        let id = sv.id();
        if !force && self.ui.journal.unit_id == id {
            return;
        }
        let is_fake = match sv.scope {
            Scope::System => self.sys_mgr.is_fake(),
            Scope::User => self.usr_mgr.is_fake(),
        };
        self.ui.journal.unit_id = id.clone();
        self.ui.journal.loading = true;
        self.ui.journal.dry_run = false;
        self.ui.journal.lines.clear();
        self.ui.journal.scroll = 0;
        if let Some((id, scope, name, fake)) = self.journal_gate.request((id, sv.scope, sv.name, is_fake)) {
            spawn_journal_fetch(id, scope, name, fake, tx.clone());
        }
    }

    fn apply_setting(&mut self, key: &str, val: Value) -> Result<(), String> {
        let mut ch = Map::new();
        match key {
            "theme" => {
                let s = val.as_str().unwrap_or("follow").to_string();
                ch.insert("theme".into(), json!(s));
                let _ = self.cfg.change(&ch);
                Ok(())
            }
            "actions_pane" => {
                let on = val.as_bool().unwrap_or(true);
                self.ui.show_inspector = on;
                ch.insert("actions_pane".into(), json!(on));
                let _ = self.cfg.change(&ch);
                Ok(())
            }
            "view" => {
                let v = ViewMode::from_str(val.as_str().unwrap_or("extended"));
                self.ui.view = v;
                ch.insert("view".into(), json!(v.as_str()));
                let _ = self.cfg.change(&ch);
                Ok(())
            }
            _ => Err(format!("unknown key {key}")),
        }
    }
}

fn spawn_async_scan(sys: Arc<Manager>, usr: Arc<Manager>, tx: BgTx) {
    thread::spawn(move || {
        let with_pkgs = sys.is_fake() || usr.is_fake();
        let sc = scan(&sys, &usr, with_pkgs);
        let _ = tx.send(BgEvent::ScanDone(sc));
    });
}

fn spawn_pkg_enrichment(services: Vec<Service>, tx: BgTx) {
    thread::spawn(move || {
        let mut copy = services;
        fill_packages(&mut copy);
        let updates: Vec<(String, String, String)> = copy
            .into_iter()
            .filter(|s| !s.package.is_empty() || !s.long_desc.is_empty())
            .map(|s| (s.id(), s.package, s.long_desc))
            .collect();
        let _ = tx.send(BgEvent::PackagesFilled(updates));
    });
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    wake::init_signal_fd();
    // SAFETY: standard POSIX signal handlers doing only an atomic store and one eventfd write.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }

    let raw_args: Vec<String> = env::args().skip(1).collect();
    let opts = match parse_launch(&raw_args) {
        Ok(o) => o,
        Err((code, msg)) => {
            if let Some(m) = msg {
                eprintln!("{m}");
            }
            std::process::exit(code);
        }
    };

    let sock = socket_path();
    let _instance_lock = if opts.embed.is_none() && !opts.standalone {
        let cmd = match &opts.select {
            Some(sel) => format!("SELECT\t{sel}"),
            None => "SHOW".to_string(),
        };
        if let ipc::AskResult::Reply(reply) = ipc::ask(&sock, &cmd, Duration::from_secs(5)) {
            if let Some(err) = reply.strip_prefix("ERR ") {
                eprintln!("{APP_NAME}: {err}");
                std::process::exit(1);
            }
            return;
        }
        match InstanceLock::acquire_app(APP_NAME) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                if ipc::hand_over(&sock, &cmd, Duration::from_secs(8), Duration::from_secs(5))
                    .is_some()
                {
                    return;
                }
                eprintln!("{APP_NAME}: the open Services window does not answer");
                std::process::exit(1);
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP_NAME}: cannot connect to X11 display: {e}");
            std::process::exit(1);
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let geom_store = WindowGeomStore::for_app(FILES_DIR).ok();
    let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
    let place_hint = if opts.embed.is_none() {
        geom_store
            .as_ref()
            .and_then(|st| st.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let scale_cell = Cell::new(scale);

    // Load settings & initial state
    let cfg = ConfigStore::new(settings_path(), default_settings_map());
    let init_view = ViewMode::from_str(
        cfg.data
            .get("view")
            .and_then(|v| v.as_str())
            .unwrap_or("extended"),
    );
    let init_inspector = cfg
        .data
        .get("actions_pane")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let sys_mgr = Arc::new(Manager::new(Scope::System));
    let usr_mgr = Arc::new(Manager::new(Scope::User));

    // Ultra-fast synchronous initial scan:
    // - In stand-in mode (~21 units): full detailed scan + packages in < 15 ms.
    // - On real systemd (380+ units): 2-call fast scan (< 15 ms!) to map & paint immediately,
    //   followed by background pipelined detail + package hydration.
    let fast_pkgs = sys_mgr.is_fake() || usr_mgr.is_fake();
    let initial_scan = if fast_pkgs {
        scan(&sys_mgr, &usr_mgr, true)
    } else {
        model::scan_fast(&sys_mgr, &usr_mgr)
    };

    // Background threads queue messages and bump `loop_wake`, so the idle loop can sleep in
    // poll() with no timeout (0 wakeups while idle).
    let loop_wake = wake::Wake::new();
    let (raw_bg_tx, bg_rx): (mpsc::Sender<BgEvent>, Receiver<BgEvent>) = mpsc::channel();
    let bg_tx: BgTx = wake::WakingSender::new(raw_bg_tx, loop_wake.clone());
    if !fast_pkgs {
        spawn_async_scan(Arc::clone(&sys_mgr), Arc::clone(&usr_mgr), bg_tx.clone());
    }

    let mut ctx = AppCtx {
        sys_mgr: Arc::clone(&sys_mgr),
        usr_mgr: Arc::clone(&usr_mgr),
        changes: Changes::new(),
        scan_res: initial_scan,
        scans: 1,
        events: 0,
        scanning: false,
        cfg,
        keys: build_key_table(),
        theme_override: opts.theme_override.clone(),
        ui: UiState::new(init_view, init_inspector, opts.embed.is_some()),
        layout: FrameLayout::default(),
        journal_gate: JournalGate::default(),
    };

    if let Some(ref sel_q) = opts.select {
        let _ = ctx.select_by_query(sel_q);
    } else {
        let first_id = visible_services(&ctx.scan_res.services, &ctx.ui)
            .first()
            .map(|s| s.id());
        ctx.ui.selected_id = first_id;
    }
    ctx.request_journal_for_selected(&bg_tx, true);

    // Start live systemd signal watchers
    spawn_bus_watcher(Arc::clone(&sys_mgr), bg_tx.clone());
    spawn_bus_watcher(Arc::clone(&usr_mgr), bg_tx.clone());

    // Create X11 window (either embedded in Computer Management slot OR zero-flicker top-level)
    // Sized cleanly for 1366x768 @ 100%, 1920x1080 @ 150% (1280x720 lpx), and 3840x2160 @ 200%
    let default_w = (1200.0 * scale).round() as u32;
    let default_h = (680.0 * scale).round() as u32;
    let min_w = (700.0 * scale).round() as u32;
    let min_h = (420.0 * scale).round() as u32;

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE;

    let mut embed_wire: Option<EmbedWire> = None;
    let (win, gc, wm_protocols, wm_delete, dialog_parent, mut win_w, mut win_h) =
        if let Some(es) = opts.embed {
            let slot_geom = conn
                .get_geometry(es.slot)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|g| (g.width.max(100) as u32, g.height.max(100) as u32))
                .unwrap_or((default_w, default_h));
            let (Ok(w_id), Ok(gc_id)) = (conn.generate_id(), conn.generate_id()) else {
                eprintln!("{APP_NAME}: cannot embed: the X server gave no window ids");
                std::process::exit(1);
            };
            let aux = CreateWindowAux::new()
                .background_pixmap(BackPixmap::NONE)
                .bit_gravity(Gravity::NORTH_WEST)
                .event_mask(mask);
            if let Err(e) = conn.create_window(
                depth,
                w_id,
                es.slot,
                0,
                0,
                slot_geom.0 as u16,
                slot_geom.1 as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &aux,
            ) {
                eprintln!("{APP_NAME}: cannot embed: {e}");
                std::process::exit(1);
            }
            let _ = conn.create_gc(gc_id, w_id, &CreateGCAux::new());
            let mut wire = match EmbedWire::start(es, loop_wake.clone()) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("{APP_NAME}: cannot start embed wire: {e}");
                    std::process::exit(1);
                }
            };
            wire.announce(w_id, APP_NAME);
            embed_wire = Some(wire);
            let tp = if es.top != 0 { es.top } else { w_id };
            (w_id, gc_id, 0, 0, tp, slot_geom.0, slot_geom.1)
        } else {
            let saved = geom_store
                .as_ref()
                .and_then(|st| st.load("main", scale))
                .unwrap_or_else(|| SavedGeom::new(80, 48, default_w, default_h, false, scale));
            let (cx, cy, cw, ch) = window_geom::clamp_client_to_workarea(
                &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h,
            );
            let zw = match window_geom::create_zero_flicker_window(
                &conn, screen_num, cx, cy, cw, ch, min_w, min_h, None, mask,
            ) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("{APP_NAME}: create window failed: {e}");
                    std::process::exit(1);
                }
            };
            window_geom::set_window_title(&conn, zw.window, i18n::tr("Services"));
            window_geom::set_wm_class(&conn, zw.window, APP_NAME, APP_NAME);
            (
                zw.window,
                zw.gc,
                zw.wm_protocols,
                zw.wm_delete_window,
                zw.window,
                cw,
                ch,
            )
        };
    let mut win_scale = WindowScale::attach(&conn, root, win, scale);

    // Start Unix socket server (when not embedded)
    let mut ipc_server: Option<LineServer> = if opts.embed.is_none() {
        LineServer::bind(&sock).ok().flatten()
    } else {
        None
    };

    // Initialize shared toolkit helpers
    let smoothing = theme::font_smoothing();
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP_NAME}: cannot start the text engine (FreeType or the UI font is missing)");
        std::process::exit(1);
    };
    text.set_mode(TextMode::from(smoothing));
    let mut icons = IconCache::new();
    let mut menu_icons = IconLoader::new();
    let mut surf = ShmSurface::new(&conn);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clipboard = ClipboardManager::new(&conn).ok();
    let keys = PhysicalKeys::from_connection(&conn);

    // Paint initial frame BEFORE map_window (zero flicker / zero white flash!)
    surf.ensure_size(&conn, win_w, win_h);
    let pal = ctx.palette();
    let init_err = ctx.scope_error().map(str::to_string);
    ctx.layout = render_main_window(
        &mut surf,
        &mut text,
        &mut icons,
        &pal,
        scale,
        &mut ctx.ui,
        &ctx.scan_res.services,
        init_err.as_deref(),
    );
    // `--select NAME`: the layout is known now, so scroll the chosen row into view (it used
    // to stay off-screen when it sorted below the first page).
    if opts.select.is_some() {
        let before = ctx.ui.scroll_y;
        ctx.ensure_selection_visible(scale);
        if ctx.ui.scroll_y != before {
            ctx.layout = render_main_window(
                &mut surf,
                &mut text,
                &mut icons,
                &pal,
                scale,
                &mut ctx.ui,
                &ctx.scan_res.services,
                init_err.as_deref(),
            );
        }
    }
    let _ = surf.present(&conn, win, gc, depth);
    let _ = conn.map_window(win);
    if opts.embed.is_none() {
        window_geom::raise_and_activate(&conn, root, win);
    }
    let _ = conn.flush();

    let mut drag = DragState::None;
    let mut last_click_row: Option<(usize, Instant)> = None;
    let mut pending_debounce: Option<Instant> = None;
    let mut last_theme_check = Instant::now();
    let mut last_locale = i18n::active_locale();
    // Live theme / font-smoothing / locale reload through inotify (zero idle wakeups); without
    // inotify the old once-a-second check is the fallback.
    let mut file_watcher = FileWatcher::new(&[
        theme::theme_file(),
        theme::fonts_file(),
        i18n::locale_file(),
    ])
    .ok();
    let mut theme_dirty = false;
    let mut x_lost = false;
    let mut last_smoothing = smoothing;
    let mut last_palette_key = (pal.light, pal.accent, pal.canvas, pal.card, pal.sharp);

    // Helper: repaint main window immediately
    let repaint_now = |ctx: &mut AppCtx,
                       surf: &mut ShmSurface,
                       text: &mut TextEngine,
                       icons: &mut IconCache,
                       win_w: u32,
                       win_h: u32| {
        surf.ensure_size(&conn, win_w, win_h);
        let p = ctx.palette();
        let err_s = ctx.scope_error().map(str::to_string);
        ctx.layout = render_main_window(
            surf,
            text,
            icons,
            &p,
            scale_cell.get(),
            &mut ctx.ui,
            &ctx.scan_res.services,
            err_s.as_deref(),
        );
        let _ = surf.present(&conn, win, gc, depth);
        let _ = conn.flush();
    };

    // Execute a user-triggered service action with the full safety / warning / polkit flow
    let run_service_request = |ctx: &mut AppCtx,
                               text: &mut TextEngine,
                               icons: &mut IconCache,
                               on_expose: &mut dyn FnMut(),
                               target_in: &Service,
                               action: &str,
                               extra: ChangeExtra|
     -> Option<Service> {
        let p = ctx.palette();
        let mgr = match target_in.scope {
            Scope::System => &ctx.sys_mgr,
            Scope::User => &ctx.usr_mgr,
        };
        let hydrated;
        let target = if (target_in.names.is_empty() || target_in.deps.is_empty())
            && target_in.path.is_some()
        {
            hydrated = model::read_one(
                mgr,
                target_in,
                target_in.path.as_deref().unwrap_or(""),
                &model::load_shell_apps(),
            );
            &hydrated
        } else {
            target_in
        };
        let al = target.allowed();
        let mut blocked =
            if action == "startup" && matches!(&extra, ChangeExtra::Startup(k) if k == "Disabled") {
                target.blocks.get("disabled").cloned()
            } else if !al.get(action).map(|(ok, _)| *ok).unwrap_or(false) {
                target.blocks.get(action).cloned()
            } else {
                None
            };
        if blocked.is_none()
            && matches!(action, "start" | "restart")
            && al.get(action).map(|(ok, _)| *ok).unwrap_or(false)
        {
            if let Some((conf_unit, conf_why)) = mgr.find_start_conflict(&target.name) {
                blocked = Some(format!(
                    "starting {} conflicts with {conf_unit} ({conf_why})",
                    target.name
                ));
            }
        }

        if let Some(why) = blocked {
            model::log_change(
                target.scope,
                &target.name,
                &model::describe_action(action, &extra),
                "refused",
                &format!("blocked: {why}"),
            );
            let raw_blocked = protect::blocked_text(&why);
            let blocked_disp = tr_text(&raw_blocked);
            let body = if i18n::current_locale() == "en" {
                let verb = if action == "startup" {
                    "set Disabled for"
                } else {
                    action
                };
                format!("Services cannot {verb} {}.\n\n{}", target.display, blocked_disp)
            } else {
                format!("{}: {}\n\n{}", i18n::tr("Blocked"), target.display, blocked_disp)
            };
            show_message_modal(
                &conn,
                screen_num,
                dialog_parent,
                text,
                icons,
                &p,
                scale_cell.get(),
                &MessageModalOpts {
                    title: i18n::tr("Services"),
                    heading: None,
                    text: &body,
                    items: &[],
                    after: None,
                    glyph: Glyph::Blocked,
                    typed_target: None,
                    yes_no: false,
                },
                on_expose,
            );
            return None;
        }

        if let Some((false, why)) = al.get(action) {
            let why_tr = tr_text(why);
            show_message_modal(
                &conn,
                screen_num,
                dialog_parent,
                text,
                icons,
                &p,
                scale_cell.get(),
                &MessageModalOpts {
                    title: i18n::tr("Services"),
                    heading: None,
                    text: &why_tr,
                    items: &[],
                    after: None,
                    glyph: Glyph::Help,
                    typed_target: None,
                    yes_no: false,
                },
                on_expose,
            );
            return None;
        }

        if let Some(why) = change_gate(mgr.is_fake()) {
            model::log_change(
                target.scope,
                &target.name,
                &model::describe_action(action, &extra),
                "refused",
                &why,
            );
            let why_tr = tr_text(&why);
            let body = if i18n::current_locale() == "en" {
                format!("Nothing was changed: {why_tr}.")
            } else {
                format!("{} ({why_tr})", i18n::tr("Nothing was changed."))
            };
            show_message_modal(
                &conn,
                screen_num,
                dialog_parent,
                text,
                icons,
                &p,
                scale_cell.get(),
                &MessageModalOpts {
                    title: i18n::tr("Services"),
                    heading: None,
                    text: &body,
                    items: &[],
                    after: None,
                    glyph: Glyph::Help,
                    typed_target: None,
                    yes_no: false,
                },
                on_expose,
            );
            return None;
        }

        let mut confirmed_bool = false;
        let mut confirmed_text: Option<String> = None;
        if let Some(w) = target.warning(action, extra.as_str_opt()) {
            let w_title = i18n::tr_dyn(&w.title);
            let w_text = tr_text(&w.text);
            let w_head = i18n::tr("Warning: this changes how this PC works.");
            if let Some(ref need) = w.typed {
                match show_message_modal(
                    &conn,
                    screen_num,
                    dialog_parent,
                    text,
                    icons,
                    &p,
                    scale_cell.get(),
                    &MessageModalOpts {
                        title: &w_title,
                        heading: Some(w_head),
                        text: &w_text,
                        items: &[],
                        after: None,
                        glyph: Glyph::Warning,
                        typed_target: Some(need),
                        yes_no: true,
                    },
                    on_expose,
                ) {
                    MessageOutcome::Yes(typed) => {
                        confirmed_bool = true;
                        confirmed_text = Some(typed);
                    }
                    _ => return None,
                }
            } else {
                let ok = dialogs::show_confirm_dialog(
                    &conn,
                    screen_num,
                    dialog_parent,
                    text,
                    scale_cell.get(),
                    p.light,
                    &ConfirmOpts {
                        title: &w_title,
                        heading: w_head,
                        body: &w_text,
                        confirm_label: i18n::tr("Yes"),
                        cancel_label: i18n::tr("No"),
                        danger: true,
                    },
                    on_expose,
                );
                if !ok {
                    return None;
                }
                confirmed_bool = true;
            }
        }

        // Stop confirmation / Stop Other Services
        let is_stop = action == "stop"
            || (action == "startup"
                && matches!(&extra, ChangeExtra::Startup(k) if k == "Disabled")
                && target.running());
        if is_stop {
            let deps = running_dependents(&ctx.scan_res.services, target);
            if !confirmed_bool || !deps.is_empty() {
                let dep_names: Vec<String> = deps.iter().map(|d| d.display.clone()).collect();
                let (title, body, after) = if !dep_names.is_empty() {
                    let body = if i18n::current_locale() == "en" {
                        format!(
                            "When {} stops, these other services will also stop.",
                            target.display
                        )
                    } else {
                        format!(
                            "{}: {} ({})",
                            i18n::tr("Stop"),
                            target.display,
                            i18n::tr("Do you want to stop these services?")
                        )
                    };
                    (
                        i18n::tr("Stop Other Services"),
                        body,
                        Some(i18n::tr("Do you want to stop these services?")),
                    )
                } else {
                    let body = if i18n::current_locale() == "en" {
                        format!(
                            "Are you sure you want to stop the {} service?",
                            target.display
                        )
                    } else {
                        format!("{}: {}?", i18n::tr("Stop"), target.display)
                    };
                    (i18n::tr("Services"), body, None)
                };
                match show_message_modal(
                    &conn,
                    screen_num,
                    dialog_parent,
                    text,
                    icons,
                    &p,
                    scale_cell.get(),
                    &MessageModalOpts {
                        title,
                        heading: None,
                        text: &body,
                        items: &dep_names,
                        after,
                        glyph: Glyph::Help,
                        typed_target: None,
                        yes_no: true,
                    },
                    on_expose,
                ) {
                    MessageOutcome::Yes(_) => {}
                    _ => return None,
                }
            }
        }

        // Perform the change via systemd D-Bus
        let res = ctx.changes.execute(
            mgr,
            target,
            action,
            &extra,
            confirmed_text.as_deref(),
            confirmed_bool,
        );
        if let Err(err) = res {
            let where_s = if target.scope == Scope::System {
                i18n::tr("Local Computer")
            } else {
                i18n::tr("your user manager")
            };
            let body = if i18n::current_locale() == "en" {
                format!(
                    "NFUA OS could not {action} the {} service on {where_s}.\n\n{err}",
                    target.display
                )
            } else {
                format!(
                    "{}: {} ({where_s})\n\n{err}",
                    i18n::tr("Error"),
                    target.display
                )
            };
            show_message_modal(
                &conn,
                screen_num,
                dialog_parent,
                text,
                icons,
                &p,
                scale_cell.get(),
                &MessageModalOpts {
                    title: i18n::tr("Services"),
                    heading: None,
                    text: &body,
                    items: &[],
                    after: None,
                    glyph: Glyph::Help,
                    typed_target: None,
                    yes_no: false,
                },
                on_expose,
            );
            return None;
        }

        // Refresh the unit immediately and update scan state
        let fresh = mgr
            .unit_path(&target.name, true)
            .ok()
            .flatten()
            .map(|up| model::read_one(mgr, target, &up, &model::load_shell_apps()));
        if let Some(ref f) = fresh {
            if let Some(slot) = ctx
                .scan_res
                .services
                .iter_mut()
                .find(|x| x.id() == f.id())
            {
                *slot = f.clone();
            }
        }
        if matches!(action, "stop" | "startup" | "recovery") {
            let with_pkgs = ctx.sys_mgr.is_fake() || ctx.usr_mgr.is_fake();
            ctx.scan_res = scan(&ctx.sys_mgr, &ctx.usr_mgr, with_pkgs);
            ctx.scans += 1;
        }
        ctx.scan_res.by_id(&target.id()).cloned().or(fresh)
    };

    // High-level UI action dispatcher
    let dispatch_action = |action: &str,
                           ctx: &mut AppCtx,
                           surf: &mut ShmSurface,
                           text: &mut TextEngine,
                           icons: &mut IconCache,
                           clipboard: &mut Option<ClipboardManager>,
                           win_w: u32,
                           win_h: u32,
                           props_tab: usize|
     -> bool {
        match action {
            "exit" => return true,
            "refresh" => {
                if !ctx.scanning {
                    ctx.scanning = true;
                    spawn_async_scan(
                        Arc::clone(&ctx.sys_mgr),
                        Arc::clone(&ctx.usr_mgr),
                        bg_tx.clone(),
                    );
                }
                ctx.request_journal_for_selected(&bg_tx, true);
            }
            "toggle_pane" | "pane" => {
                let next = !ctx.ui.show_inspector;
                let _ = ctx.apply_setting("actions_pane", json!(next));
                repaint_now(ctx, surf, text, icons, win_w, win_h);
            }
            "theme_follow" => {
                ctx.theme_override = None;
                let _ = ctx.apply_setting("theme", json!("follow"));
                icons.clear();
                repaint_now(ctx, surf, text, icons, win_w, win_h);
            }
            "theme_dark" => {
                ctx.theme_override = None;
                let _ = ctx.apply_setting("theme", json!("dark"));
                icons.clear();
                repaint_now(ctx, surf, text, icons, win_w, win_h);
            }
            "theme_light" => {
                ctx.theme_override = None;
                let _ = ctx.apply_setting("theme", json!("light"));
                icons.clear();
                repaint_now(ctx, surf, text, icons, win_w, win_h);
            }
            "copy_unit" => {
                if let (Some(sv), Some(cb)) = (ctx.current_service().cloned(), clipboard.as_mut()) {
                    cb.set_text(&conn, win, sv.name);
                    ctx.ui.copied_tag = Some(("unit", Instant::now()));
                    repaint_now(ctx, surf, text, icons, win_w, win_h);
                }
            }
            "export" => {
                let home = model::home_dir();
                let (light, _) =
                    effective_is_light(&ctx.theme_setting(), ctx.theme_override.as_deref());
                let Some(out_path) = pick_export_save_path(&home, light) else {
                    repaint_now(ctx, surf, text, icons, win_w, win_h);
                    return false;
                };
                let rows = visible_services(&ctx.scan_res.services, &ctx.ui);
                let msg = match export_services_to_file(&rows, &out_path) {
                    Ok(()) => {
                        if i18n::current_locale() == "en" {
                            format!(
                                "Exported {} services to {}.",
                                rows.len(),
                                out_path.display()
                            )
                        } else {
                            format!(
                                "{} ({}) \u{2192} {}",
                                i18n::tr("Export List"),
                                i18n::format_items_count(i18n::current_locale(), rows.len()),
                                out_path.display()
                            )
                        }
                    }
                    Err(e) => {
                        if i18n::current_locale() == "en" {
                            format!("Could not export list: {e}")
                        } else {
                            format!("{}: {e}", i18n::tr("Error"))
                        }
                    }
                };
                let p = ctx.palette();
                let mut on_expose = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                show_message_modal(
                    &conn,
                    screen_num,
                    dialog_parent,
                    text,
                    icons,
                    &p,
                    scale_cell.get(),
                    &MessageModalOpts {
                        title: i18n::tr("Export List"),
                        heading: None,
                        text: &msg,
                        items: &[],
                        after: None,
                        glyph: Glyph::Help,
                        typed_target: None,
                        yes_no: false,
                    },
                    &mut on_expose,
                );
                repaint_now(ctx, surf, text, icons, win_w, win_h);
            }
            "help" | "about" => {
                let p = ctx.palette();
                let log_p = changes_log_path();
                let home = model::home_dir();
                let nice_path = log_p
                    .strip_prefix(&home)
                    .map(|rel| format!("~/{}", rel.display()))
                    .unwrap_or_else(|_| log_p.display().to_string());
                let footer = if i18n::current_locale() == "en" {
                    format!("Changes are written to {nice_path}.")
                } else {
                    nice_path
                };
                let mut on_expose = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                dialogs::show_about_dialog(
                    &conn,
                    screen_num,
                    dialog_parent,
                    text,
                    scale_cell.get(),
                    p.light,
                    &AboutInfo {
                        app_name: i18n::tr("Services"),
                        version: "2.0.0",
                        summary: i18n::tr("Modern native Rust manager for systemd system and user services."),
                        bullets: &[
                            i18n::tr("Filter live by Running, Failed, Stopped, System, User, or instant search"),
                            i18n::tr("Start, stop, pause, resume, restart, and configure startup policy or failure recovery"),
                            i18n::tr("Inspect PID, memory usage, dependencies, and recent journal logs inline"),
                            i18n::tr("Live updates from systemd signals; system changes prompt via polkit"),
                        ],
                        shortcuts: &[
                            ("F5", i18n::tr("Refresh service list")),
                            ("Enter", i18n::tr("Open selected service properties")),
                            ("Ctrl+F", i18n::tr("Focus live search")),
                            ("Ctrl+C", i18n::tr("Copy selected unit name")),
                            ("F1", i18n::tr("About Services")),
                        ],
                        footer: &footer,
                    },
                    &mut on_expose,
                );
            }
            "properties" => {
                if let Some(mut sv) = ctx.current_service().cloned() {
                    if sv.command.is_empty() && sv.deps.is_empty() {
                        let mgr = match sv.scope {
                            Scope::System => &ctx.sys_mgr,
                            Scope::User => &ctx.usr_mgr,
                        };
                        if let Some(ref up) = sv.path.clone() {
                            sv = model::read_one(mgr, &sv, up, &model::load_shell_apps());
                        }
                    }
                    let p = ctx.palette();
                    let all_copy = ctx.scan_res.services.clone();
                    let lookup = move |sc: Scope, name: &str| -> Option<String> {
                        all_copy
                            .iter()
                            .find(|x| x.scope == sc && x.name == name)
                            .map(|x| x.display.clone())
                    };
                    let mut on_expose = || {
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                    };
                    show_properties_modal(
                        &conn,
                        screen_num,
                        dialog_parent,
                        text,
                        icons,
                        &p,
                        scale_cell.get(),
                        &sv,
                        props_tab,
                        lookup,
                        |s_arg, act, t_eng, ic_cache, host_exp| match act {
                            PropsAction::ServiceOp(op) => run_service_request(
                                ctx,
                                t_eng,
                                ic_cache,
                                host_exp,
                                s_arg,
                                &op,
                                ChangeExtra::None,
                            ),
                            PropsAction::ApplyStartup(kind) => run_service_request(
                                ctx,
                                t_eng,
                                ic_cache,
                                host_exp,
                                s_arg,
                                "startup",
                                ChangeExtra::Startup(kind),
                            ),
                            PropsAction::ApplyRecovery(rec) => run_service_request(
                                ctx,
                                t_eng,
                                ic_cache,
                                host_exp,
                                s_arg,
                                "recovery",
                                ChangeExtra::Recovery(rec),
                            ),
                            PropsAction::RemoveRecovery => run_service_request(
                                ctx,
                                t_eng,
                                ic_cache,
                                host_exp,
                                s_arg,
                                "recovery",
                                ChangeExtra::RecoveryRemove,
                            ),
                        },
                        &mut on_expose,
                    );
                    ctx.request_journal_for_selected(&bg_tx, true);
                    repaint_now(ctx, surf, text, icons, win_w, win_h);
                }
            }
            "start" | "stop" | "pause" | "resume" | "restart" => {
                if let Some(sv) = ctx.current_service().cloned() {
                    let mut on_expose = || {
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                    };
                    if run_service_request(
                        ctx,
                        text,
                        icons,
                        &mut on_expose,
                        &sv,
                        action,
                        ChangeExtra::None,
                    )
                    .is_some()
                    {
                        ctx.request_journal_for_selected(&bg_tx, true);
                    }
                    repaint_now(ctx, surf, text, icons, win_w, win_h);
                }
            }
            _ => {}
        }
        false
    };

    // If `--properties` was requested (e.g., deterministic screenshot/inspection), open it now
    if opts.open_props && ctx.current_service().is_some() {
        let _ = dispatch_action(
            "properties",
            &mut ctx,
            &mut surf,
            &mut text,
            &mut icons,
            &mut clipboard,
            win_w,
            win_h,
            opts.props_tab,
        );
    }

    // Helper: handle one IPC/embed command line
    let handle_command = |line: &str,
                          ctx: &mut AppCtx,
                          surf: &mut ShmSurface,
                          text: &mut TextEngine,
                          icons: &mut IconCache,
                          win_w: u32,
                          win_h: u32|
     -> (String, bool) {
        if line == "PING" {
            return ("PONG".into(), false);
        }
        if line == "QUIT" {
            return ("OK".into(), true);
        }
        if line == "SHOW" {
            window_geom::raise_and_activate(&conn, root, win);
            return ("OK".into(), false);
        }
        if let Some(rest) = line.strip_prefix("SELECT\t") {
            window_geom::raise_and_activate(&conn, root, win);
            let res = ctx.select_by_query(rest);
            ctx.ensure_selection_visible(scale_cell.get());
            ctx.request_journal_for_selected(&bg_tx, false);
            repaint_now(ctx, surf, text, icons, win_w, win_h);
            return match res {
                Some(id) => (format!("OK {id}"), false),
                None => (format!("ERR no service matches {rest}"), false),
            };
        }
        if line == "DO refresh" || line.starts_with("DO refresh ") {
            if !ctx.scanning {
                ctx.scanning = true;
                spawn_async_scan(
                    Arc::clone(&ctx.sys_mgr),
                    Arc::clone(&ctx.usr_mgr),
                    bg_tx.clone(),
                );
            }
            return ("OK".into(), false);
        }
        let keys_copy = ctx.keys.clone();
        let status_snap = ctx.status_map(true, true);
        let settings_snap = ctx.cfg.data.clone();
        let mut pending_sets: Vec<(String, Value)> = Vec::new();
        let hook_reply = cli::serve_hook(
            line,
            &keys_copy,
            || settings_snap.clone(),
            |k, v| {
                pending_sets.push((k.to_string(), v));
                Ok(())
            },
            || status_snap.clone(),
        );
        if let Some(reply) = hook_reply {
            if !pending_sets.is_empty() {
                for (k, v) in pending_sets {
                    let _ = ctx.apply_setting(&k, v);
                }
                icons.clear();
                repaint_now(ctx, surf, text, icons, win_w, win_h);
            }
            return (reply, false);
        }
        ("ERR unknown command".into(), false)
    };

    // ---------------- Main Event Loop ----------------
    'main: while !STOP.load(Ordering::Relaxed) {
        let mut need_paint = false;

        // Clear expired "Copied" feedback tag
        if let Some((_, at)) = ctx.ui.copied_tag {
            if at.elapsed() >= Duration::from_millis(1400) {
                ctx.ui.copied_tag = None;
                need_paint = true;
            }
        }

        // 1. Drain IPC socket requests
        if let Some(ref mut server) = ipc_server {
            let mut should_quit = false;
            server.poll_once(|line, _pid| {
                let (rep, q) = handle_command(
                    line,
                    &mut ctx,
                    &mut surf,
                    &mut text,
                    &mut icons,
                    win_w,
                    win_h,
                );
                if q {
                    should_quit = true;
                }
                Some(rep)
            });
            if should_quit {
                break 'main;
            }
        }

        // 2. Drain Computer Management embed wire commands
        if let Some(ref mut wire) = embed_wire {
            while let Ok(msg) = wire.rx.try_recv() {
                match msg {
                    EmbedMsg::Eof => break 'main,
                    EmbedMsg::Line(line) => {
                        if let Some(rest) = line.strip_prefix('@') {
                            let (verb, arg) = rest.split_once(' ').unwrap_or((rest, ""));
                            match verb {
                                "QUIT" => {
                                    wire.send("R OK");
                                    break 'main;
                                }
                                "PANE" => {
                                    ctx.ui.show_inspector =
                                        !matches!(arg.trim(), "0" | "false" | "off");
                                    need_paint = true;
                                    wire.send("R OK");
                                }
                                "TREESEL" => {
                                    let sc = match arg.trim() {
                                        "0" => Some(ScopeFilter::System),
                                        "1" => Some(ScopeFilter::User),
                                        "1/0" => Some(ScopeFilter::Shell),
                                        _ => None,
                                    };
                                    if let Some(s_filter) = sc {
                                        ctx.ui.scope_filter = s_filter;
                                        ctx.ui.scroll_y = 0;
                                        need_paint = true;
                                        wire.send("R OK");
                                    } else {
                                        wire.send(&format!("R ERR no such tree item {arg}"));
                                    }
                                }
                                "TREE" => {
                                    let user_tree_lbl = if i18n::current_locale() == "en" {
                                        format!("Services (User: {})", current_username())
                                    } else {
                                        format!(
                                            "{} ({}: {})",
                                            i18n::tr("Services"),
                                            i18n::tr("User"),
                                            current_username()
                                        )
                                    };
                                    let tree = json!([
                                        {"t": i18n::tr("Services (Local)"), "i": null, "x": false, "on": true, "p": "0", "k": []},
                                        {"t": user_tree_lbl, "i": null, "x": true, "on": true, "p": "1",
                                         "k": [{"t": i18n::tr("This shell's services"), "i": null, "x": false, "on": true, "p": "1/0", "k": []}]}
                                    ]);
                                    wire.send(&format!("TREE {tree}"));
                                }
                                "MENUS" => wire.send("MENUS []"),
                                "TOOLBAR" => wire.send("TOOLBAR []"),
                                "FOCUS" => wire.send("R OK"),
                                "KEYS" => {}
                                _ => wire.send(&format!("R ERR unknown embed command {verb}")),
                            }
                        } else {
                            let (rep, q) = handle_command(
                                &line,
                                &mut ctx,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                win_w,
                                win_h,
                            );
                            wire.send(&format!("R {rep}"));
                            if q {
                                break 'main;
                            }
                        }
                    }
                }
            }
        }

        // 3. Drain background D-Bus signals / scan completions / journal tails
        while let Ok(ev) = bg_rx.try_recv() {
            match ev {
                BgEvent::BusSignal(_scope) => {
                    ctx.events += 1;
                    pending_debounce = Some(Instant::now() + Duration::from_millis(250));
                }
                BgEvent::ScanDone(res) => {
                    ctx.scanning = false;
                    ctx.scan_res = res;
                    ctx.scans += 1;
                    if ctx.ui.selected_id.is_none() {
                        ctx.ui.selected_id = visible_services(&ctx.scan_res.services, &ctx.ui)
                            .first()
                            .map(|s| s.id());
                        ctx.request_journal_for_selected(&bg_tx, false);
                    }
                    if !(ctx.sys_mgr.is_fake() || ctx.usr_mgr.is_fake()) {
                        spawn_pkg_enrichment(ctx.scan_res.services.clone(), bg_tx.clone());
                    }
                    need_paint = true;
                }
                BgEvent::PackagesFilled(updates) => {
                    let mut changed = false;
                    for (id, pkg, desc) in updates {
                        if let Some(s) = ctx.scan_res.services.iter_mut().find(|x| x.id() == id) {
                            if s.package != pkg || s.long_desc != desc {
                                s.package = pkg;
                                s.long_desc = desc;
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        need_paint = true;
                    }
                }
                BgEvent::JournalLoaded {
                    unit_id,
                    dry_run,
                    lines,
                } => {
                    if let Some((id, scope, name, fake)) = ctx.journal_gate.finished() {
                        spawn_journal_fetch(id, scope, name, fake, bg_tx.clone());
                    }
                    if ctx.ui.journal.unit_id == unit_id {
                        ctx.ui.journal.loading = false;
                        ctx.ui.journal.dry_run = dry_run;
                        ctx.ui.journal.lines = lines;
                        ctx.ui.journal.scroll = 0;
                        need_paint = true;
                    }
                }
            }
        }

        if let Some(due) = pending_debounce {
            if Instant::now() >= due {
                pending_debounce = None;
                if !ctx.scanning {
                    ctx.scanning = true;
                    spawn_async_scan(
                        Arc::clone(&ctx.sys_mgr),
                        Arc::clone(&ctx.usr_mgr),
                        bg_tx.clone(),
                    );
                }
            }
        }

        // 4. Theme / font-smoothing reload (inotify-driven; every 1 s only without inotify)
        let theme_due = if file_watcher.is_some() {
            std::mem::take(&mut theme_dirty)
        } else {
            last_theme_check.elapsed() >= Duration::from_secs(1)
        };
        if theme_due {
            last_theme_check = Instant::now();
            let new_loc = i18n::reload_active_locale();
            if new_loc != last_locale {
                last_locale = new_loc;
                if opts.embed.is_none() {
                    window_geom::set_window_title(&conn, win, i18n::tr("Services"));
                }
                need_paint = true;
            }
            let sm = theme::font_smoothing();
            if sm != last_smoothing {
                last_smoothing = sm;
                text.set_mode(TextMode::from(sm));
                need_paint = true;
            }
            let p = ctx.palette();
            let key = (p.light, p.accent, p.canvas, p.card, p.sharp);
            if key != last_palette_key {
                last_palette_key = key;
                icons.clear();
                need_paint = true;
            }
        }

        // 5. Drain X11 events
        while let Some(ev) = next_x_event(&conn, &mut x_lost) {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new;
                scale_cell.set(scale);
                icons.clear();
                menu_icons.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                if opts.embed.is_none() {
                    let min_w = (700.0 * scale).round() as u32;
                    let min_h = (420.0 * scale).round() as u32;
                    let mut hints = [0u32; 18];
                    hints[0] = 1 << 4; // PMinSize
                    hints[5] = min_w;
                    hints[6] = min_h;
                    let _ = conn.change_property32(
                        PropMode::REPLACE,
                        win,
                        AtomEnum::WM_NORMAL_HINTS,
                        AtomEnum::WM_SIZE_HINTS,
                        &hints,
                    );
                }
                ctx.ui.scroll_y = ((ctx.ui.scroll_y as f32) * ratio).round().max(0.0) as i32;
                ctx.ui.journal.scroll =
                    ((ctx.ui.journal.scroll as f32) * ratio).round().max(0.0) as i32;
                drag = DragState::None;
                ctx.ui.hover = HitTarget::None;
                need_paint = true;
            }
            match ev {
                Event::Expose(e) if e.window == win => {
                    if e.count == 0 {
                        need_paint = true;
                    }
                }
                Event::ConfigureNotify(c) if c.window == win => {
                    let nw = (c.width as u32).max(1);
                    let nh = (c.height as u32).max(1);
                    if nw != win_w || nh != win_h {
                        win_w = nw;
                        win_h = nh;
                        need_paint = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win && cm.type_ == wm_protocols => {
                    if cm.data.as_data32()[0] == wm_delete {
                        break 'main;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref cb) = clipboard {
                        cb.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev_sc) => {
                    if let Some(ref mut cb) = clipboard {
                        cb.handle_selection_clear(&ev_sc);
                    }
                }
                Event::MotionNotify(m) if m.event == win => {
                    let x = m.event_x as i32;
                    let y = m.event_y as i32;
                    match drag {
                        DragState::SplitInspector => {
                            let right_px = (win_w as i32 - x - (14.0 * scale).round() as i32).max(260);
                            ctx.ui.inspector_w_logical =
                                ((right_px as f32) / scale).round().clamp(260.0, 440.0) as i32;
                            need_paint = true;
                        }
                        DragState::VScroll { grab_off } => {
                            if let Some(sb) = ctx.layout.vscroll {
                                ctx.ui.scroll_y = sb.drag_scroll(y, grab_off);
                                need_paint = true;
                            }
                        }
                        DragState::LogVScroll { grab_off } => {
                            if let Some(sb) = ctx.layout.log_vscroll {
                                ctx.ui.journal.scroll = sb.drag_scroll(y, grab_off);
                                need_paint = true;
                            }
                        }
                        DragState::None => {
                            let hit = ctx.layout.hit_test(x, y);
                            let kind = match hit {
                                HitTarget::SplitterInspector => CursorKind::ResizeEW,
                                HitTarget::SearchBox => CursorKind::Text,
                                HitTarget::CountPill(_)
                                | HitTarget::FilterAll
                                | HitTarget::FilterStatus(_)
                                | HitTarget::FilterScope(_)
                                | HitTarget::SearchClear
                                | HitTarget::RefreshBtn
                                | HitTarget::InspectorToggle
                                | HitTarget::OverflowMenu
                                | HitTarget::ResetFilters
                                | HitTarget::InspectorAction(_)
                                | HitTarget::InspectorStartup(_)
                                | HitTarget::InspectorCopyUnit
                                | HitTarget::InspectorCopyLogs
                                | HitTarget::InspectorRefreshLogs => CursorKind::Pointer,
                                _ => CursorKind::Arrow,
                            };
                            cursors.set(&conn, win, kind);
                            if hit != ctx.ui.hover {
                                ctx.ui.hover = hit;
                                need_paint = true;
                            }
                        }
                    }
                }
                Event::LeaveNotify(l) if l.event == win => {
                    if drag == DragState::None && ctx.ui.hover != HitTarget::None {
                        ctx.ui.hover = HitTarget::None;
                        cursors.set(&conn, win, CursorKind::Arrow);
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    drag = DragState::None;
                    if ctx.ui.vscroll_dragging || ctx.ui.log_vscroll_dragging {
                        ctx.ui.vscroll_dragging = false;
                        ctx.ui.log_vscroll_dragging = false;
                        need_paint = true;
                    }
                }
                Event::ButtonPress(b) if b.event == win => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;

                    // Mouse wheel: one row per event (never coalesced)
                    if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                        if ctx.layout.inspector_logs_box.w > 0
                            && ctx.layout.inspector_logs_box.contains(x, y)
                        {
                            let step = if dir > 0 { -1 } else { 1 };
                            ctx.ui.journal.scroll = (ctx.ui.journal.scroll + step).max(0);
                        } else {
                            let row_h =
                                (((ROW_H_LOGICAL as f32) * scale).round() as i32).max(28);
                            let step = row_h;
                            if dir > 0 {
                                ctx.ui.scroll_y = (ctx.ui.scroll_y - step).max(0);
                            } else {
                                ctx.ui.scroll_y += step;
                            }
                        }
                        need_paint = true;
                        continue;
                    }

                    let hit = ctx.layout.hit_test(x, y);

                    // Right-click on table row -> native themed context menu
                    if b.detail == 3 {
                        if let HitTarget::TableRow(idx) = hit {
                            let rows = visible_services(&ctx.scan_res.services, &ctx.ui);
                            if let Some(sv) = rows.get(idx).copied().cloned() {
                                ctx.ui.focus = FocusPane::List;
                                ctx.ui.selected_id = Some(sv.id());
                                ctx.request_journal_for_selected(&bg_tx, false);
                                repaint_now(
                                    &mut ctx, &mut surf, &mut text, &mut icons, win_w, win_h,
                                );
                                let (ox, oy) = window_root_origin(&conn, win, root);
                                let items = build_row_context_menu(&sv);
                                let p = ctx.palette();
                                let mut on_expose = || {
                                    let _ = surf.present(&conn, win, gc, depth);
                                    let _ = conn.flush();
                                };
                                let picked = show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut menu_icons,
                                    &items,
                                    ox + x,
                                    oy + y,
                                    scale,
                                    None,
                                    Some(p.light),
                                    Some(&mut on_expose),
                                );
                                if let Some(id) = picked {
                                    if dispatch_action(
                                        &id,
                                        &mut ctx,
                                        &mut surf,
                                        &mut text,
                                        &mut icons,
                                        &mut clipboard,
                                        win_w,
                                        win_h,
                                        0,
                                    ) {
                                        break 'main;
                                    }
                                }
                                need_paint = true;
                            }
                        }
                        continue;
                    }

                    if b.detail != 1 {
                        continue;
                    }

                    match hit {
                        HitTarget::CountPill(sf) | HitTarget::FilterStatus(sf) => {
                            ctx.ui.status_filter = if ctx.ui.status_filter == sf {
                                StatusFilter::All
                            } else {
                                sf
                            };
                            ctx.ui.scroll_y = 0;
                            need_paint = true;
                        }
                        HitTarget::FilterAll => {
                            ctx.ui.status_filter = StatusFilter::All;
                            ctx.ui.scope_filter = ScopeFilter::All;
                            ctx.ui.scroll_y = 0;
                            need_paint = true;
                        }
                        HitTarget::FilterScope(sc) => {
                            ctx.ui.scope_filter = if ctx.ui.scope_filter == sc {
                                ScopeFilter::All
                            } else {
                                sc
                            };
                            ctx.ui.scroll_y = 0;
                            need_paint = true;
                        }
                        HitTarget::ResetFilters => {
                            ctx.ui.search_query.clear();
                            ctx.ui.status_filter = StatusFilter::All;
                            ctx.ui.scope_filter = ScopeFilter::All;
                            ctx.ui.scroll_y = 0;
                            need_paint = true;
                        }
                        HitTarget::SearchBox => {
                            ctx.ui.focus = FocusPane::Search;
                            need_paint = true;
                        }
                        HitTarget::SearchClear => {
                            ctx.ui.search_query.clear();
                            ctx.ui.scroll_y = 0;
                            ctx.ui.focus = FocusPane::Search;
                            need_paint = true;
                        }
                        HitTarget::RefreshBtn => {
                            let _ = dispatch_action(
                                "refresh",
                                &mut ctx,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                &mut clipboard,
                                win_w,
                                win_h,
                                0,
                            );
                            need_paint = true;
                        }
                        HitTarget::InspectorToggle => {
                            let _ = dispatch_action(
                                "toggle_pane",
                                &mut ctx,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                &mut clipboard,
                                win_w,
                                win_h,
                                0,
                            );
                            need_paint = true;
                        }
                        HitTarget::OverflowMenu => {
                            let (ox, oy) = window_root_origin(&conn, win, root);
                            let r = ctx.layout.overflow_rect;
                            let ts = ctx.theme_setting();
                            let items = build_overflow_menu(&ctx.ui, &ts);
                            let p = ctx.palette();
                            let mut on_expose = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            let picked = show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut menu_icons,
                                &items,
                                ox + r.x,
                                oy + r.y + r.h + 4,
                                scale,
                                None,
                                Some(p.light),
                                Some(&mut on_expose),
                            );
                            if let Some(id) = picked {
                                if dispatch_action(
                                    &id,
                                    &mut ctx,
                                    &mut surf,
                                    &mut text,
                                    &mut icons,
                                    &mut clipboard,
                                    win_w,
                                    win_h,
                                    0,
                                ) {
                                    break 'main;
                                }
                            }
                            need_paint = true;
                        }
                        HitTarget::SplitterInspector => {
                            drag = DragState::SplitInspector;
                        }
                        HitTarget::ColHeader(ci) => {
                            if ctx.ui.sort_col == ci {
                                ctx.ui.sort_asc = !ctx.ui.sort_asc;
                            } else {
                                ctx.ui.sort_col = ci;
                                ctx.ui.sort_asc = true;
                            }
                            // Keep the selected row in view after the re-sort.
                            ctx.ensure_selection_visible(scale);
                            need_paint = true;
                        }
                        HitTarget::TableRow(idx) => {
                            ctx.ui.focus = FocusPane::List;
                            let rows = visible_services(&ctx.scan_res.services, &ctx.ui);
                            if let Some(sv) = rows.get(idx) {
                                let id = sv.id();
                                let is_dbl = last_click_row.is_some_and(|(prev, t)| {
                                    prev == idx && t.elapsed() < Duration::from_millis(400)
                                });
                                ctx.ui.selected_id = Some(id);
                                ctx.request_journal_for_selected(&bg_tx, false);
                                last_click_row = Some((idx, Instant::now()));
                                repaint_now(
                                    &mut ctx, &mut surf, &mut text, &mut icons, win_w, win_h,
                                );
                                if is_dbl {
                                    last_click_row = None;
                                    let _ = dispatch_action(
                                        "properties",
                                        &mut ctx,
                                        &mut surf,
                                        &mut text,
                                        &mut icons,
                                        &mut clipboard,
                                        win_w,
                                        win_h,
                                        0,
                                    );
                                }
                            }
                            need_paint = true;
                        }
                        HitTarget::InspectorAction(act) => {
                            let enabled = ctx
                                .layout
                                .inspector_actions
                                .iter()
                                .find(|(k, _, _)| *k == act)
                                .map(|(_, _, en)| *en)
                                .unwrap_or(false);
                            if enabled {
                                let _ = dispatch_action(
                                    act,
                                    &mut ctx,
                                    &mut surf,
                                    &mut text,
                                    &mut icons,
                                    &mut clipboard,
                                    win_w,
                                    win_h,
                                    0,
                                );
                            }
                            need_paint = true;
                        }
                        HitTarget::InspectorStartup(kind) => {
                            let enabled = ctx
                                .layout
                                .inspector_startup_segs
                                .iter()
                                .find(|(k, _, _)| *k == kind)
                                .map(|(_, _, en)| *en)
                                .unwrap_or(false);
                            if enabled {
                                if let Some(sv) = ctx.current_service().cloned() {
                                    if sv.startup_base() != kind {
                                        let mut on_expose = || {
                                            let _ = surf.present(&conn, win, gc, depth);
                                            let _ = conn.flush();
                                        };
                                        let _ = run_service_request(
                                            &mut ctx,
                                            &mut text,
                                            &mut icons,
                                            &mut on_expose,
                                            &sv,
                                            "startup",
                                            ChangeExtra::Startup(kind.to_string()),
                                        );
                                    }
                                }
                            }
                            need_paint = true;
                        }
                        HitTarget::InspectorCopyUnit => {
                            let _ = dispatch_action(
                                "copy_unit",
                                &mut ctx,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                &mut clipboard,
                                win_w,
                                win_h,
                                0,
                            );
                        }
                        HitTarget::InspectorCopyLogs => {
                            if !ctx.ui.journal.lines.is_empty() {
                                if let Some(cb) = clipboard.as_mut() {
                                    cb.set_text(&conn, win, ctx.ui.journal.lines.join("\n"));
                                    ctx.ui.copied_tag = Some(("logs", Instant::now()));
                                    need_paint = true;
                                }
                            }
                        }
                        HitTarget::InspectorRefreshLogs => {
                            ctx.request_journal_for_selected(&bg_tx, true);
                            need_paint = true;
                        }
                        HitTarget::VScrollThumb | HitTarget::VScrollTrack => {
                            if let Some(sb) = ctx.layout.vscroll {
                                if let Some((grab_off, jumped)) = sb.on_press(x, y) {
                                    if let Some(new_scroll) = jumped {
                                        ctx.ui.scroll_y = new_scroll;
                                    }
                                    drag = DragState::VScroll { grab_off };
                                    ctx.ui.vscroll_dragging = true;
                                    need_paint = true;
                                }
                            }
                        }
                        HitTarget::LogVScrollThumb | HitTarget::LogVScrollTrack => {
                            if let Some(sb) = ctx.layout.log_vscroll {
                                if let Some((grab_off, jumped)) = sb.on_press(x, y) {
                                    if let Some(new_scroll) = jumped {
                                        ctx.ui.journal.scroll = new_scroll;
                                    }
                                    drag = DragState::LogVScroll { grab_off };
                                    ctx.ui.log_vscroll_dragging = true;
                                    need_paint = true;
                                }
                            }
                        }
                        HitTarget::InspectorLogsBox | HitTarget::None => {
                            if ctx.ui.focus == FocusPane::Search {
                                ctx.ui.focus = FocusPane::List;
                                need_paint = true;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == win => {
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ks = keys.shifted_keysym(kp.detail, shift);
                    let g0 = keys.group0_keysym(kp.detail);

                    if ks == XK_F1 {
                        let _ = dispatch_action(
                            "about",
                            &mut ctx,
                            &mut surf,
                            &mut text,
                            &mut icons,
                            &mut clipboard,
                            win_w,
                            win_h,
                            0,
                        );
                        need_paint = true;
                        continue;
                    }
                    if ks == XK_F5 {
                        let _ = dispatch_action(
                            "refresh",
                            &mut ctx,
                            &mut surf,
                            &mut text,
                            &mut icons,
                            &mut clipboard,
                            win_w,
                            win_h,
                            0,
                        );
                        need_paint = true;
                        continue;
                    }
                    if ctrl && (g0 == b'f' as u32 || g0 == b'F' as u32) {
                        ctx.ui.focus = FocusPane::Search;
                        need_paint = true;
                        continue;
                    }
                    if ctrl
                        && (g0 == b'c' as u32 || g0 == b'C' as u32)
                        && ctx.ui.focus != FocusPane::Search
                    {
                        let _ = dispatch_action(
                            "copy_unit",
                            &mut ctx,
                            &mut surf,
                            &mut text,
                            &mut icons,
                            &mut clipboard,
                            win_w,
                            win_h,
                            0,
                        );
                        continue;
                    }
                    if ctrl && (g0 == b'q' as u32 || g0 == b'Q' as u32) {
                        break 'main;
                    }

                    if ctx.ui.focus == FocusPane::Search {
                        if ks == XK_ESCAPE {
                            if !ctx.ui.search_query.is_empty() {
                                ctx.ui.search_query.clear();
                                ctx.ui.scroll_y = 0;
                            } else {
                                ctx.ui.focus = FocusPane::List;
                            }
                            need_paint = true;
                        } else if ks == XK_BACKSPACE {
                            ctx.ui.search_query.pop();
                            ctx.ui.scroll_y = 0;
                            need_paint = true;
                        } else if ks == XK_RETURN || ks == XK_KP_ENTER || ks == XK_DOWN {
                            ctx.ui.focus = FocusPane::List;
                            let rows = visible_services(&ctx.scan_res.services, &ctx.ui);
                            if let Some(first) = rows.first() {
                                let first_id = first.id();
                                if ctx.ui.selected_id.as_deref() != Some(first_id.as_str()) {
                                    ctx.ui.selected_id = Some(first_id);
                                    ctx.request_journal_for_selected(&bg_tx, false);
                                }
                            }
                            need_paint = true;
                        } else if !ctrl {
                            if let Some(ch) = keysym_to_char(ks) {
                                if ctx.ui.search_query.len() < 80 {
                                    ctx.ui.search_query.push(ch);
                                    ctx.ui.scroll_y = 0;
                                    need_paint = true;
                                }
                            }
                        }
                        continue;
                    }

                    // Table navigation
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        if ctx.current_service().is_some() {
                            let _ = dispatch_action(
                                "properties",
                                &mut ctx,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                &mut clipboard,
                                win_w,
                                win_h,
                                0,
                            );
                            need_paint = true;
                        }
                    } else if matches!(
                        ks,
                        XK_UP | XK_DOWN | XK_PAGE_UP | XK_PAGE_DOWN | XK_HOME | XK_END
                    ) {
                        let rows = visible_services(&ctx.scan_res.services, &ctx.ui);
                        if !rows.is_empty() {
                            ctx.ui.focus = FocusPane::List;
                            let cur_idx = ctx
                                .ui
                                .selected_id
                                .as_deref()
                                .and_then(|id| rows.iter().position(|s| s.id() == id));
                            let row_h = ((ROW_H_LOGICAL as f32) * scale).max(28.0);
                            let page =
                                ((ctx.layout.table_body_rect.h as f32 / row_h) as usize).max(1);
                            let next_idx = match ks {
                                XK_UP => cur_idx.map(|i| i.saturating_sub(1)).unwrap_or(0),
                                XK_DOWN => {
                                    cur_idx.map(|i| (i + 1).min(rows.len() - 1)).unwrap_or(0)
                                }
                                XK_PAGE_UP => {
                                    cur_idx.map(|i| i.saturating_sub(page)).unwrap_or(0)
                                }
                                XK_PAGE_DOWN => {
                                    cur_idx.map(|i| (i + page).min(rows.len() - 1)).unwrap_or(0)
                                }
                                XK_HOME => 0,
                                XK_END => rows.len() - 1,
                                _ => 0,
                            };
                            ctx.ui.selected_id = Some(rows[next_idx].id());
                            ctx.ensure_selection_visible(scale);
                            ctx.request_journal_for_selected(&bg_tx, false);
                            need_paint = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if need_paint {
            repaint_now(&mut ctx, &mut surf, &mut text, &mut icons, win_w, win_h);
        }

        if x_lost {
            break 'main;
        }

        // Sleep until X11 / IPC / inotify / a background thread / a signal needs us, or the
        // next time-based job is due. Idle = poll(-1) = 0 wakeups.
        let deadline = [
            ctx.ui.copied_tag.map(|(_, at)| at + Duration::from_millis(1400)),
            pending_debounce,
        ]
        .into_iter()
        .flatten()
        .min();
        let timeout_ms = wake::loop_poll_ms(
            wake::LoopNeeds {
                deadline,
                no_wake: !loop_wake.is_live(),
                no_watch: file_watcher.is_none(),
                ipc_clients: ipc_server
                    .as_ref()
                    .is_some_and(|srv| !srv.client_fds().is_empty()),
            },
            Instant::now(),
        );
        let mut pfds = Vec::with_capacity(8);
        pfds.push(libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        pfds.push(libc::pollfd {
            fd: loop_wake.fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        pfds.push(libc::pollfd {
            fd: wake::signal_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        pfds.push(libc::pollfd {
            fd: file_watcher.as_ref().map_or(-1, |w| w.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(ref srv) = ipc_server {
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
        // SAFETY: `pfds` is a valid contiguous slice of `pollfd`.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc > 0 {
            if wake::x_fd_dead(pfds[0].revents) {
                // X server gone: without this, poll() would return at once forever (100% CPU).
                x_lost = true;
                break 'main;
            }
            if pfds[1].revents != 0 {
                loop_wake.drain();
            }
            if pfds[3].revents != 0 {
                if let Some(w) = file_watcher.as_mut() {
                    if !w.drain_changes().is_empty() {
                        theme_dirty = true;
                    }
                }
            }
        }
    }

    // Save outer window geometry on clean shutdown (only when not embedded; without X every
    // query would fail, so skip it when the connection is gone)
    if opts.embed.is_none() && !x_lost {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
                let maxed = window_geom::is_maximized(&conn, win);
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, maxed, scale));
            }
        }
    }

    drop(ipc_server.take());
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    shm_surface::trim_heap();
    let _ = ThemeTarget::Apps;
}

/// Next queued X event; on a connection error set `lost` and stop draining.
pub(crate) fn next_x_event(conn: &RustConnection, lost: &mut bool) -> Option<Event> {
    match conn.poll_for_event() {
        Ok(ev) => ev,
        Err(_) => {
            *lost = true;
            None
        }
    }
}

/// Normalize a path returned by a save dialog (trim, expand `~/`, default to `.txt` if extensionless).
fn normalize_export_path(raw: &str, home: &std::path::Path) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut path = if let Some(rest) = trimmed.strip_prefix("~/") {
        home.join(rest)
    } else if trimmed == "~" {
        home.join("services.txt")
    } else {
        PathBuf::from(trimmed)
    };
    if path.extension().is_none() {
        path.set_extension("txt");
    }
    Some(path)
}

/// Open a native Save File dialog (`nfua-filedialog --save` -> `zenity` -> `kdialog`)
/// supporting both tab-delimited `.txt` and comma-delimited `.csv`.
fn pick_export_save_path(home: &std::path::Path, light: bool) -> Option<PathBuf> {
    use std::process::{Command, Stdio};
    let dir_str = home.to_string_lossy().into_owned();
    let theme_arg = if light { "light" } else { "dark" };

    let export_title = i18n::tr("Export List");
    let zenity_title_arg = format!("--title={export_title}");
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--save",
            "--title",
            export_title,
            "--dir",
            &dir_str,
            "--name",
            "services.txt",
            "--theme",
            theme_arg,
            "--filter",
            "Text (Tab Delimited)|*.txt",
            "--filter",
            "Text (Comma Delimited)|*.csv",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return normalize_export_path(&line, home);
        }
        return None;
    }

    let default_file = home.join("services.txt").to_string_lossy().into_owned();
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--save",
            "--confirm-overwrite",
            &zenity_title_arg,
            &format!("--filename={default_file}"),
            "--file-filter=Text (Tab Delimited) (*.txt) | *.txt",
            "--file-filter=Text (Comma Delimited) (*.csv) | *.csv",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return normalize_export_path(&line, home);
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getsavefilename",
            &default_file,
            "*.txt|Text (Tab Delimited)\n*.csv|Text (Comma Delimited)",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return normalize_export_path(&line, home);
        }
        return None;
    }

    None
}

#[cfg(test)]
mod bus_signal_tests {
    use super::*;

    #[test]
    fn only_service_unit_changes_trigger_a_rescan() {
        assert!(bus_signal_wants_rescan("UnitFilesChanged", "/org/freedesktop/systemd1", ""));
        assert!(bus_signal_wants_rescan("Reloading", "/org/freedesktop/systemd1", ""));
        assert!(bus_signal_wants_rescan("JobRemoved", "/org/freedesktop/systemd1", "cups.service"));
        assert!(!bus_signal_wants_rescan("JobRemoved", "/org/freedesktop/systemd1", "fstrim.timer"));
        assert!(!bus_signal_wants_rescan("UnitNew", "/org/freedesktop/systemd1", "session-3.scope"));
        assert!(bus_signal_wants_rescan("UnitRemoved", "/org/freedesktop/systemd1", ""));
        assert!(bus_signal_wants_rescan(
            "PropertiesChanged",
            "/org/freedesktop/systemd1/unit/cups_2eservice",
            ""
        ));
        assert!(!bus_signal_wants_rescan(
            "PropertiesChanged",
            "/org/freedesktop/systemd1/unit/dev_2dsda_2edevice",
            ""
        ));
        assert!(!bus_signal_wants_rescan("StartupFinished", "/org/freedesktop/systemd1", ""));
        assert!(!bus_signal_wants_rescan("", "", ""));
    }
}

#[cfg(test)]
mod journal_gate_tests {
    use super::*;

    fn req(n: &str) -> JournalReq {
        (n.to_string(), Scope::System, n.to_string(), true)
    }

    #[test]
    fn only_one_fetch_runs_and_the_latest_queued_request_wins() {
        let mut g = JournalGate::default();
        assert_eq!(g.request(req("a")).map(|r| r.0), Some("a".into()));
        // Key repeat while "a" runs: nothing new starts, only the last one is kept.
        assert!(g.request(req("b")).is_none());
        assert!(g.request(req("c")).is_none());
        assert!(g.request(req("d")).is_none());
        assert_eq!(g.finished().map(|r| r.0), Some("d".into()));
        assert!(g.request(req("e")).is_none());
        assert_eq!(g.finished().map(|r| r.0), Some("e".into()));
        assert!(g.finished().is_none());
        assert!(!g.in_flight);
        assert_eq!(g.request(req("f")).map(|r| r.0), Some("f".into()));
    }
}

#[cfg(test)]
mod export_dialog_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn normalize_export_path_preserves_txt_and_csv_and_defaults_extension() {
        let home = Path::new("/tmp/home-test");
        assert_eq!(normalize_export_path("", home), None);
        assert_eq!(normalize_export_path("   ", home), None);
        assert_eq!(
            normalize_export_path("~/all services.csv\n", home),
            Some(PathBuf::from("/tmp/home-test/all services.csv"))
        );
        assert_eq!(
            normalize_export_path("/tmp/out/list.txt", home),
            Some(PathBuf::from("/tmp/out/list.txt"))
        );
        assert_eq!(
            normalize_export_path("/tmp/out/services", home),
            Some(PathBuf::from("/tmp/out/services.txt"))
        );
    }

    #[test]
    fn export_services_supports_txt_and_csv_formats() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-services-export-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let mut svc = Service::new(Scope::User, "demo.service".into());
        svc.display = "Demo \"Service\"".into();
        svc.description = "Sample, desc\twith tab".into();
        svc.long_desc = "Sample, desc\twith tab".into();
        svc.load = "loaded".into();
        svc.active = "active".into();
        svc.sub = "running".into();
        svc.file_state = "enabled".into();
        svc.user = "tester".into();
        let rows = vec![&svc];

        let txt_path = tmp.join("services.txt");
        export_services_to_file(&rows, &txt_path).expect("export txt");
        let txt = std::fs::read_to_string(&txt_path).unwrap();
        assert!(txt.starts_with("Name\tDescription\tStatus\tStartup Type\tLog On As\n"));
        assert!(txt.contains("Demo \"Service\"\tSample, desc with tab\tRunning\t"));

        let csv_path = tmp.join("services.csv");
        export_services_to_file(&rows, &csv_path).expect("export csv");
        let csv = std::fs::read_to_string(&csv_path).unwrap();
        assert!(csv.starts_with("\"Name\",\"Description\",\"Status\",\"Startup Type\",\"Log On As\"\n"));
        assert!(csv.contains("\"Demo \"\"Service\"\"\",\"Sample, desc\twith tab\",\"Running\","));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_selection() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut svc = Service::new(Scope::User, "demo.service".into());
        svc.display = "Demo Service".into();
        svc.description = "Sample service".into();
        svc.active = "active".into();
        svc.sub = "running".into();
        let services = vec![svc];
        let mut ui = UiState::new(ViewMode::Extended, true, false);
        ui.selected_id = Some(services[0].id());
        let pal = Palette::for_mode(true, "#0067c0");
        let mut icons = IconCache::new();
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons.clear();
            let w = (1200.0 * ch.new).round() as u32;
            let h = (680.0 * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            let lay = render_main_window(&mut surf, &mut text, &mut icons, &pal, ch.new, &mut ui, &services, None);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert!(lay.search_rect.w > 0 && lay.search_rect.h > 0);
            assert_eq!(ui.selected_id.as_deref(), Some(services[0].id().as_str()));
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, win, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }
}
