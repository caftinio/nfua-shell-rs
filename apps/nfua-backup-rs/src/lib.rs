//! `nfua-backup-rs`: 1:1 pixel-perfect & behavior-perfect native Rust rewrite of
//! Backup and Restore (`nfua-backup`) for NFUA OS.

mod apply;
mod conditions;
mod drives;
mod engine;
mod fmt_util;
mod keyring;
mod listing;
mod modal_dialogs;
mod notify;
mod profile_sync;
mod repo;
mod restore;
mod restore_fs;
mod runner;
mod safety;
mod schedule;
mod secret;
mod settings;
mod theme;
mod ui;

use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::{self, IconLoader};
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self as shell_theme, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use nfua_common_rs::xkb::{self, keysym_to_char, CoreKeymap};
use crate::fmt_util::{fmt_datetime, fmt_int, fmt_size, fmt_vtime};
use crate::repo::{ChildEntry, Repo, ResticRepo, VersionRow};
use crate::settings::{APP, DAYS, DAY_NAMES, DISPLAY_NAME, MY_FILES, SETTINGS_EXTRA, VERSION};
use crate::theme::{resolve_palette, Palette};
use crate::ui::{
    AppState, LayoutInfo, Page, UiHit, CONFLICT_OPTIONS, DEFAULT_H_LOG, DEFAULT_W_LOG, MIN_H_LOG,
    MIN_W_LOG,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_KP_ENTER: u32 = 0xff8d;

static UI_QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_ui_sigterm(_: libc::c_int) {
    UI_QUIT.store(true, Ordering::SeqCst);
}

const HELP_TEXT: &str = "\
Backup and Restore (NFUA OS): versioned backups of files and settings to a folder or drive.

    nfua-backup                         open the window
    nfua-backup --standalone            open independent window without single-instance lock
    nfua-backup --run [--anyway]        back up now (JSON result; --anyway: also while Game Mode
                                        or power saving is on)
    nfua-backup --scheduled             what the timer runs (waits for the drive / Game Mode)
    nfua-backup --cancel                stop the running backup
    nfua-backup --target PATH           choose the backup folder or drive ('' = none)
    nfua-backup --list --json [--sizes] settings, drive, versions, schedule, last result
    nfua-backup --plan backup           what a backup would copy now (dry run, JSON)
    nfua-backup --plan restore VERSION [--item PATH]... [--to DIR] [--conflict keep_both|replace|skip]
    nfua-backup --restore VERSION [--item PATH]... [--to DIR] [--conflict ...] --yes
    nfua-backup --delete VERSION --yes  remove one version
    nfua-backup --export-profile FILE   save portable 1-file OS profile snapshot (JSON)
    nfua-backup --import-profile FILE [--dry-run]
                                        apply a 1-file OS profile snapshot (.bak backups kept)
    nfua-backup --inspect-profile FILE  inspect a portable OS profile snapshot (JSON summary)
    nfua-backup --set-password          the password of the encrypted backup (first line of stdin),
                                        checked against the drive's backup, kept in the keyring
    nfua-backup --status | --get KEY | --set KEY=VALUE [...] | --keys
    nfua-backup --quit | --version

VERSION: a name from --list (2026-11-19_190000), a date prefix (2026-11-19) or `latest`.
PATH inside a version: home/Documents, home/.config, root/srv/data ... (default: everything).
Changes (run, restore, delete, schedule, target, cancel) are refused from an agent session.";

fn fail(msg: &str, rc: i32) -> i32 {
    eprintln!("{APP}: {msg}");
    rc
}

fn dump_json(val: &Value) {
    if let Ok(s) = serde_json::to_string_pretty(val) {
        println!("{s}");
    }
}

fn opt_value<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    if let Some(pos) = args.iter().position(|a| a == name) {
        if pos + 1 >= args.len() {
            return Err(format!("{name} needs a value"));
        }
        return Ok(Some(args[pos + 1].as_str()));
    }
    Ok(None)
}

fn opt_values(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0..args.len().saturating_sub(1) {
        if args[i] == name {
            out.push(args[i + 1].clone());
        }
    }
    out
}

fn theme_status_fields(setting: &str) -> Map<String, Value> {
    let mut m = shell_theme::status_fields(ThemeTarget::Apps);
    let eff = match setting {
        "light" => "light",
        "dark" => "dark",
        _ => m.get("theme").and_then(Value::as_str).unwrap_or("dark"),
    };
    let eff_owned = eff.to_string();
    m.insert("theme".into(), json!(eff_owned));
    m.insert("theme_setting".into(), json!(setting));
    m.insert("has_light".into(), json!(true));
    m
}

fn stopped_state() -> Map<String, Value> {
    let s = settings::load();
    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    for (k, v) in theme_status_fields(&s.theme) {
        st.insert(k, v);
    }
    st
}

fn parse_set_args(table: &KeyTable, rest: &[String]) -> Result<Map<String, Value>, String> {
    if rest.is_empty() {
        return Err("--set needs KEY=VALUE or KEY VALUE".to_string());
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    if rest.len() == 2 && !rest[0].contains('=') {
        pairs.push((rest[0].clone(), rest[1].clone()));
    } else {
        for arg in rest {
            let Some((k, v)) = arg.split_once('=') else {
                return Err(format!("expected KEY=VALUE, got {arg:?}"));
            };
            pairs.push((k.to_string(), v.to_string()));
        }
    }
    let mut out = Map::new();
    for (k, raw_s) in pairs {
        let parsed = settings::parse_key(table, &k, &Value::String(raw_s))?;
        out.insert(k, parsed);
    }
    Ok(out)
}

fn run_cli_hooks(args: &[String], sock: &Path, table: &KeyTable) -> i32 {
    match args[0].as_str() {
        "--keys" => {
            if args.iter().any(|a| a == "--json") {
                dump_json(&table.keys_json());
            } else {
                println!("{}", table.markdown_table());
            }
            0
        }
        "--status" => {
            let st = cli::query_status(
                table,
                Some(sock),
                &settings::settings_path(),
                stopped_state,
                || ipc::lock_pid(APP),
            );
            dump_json(&Value::Object(st));
            0
        }
        "--get" => {
            if args.len() != 2 {
                return fail("--get KEY", cli::USAGE);
            }
            let key = &args[1];
            if table.get(key).is_none() {
                return fail(&format!("unknown key {key:?}"), cli::USAGE);
            }
            if let AskResult::Reply(rep) = ipc::ask(sock, &format!("GET {key}"), Duration::from_secs(2)) {
                if let Some(body) = rep.strip_prefix("OK ") {
                    println!("{body}");
                    return 0;
                }
            }
            let cur = settings::load().to_map();
            if let Some(val) = cur.get(key) {
                if let Some(s) = val.as_str() {
                    println!("{s}");
                } else {
                    println!("{val}");
                }
            }
            0
        }
        "--set" => {
            if let Some(why) = safety::gate() {
                return fail(&why, cli::REFUSED);
            }
            let parsed = match parse_set_args(table, &args[1..]) {
                Ok(m) => m,
                Err(e) => return fail(&e, cli::USAGE),
            };
            // Try live window first if running
            let payload = serde_json::to_string(&Value::Object(parsed.clone())).unwrap_or_default();
            match ipc::ask(sock, &format!("SETMANY {payload}"), Duration::from_secs(3)) {
                AskResult::Reply(rep) => {
                    if rep == "OK" || rep.starts_with("OK ") {
                        return 0;
                    }
                    let msg = rep.strip_prefix("ERR ").unwrap_or(&rep);
                    return fail(msg, cli::REFUSED);
                }
                AskResult::NoServer => {}
                AskResult::NoReply => {
                    return fail("running window did not answer", cli::REFUSED);
                }
            }
            match apply::write_many(&parsed) {
                Ok(()) => 0,
                Err(e) => fail(&e, cli::REFUSED),
            }
        }
        _ => fail("unsupported hook", cli::USAGE),
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    shm_surface::configure_glibc_allocator();
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    let rc = dispatch(&args);
    std::process::exit(rc);
}

fn dispatch(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return 0;
    }
    if args.first().map(String::as_str) == Some("--version") {
        println!("{APP} {VERSION}");
        return 0;
    }

    let sock = ipc::socket_path(APP, true);
    let table = settings::key_table();

    if let Some(first) = args.first() {
        if cli::HOOKS.contains(&first.as_str()) {
            return run_cli_hooks(args, &sock, &table);
        }
    }

    if args.iter().any(|a| a == "--list") {
        if !args.iter().any(|a| a == "--json") {
            return fail("--list needs --json (the only output form)", cli::USAGE);
        }
        let sizes = args.iter().any(|a| a == "--sizes");
        dump_json(&listing::everything(sizes));
        return 0;
    }

    if args.first().map(String::as_str) == Some("--plan") {
        if args.get(1).map(String::as_str) == Some("backup") {
            dump_json(&listing::plan_backup());
            return 0;
        }
        if args.get(1).map(String::as_str) == Some("restore") && args.len() >= 3 {
            let conflict = match opt_value(args, "--conflict") {
                Ok(Some(c)) => c,
                Ok(None) => "keep_both",
                Err(e) => return fail(&e, cli::USAGE),
            };
            if !restore::CONFLICTS.contains(&conflict) {
                return fail("--conflict keep_both|replace|skip", cli::USAGE);
            }
            let to = match opt_value(args, "--to") {
                Ok(v) => v,
                Err(e) => return fail(&e, cli::USAGE),
            };
            let items = opt_values(args, "--item");
            dump_json(&listing::plan_restore(&args[2], &items, to, conflict));
            return 0;
        }
        return fail("--plan backup | --plan restore VERSION [...]", cli::USAGE);
    }

    if matches!(args.first().map(String::as_str), Some("--run" | "--scheduled")) {
        let scheduled = args[0] == "--scheduled";
        let anyway = args.iter().any(|a| a == "--anyway");
        let show_prog = args.iter().any(|a| a == "--progress");
        let mut printer = |d: &Map<String, Value>| {
            println!("{}", json!({"progress": d}));
            let _ = io::stdout().flush();
        };
        let (rc, res) = runner::run(
            scheduled,
            anyway,
            if show_prog { Some(&mut printer) } else { None },
        );
        dump_json(&Value::Object(res));
        return rc;
    }

    if args.first().map(String::as_str) == Some("--cancel") {
        match runner::cancel() {
            Ok(()) => {
                dump_json(&json!({"done": true, "why": Value::Null}));
                return 0;
            }
            Err(why) => {
                dump_json(&json!({"done": false, "why": why}));
                return 1;
            }
        }
    }

    if args.first().map(String::as_str) == Some("--target") {
        if args.len() != 2 {
            return fail("--target PATH", cli::USAGE);
        }
        if let Some(why) = safety::gate() {
            dump_json(&json!({"done": false, "why": why}));
            return 1;
        }
        match runner::set_target(&args[1]) {
            Ok(drive) => {
                dump_json(&json!({"done": true, "drive": drive}));
                return 0;
            }
            Err(why) => {
                dump_json(&json!({"done": false, "why": why}));
                return 1;
            }
        }
    }

    if args.first().map(String::as_str) == Some("--set-password") {
        if let Some(why) = safety::gate() {
            dump_json(&json!({"done": false, "why": why}));
            return 1;
        }
        let s = settings::load();
        let target = match runner::where_target(&s) {
            Ok(t) => t,
            Err(why) => {
                dump_json(&json!({"done": false, "why": why}));
                return 1;
            }
        };
        // Read straight into a wipe-on-drop buffer.
        let pw = secret::Secret::read_line(&mut io::stdin().lock(), 1024 * 1024)
            .unwrap_or_default();
        let pw = pw.as_str();
        if pw.is_empty() {
            return fail(
                "--set-password reads the password from the first line of standard input",
                cli::USAGE,
            );
        }
        let mut rr = ResticRepo::new(s, target);
        match rr.set_password(pw) {
            Ok(()) => {
                dump_json(&json!({"done": true}));
                return 0;
            }
            Err(e) => {
                dump_json(&json!({"done": false, "why": e.message()}));
                return 1;
            }
        }
    }

    if matches!(args.first().map(String::as_str), Some("--restore" | "--delete")) {
        if args.len() < 2 {
            return fail(&format!("{} VERSION ... --yes", args[0]), cli::USAGE);
        }
        if let Some(why) = safety::gate() {
            dump_json(&json!({"done": false, "why": why}));
            return 1;
        }
        if !args.iter().any(|a| a == "--yes") {
            dump_json(&json!({"done": false, "why": "nothing done: add --yes after checking --plan / --list"}));
            return 1;
        }
        let s = settings::load();
        let target = match runner::where_target(&s) {
            Ok(t) => t,
            Err(why) => {
                dump_json(&json!({"done": false, "why": why}));
                return 1;
            }
        };
        let mut rp = Repo::open(s, target);
        let v = match rp.find(&args[1]) {
            Ok(Some(v)) => v,
            Ok(None) => {
                dump_json(&json!({"done": false, "why": format!("no version {:?}", args[1])}));
                return 1;
            }
            Err(e) => {
                dump_json(&json!({"done": false, "why": e.message()}));
                return 1;
            }
        };
        if args[0] == "--delete" {
            return match rp.delete(&v) {
                Ok(()) => {
                    dump_json(&json!({"done": true, "deleted": v.name}));
                    0
                }
                Err(e) => {
                    dump_json(&json!({"done": false, "why": e.message()}));
                    1
                }
            };
        }
        let conflict = match opt_value(args, "--conflict") {
            Ok(Some(c)) => c,
            Ok(None) => "keep_both",
            Err(e) => return fail(&e, cli::USAGE),
        };
        if !restore::CONFLICTS.contains(&conflict) {
            return fail("--conflict keep_both|replace|skip", cli::USAGE);
        }
        let to = match opt_value(args, "--to") {
            Ok(v) => v,
            Err(e) => return fail(&e, cli::USAGE),
        };
        let mut items = opt_values(args, "--item");
        if items.is_empty() {
            items = listing::default_items(&mut rp, &v);
        }
        for it in &items {
            if let Err(e) = restore::check_item(it) {
                dump_json(&json!({"done": false, "why": e}));
                return 1;
            }
        }
        let opened = match rp.opened(&v, &items) {
            Ok(o) => o,
            Err(e) => {
                dump_json(&json!({"done": false, "why": e.message()}));
                return 1;
            }
        };
        return match restore::run(
            &opened.view_path,
            &items,
            to.map(Path::new),
            conflict,
            None,
            false,
            None,
            None,
        ) {
            Ok(mut r) => {
                let failed = r.get("failed").and_then(Value::as_u64).unwrap_or(0);
                r.insert("done".into(), json!(failed == 0));
                r.insert("version".into(), json!(v.name));
                r.insert("items".into(), json!(items));
                dump_json(&Value::Object(r));
                if failed == 0 { 0 } else { 1 }
            }
            Err(e) => {
                dump_json(&json!({"done": false, "why": e}));
                1
            }
        };
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return 0;
    }

    if args.iter().any(|a| a == "--export-profile") {
        let raw_path = match opt_value(args, "--export-profile") {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--export-profile needs a file path", cli::USAGE),
            Err(e) => return fail(&e, cli::USAGE),
        };
        let out_path = settings::expand_user(raw_path);
        let config_root = paths::xdg_base(XdgKind::Config);
        let home_dir = settings::home();
        return match profile_sync::export_profile_from(&config_root, &home_dir, &out_path) {
            Ok(summary) => {
                dump_json(&json!({
                    "done": true,
                    "path": out_path.display().to_string(),
                    "summary": summary,
                }));
                0
            }
            Err(why) => {
                dump_json(&json!({"done": false, "why": why}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--inspect-profile") {
        let raw_path = match opt_value(args, "--inspect-profile") {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--inspect-profile needs a file path", cli::USAGE),
            Err(e) => return fail(&e, cli::USAGE),
        };
        let in_path = settings::expand_user(raw_path);
        return match profile_sync::preview_profile(&in_path) {
            Ok(summary) => {
                dump_json(&json!({
                    "valid": true,
                    "path": in_path.display().to_string(),
                    "summary": summary,
                }));
                0
            }
            Err(why) => {
                dump_json(&json!({"valid": false, "why": why}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--import-profile") {
        let raw_path = match opt_value(args, "--import-profile") {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--import-profile needs a file path", cli::USAGE),
            Err(e) => return fail(&e, cli::USAGE),
        };
        let in_path = settings::expand_user(raw_path);
        let dry_run = args.iter().any(|a| a == "--dry-run");
        let config_root = paths::xdg_base(XdgKind::Config);
        let home_dir = settings::home();
        if dry_run {
            return match profile_sync::dry_run_import_plan(&in_path, &config_root, &home_dir) {
                Ok(plan) => {
                    dump_json(&plan);
                    0
                }
                Err(why) => {
                    dump_json(&json!({"done": false, "dry_run": true, "why": why}));
                    1
                }
            };
        }
        if let Some(why) = safety::gate() {
            dump_json(&json!({"done": false, "why": why}));
            return 1;
        }
        return match profile_sync::import_profile_into(&in_path, &config_root, &home_dir) {
            Ok(mut report) => {
                report.reloaded_daemons = profile_sync::notify_shell_reload();
                dump_json(&json!({"done": true, "report": report}));
                0
            }
            Err(why) => {
                dump_json(&json!({"done": false, "why": why}));
                1
            }
        };
    }

    // Parse GUI options
    let mut standalone = false;
    let mut start_page: Option<Page> = None;
    let mut force_theme: Option<bool> = None;
    let mut shot_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => standalone = true,
            "--page" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return fail("--page needs a page name", cli::USAGE);
                };
                start_page = Page::from_key(val);
                if start_page.is_none() {
                    return fail(&format!("unknown page {val:?}"), cli::USAGE);
                }
            }
            "--theme" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return fail("--theme needs light|dark", cli::USAGE);
                };
                match val.as_str() {
                    "light" => force_theme = Some(true),
                    "dark" => force_theme = Some(false),
                    _ => return fail("--theme light|dark", cli::USAGE),
                }
            }
            "--shot" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return fail("--shot needs a PNG path", cli::USAGE);
                };
                shot_path = Some(PathBuf::from(val));
                standalone = true;
            }
            a if a.starts_with('-') => {
                return fail(&format!("unknown argument {a} (see --help)"), cli::USAGE);
            }
            _ => {}
        }
        i += 1;
    }

    // Single-instance handover unless --standalone / --shot
    if !standalone {
        let msg = match start_page {
            Some(p) => format!("SHOW\t{}", p.key()),
            None => "SHOW".to_string(),
        };
        match ipc::ask(&sock, &msg, Duration::from_secs(5)) {
            AskResult::Reply(_) => return 0,
            AskResult::NoReply => {
                return fail(&format!("the open {APP} window does not answer"), 1);
            }
            AskResult::NoServer => {}
        }
    }

    run_gui(standalone, start_page, force_theme, shot_path)
}

// =========================================================================
// Background Worker Messages + Self-Pipe Wakeup
// =========================================================================

struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [0 as RawFd; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.read_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

enum WorkerMsg {
    EstimateDone(Value),
    VersionsLoaded {
        versions: Vec<VersionRow>,
        why: Option<String>,
    },
    TreeRootLoaded {
        ver_name: String,
        kids: Result<Vec<ChildEntry>, String>,
    },
    PreviewLoaded {
        rel: String,
        is_image: bool,
        data: Result<Vec<u8>, String>,
    },
    BackupFinished {
        anyway: bool,
        result: Map<String, Value>,
    },
    RestoreDone(Result<Map<String, Value>, String>),
    RestoreProgress(String),
    RestorePrepared(Box<PreparedRestore>),
    DeleteDone(Result<(), String>),
    FilterResults {
        ver_name: String,
        needle: String,
        rows: Vec<ui::FlatTreeRow>,
    },
}

/// Generation of the newest restore-filter search; older searches stop early.
static FILTER_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Start (or cancel) the whole-snapshot search when the filter text or snapshot changed since
/// the last request. `last` remembers the (version, needle) pair already asked for.
fn sync_filter_search(
    state: &mut AppState,
    last: &mut Option<(String, String)>,
    wtx: &Sender<WorkerMsg>,
    wake_fd: RawFd,
) -> bool {
    let needle = state.restore_needle();
    let ver = state.current_version().cloned();
    let want = match (&ver, needle.is_empty()) {
        (Some(v), false) => Some((v.name.clone(), needle.clone())),
        _ => None,
    };
    if *last == want {
        return false;
    }
    *last = want.clone();
    let gen = FILTER_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let (Some((ver_name, needle)), Some(sn)) = (want, ver) else {
        state.filter_hits = None;
        state.filter_searching = false;
        return true;
    };
    state.filter_searching = true;
    let s = state.settings.clone();
    let tx = wtx.clone();
    thread::spawn(move || {
        let Ok(target) = runner::where_target(&s) else {
            send_worker(&tx, wake_fd, WorkerMsg::FilterResults { ver_name, needle, rows: Vec::new() });
            return;
        };
        let mut rp = Repo::open(s, target);
        let mut children = |rel: &str| rp.children(&sn, rel).unwrap_or_default();
        let keep_going = || FILTER_GEN.load(Ordering::SeqCst) == gen;
        if let Some(rows) = ui::search_snapshot(&needle, &mut children, &keep_going) {
            send_worker(&tx, wake_fd, WorkerMsg::FilterResults { ver_name, needle, rows });
        }
    });
    true
}

fn send_worker(tx: &Sender<WorkerMsg>, wake_fd: RawFd, msg: WorkerMsg) {
    let _ = tx.send(msg);
    let b = [1u8];
    unsafe {
        libc::write(wake_fd, b.as_ptr() as *const libc::c_void, 1);
    }
}

// =========================================================================
// X11 GUI Main Loop
// =========================================================================

fn run_gui(
    standalone: bool,
    start_page: Option<Page>,
    force_theme: Option<bool>,
    shot_path: Option<PathBuf>,
) -> i32 {
    let _ = i18n::reload_active_locale();
    let _instance_lock = if !standalone {
        match InstanceLock::acquire_app(APP).ok().flatten() {
            Some(l) => Some(l),
            None => {
                let sock = ipc::socket_path(APP, true);
                return if ipc::hand_over(&sock, "SHOW", Duration::from_secs(8), Duration::from_secs(2)).is_some() {
                    0
                } else {
                    1
                };
            }
        }
    } else {
        None
    };

    if safety::gate().is_none() {
        let _ = schedule::migrate_legacy(&settings::load());
        // A restore that died half-way (crash, power loss) is put back before anything else.
        let _ = restore::recover_interrupted(&settings::state_dir());
    }

    UI_QUIT.store(false, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_ui_sigterm as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => return fail(&format!("cannot connect to X11: {e}"), 1),
    };
    let mut scale = detect_scale_strict(Some(&conn), screen_num);
    if (scale - 1.0).abs() < 0.01 {
        let cfg_scale = nfua_common_rs::x11::app_scale(APP) as f32;
        if cfg_scale.is_finite() && cfg_scale > 1.01 {
            scale = cfg_scale.clamp(0.5, 4.0);
        }
    }
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => return fail("cannot initialize font engine", 1),
    };
    let mut icons = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut phys_keys = PhysicalKeys::from_connection(&conn);
    // XKB-aware connection: KeyPress state then carries the active layout group, so typed text
    // follows the Ukrainian layout (shared with the modal dialogs on this connection).
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut tkeys = CoreKeymap::from_connection(&conn);

    let geom_store = WindowGeomStore::for_app(APP).ok();
    let def_w = ((DEFAULT_W_LOG as f32) * scale).round() as u32;
    let def_h = ((DEFAULT_H_LOG as f32) * scale).round() as u32;
    let min_w = ((MIN_W_LOG as f32) * scale).round() as u32;
    let min_h = ((MIN_H_LOG as f32) * scale).round() as u32;

    let saved = if shot_path.is_some() {
        None
    } else {
        geom_store.as_ref().and_then(|s| s.load("main", scale))
    };
    let (req_x, req_y, req_w, req_h) = match saved {
        Some(g) => (g.x, g.y, g.w.max(min_w), g.h.max(min_h)),
        None => (120, 80, def_w, def_h),
    };
    let (wx, wy, ww, wh) =
        window_geom::clamp_to_workarea(&conn, screen_num, req_x, req_y, req_w, req_h, min_w, min_h);

    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE,
    ) {
        Ok(w) => w,
        Err(e) => return fail(&format!("cannot create window: {e}"), 1),
    };
    window_geom::set_window_title(&conn, win.window, i18n::tr(DISPLAY_NAME));
    window_geom::set_wm_class(&conn, win.window, APP, APP);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);

    let mut state = AppState::new(settings::load(), safety::gate());
    if let Some(p) = start_page {
        state.page = p;
    }
    let mut local_theme_override: Option<String> = None;
    let mut pal = current_pal(&state, local_theme_override.as_deref(), force_theme);

    let wake = match WakePipe::new() {
        Ok(w) => w,
        Err(e) => return fail(&format!("cannot create wake pipe: {e}"), 1),
    };
    let wake_fd = wake.write_fd;
    let (wtx, wrx): (Sender<WorkerMsg>, Receiver<WorkerMsg>) = mpsc::channel();
    let mut filter_req: Option<(String, String)> = None;

    // Start single-instance Unix socket server unless --standalone
    let mut ipc_server = if !standalone {
        let sock = ipc::socket_path(APP, true);
        LineServer::bind(&sock).ok().flatten()
    } else {
        None
    };

    refresh_home_data(&mut state);
    if matches!(state.page, Page::Restore | Page::Versions) {
        if shot_path.is_some() {
            load_versions_sync(&mut state);
        } else {
            spawn_load_versions(&state, &wtx, wake_fd);
        }
    }

    // Paint initial frame BEFORE map_window (zero flash!)
    let mut layout = ui::render_and_clamp(&mut surf, &mut text, &mut state, &pal, scale);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    // If `--shot PNG` was requested, save rendered frame directly and exit cleanly.
    if let Some(ref sp) = shot_path {
        if let Some(parent) = sp.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(e) = surf.save_png(sp) {
            return fail(&format!("failed to save shot: {e}"), 1);
        }
        cursors.release(&conn);
        surf.release(&conn);
        let _ = conn.free_gc(win.gc);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        return 0;
    }

    let x_fd = conn.stream().as_raw_fd();
    let mut last_poll = Instant::now();
    let mut last_theme_check = Instant::now();
    let mut win_w = ww;
    let mut win_h = wh;
    let mut running = true;
    let mut need_paint = false;

    while running && !UI_QUIT.load(Ordering::SeqCst) {
        // 1. Drain X11 events. A broken connection (X server gone) ends the app: otherwise
        // poll() kept returning at once on the hung-up socket and the loop spun at 100% CPU.
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    running = false;
                    break;
                }
            };
            match ev {
                Event::Expose(e) if e.window == win.window && e.count == 0 => {
                    need_paint = true;
                }
                Event::ConfigureNotify(cfg) if cfg.window == win.window => {
                    let nw = (cfg.width as u32).max(min_w);
                    let nh = (cfg.height as u32).max(min_h);
                    if nw != win_w || nh != win_h {
                        win_w = nw;
                        win_h = nh;
                        surf.ensure_size(&conn, win_w, win_h);
                        need_paint = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        running = false;
                    }
                }
                Event::LeaveNotify(ln) if ln.event == win.window => {
                    if state.hover_hit.is_some() {
                        state.hover_hit = None;
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        need_paint = true;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let Some((ref sb_hit, grab)) = state.sb_drag {
                        if let Some((ref active_hit, sb)) = layout.active_sb {
                            if active_hit == sb_hit {
                                let ns = sb.drag_scroll(my, grab);
                                match sb_hit {
                                    UiHit::HomeScrollbarTrack => {
                                        if ns != state.home_scroll {
                                            state.home_scroll = ns;
                                            need_paint = true;
                                        }
                                    }
                                    UiHit::PageScrollbarTrack => {
                                        if ns != state.what_scroll {
                                            state.what_scroll = ns;
                                            need_paint = true;
                                        }
                                    }
                                    UiHit::SchedScrollbarTrack if ns != state.sched_scroll => {
                                        state.sched_scroll = ns;
                                        need_paint = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        continue;
                    }
                    let found = layout.hit_test(mx, my);
                    let new_hover = found.filter(|t| t.enabled).map(|t| t.hit.clone());
                    let new_cursor = found
                        .filter(|t| t.enabled)
                        .map(|t| t.cursor)
                        .unwrap_or(CursorKind::Arrow);
                    cursors.set(&conn, win.window, new_cursor);
                    if new_hover != state.hover_hit {
                        state.hover_hit = new_hover;
                        need_paint = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win.window => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        handle_wheel(&mut state, &layout, mx, my, dir, scale);
                        need_paint = true;
                    } else if bp.detail == 1 {
                        if let Some((ref sb_hit, sb)) = layout.active_sb {
                            if let Some((grab, jump)) = sb.on_press(mx, my) {
                                state.sb_drag = Some((sb_hit.clone(), grab));
                                if let Some(ns) = jump {
                                    match sb_hit {
                                        UiHit::HomeScrollbarTrack => state.home_scroll = ns,
                                        UiHit::PageScrollbarTrack => state.what_scroll = ns,
                                        UiHit::SchedScrollbarTrack => state.sched_scroll = ns,
                                        _ => {}
                                    }
                                }
                                need_paint = true;
                                continue;
                            }
                        }
                        if let Some(target) = layout.hit_test(mx, my).cloned() {
                            if target.enabled {
                                state.pressed_hit = Some(target.hit.clone());
                                need_paint = true;
                            }
                        } else if state.exclude_input_focused
                            || state.restore_filter_focused
                            || state.versions_filter_focused
                            || state.focused_spin.is_some()
                        {
                            state.exclude_input_focused = false;
                            state.restore_filter_focused = false;
                            state.versions_filter_focused = false;
                            state.focused_spin = None;
                            need_paint = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.event == win.window && br.detail == 1 => {
                    if state.sb_drag.take().is_some() {
                        let (mx, my) = (br.event_x as i32, br.event_y as i32);
                        state.hover_hit = layout
                            .hit_test(mx, my)
                            .filter(|t| t.enabled)
                            .map(|t| t.hit.clone());
                        need_paint = true;
                        continue;
                    }
                    let pressed = state.pressed_hit.take();
                    let (mx, my) = (br.event_x as i32, br.event_y as i32);
                    let ctrl = br.state.contains(KeyButMask::CONTROL);
                    if let Some(hit) = pressed {
                        let still_inside = layout
                            .hit_test(mx, my)
                            .is_some_and(|t| t.hit == hit && t.enabled);
                        if still_inside {
                            handle_click(
                                &conn,
                                screen_num,
                                &win,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                &mut state,
                                &mut pal,
                                &mut local_theme_override,
                                force_theme,
                                scale,
                                &layout,
                                hit,
                                ctrl,
                                &wtx,
                                wake_fd,
                                &mut running,
                            );
                        }
                        need_paint = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == win.window => {
                    handle_key(
                        (&conn, screen_num, &win),
                        (&mut surf, &mut text, &pal, scale),
                        &mut state,
                        (&phys_keys, &tkeys, kp.detail, kp.state),
                        (&wtx, wake_fd),
                    );
                    need_paint = true;
                }
                Event::MappingNotify(m) if m.request != x11rb::protocol::xproto::Mapping::POINTER => {
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    tkeys = CoreKeymap::from_connection(&conn);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    tkeys = CoreKeymap::from_connection(&conn);
                }
                _ => {}
            }
        }

        // 2. Drain background worker completions
        while let Ok(msg) = wrx.try_recv() {
            match msg {
                WorkerMsg::EstimateDone(val) => {
                    state.estimating = false;
                    state.estimate_text = format_estimate(&val);
                    need_paint = true;
                }
                WorkerMsg::VersionsLoaded { versions, why } => {
                    apply_versions_loaded(&mut state, versions, why, &wtx, wake_fd);
                    need_paint = true;
                }
                WorkerMsg::FilterResults { ver_name, needle, rows } => {
                    let current = state.current_version().map(|v| v.name.clone());
                    if current.as_deref() == Some(ver_name.as_str()) && state.restore_needle() == needle {
                        state.filter_searching = false;
                        state.filter_hits = Some((ver_name, needle, rows));
                        need_paint = true;
                    }
                }
                WorkerMsg::TreeRootLoaded { ver_name, kids } => {
                    if state.current_version().map(|v| v.name.as_str()) == Some(ver_name.as_str()) {
                        match kids {
                            Ok(list) => {
                                state.tree_roots = AppState::build_tree_children("", 0, &list);
                            }
                            Err(e) => {
                                state.restore_status = i18n::tr_dyn(&e).into_owned();
                            }
                        }
                        need_paint = true;
                    }
                }
                WorkerMsg::PreviewLoaded {
                    rel,
                    is_image,
                    data,
                } => {
                    if state.tree_selected.len() == 1 && state.tree_selected.contains(&rel) {
                        if let Ok(bytes) = data {
                            if is_image {
                                if let Some(pxm) =
                                    icon_loader::decode_png_bytes(&bytes, (240.0 * scale) as u32)
                                {
                                    state.preview_image = Some(pxm);
                                }
                            } else if !bytes.contains(&0) {
                                let txt = String::from_utf8_lossy(&bytes);
                                state.preview_text.push_str(&txt);
                            }
                            need_paint = true;
                        }
                    }
                }
                WorkerMsg::BackupFinished { anyway, result } => {
                    state.child_running = false;
                    handle_backup_finished(
                        &conn,
                        screen_num,
                        &win,
                        &mut surf,
                        &mut text,
                        &mut state,
                        &pal,
                        scale,
                        anyway,
                        result,
                        &wtx,
                        wake_fd,
                    );
                    need_paint = true;
                }
                WorkerMsg::RestoreProgress(line) => {
                    if state.restore_job {
                        state.restore_status = line;
                        need_paint = true;
                    }
                }
                WorkerMsg::RestorePrepared(prep) => {
                    confirm_prepared_restore(
                        &conn,
                        screen_num,
                        &win,
                        &mut surf,
                        &mut text,
                        &mut state,
                        &pal,
                        scale,
                        *prep,
                        &wtx,
                        wake_fd,
                    );
                    need_paint = true;
                }
                WorkerMsg::RestoreDone(res) => {
                    end_restore_job(&mut state);
                    let msg = match res {
                        Ok(r) if r.get("rolled_back").and_then(Value::as_bool) == Some(true) => {
                            restore_rollback_message(&r)
                        }
                        Ok(r) => {
                            let new_n = r.get("new").and_then(Value::as_u64).unwrap_or(0);
                            let rep_n = r.get("replaced").and_then(Value::as_u64).unwrap_or(0);
                            let both_n = r.get("both").and_then(Value::as_u64).unwrap_or(0);
                            let skip_n = r.get("skipped").and_then(Value::as_u64).unwrap_or(0);
                            let same_n = r.get("same").and_then(Value::as_u64).unwrap_or(0);
                            let failed = r.get("failed").and_then(Value::as_u64).unwrap_or(0);
                            let first_err = r
                                .get("errors")
                                .and_then(Value::as_array)
                                .and_then(|a| a.first())
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let saved_to = r.get("saved_to").and_then(Value::as_str);
                            if i18n::current_locale() == "en" {
                                let mut t = format!(
                                    "Restored: {new_n} new, {rep_n} replaced, {both_n} kept both, {skip_n} skipped, {same_n} already the same."
                                );
                                if failed > 0 {
                                    t.push_str(&format!(" {failed} could not be written ({first_err})."));
                                }
                                if let Some(sv) = saved_to {
                                    t.push_str(&format!(
                                        " The settings files that were replaced are kept in {sv}."
                                    ));
                                } else if let Some(u) = r.get("undo_dir").and_then(Value::as_str) {
                                    t.push_str(&format!(" The files that were replaced are kept in {u}."));
                                }
                                t
                            } else {
                                let mut t = format!(
                                    "{}: {new_n}, {}: {rep_n}, {}: {both_n}, {}: {skip_n}, {}: {same_n}.",
                                    i18n::t(MsgKey::Restore),
                                    i18n::tr("Replace the file that is there"),
                                    i18n::tr("Keep both (the restored copy gets a new name)"),
                                    i18n::t(MsgKey::Skip),
                                    i18n::tr("Done"),
                                );
                                if failed > 0 {
                                    t.push_str(&format!(" {failed}: {}", i18n::tr_dyn(first_err)));
                                }
                                if let Some(sv) = saved_to {
                                    t.push_str(&format!(" ({sv})"));
                                } else if let Some(u) = r.get("undo_dir").and_then(Value::as_str) {
                                    t.push_str(&format!(
                                        " {} {u}.",
                                        restore::say(
                                            "Замінені файли збережено в",
                                            "The files that were replaced are kept in"
                                        )
                                    ));
                                }
                                t
                            }
                        }
                        Err(e) => {
                            let tr_e = i18n::tr_dyn(&e);
                            if i18n::current_locale() == "en" {
                                format!("The restore stopped: {e}")
                            } else {
                                format!("{}: {tr_e}", i18n::t(MsgKey::Restore))
                            }
                        }
                    };
                    state.restore_status = msg.clone();
                    state.last_message.clear();
                    let mut repaint = || {
                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                        let _ = conn.flush();
                    };
                    modal_dialogs::show_message_dialog(
                        &conn,
                        screen_num,
                        win.window,
                        &mut text,
                        &pal,
                        scale,
                        i18n::tr(DISPLAY_NAME),
                        &msg,
                        false,
                        &mut repaint,
                    );
                    need_paint = true;
                }
                WorkerMsg::DeleteDone(res) => {
                    state.busy_restore = false;
                    if let Err(e) = res {
                        let mut repaint = || {
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            let _ = conn.flush();
                        };
                        let tr_e = i18n::tr_dyn(&e);
                        modal_dialogs::show_message_dialog(
                            &conn,
                            screen_num,
                            win.window,
                            &mut text,
                            &pal,
                            scale,
                            i18n::tr(DISPLAY_NAME),
                            &tr_e,
                            true,
                            &mut repaint,
                        );
                    }
                    spawn_load_versions(&state, &wtx, wake_fd);
                    need_paint = true;
                }
            }
        }

        // 3. Poll single-instance Unix socket IPC (zero extra threads)
        if let Some(ref mut srv) = ipc_server {
            let table = settings::key_table();
            let handled = srv.poll_once(|line, _pid| {
                if line == "PING" {
                    return Some("OK".to_string());
                }
                if line == "QUIT" {
                    running = false;
                    return Some("OK".to_string());
                }
                if line == "SHOW" || line.starts_with("SHOW\t") {
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    if let Some((_, pk)) = line.split_once('\t') {
                        if let Some(p) = Page::from_key(pk) {
                            state.page = p;
                            if matches!(p, Page::Restore | Page::Versions) {
                                spawn_load_versions(&state, &wtx, wake_fd);
                            }
                        }
                    }
                    need_paint = true;
                    return Some("OK".to_string());
                }
                let get_settings = || settings::load().to_map();
                let mut changed = false;
                let mut theme_changed: Option<String> = None;
                let apply_cb = |k: &str, v: Value| -> Result<(), String> {
                    if k == "theme" {
                        if let Some(ts) = v.as_str() {
                            theme_changed = Some(ts.to_string());
                        }
                    }
                    let mut m = Map::new();
                    m.insert(k.to_string(), v);
                    apply::write_many(&m)?;
                    changed = true;
                    Ok(())
                };
                let get_state = || -> Map<String, Value> {
                    let mut st = Map::new();
                    st.insert("visible".into(), json!(true));
                    st.insert("page".into(), json!(state.page.key()));
                    st.insert("running".into(), json!(runner::running_pid().is_some()));
                    st.insert("process".into(), json!(state.child_running));
                    st.insert("restoring".into(), json!(state.busy_restore));
                    st.insert("gate".into(), json!(state.gate_text));
                    st.insert("message".into(), json!(state.last_message));
                    st.insert("painted".into(), json!(true));
                    st.insert("versions".into(), json!(state.versions.len()));
                    let eff_setting = local_theme_override
                        .as_deref()
                        .unwrap_or(&state.settings.theme);
                    for (k, v) in theme_status_fields(eff_setting) {
                        st.insert(k, v);
                    }
                    st
                };
                let rep = cli::serve_hook(line, &table, get_settings, apply_cb, get_state);
                if changed {
                    if theme_changed.is_some() {
                        local_theme_override = None;
                    }
                    state.settings = settings::load();
                    state.sync_draft_from_settings();
                    pal = current_pal(&state, local_theme_override.as_deref(), force_theme);
                    refresh_home_data(&mut state);
                    if matches!(state.page, Page::Restore | Page::Versions) {
                        spawn_load_versions(&state, &wtx, wake_fd);
                    }
                    need_paint = true;
                }
                rep.or_else(|| Some("ERR unknown command".to_string()))
            });
            if handled {
                need_paint = true;
            }
        }

        // 4. Periodic 1s backup progress poll + theme hot-reload
        if last_poll.elapsed() >= Duration::from_secs(1) {
            last_poll = Instant::now();
            let was_running = state.run_state.get("running").is_some() || state.running_pid.is_some();
            let cur_pid = runner::running_pid();
            if cur_pid.is_some() || was_running || state.child_running {
                refresh_home_data(&mut state);
                need_paint = true;
            }
        }
        if last_theme_check.elapsed() >= Duration::from_secs(2) {
            last_theme_check = Instant::now();
            let new_pal = current_pal(&state, local_theme_override.as_deref(), force_theme);
            if new_pal != pal {
                pal = new_pal;
                need_paint = true;
            }
        }

        if sync_filter_search(&mut state, &mut filter_req, &wtx, wake_fd) {
            need_paint = true;
        }

        if need_paint && running {
            layout = ui::render_and_clamp(&mut surf, &mut text, &mut state, &pal, scale);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
            need_paint = false;
        }

        if !running || UI_QUIT.load(Ordering::SeqCst) {
            break;
        }

        // Block cleanly with poll() at 0% idle CPU
        let timeout_ms = if state.is_busy_backup() { 250 } else { 1000 };
        let mut pfds = vec![
            libc::pollfd {
                fd: x_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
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
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
        if (pfds[1].revents & libc::POLLIN) != 0 {
            wake.drain();
        }
    }

    // Persist outer window geometry cleanly on exit (zero drift!); read-only mode writes nothing.
    if let Some(ref store) = geom_store {
        if safety::gate().is_none() && safety::check_write(store.path()).is_ok() {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    0
}

fn current_pal(
    state: &AppState,
    local_override: Option<&str>,
    force_theme: Option<bool>,
) -> Palette {
    let setting = local_override.unwrap_or(&state.settings.theme);
    resolve_palette(setting, force_theme)
}

fn refresh_home_data(state: &mut AppState) {
    state.settings = settings::load();
    state.remembered = runner::remembered();
    match runner::where_target(&state.settings) {
        Ok(p) => {
            if let Some((free, total)) = drives::space_bytes(&p) {
                state.free_bytes = Some(free);
                state.total_bytes = Some(total);
            } else {
                state.free_bytes = drives::free_bytes(&p);
                state.total_bytes = None;
            }
            state.target_resolved = Ok(p.to_string_lossy().to_string());
        }
        Err(why) => {
            state.free_bytes = None;
            state.total_bytes = None;
            state.target_resolved = Err(why);
        }
    }
    let home = settings::home();
    let loc = i18n::current_locale();
    state.my_file_hints = MY_FILES
        .iter()
        .map(|&name| {
            let p = home.join(name);
            match fs::read_dir(&p) {
                Ok(rd) => {
                    let count = rd.take(101).count();
                    if count == 0 {
                        if loc == "en" {
                            "Empty".to_string()
                        } else {
                            i18n::tr("(Empty)").to_string()
                        }
                    } else if count == 1 {
                        i18n::tr("1 item").to_string()
                    } else if count > 100 {
                        i18n::tr("100+ items").to_string()
                    } else if loc == "en" {
                        format!("{count} items")
                    } else {
                        i18n::format_items_count(loc, count)
                    }
                }
                Err(_) => i18n::tr("Not present").to_string(),
            }
        })
        .collect();
    state.run_state = runner::read_state();
    state.running_pid = runner::running_pid();
    state.profile_summary = Some(profile_sync::inspect_local_profile(
        &paths::xdg_base(XdgKind::Config),
        &home,
    ));
}

fn spawn_load_versions(state: &AppState, wtx: &Sender<WorkerMsg>, wake_fd: RawFd) {
    let s = state.settings.clone();
    let tx = wtx.clone();
    thread::spawn(move || {
        let (versions, why) = match runner::where_target(&s) {
            Ok(target) => {
                let mut rp = Repo::open(s, target);
                match rp.versions() {
                    Ok(vs) => (vs, None),
                    Err(e) => (Vec::new(), Some(e.message().to_string())),
                }
            }
            Err(why) => (Vec::new(), Some(why)),
        };
        send_worker(&tx, wake_fd, WorkerMsg::VersionsLoaded { versions, why });
    });
}

fn load_versions_sync(state: &mut AppState) {
    let s = state.settings.clone();
    let (versions, why) = match runner::where_target(&s) {
        Ok(target) => {
            let mut rp = Repo::open(s.clone(), target);
            match rp.versions() {
                Ok(vs) => {
                    let first_kids = vs.first().map(|v| rp.children(v, "").unwrap_or_default());
                    if let Some(kids) = first_kids {
                        state.tree_roots = AppState::build_tree_children("", 0, &kids);
                    }
                    (vs, None)
                }
                Err(e) => (Vec::new(), Some(e.message().to_string())),
            }
        }
        Err(why) => (Vec::new(), Some(why)),
    };
    state.versions = versions;
    state.versions_ready = true;
    if !state.versions.is_empty() {
        state.selected_version = Some(0);
        let sn = &state.versions[0];
        state.restore_status = format_version_status(sn);
    } else {
        state.selected_version = None;
        state.restore_status = why
            .map(|w| i18n::tr_dyn(&w).into_owned())
            .unwrap_or_else(|| i18n::tr("No backups on this drive yet.").to_string());
    }
}

fn format_version_status(sn: &VersionRow) -> String {
    let dt = fmt_vtime(sn.time, &sn.name);
    let sz = fmt_size(sn.bytes);
    if i18n::current_locale() == "en" {
        format!("{dt}: {} files, {sz}.", fmt_int(sn.files as i64))
    } else {
        format!(
            "{dt}: {} — {}, {sz}.",
            i18n::tr("Files").to_lowercase(),
            fmt_int(sn.files as i64)
        )
    }
}

fn apply_versions_loaded(
    state: &mut AppState,
    versions: Vec<VersionRow>,
    why: Option<String>,
    wtx: &Sender<WorkerMsg>,
    wake_fd: RawFd,
) {
    let prev_name = state.current_version().map(|v| v.name.clone());
    let prev_table = state.table_selected_version().map(|v| v.name.clone());
    state.versions = versions;
    state.versions_ready = true;
    // The history table selection follows its version, not its row number (a new or deleted
    // backup shifts the rows); a version that is gone leaves nothing selected.
    state.table_selected = prev_table
        .as_deref()
        .and_then(|pn| state.versions.iter().position(|v| v.name == pn));
    let next_idx = prev_name
        .as_deref()
        .and_then(|pn| state.versions.iter().position(|v| v.name == pn))
        .or_else(|| (!state.versions.is_empty()).then_some(0));
    state.selected_version = next_idx;
    if let Some(idx) = next_idx {
        pick_version(state, idx, wtx, wake_fd);
    } else {
        state.tree_roots.clear();
        state.tree_selected.clear();
        state.preview_text.clear();
        state.preview_image = None;
        let raw_why = why.unwrap_or_else(|| "No backups on this drive yet.".to_string());
        let need_pw = raw_why.contains("password");
        let mut msg = i18n::tr_dyn(&raw_why).into_owned();
        if state.settings.kind == "encrypted" && need_pw {
            msg.push(' ');
            msg.push_str(i18n::tr(" Choose Back up > Change type > Encrypted to type it.").trim());
        }
        state.restore_status = msg;
    }
}

fn pick_version(state: &mut AppState, idx: usize, wtx: &Sender<WorkerMsg>, wake_fd: RawFd) {
    let Some(sn) = state.versions.get(idx).cloned() else {
        return;
    };
    state.selected_version = Some(idx);
    state.tree_roots.clear();
    state.tree_selected.clear();
    state.tree_scroll = 0;
    state.preview_text.clear();
    state.preview_image = None;
    state.restore_status = format_version_status(&sn);
    let s = state.settings.clone();
    let tx = wtx.clone();
    let ver_name = sn.name.clone();
    thread::spawn(move || {
        let kids = match runner::where_target(&s) {
            Ok(target) => {
                let mut rp = Repo::open(s, target);
                rp.children(&sn, "").map_err(|e| e.message().to_string())
            }
            Err(why) => Err(why),
        };
        send_worker(&tx, wake_fd, WorkerMsg::TreeRootLoaded { ver_name, kids });
    });
}

fn toggle_tree_node(state: &mut AppState, rel: &str) {
    let Some(sn) = state.current_version().cloned() else {
        return;
    };
    let need_load = {
        let Some(node) = state.find_tree_node_mut(rel) else {
            return;
        };
        if !node.is_dir {
            return;
        }
        node.expanded = !node.expanded;
        node.expanded && !node.loaded
    };
    if need_load {
        if let Ok(target) = runner::where_target(&state.settings) {
            let mut rp = Repo::open(state.settings.clone(), target);
            if let Ok(kids) = rp.children(&sn, rel) {
                if let Some(node) = state.find_tree_node_mut(rel) {
                    let depth = node.depth + 1;
                    node.children = AppState::build_tree_children(rel, depth, &kids);
                    node.loaded = true;
                }
            }
        }
    }
}

fn update_preview(state: &mut AppState, wtx: &Sender<WorkerMsg>, wake_fd: RawFd) {
    state.preview_text.clear();
    state.preview_image = None;
    state.preview_scroll = 0;
    if state.tree_selected.len() != 1 {
        return;
    }
    let Some(sn) = state.current_version().cloned() else {
        return;
    };
    let Some(rel) = state.tree_selected.iter().next().cloned() else {
        return;
    };
    let flat = state.visible_tree_rows();
    let Some(row) = flat.iter().find(|r| r.rel == rel).cloned() else {
        return;
    };
    let dest = restore::destination(&rel, None, None)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let short_name = rel.split_once('/').map(|(_, r)| r).unwrap_or(&rel);
    let size_part = if row.is_dir {
        if i18n::current_locale() == "en" {
            "folder".to_string()
        } else {
            i18n::tr("Folder").to_lowercase()
        }
    } else {
        fmt_size(row.size)
    };
    let mtime_part = row
        .mtime
        .map(|m| {
            if i18n::current_locale() == "en" {
                format!(", changed {}", fmt_datetime(m))
            } else {
                format!(", {}", fmt_datetime(m))
            }
        })
        .unwrap_or_default();
    let exists_note = if fs::symlink_metadata(&dest).is_ok() {
        i18n::tr("(there is a file there now)")
    } else {
        ""
    };
    if i18n::current_locale() == "en" {
        state.preview_text = format!(
            "{short_name}\n{size_part}{mtime_part}\nGoes back to: {dest}\n{exists_note}\n\n"
        );
    } else {
        state.preview_text = format!(
            "{short_name}\n{size_part}{mtime_part}\n{dest}\n{exists_note}\n\n"
        );
    }

    if row.is_dir {
        // Ensure loaded to show folder contents
        if let Ok(target) = runner::where_target(&state.settings) {
            let mut rp = Repo::open(state.settings.clone(), target);
            if let Ok(kids) = rp.children(&sn, &rel) {
                let names: Vec<String> = kids.iter().take(30).map(|k| k.name.clone()).collect();
                let summary_count = if i18n::current_locale() == "en" {
                    format!("{} items", kids.len())
                } else {
                    i18n::format_items_count(i18n::current_locale(), kids.len())
                };
                state
                    .preview_text
                    .push_str(&format!("{summary_count}: {}", names.join(", ")));
            }
        }
        return;
    }

    let low = rel.to_ascii_lowercase();
    let is_image = [".png", ".jpg", ".jpeg", ".gif", ".bmp", ".webp"]
        .iter()
        .any(|ext| low.ends_with(ext));
    if is_image && row.size > 30 * 1024 * 1024 {
        return;
    }
    let limit = if is_image {
        (row.size as usize).saturating_add(1)
    } else {
        16384
    };
    let s = state.settings.clone();
    let tx = wtx.clone();
    thread::spawn(move || {
        let data = match runner::where_target(&s) {
            Ok(target) => {
                let mut rp = Repo::open(s, target);
                rp.head(&sn, &rel, limit).map_err(|e| e.message().to_string())
            }
            Err(why) => Err(why),
        };
        send_worker(
            &tx,
            wake_fd,
            WorkerMsg::PreviewLoaded {
                rel,
                is_image,
                data,
            },
        );
    });
}

fn format_estimate(r: &Value) -> String {
    if let Some(w) = r.get("why").and_then(Value::as_str) {
        return i18n::tr_dyn(w).into_owned();
    }
    if let Some(e) = r.get("error").and_then(Value::as_str) {
        return i18n::tr_dyn(e).into_owned();
    }
    let files = r.get("files").and_then(Value::as_u64).unwrap_or(0) as i64;
    let bytes = r.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let bnew = r.get("bytes_new").and_then(Value::as_u64).unwrap_or(0);
    let mut t = if i18n::current_locale() == "en" {
        format!(
            "{} files, {} in all. The next backup copies about {}.",
            fmt_int(files),
            fmt_size(bytes),
            fmt_size(bnew)
        )
    } else {
        format!(
            "{}: {}, {} (+{}).",
            i18n::tr("Files"),
            fmt_int(files),
            fmt_size(bytes),
            fmt_size(bnew)
        )
    };
    if let Some(free) = r.get("free_bytes").and_then(Value::as_u64) {
        if i18n::current_locale() == "en" {
            t.push_str(&format!(" Free on the backup drive: {}.", fmt_size(free)));
        } else {
            t.push_str(&format!(" {}: {}.", i18n::tr("Free"), fmt_size(free)));
        }
    }
    if !r
        .get("enough_room")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        t.push(' ');
        t.push_str(i18n::tr(" NOT ENOUGH ROOM.").trim());
    }
    if !r.get("links").and_then(Value::as_bool).unwrap_or(true) {
        t.push(' ');
        t.push_str(
            i18n::tr(" This drive cannot share unchanged files between versions: every backup is a full copy.").trim(),
        );
    }
    t
}

type GuiX11<'a> = (&'a RustConnection, usize, &'a window_geom::ZeroFlickerWindow);
type GuiDraw<'a> = (&'a mut ShmSurface, &'a mut TextEngine, &'a Palette, f32);

fn save_keys_gui(
    x11: GuiX11<'_>,
    draw: GuiDraw<'_>,
    state: &mut AppState,
    changes: &Map<String, Value>,
) -> bool {
    let (conn, screen_num, win) = x11;
    let (surf, text, pal, scale) = draw;
    if let Some(ref gate) = state.gate_text.clone() {
        state.settings = settings::load();
        state.sync_draft_from_settings();
        refresh_home_data(state);
        let mut repaint = || {
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        };
        modal_dialogs::show_message_dialog(
            conn,
            screen_num,
            win.window,
            text,
            pal,
            scale,
            DISPLAY_NAME,
            gate,
            true,
            &mut repaint,
        );
        return false;
    }
    if let Err(e) = settings::save(changes) {
        let mut repaint = || {
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        };
        modal_dialogs::show_message_dialog(
            conn,
            screen_num,
            win.window,
            text,
            pal,
            scale,
            DISPLAY_NAME,
            &e,
            true,
            &mut repaint,
        );
    }
    refresh_home_data(state);
    true
}

fn spawn_backup_now(state: &mut AppState, anyway: bool, wtx: &Sender<WorkerMsg>, wake_fd: RawFd) {
    if state.gate_text.is_some() || state.child_running || runner::running_pid().is_some() {
        return;
    }
    state.last_message.clear();
    state.child_running = true;
    let tx = wtx.clone();
    thread::spawn(move || {
        let mut cmd = nfua_common_rs::paths::self_command(APP);
        cmd.arg("--run");
        if anyway {
            cmd.arg("--anyway");
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child: io::Result<Child> = cmd.spawn();
        let result = match child {
            Ok(c) => match c.wait_with_output() {
                Ok(out) => {
                    let s_out = String::from_utf8_lossy(&out.stdout);
                    if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&s_out) {
                        m
                    } else {
                        let s_err = String::from_utf8_lossy(&out.stderr);
                        let raw = if s_out.trim().is_empty() {
                            s_err.trim()
                        } else {
                            s_out.trim()
                        };
                        let mut m = Map::new();
                        m.insert(
                            "why".into(),
                            json!(raw.chars().rev().take(300).collect::<String>().chars().rev().collect::<String>()),
                        );
                        m
                    }
                }
                Err(e) => {
                    let mut m = Map::new();
                    m.insert("why".into(), json!(e.to_string()));
                    m
                }
            },
            Err(e) => {
                let mut m = Map::new();
                m.insert("why".into(), json!(e.to_string()));
                m
            }
        };
        send_worker(&tx, wake_fd, WorkerMsg::BackupFinished { anyway, result });
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_backup_finished(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    was_anyway: bool,
    res: Map<String, Value>,
    wtx: &Sender<WorkerMsg>,
    wake_fd: RawFd,
) {
    let done = res.get("done").and_then(Value::as_bool).unwrap_or(false);
    let need_pw = res
        .get("need_password")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if need_pw && state.gate_text.is_none() {
        if let Ok(target) = runner::where_target(&state.settings) {
            if ask_password_flow(conn, screen_num, win, surf, text, state, pal, scale, target) {
                spawn_backup_now(state, was_anyway, wtx, wake_fd);
                return;
            }
        }
        state.last_message = res
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    } else if !done && res.get("waiting").and_then(Value::as_array).is_some() {
        let waits: Vec<String> = res
            .get("waiting")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| i18n::tr_dyn(s).into_owned()))
                    .collect()
            })
            .unwrap_or_default();
        let body = if i18n::current_locale() == "en" {
            format!(
                "A backup now may slow the computer down: {}.\n\nBack up anyway?",
                waits.join(" and ")
            )
        } else {
            format!("{}.\n\n{}", waits.join(", "), i18n::tr("Back up anyway?"))
        };
        let mut repaint = || {
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        };
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win.window,
            text,
            scale,
            pal.light,
            &ConfirmOpts {
                title: i18n::tr(DISPLAY_NAME),
                heading: i18n::tr("Back up anyway?"),
                body: &body,
                confirm_label: i18n::t(MsgKey::Yes),
                cancel_label: i18n::t(MsgKey::No),
                danger: false,
            },
            &mut repaint,
        );
        if ok {
            spawn_backup_now(state, true, wtx, wake_fd);
            return;
        }
        state.last_message = if i18n::current_locale() == "en" {
            format!("Not started: {}.", waits.join(", "))
        } else {
            format!("{}: {}.", i18n::tr("Waiting for conditions to clear..."), waits.join(", "))
        };
    } else if !done {
        let raw_why = res
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("The backup did not finish.");
        state.last_message = i18n::tr_dyn(raw_why).into_owned();
    } else {
        state.last_message.clear();
    }
    refresh_home_data(state);
    if matches!(state.page, Page::Restore | Page::Versions) {
        spawn_load_versions(state, wtx, wake_fd);
    }
}

#[allow(clippy::too_many_arguments)]
fn ask_password_flow(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    target: PathBuf,
) -> bool {
    let mut rr = ResticRepo::new(state.settings.clone(), target);
    let is_new = !rr.exists_repo();
    loop {
        let mut repaint = || {
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        };
        let Some(pw) = modal_dialogs::show_password_dialog(
            conn,
            screen_num,
            win.window,
            text,
            pal,
            scale,
            is_new,
            &mut repaint,
        ) else {
            return false;
        };
        match rr.set_password(pw.as_str()) {
            Ok(()) => return true,
            Err(e) if e.is_need_password() => {
                let msg = format!("{}", i18n::tr_dyn(e.message()));
                modal_dialogs::show_message_dialog(
                    conn,
                    screen_num,
                    win.window,
                    text,
                    pal,
                    scale,
                    i18n::tr(DISPLAY_NAME),
                    &msg,
                    true,
                    &mut repaint,
                );
            }
            Err(e) => {
                let msg = if i18n::current_locale() == "en" {
                    format!("The password could not be kept in the keyring: {}", e.message())
                } else {
                    i18n::tr_dyn(e.message()).into_owned()
                };
                modal_dialogs::show_message_dialog(
                    conn,
                    screen_num,
                    win.window,
                    text,
                    pal,
                    scale,
                    i18n::tr(DISPLAY_NAME),
                    &msg,
                    true,
                    &mut repaint,
                );
                return false;
            }
        }
    }
}

fn handle_wheel(
    state: &mut AppState,
    layout: &LayoutInfo,
    mx: i32,
    my: i32,
    dir: i32,
    scale: f32,
) {
    // dir > 0 = wheel up (Button4), dir < 0 = wheel down (Button5)
    let step = if dir > 0 { -1 } else if dir < 0 { 1 } else { return };
    let scroll_px = (36.0 * scale).round() as i32;
    match state.page {
        Page::Home => {
            state.home_scroll =
                (state.home_scroll + step * scroll_px).clamp(0, state.home_max_scroll);
        }
        Page::What => {
            state.what_scroll =
                (state.what_scroll + step * scroll_px).clamp(0, state.what_max_scroll);
        }
        Page::Schedule => {
            let mut stepped_spin = false;
            if let Some(target) = layout.hit_test(mx, my) {
                if target.enabled {
                    match target.hit {
                        UiHit::SchedTimeField | UiHit::SchedTimeUp | UiHit::SchedTimeDown => {
                            step_schedule_time(state, -step);
                            stepped_spin = true;
                        }
                        UiHit::SchedWaitField | UiHit::SchedWaitUp | UiHit::SchedWaitDown => {
                            state.draft_wait_minutes =
                                (state.draft_wait_minutes - step as i64).clamp(0, 1440);
                            stepped_spin = true;
                        }
                        _ => {}
                    }
                }
            }
            if !stepped_spin && state.sched_max_scroll > 0 {
                state.sched_scroll =
                    (state.sched_scroll + step * scroll_px).clamp(0, state.sched_max_scroll);
            }
        }
        Page::Restore => {
            if layout.ver_list_rect.is_some_and(|r| r.contains(mx, my)) {
                state.ver_list_scroll = (state.ver_list_scroll + step * scroll_px).max(0);
            } else if layout.tree_rect.is_some_and(|r| r.contains(mx, my)) {
                state.tree_scroll = (state.tree_scroll + step * scroll_px).max(0);
            } else if layout.preview_rect.is_some_and(|r| r.contains(mx, my)) {
                state.preview_scroll = (state.preview_scroll + step * scroll_px).max(0);
            }
        }
        Page::Versions => {
            if layout.ver_table_rect.is_some_and(|r| r.contains(mx, my)) {
                state.table_scroll = (state.table_scroll + step * scroll_px).max(0);
            }
        }
    }
}

fn step_schedule_time(state: &mut AppState, delta_min: i32) {
    let total = (state.draft_time_hour as i32 * 60 + state.draft_time_min as i32 + delta_min * 15)
        .rem_euclid(24 * 60);
    state.draft_time_hour = (total / 60) as u32;
    state.draft_time_min = (total % 60) as u32;
}

#[allow(clippy::too_many_arguments)]
fn handle_click(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &mut Palette,
    local_theme_override: &mut Option<String>,
    force_theme: Option<bool>,
    scale: f32,
    layout: &LayoutInfo,
    hit: UiHit,
    ctrl: bool,
    wtx: &Sender<WorkerMsg>,
    wake_fd: RawFd,
    running: &mut bool,
) {
    state.exclude_input_focused = matches!(hit, UiHit::ExcludeInput);
    state.restore_filter_focused = matches!(hit, UiHit::RestoreSearchInput);
    state.versions_filter_focused = matches!(hit, UiHit::VersionsSearchInput);
    state.focused_spin = match &hit {
        UiHit::SchedTimeField | UiHit::SchedTimeUp | UiHit::SchedTimeDown => {
            Some(UiHit::SchedTimeField)
        }
        UiHit::SchedWaitField | UiHit::SchedWaitUp | UiHit::SchedWaitDown => {
            Some(UiHit::SchedWaitField)
        }
        UiHit::KeepSpinField(i) | UiHit::KeepSpinUp(i) | UiHit::KeepSpinDown(i) => {
            Some(UiHit::KeepSpinField(*i))
        }
        _ => None,
    };

    match hit {
        UiHit::MenuBar(mut idx) => {
            let (ox, oy) = window_origin(conn, win.root, win.window);
            loop {
                state.active_menu = Some(idx);
                let _ = ui::render_and_clamp(surf, text, state, pal, scale);
                let _ = surf.present(conn, win.window, win.gc, win.depth);
                let _ = conn.flush();

                let cur_theme = local_theme_override
                    .as_deref()
                    .unwrap_or(&state.settings.theme);
                let items = match idx {
                    0 => vec![
                        MenuItem::action("backup_now", i18n::tr("Back up now"))
                            .with_shortcut("Ctrl+B")
                            .with_enabled(state.can_backup_now()),
                        MenuItem::Separator,
                        MenuItem::action("exit", i18n::tr("Exit")),
                    ],
                    1 => vec![
                        MenuItem::action("refresh", i18n::t(MsgKey::Refresh)).with_shortcut("F5"),
                        MenuItem::submenu(
                            i18n::tr("Theme"),
                            vec![
                                MenuItem::action("theme_follow", i18n::tr("Follow the Apps Setting"))
                                    .with_mark(if cur_theme == "follow" {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    }),
                                MenuItem::action("theme_light", i18n::t(MsgKey::Light)).with_mark(
                                    if cur_theme == "light" {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                                MenuItem::action("theme_dark", i18n::t(MsgKey::Dark)).with_mark(
                                    if cur_theme == "dark" {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                            ],
                        ),
                    ],
                    _ => help_menu_items(),
                };
                let (rx, ry, _rw, rh) = layout.menubar_rects[idx];
                let screen_rects: Vec<(i32, i32, i32, i32)> = layout
                    .menubar_rects
                    .iter()
                    .map(|&(x, y, w, h)| (ox + x, oy + y, w, h))
                    .collect();
                let mut repaint = || {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                    let _ = conn.flush();
                };
                let outcome = show_menubar_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    ox + rx,
                    oy + ry + rh,
                    scale,
                    None,
                    Some(pal.light),
                    Some(&mut repaint),
                    &screen_rects,
                    idx,
                );
                state.active_menu = None;
                // The menu grabbed the pointer, so no MotionNotify cleared the menubar hover:
                // without this the title stayed highlighted after a pick until the next hover.
                state.hover_hit = None;
                match outcome {
                    MenuOutcome::SwitchMenu(next) => {
                        idx = next;
                        continue;
                    }
                    MenuOutcome::Picked(action) => {
                        match action.as_str() {
                            "backup_now" => spawn_backup_now(state, false, wtx, wake_fd),
                            "exit" => *running = false,
                            "refresh" => {
                                refresh_home_data(state);
                                state.sync_draft_from_settings();
                                if matches!(state.page, Page::Restore | Page::Versions) {
                                    spawn_load_versions(state, wtx, wake_fd);
                                }
                            }
                            "theme_follow" | "theme_light" | "theme_dark" => {
                                let val = action.strip_prefix("theme_").unwrap_or("follow");
                                if state.gate_text.is_some() {
                                    *local_theme_override = Some(val.to_string());
                                } else {
                                    *local_theme_override = None;
                                    let mut ch = Map::new();
                                    ch.insert("theme".into(), json!(val));
                                    save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
                                }
                                *pal = current_pal(state, local_theme_override.as_deref(), force_theme);
                            }
                            "shortcuts" => {
                                let mut repaint2 = || {
                                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                                    let _ = conn.flush();
                                };
                                dialogs::show_shortcuts_dialog(
                                    conn,
                                    screen_num,
                                    win.window,
                                    text,
                                    scale,
                                    pal.light,
                                    i18n::tr("Keyboard Shortcuts"),
                                    &[(
                                        i18n::tr(DISPLAY_NAME),
                                        &[
                                            ("Ctrl+B", i18n::tr("Back up now")),
                                            ("F5", i18n::tr("Refresh drives, status, and versions")),
                                            ("F1", i18n::tr("About Backup and Restore")),
                                        ],
                                    )],
                                    &mut repaint2,
                                );
                            }
                            "about" => {
                                show_about_modal(conn, screen_num, win, surf, text, state, pal, scale);
                            }
                            _ => {}
                        }
                        break;
                    }
                    MenuOutcome::Closed => break,
                }
            }
        }
        UiHit::NavItem(idx) => {
            let p = Page::from_index(idx);
            state.page = p;
            if matches!(p, Page::Restore | Page::Versions) {
                state.restore_status = i18n::tr("Reading the backups...").to_string();
                spawn_load_versions(state, wtx, wake_fd);
            }
        }
        UiHit::BtnExportProfile => {
            run_export_profile_gui(conn, screen_num, win, surf, text, state, pal, scale);
        }
        UiHit::BtnImportProfile => {
            run_import_profile_gui(
                conn,
                screen_num,
                win,
                surf,
                text,
                state,
                pal,
                local_theme_override.as_deref(),
                force_theme,
                scale,
            );
        }
        UiHit::LinkLocation => {
            if let Some(ref gate) = state.gate_text.clone() {
                show_warn(conn, screen_num, win, surf, text, state, pal, scale, gate);
                return;
            }
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
                let _ = conn.flush();
            };
            let Some(chosen) = modal_dialogs::show_location_dialog(
                conn,
                screen_num,
                win.window,
                text,
                pal,
                scale,
                &mut repaint,
            ) else {
                return;
            };
            let info = drives::identify(Path::new(&chosen));
            let home_info = drives::identify(&settings::home());
            if info.mount == home_info.mount && info.uuid == home_info.uuid {
                let ok = dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win.window,
                    text,
                    scale,
                    pal.light,
                    &ConfirmOpts {
                        title: i18n::tr(DISPLAY_NAME),
                        heading: i18n::tr("Same drive as your files"),
                        body: i18n::tr("This folder is on the same drive as your files. If that drive fails, the backup is lost with them.\n\nUse it anyway?"),
                        confirm_label: i18n::t(MsgKey::Yes),
                        cancel_label: i18n::t(MsgKey::No),
                        danger: true,
                    },
                    &mut repaint,
                );
                if !ok {
                    return;
                }
            }
            if let Err(e) = runner::set_target(&chosen) {
                show_warn(conn, screen_num, win, surf, text, state, pal, scale, &e);
                return;
            }
            state.last_message.clear();
            refresh_home_data(state);
        }
        UiHit::LinkType => {
            if let Some(ref gate) = state.gate_text.clone() {
                show_warn(conn, screen_num, win, surf, text, state, pal, scale, gate);
                return;
            }
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
                let _ = conn.flush();
            };
            let Some(chosen_kind) = modal_dialogs::show_type_dialog(
                (conn, screen_num, win.window),
                text,
                pal,
                scale,
                &state.settings.kind,
                &mut repaint,
            ) else {
                return;
            };
            if chosen_kind == "folders" && state.settings.kind == "folders" {
                return;
            }
            if chosen_kind == "folders" {
                let mut ch = Map::new();
                ch.insert("kind".into(), json!("folders"));
                save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
                return;
            }
            let target = match runner::where_target(&state.settings) {
                Ok(t) => t,
                Err(why) => {
                    show_warn(conn, screen_num, win, surf, text, state, pal, scale, &why);
                    return;
                }
            };
            if repo::restic_bin().is_none() {
                show_warn(
                    conn,
                    screen_num,
                    win,
                    surf,
                    text,
                    state,
                    pal,
                    scale,
                    repo::MISSING_RESTIC,
                );
                return;
            }
            if let Err(e) = keyring::tool() {
                show_warn(conn, screen_num, win, surf, text, state, pal, scale, &e);
                return;
            }
            if ask_password_flow(conn, screen_num, win, surf, text, state, pal, scale, target) {
                if state.settings.kind != "encrypted" {
                    let mut ch = Map::new();
                    ch.insert("kind".into(), json!("encrypted"));
                    if let Err(e) = apply::write_many(&ch) {
                        show_warn(conn, screen_num, win, surf, text, state, pal, scale, &e);
                    }
                }
                refresh_home_data(state);
            }
        }
        UiHit::LinkContents => state.page = Page::What,
        UiHit::LinkSchedule => state.page = Page::Schedule,
        UiHit::BtnBackupNow => spawn_backup_now(state, false, wtx, wake_fd),
        UiHit::BtnStopBackup => {
            if let Err(e) = runner::cancel() {
                show_warn(conn, screen_num, win, surf, text, state, pal, scale, &e);
            }
        }
        UiHit::BtnRestoreMyFiles => {
            state.page = Page::Restore;
            state.restore_status = i18n::tr("Reading the backups...").to_string();
            spawn_load_versions(state, wtx, wake_fd);
        }
        UiHit::BtnRestoreSettingsHome => {
            run_restore_settings_action(conn, screen_num, win, surf, text, state, pal, scale, true, wtx, wake_fd);
        }
        UiHit::HomeScrollbarTrack | UiHit::SchedScrollbarTrack => {}
        // Page: What
        UiHit::ChkMyFile(i) => {
            if let Some(&name) = MY_FILES.get(i) {
                let mut cur = state.settings.my_files.clone();
                if let Some(pos) = cur.iter().position(|x| x == name) {
                    cur.remove(pos);
                } else {
                    cur.push(name.to_string());
                }
                let mut ch = Map::new();
                ch.insert("my_files".into(), json!(cur));
                save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
            }
        }
        UiHit::ChkSettings => {
            let mut ch = Map::new();
            ch.insert("settings".into(), json!(!state.settings.settings));
            save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
        }
        UiHit::ChkSettingsExtra(i) => {
            if let Some(&(k, _, _)) = SETTINGS_EXTRA.get(i) {
                let mut cur = state.settings.settings_extra.clone();
                if let Some(pos) = cur.iter().position(|x| x == k) {
                    cur.remove(pos);
                } else {
                    cur.push(k.to_string());
                }
                let mut ch = Map::new();
                ch.insert("settings_extra".into(), json!(cur));
                save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
            }
        }
        UiHit::ChkEverything => {
            let mut ch = Map::new();
            ch.insert("everything".into(), json!(!state.settings.everything));
            save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
        }
        UiHit::CustomRow(idx) => {
            state.custom_selected = Some(idx);
        }
        UiHit::BtnAddFolder => {
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
                let _ = conn.flush();
            };
            let home_s = settings::home().to_string_lossy().to_string();
            if let Some(folder) = modal_dialogs::show_folder_input_dialog(
                conn,
                screen_num,
                win.window,
                text,
                pal,
                scale,
                i18n::tr("Add a folder to back up"),
                &home_s,
                &mut repaint,
            ) {
                let mut cur = state.settings.custom.clone();
                cur.push(folder);
                let mut ch = Map::new();
                ch.insert("custom".into(), json!(cur));
                save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
            }
        }
        UiHit::BtnRemoveFolder => {
            if let Some(idx) = state.custom_selected {
                if idx < state.settings.custom.len() {
                    let mut cur = state.settings.custom.clone();
                    cur.remove(idx);
                    state.custom_selected = None;
                    let mut ch = Map::new();
                    ch.insert("custom".into(), json!(cur));
                    save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
                }
            }
        }
        UiHit::RemoveCustomAt(idx) => {
            if idx < state.settings.custom.len() {
                let mut cur = state.settings.custom.clone();
                cur.remove(idx);
                state.custom_selected = None;
                let mut ch = Map::new();
                ch.insert("custom".into(), json!(cur));
                save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
            }
        }
        UiHit::ExcludeRow(idx) => {
            state.exclude_selected = Some(idx);
        }
        UiHit::ExcludeInput => {
            state.exclude_input_focused = true;
        }
        UiHit::BtnAddExclude => {
            let trimmed = state.exclude_input.trim().to_string();
            if !trimmed.is_empty() {
                let mut cur = state.settings.excludes.clone();
                cur.push(trimmed);
                let mut ch = Map::new();
                ch.insert("excludes".into(), json!(cur));
                if save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch) {
                    state.exclude_input.clear();
                }
            }
        }
        UiHit::BtnRemoveExclude => {
            if let Some(idx) = state.exclude_selected {
                if idx < state.settings.excludes.len() {
                    let mut cur = state.settings.excludes.clone();
                    cur.remove(idx);
                    state.exclude_selected = None;
                    let mut ch = Map::new();
                    ch.insert("excludes".into(), json!(cur));
                    save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
                }
            }
        }
        UiHit::RemoveExcludeAt(idx) => {
            if idx < state.settings.excludes.len() {
                let mut cur = state.settings.excludes.clone();
                cur.remove(idx);
                state.exclude_selected = None;
                let mut ch = Map::new();
                ch.insert("excludes".into(), json!(cur));
                save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
            }
        }
        UiHit::BtnEstimate => {
            if !state.estimating {
                state.estimating = true;
                state.estimate_text = i18n::tr("Counting...").to_string();
                let tx = wtx.clone();
                thread::spawn(move || {
                    let res = listing::plan_backup();
                    send_worker(&tx, wake_fd, WorkerMsg::EstimateDone(res));
                });
            }
        }
        UiHit::PageScrollbarTrack => {}
        // Page: Schedule
        UiHit::SchedMasterToggle => {
            if state.draft_schedule == "off" {
                let next = if state.draft_last_active_sched == "off" {
                    "daily".to_string()
                } else {
                    state.draft_last_active_sched.clone()
                };
                state.draft_schedule = next;
            } else {
                state.draft_last_active_sched = state.draft_schedule.clone();
                state.draft_schedule = "off".to_string();
            }
        }
        UiHit::RadioSched(idx) => {
            let keys = ["off", "hourly", "daily", "weekly"];
            if let Some(&k) = keys.get(idx) {
                if k != "off" {
                    state.draft_last_active_sched = k.to_string();
                }
                state.draft_schedule = k.to_string();
            }
        }
        UiHit::SchedTimeUp => step_schedule_time(state, 1),
        UiHit::SchedTimeDown => step_schedule_time(state, -1),
        UiHit::SchedTimeField => {}
        UiHit::SchedDayCombo => {
            if let Some(dr) = layout.sched_day_rect {
                let (ox, oy) = window_origin(conn, win.root, win.window);
                let items: Vec<MenuItem> = DAYS
                    .iter()
                    .zip(DAY_NAMES.iter())
                    .map(|(&k, &name)| {
                        MenuItem::action(k, i18n::tr(name)).with_mark(if state.draft_day == k {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                let mut repaint = || {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    ox + dr.x,
                    oy + dr.y + dr.h,
                    scale,
                    None,
                    Some(pal.light),
                    Some(&mut repaint),
                ) {
                    state.draft_day = picked;
                }
            }
        }
        UiHit::SchedWaitUp => {
            state.draft_wait_minutes = (state.draft_wait_minutes + 1).min(1440);
        }
        UiHit::SchedWaitDown => {
            state.draft_wait_minutes = (state.draft_wait_minutes - 1).max(0);
        }
        UiHit::SchedWaitField => {}
        UiHit::ChkNotify => {
            state.draft_notify = !state.draft_notify;
        }
        UiHit::BtnSaveSchedule => {
            if let Some(ref gate) = state.gate_text.clone() {
                show_warn(conn, screen_num, win, surf, text, state, pal, scale, gate);
                return;
            }
            let mut ch = Map::new();
            ch.insert("schedule".into(), json!(state.draft_schedule));
            ch.insert("schedule_time".into(), json!(state.draft_time_str()));
            ch.insert("schedule_day".into(), json!(state.draft_day));
            ch.insert("wait_minutes".into(), json!(state.draft_wait_minutes));
            ch.insert("notify".into(), json!(state.draft_notify));
            let err = match settings::save(&ch) {
                Ok(_) => match schedule::sync(&settings::load()) {
                    Ok(e) => e,
                    Err(e) => Some(e),
                },
                Err(e) => Some(e),
            };
            refresh_home_data(state);
            state.sync_draft_from_settings();
            if let Some(e) = err {
                let msg = if i18n::current_locale() == "en" {
                    format!("The schedule is saved, but the timer could not be set: {e}")
                } else {
                    format!("{}: {}", i18n::tr("Schedule"), i18n::tr_dyn(&e))
                };
                show_warn(
                    conn,
                    screen_num,
                    win,
                    surf,
                    text,
                    state,
                    pal,
                    scale,
                    &msg,
                );
            }
        }
        // Page: Restore
        UiHit::RestoreSearchInput => {
            state.restore_filter_focused = true;
        }
        UiHit::RestoreSearchClear => {
            state.restore_filter.clear();
            state.tree_scroll = 0;
        }
        UiHit::VersionListRow(idx) => {
            state.restore_filter.clear();
            pick_version(state, idx, wtx, wake_fd);
        }
        UiHit::TreeToggle(idx) => {
            let flat = state.visible_tree_rows();
            if let Some(node) = flat.get(idx) {
                toggle_tree_node(state, &node.rel);
            }
        }
        UiHit::TreeRow(idx) => {
            let flat = state.visible_tree_rows();
            if let Some(node) = flat.get(idx) {
                if ctrl {
                    if !state.tree_selected.remove(&node.rel) {
                        state.tree_selected.insert(node.rel.clone());
                    }
                } else {
                    state.tree_selected.clear();
                    state.tree_selected.insert(node.rel.clone());
                }
                update_preview(state, wtx, wake_fd);
            }
        }
        UiHit::ConflictCombo => {
            if let Some(cr) = layout.conflict_rect {
                let (ox, oy) = window_origin(conn, win.root, win.window);
                let items: Vec<MenuItem> = CONFLICT_OPTIONS
                    .iter()
                    .enumerate()
                    .map(|(i, &(k, label))| {
                        MenuItem::action(k, i18n::tr(label)).with_mark(if state.conflict_idx == i {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                let mut repaint = || {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    ox + cr.x,
                    oy + cr.y + cr.h,
                    scale,
                    None,
                    Some(pal.light),
                    Some(&mut repaint),
                ) {
                    if let Some(i) = CONFLICT_OPTIONS.iter().position(|(k, _)| *k == picked) {
                        state.conflict_idx = i;
                    }
                }
            }
        }
        UiHit::BtnRestoreOriginal => {
            run_restore_files_action(conn, screen_num, win, surf, text, state, pal, scale, false, wtx, wake_fd);
        }
        UiHit::BtnRestoreToFolder => {
            run_restore_files_action(conn, screen_num, win, surf, text, state, pal, scale, true, wtx, wake_fd);
        }
        UiHit::BtnRestoreSettingsDate => {
            run_restore_settings_action(conn, screen_num, win, surf, text, state, pal, scale, false, wtx, wake_fd);
        }
        UiHit::BtnCancelRestore => {
            if state.restore_job {
                RESTORE_STOP.store(true, Ordering::SeqCst);
                state.restore_status = restore::say("Зупинка...", "Stopping...").to_string();
            }
        }
        // Page: Versions
        UiHit::VersionsSearchInput => {
            state.versions_filter_focused = true;
        }
        UiHit::VersionsSearchClear => {
            state.versions_filter.clear();
            state.table_scroll = 0;
        }
        UiHit::KeepSpinUp(idx) => adjust_keep_rule(conn, screen_num, win, surf, text, state, pal, scale, idx, 1),
        UiHit::KeepSpinDown(idx) => adjust_keep_rule(conn, screen_num, win, surf, text, state, pal, scale, idx, -1),
        UiHit::KeepSpinField(_) => {}
        UiHit::VersionTableRow(idx) => {
            state.table_selected = Some(idx);
        }
        UiHit::BtnInspectVersion => {
            if let Some(idx) = state.table_selected_index() {
                state.page = Page::Restore;
                state.restore_filter.clear();
                pick_version(state, idx, wtx, wake_fd);
            }
        }
        UiHit::BtnDeleteVersion => {
            if let Some(ref gate) = state.gate_text.clone() {
                show_warn(conn, screen_num, win, surf, text, state, pal, scale, gate);
                return;
            }
            let Some(idx) = state.table_selected_index() else {
                show_warn(
                    conn,
                    screen_num,
                    win,
                    surf,
                    text,
                    state,
                    pal,
                    scale,
                    i18n::tr("Pick one version in the list first."),
                );
                return;
            };
            let Some(sn) = state.versions.get(idx).cloned() else {
                return;
            };
            let vdt = fmt_vtime(sn.time, &sn.name);
            let body = if i18n::current_locale() == "en" {
                format!(
                    "Delete the backup of {vdt} for good?\n\nFiles that only this version holds are gone afterwards; the other versions stay complete."
                )
            } else {
                format!("{} ({vdt})", i18n::tr("Delete version?"))
            };
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
                let _ = conn.flush();
            };
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win.window,
                text,
                scale,
                pal.light,
                &ConfirmOpts {
                    title: i18n::tr(DISPLAY_NAME),
                    heading: i18n::tr("Delete version?"),
                    body: &body,
                    confirm_label: i18n::t(MsgKey::Yes),
                    cancel_label: i18n::t(MsgKey::No),
                    danger: true,
                },
                &mut repaint,
            );
            if !ok {
                return;
            }
            state.busy_restore = true;
            let s = state.settings.clone();
            let tx = wtx.clone();
            thread::spawn(move || {
                let res = match runner::where_target(&s) {
                    Ok(target) => {
                        let mut rp = Repo::open(s, target);
                        rp.delete(&sn).map_err(|e| e.message().to_string())
                    }
                    Err(why) => Err(why),
                };
                send_worker(&tx, wake_fd, WorkerMsg::DeleteDone(res));
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn adjust_keep_rule(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    idx: usize,
    delta: i64,
) {
    let (key, next_val) = match idx {
        0 => ("keep_last", (state.settings.keep_last + delta).clamp(1, 1000)),
        1 => ("keep_daily", (state.settings.keep_daily + delta).clamp(0, 3650)),
        2 => ("keep_weekly", (state.settings.keep_weekly + delta).clamp(0, 520)),
        3 => ("keep_monthly", (state.settings.keep_monthly + delta).clamp(0, 1200)),
        _ => return,
    };
    let mut ch = Map::new();
    ch.insert(key.to_string(), json!(next_val));
    save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch);
}

#[allow(clippy::too_many_arguments)]
fn run_restore_files_action(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    to_folder: bool,
    wtx: &Sender<WorkerMsg>,
    wake_fd: RawFd,
) {
    if state.busy_restore {
        return;
    }
    if let Some(ref gate) = state.gate_text.clone() {
        show_warn(conn, screen_num, win, surf, text, state, pal, scale, gate);
        return;
    }
    let Some(sn) = state.current_version().cloned() else {
        show_warn(conn, screen_num, win, surf, text, state, pal, scale, i18n::tr("Pick a date first."));
        return;
    };
    let mut items: Vec<String> = state.tree_selected.iter().cloned().collect();
    items.sort();
    items.retain(|x| {
        !state
            .tree_selected
            .iter()
            .any(|y| y != x && x.starts_with(&format!("{y}/")))
    });
    if items.is_empty() {
        items = state.tree_roots.iter().map(|n| n.rel.clone()).collect();
    }
    if items.is_empty() {
        show_warn(conn, screen_num, win, surf, text, state, pal, scale, i18n::tr("Nothing to restore."));
        return;
    }
    let to_dir = if to_folder {
        let mut repaint = || {
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        };
        let home_s = settings::home().to_string_lossy().to_string();
        match modal_dialogs::show_folder_input_dialog(
            conn,
            screen_num,
            win.window,
            text,
            pal,
            scale,
            i18n::tr("Restore to which folder?"),
            &home_s,
            &mut repaint,
        ) {
            Some(p) => Some(PathBuf::from(p)),
            None => return,
        }
    } else {
        None
    };

    let conflict = CONFLICT_OPTIONS
        .get(state.conflict_idx)
        .map(|(k, _)| *k)
        .unwrap_or("keep_both")
        .to_string();

    let Ok(target) = runner::where_target(&state.settings) else {
        show_warn(conn, screen_num, win, surf, text, state, pal, scale, i18n::tr("Backup drive is not connected."));
        return;
    };
    // Unpacking an encrypted backup and planning can take minutes: both run on a worker
    // with progress and Cancel; the confirmation follows in `confirm_prepared_restore`.
    let settings_now = state.settings.clone();
    begin_restore_job(state);
    let tx = wtx.clone();
    thread::spawn(move || {
        let mut rp = Repo::open(settings_now, target);
        let mut ticker = ProgressTicker::default();
        let mut unpack = |f: f64| {
            if let Some(msg) = ticker.unpack(f) {
                send_worker(&tx, wake_fd, WorkerMsg::RestoreProgress(msg));
            }
        };
        let dest_hint = to_dir.clone().unwrap_or_else(settings::home);
        let opened = match rp.opened_with(&sn, &items, &dest_hint, &mut unpack, &restore_stop_requested) {
            Ok(o) => o,
            Err(e) => {
                send_worker(&tx, wake_fd, WorkerMsg::RestoreDone(Err(e.message().to_string())));
                return;
            }
        };
        let mut o = restore::Opts::new(&conflict, true);
        o.to = to_dir.as_deref();
        let plan = match restore::run_opts(&opened.view_path, &items, o) {
            Ok(p) => p,
            Err(e) => {
                send_worker(&tx, wake_fd, WorkerMsg::RestoreDone(Err(e)));
                return;
            }
        };
        if restore_stop_requested() {
            send_worker(&tx, wake_fd, WorkerMsg::RestoreDone(Err(restore::cancelled_text())));
            return;
        }
        let prep = PreparedRestore {
            opened,
            plan,
            items,
            to_dir,
            conflict,
            sn,
        };
        send_worker(&tx, wake_fd, WorkerMsg::RestorePrepared(Box::new(prep)));
    });
}

/// Ask before a prepared restore, then run it on a worker (or drop the staging copy).
#[allow(clippy::too_many_arguments)]
fn confirm_prepared_restore(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    prep: PreparedRestore,
    wtx: &Sender<WorkerMsg>,
    wake_fd: RawFd,
) {
    let PreparedRestore {
        opened,
        plan,
        items,
        to_dir,
        conflict,
        sn,
    } = prep;
    let dest_label = to_dir
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| i18n::tr("their original place").to_string());
    let vdt = fmt_vtime(sn.time, &sn.name);
    let body = if i18n::current_locale() == "en" {
        format!(
            "Restore {} item{} from {vdt} to {dest_label}?\n\n{}",
            items.len(),
            if items.len() == 1 { "" } else { "s" },
            restore_plan_summary(&plan, &conflict),
        )
    } else {
        format!(
            "{}: {} ({vdt} → {dest_label})\n\n{}",
            i18n::t(MsgKey::Restore),
            i18n::format_items_count(i18n::current_locale(), items.len()),
            restore_plan_summary_display(&plan, &conflict),
        )
    };
    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        let _ = conn.flush();
    };
    let danger = conflict == "replace"
        && plan.get("replaced").and_then(Value::as_u64).unwrap_or(0) > 0;
    let ok = dialogs::show_confirm_dialog(
        conn,
        screen_num,
        win.window,
        text,
        scale,
        pal.light,
        &ConfirmOpts {
            title: i18n::tr(DISPLAY_NAME),
            heading: i18n::tr("Restore files?"),
            body: &body,
            confirm_label: i18n::t(MsgKey::Yes),
            cancel_label: i18n::t(MsgKey::No),
            danger,
        },
        &mut repaint,
    );
    if !ok {
        drop(opened);
        end_restore_job(state);
        state.restore_status = format_version_status(&sn);
        return;
    }

    state.restore_status = i18n::tr("Restoring...").to_string();
    let tx = wtx.clone();
    thread::spawn(move || {
        let mut ticker = ProgressTicker::default();
        let mut step = |done: u64, total: u64| {
            if let Some(msg) = ticker.copy(done, total) {
                send_worker(&tx, wake_fd, WorkerMsg::RestoreProgress(msg));
            }
        };
        let mut o = restore::Opts::new(&conflict, false);
        o.to = to_dir.as_deref();
        o.stop = Some(&restore_stop_requested);
        o.progress = Some(&mut step);
        let res = restore::run_opts(&opened.view_path, &items, o);
        drop(opened);
        send_worker(&tx, wake_fd, WorkerMsg::RestoreDone(res));
    });
}

/// Cancel flag of the running restore job (staging, planning or copying).
static RESTORE_STOP: AtomicBool = AtomicBool::new(false);

fn restore_stop_requested() -> bool {
    RESTORE_STOP.load(Ordering::SeqCst)
}

fn begin_restore_job(state: &mut AppState) {
    RESTORE_STOP.store(false, Ordering::SeqCst);
    state.busy_restore = true;
    state.restore_job = true;
    state.restore_status = restore::say("Підготовка до відновлення...", "Getting the restore ready...")
        .to_string();
}

fn end_restore_job(state: &mut AppState) {
    state.busy_restore = false;
    state.restore_job = false;
}

/// A restore whose files are unpacked and planned, waiting for the user's answer.
struct PreparedRestore {
    opened: crate::repo::OpenedView,
    plan: Map<String, Value>,
    items: Vec<String>,
    to_dir: Option<PathBuf>,
    conflict: String,
    sn: VersionRow,
}

/// Turns progress callbacks into at most a few status lines per second.
#[derive(Default)]
struct ProgressTicker {
    last: Option<Instant>,
    last_text: String,
}

impl ProgressTicker {
    fn emit(&mut self, text: String, last_step: bool) -> Option<String> {
        let due = self
            .last
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(200));
        if text == self.last_text || !(due || last_step) {
            return None;
        }
        self.last = Some(Instant::now());
        self.last_text = text.clone();
        Some(text)
    }

    fn unpack(&mut self, frac: f64) -> Option<String> {
        let pct = (frac * 100.0).floor() as u32;
        let text = format!(
            "{} {pct}%",
            restore::say("Розпакування зашифрованої копії...", "Unpacking the encrypted backup...")
        );
        self.emit(text, pct >= 100)
    }

    fn copy(&mut self, done: u64, total: u64) -> Option<String> {
        let text = format!("{} {done} / {total}", i18n::tr("Restoring..."));
        self.emit(text, done >= total)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_restore_settings_action(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    from_home: bool,
    wtx: &Sender<WorkerMsg>,
    wake_fd: RawFd,
) {
    if state.busy_restore {
        return;
    }
    if let Some(ref gate) = state.gate_text.clone() {
        show_warn(conn, screen_num, win, surf, text, state, pal, scale, gate);
        return;
    }
    let target = match runner::where_target(&state.settings) {
        Ok(t) => t,
        Err(why) => {
            show_warn(conn, screen_num, win, surf, text, state, pal, scale, &why);
            return;
        }
    };
    if from_home {
        state.page = Page::Restore;
        load_versions_sync(state);
    }
    let Some(sn) = state.current_version().cloned() else {
        show_warn(
            conn,
            screen_num,
            win,
            surf,
            text,
            state,
            pal,
            scale,
            i18n::tr("There is no backup to restore settings from yet."),
        );
        return;
    };
    let mut rp = Repo::open(state.settings.clone(), target);
    let items = restore::settings_items(&mut |rel| rp.exists(&sn, rel).unwrap_or(false));
    if items.is_empty() {
        let vdt = fmt_vtime(sn.time, &sn.name);
        let msg = if i18n::current_locale() == "en" {
            format!("The backup of {vdt} holds no settings.")
        } else {
            format!("{}: {vdt}", i18n::tr("There is no backup to restore settings from yet."))
        };
        show_warn(
            conn,
            screen_num,
            win,
            surf,
            text,
            state,
            pal,
            scale,
            &msg,
        );
        return;
    }
    let save_to = settings::state_dir().join(format!(
        "settings-before-restore-{}",
        fmt_util::format_stamp(None)
    ));
    let vdt = fmt_vtime(sn.time, &sn.name);
    let body = if i18n::current_locale() == "en" {
        format!(
            "Put your settings back as they were on {vdt}?\n\nClose your other programs first: a program that is open may write its settings again when it closes, or behave oddly until you sign out and in again.\n\nSettings files that are there now are replaced. A copy of each replaced file is kept in\n{}",
            save_to.display()
        )
    } else {
        format!(
            "{} ({vdt})\n\n{}",
            i18n::tr("Roll back desktop & app configuration"),
            save_to.display()
        )
    };
    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        let _ = conn.flush();
    };
    let ok = dialogs::show_confirm_dialog(
        conn,
        screen_num,
        win.window,
        text,
        scale,
        pal.light,
        &ConfirmOpts {
            title: i18n::tr(DISPLAY_NAME),
            heading: i18n::tr("Restore settings?"),
            body: &body,
            confirm_label: i18n::t(MsgKey::Yes),
            cancel_label: i18n::t(MsgKey::No),
            danger: true,
        },
        &mut repaint,
    );
    if !ok {
        return;
    }
    begin_restore_job(state);
    let tx = wtx.clone();
    thread::spawn(move || {
        let mut ticker = ProgressTicker::default();
        let mut unpack = |f: f64| {
            if let Some(msg) = ticker.unpack(f) {
                send_worker(&tx, wake_fd, WorkerMsg::RestoreProgress(msg));
            }
        };
        let opened =
            match rp.opened_with(&sn, &items, &settings::home(), &mut unpack, &restore_stop_requested) {
                Ok(o) => o,
                Err(e) => {
                    send_worker(&tx, wake_fd, WorkerMsg::RestoreDone(Err(e.message().to_string())));
                    return;
                }
            };
        let mut ticker = ProgressTicker::default();
        let mut step = |done: u64, total: u64| {
            if let Some(msg) = ticker.copy(done, total) {
                send_worker(&tx, wake_fd, WorkerMsg::RestoreProgress(msg));
            }
        };
        let mut o = restore::Opts::new("replace", false);
        o.save_to = Some(&save_to);
        o.stop = Some(&restore_stop_requested);
        o.progress = Some(&mut step);
        let res = restore::run_opts(&opened.view_path, &items, o);
        drop(opened);
        send_worker(&tx, wake_fd, WorkerMsg::RestoreDone(res));
    });
}

#[allow(clippy::too_many_arguments)]
/// Character a key press types into a text field: the active layout's keysym (all XKB
/// groups, legacy Cyrillic keysyms included), nothing while Ctrl is held.
fn typed_char(tkeys: &CoreKeymap, detail: u8, state: u16, ctrl: bool) -> Option<char> {
    if ctrl {
        return None;
    }
    keysym_to_char(tkeys.lookup(detail, state))
}

/// Second paragraph of the restore confirmation, with singular / plural forms
/// ("1 file comes back", "1 is the same already"; it used to say "1 files come back").
fn restore_plan_summary(plan: &Map<String, Value>, conflict: &str) -> String {
    let n = |k: &str| plan.get(k).and_then(Value::as_u64).unwrap_or(0);
    let new = n("new");
    let same = n("same");
    let what = match conflict {
        "replace" => {
            let r = n("replaced");
            format!("{r} {} the file that is there", if r == 1 { "replaces" } else { "replace" })
        }
        "skip" => format!("{} skipped (a file is there)", n("skipped")),
        _ => format!("{} kept beside the file that is there", n("both")),
    };
    format!(
        "{new} {} back, {what}, {same} {} the same already.",
        if new == 1 { "file comes" } else { "files come" },
        if same == 1 { "is" } else { "are" },
    )
}

/// Message for a restore that could not finish and was put back.
fn restore_rollback_message(r: &Map<String, Value>) -> String {
    let first_err = r
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .unwrap_or("");
    if r.get("cancelled").and_then(Value::as_bool) == Some(true) {
        return restore::cancelled_text();
    }
    let undo = r.get("undo_dir").and_then(Value::as_str).unwrap_or("");
    if r.get("rollback_incomplete").and_then(Value::as_bool) == Some(true) {
        return format!(
            "{} {undo}\n\n{first_err}",
            restore::say(
                "Відновлення не вдалося, і деякі файли не вдалося повернути. Їхні попередні копії збережено в",
                "The restore could not finish and some files could not be put back. Their earlier copies are kept in"
            )
        );
    }
    format!(
        "{}\n\n{}",
        restore::say(
            "Відновлення не вдалося, тому всі зміни скасовано: файли такі самі, як були.",
            "The restore could not finish, so every change was undone: your files are as they were."
        ),
        i18n::tr_dyn(first_err)
    )
}

fn restore_plan_summary_display(plan: &Map<String, Value>, conflict: &str) -> String {
    if i18n::current_locale() == "en" {
        return restore_plan_summary(plan, conflict);
    }
    let n = |k: &str| plan.get(k).and_then(Value::as_u64).unwrap_or(0);
    let new = n("new");
    let same = n("same");
    let conflict_lbl = match conflict {
        "replace" => format!("{}: {}", i18n::tr("Replace the file that is there"), n("replaced")),
        "skip" => format!("{}: {}", i18n::tr("Skip it"), n("skipped")),
        _ => format!("{}: {}", i18n::tr("Keep both (the restored copy gets a new name)"), n("both")),
    };
    format!("{}: {new} · {conflict_lbl} · {same}", i18n::tr("Files"))
}

/// Help menu. F1 opens About (see `handle_key` and the shortcuts list), so the F1 hint sits on
/// About; it used to sit on Keyboard Shortcuts, which F1 never opened.
fn help_menu_items() -> Vec<MenuItem> {
    vec![
        MenuItem::action("shortcuts", i18n::tr("Keyboard Shortcuts")),
        MenuItem::Separator,
        MenuItem::action("about", i18n::tr("About Backup and Restore")).with_shortcut("F1"),
    ]
}

fn handle_key(
    x11: GuiX11<'_>,
    draw: GuiDraw<'_>,
    state: &mut AppState,
    keys: (&PhysicalKeys, &CoreKeymap, u8, KeyButMask),
    worker: (&Sender<WorkerMsg>, RawFd),
) {
    let (conn, screen_num, win) = x11;
    let (surf, text, pal, scale) = draw;
    let (phys, tkeys, detail, mods) = keys;
    let (wtx, wake_fd) = worker;
    let ctrl = mods.contains(KeyButMask::CONTROL);
    let shift = mods.contains(KeyButMask::SHIFT);
    let g0 = phys.group0_keysym(detail);
    let sym = phys.shifted_keysym(detail, shift);
    // Text typed into the fields follows the active layout (Ukrainian included); shortcuts
    // keep using the group-0 keysym so Ctrl+B / F5 work in every layout.
    let typed = typed_char(tkeys, detail, u16::from(mods), ctrl);

    if ctrl && (g0 == b'b' as u32 || g0 == b'B' as u32) {
        if state.can_backup_now() {
            spawn_backup_now(state, false, wtx, wake_fd);
        }
        return;
    }
    if g0 == XK_F5 {
        refresh_home_data(state);
        state.sync_draft_from_settings();
        if matches!(state.page, Page::Restore | Page::Versions) {
            spawn_load_versions(state, wtx, wake_fd);
        }
        return;
    }
    if g0 == XK_F1 {
        show_about_modal(conn, screen_num, win, surf, text, state, pal, scale);
        return;
    }

    if state.restore_filter_focused {
        if phys.is_keycode(detail, XK_ESCAPE) {
            if !state.restore_filter.is_empty() {
                state.restore_filter.clear();
                state.tree_scroll = 0;
            } else {
                state.restore_filter_focused = false;
            }
        } else if sym == XK_BACKSPACE {
            state.restore_filter.pop();
            state.tree_scroll = 0;
        } else if let Some(ch) = typed {
            state.restore_filter.push(ch);
            state.tree_scroll = 0;
        }
        return;
    }

    if state.versions_filter_focused {
        if phys.is_keycode(detail, XK_ESCAPE) {
            if !state.versions_filter.is_empty() {
                state.versions_filter.clear();
                state.table_scroll = 0;
            } else {
                state.versions_filter_focused = false;
            }
        } else if sym == XK_BACKSPACE {
            state.versions_filter.pop();
            state.table_scroll = 0;
        } else if let Some(ch) = typed {
            state.versions_filter.push(ch);
            state.table_scroll = 0;
        }
        return;
    }

    if state.exclude_input_focused {
        if phys.is_keycode(detail, XK_ESCAPE) {
            state.exclude_input_focused = false;
        } else if phys.is_keycode(detail, XK_RETURN) || sym == XK_KP_ENTER {
            let trimmed = state.exclude_input.trim().to_string();
            if !trimmed.is_empty() {
                let mut cur = state.settings.excludes.clone();
                cur.push(trimmed);
                let mut ch = Map::new();
                ch.insert("excludes".into(), json!(cur));
                if save_keys_gui((conn, screen_num, win), (surf, text, pal, scale), state, &ch) {
                    state.exclude_input.clear();
                }
            }
        } else if sym == XK_BACKSPACE {
            state.exclude_input.pop();
        } else if let Some(ch) = typed {
            state.exclude_input.push(ch);
        }
        return;
    }

    if let Some(ref fspin) = state.focused_spin.clone() {
        let delta = if phys.is_keycode(detail, XK_UP) {
            Some(1)
        } else if phys.is_keycode(detail, XK_DOWN) {
            Some(-1)
        } else {
            None
        };
        if let Some(d) = delta {
            match fspin {
                UiHit::SchedTimeField if state.draft_schedule != "off" => {
                    step_schedule_time(state, d);
                }
                UiHit::SchedWaitField => {
                    state.draft_wait_minutes = (state.draft_wait_minutes + d as i64).clamp(0, 1440);
                }
                UiHit::KeepSpinField(idx) => {
                    adjust_keep_rule(conn, screen_num, win, surf, text, state, pal, scale, *idx, d as i64);
                }
                _ => {}
            }
            return;
        }
    }

    // Sidebar page navigation with Up/Down when no input/spin focused
    if !ctrl && state.page == Page::Home {
        if phys.is_keycode(detail, XK_DOWN) {
            state.page = Page::What;
        }
    } else if !ctrl && phys.is_keycode(detail, XK_UP) && state.page == Page::What && state.what_scroll == 0 {
        state.page = Page::Home;
    }
}

#[allow(clippy::too_many_arguments)]
fn show_about_modal(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _state: &mut AppState,
    pal: &Palette,
    scale: f32,
) {
    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        let _ = conn.flush();
    };
    dialogs::show_about_dialog(
        conn,
        screen_num,
        win.window,
        text,
        scale,
        pal.light,
        &AboutInfo {
            app_name: i18n::tr(DISPLAY_NAME),
            version: VERSION,
            summary: i18n::tr("Versioned backups of your files and settings to a drive or folder you choose, with scheduled runs and restore by date."),
            bullets: &[
                i18n::tr("Plain or encrypted backups to local folders and drives"),
                i18n::tr("Choose home folders, app and desktop settings, custom folders, and exclude patterns"),
                i18n::tr("Hourly, daily, or weekly schedule that waits for Game Mode, power saving, or the drive"),
                i18n::tr("Browse older snapshots with file preview, conflict handling, and settings restore"),
            ],
            shortcuts: &[
                ("Ctrl+B", i18n::tr("Back up now")),
                ("F5", i18n::tr("Refresh drives, status, and versions")),
            ],
            footer: "NFUA OS",
        },
        &mut repaint,
    );
}

#[allow(clippy::too_many_arguments)]
fn show_warn(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _state: &mut AppState,
    pal: &Palette,
    scale: f32,
    msg: &str,
) {
    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        let _ = conn.flush();
    };
    let tr_msg = i18n::tr_dyn(msg);
    modal_dialogs::show_message_dialog(
        conn,
        screen_num,
        win.window,
        text,
        pal,
        scale,
        i18n::tr(DISPLAY_NAME),
        &tr_msg,
        true,
        &mut repaint,
    );
}

#[allow(clippy::too_many_arguments)]
fn run_export_profile_gui(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) {
    if let Some(ref gate) = state.gate_text.clone() {
        show_warn(conn, screen_num, win, surf, text, state, pal, scale, gate);
        return;
    }
    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        let _ = conn.flush();
    };
    let Some(raw_path) = modal_dialogs::show_profile_path_dialog(
        conn,
        screen_num,
        win.window,
        text,
        pal,
        scale,
        i18n::tr("Export Portable Home Profile"),
        i18n::tr("Saves theme, wallpaper, taskbar, Start menu, WM, locale & shortcuts (zero secrets)."),
        "~/nfua-home-profile.json",
        i18n::tr("Export"),
        false,
        &mut repaint,
    ) else {
        return;
    };
    let out_path = settings::expand_user(&raw_path);
    if out_path.exists() {
        let body = format!(
            "{}\n\n{}",
            i18n::tr("Overwrite existing file?"),
            out_path.display()
        );
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win.window,
            text,
            scale,
            pal.light,
            &ConfirmOpts {
                title: i18n::tr(DISPLAY_NAME),
                heading: i18n::tr("Overwrite existing file?"),
                body: &body,
                confirm_label: i18n::tr("Overwrite"),
                cancel_label: i18n::tr("Cancel"),
                danger: false,
            },
            &mut repaint,
        );
        if !ok {
            return;
        }
    }

    let config_root = paths::xdg_base(XdgKind::Config);
    let home_dir = settings::home();
    match profile_sync::export_profile_from(&config_root, &home_dir, &out_path) {
        Ok(summary) => {
            let msg = if i18n::current_locale() == "en" {
                format!(
                    "Exported {} personality section{} to:\n{}\n\nTheme: {}  ·  Language: {}  ·  Wallpaper: {}",
                    summary.section_count,
                    if summary.section_count == 1 { "" } else { "s" },
                    out_path.display(),
                    summary.theme_name,
                    summary.language,
                    summary.wallpaper_mode,
                )
            } else {
                format!(
                    "{} ({}):\n{}\n\n{}: {}  ·  {}: {}  ·  {}: {}",
                    i18n::tr("Portable OS Profile Exported"),
                    summary.section_count,
                    out_path.display(),
                    i18n::tr("Theme"),
                    summary.theme_name,
                    i18n::t(MsgKey::Language),
                    summary.language,
                    i18n::tr("Wallpaper"),
                    summary.wallpaper_mode,
                )
            };
            state.profile_status = if i18n::current_locale() == "en" {
                format!(
                    "Exported {} sections to {}",
                    summary.section_count,
                    out_path.display()
                )
            } else {
                format!("{}: {}", i18n::tr("Portable OS Profile Exported"), out_path.display())
            };
            state.profile_status_is_error = false;
            modal_dialogs::show_message_dialog(
                conn,
                screen_num,
                win.window,
                text,
                pal,
                scale,
                i18n::tr("Portable OS Profile Exported"),
                &msg,
                false,
                &mut repaint,
            );
        }
        Err(why) => {
            let tr_why = i18n::tr_dyn(&why).into_owned();
            state.profile_status = tr_why.clone();
            state.profile_status_is_error = true;
            show_warn(conn, screen_num, win, surf, text, state, pal, scale, &tr_why);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_import_profile_gui(
    conn: &RustConnection,
    screen_num: usize,
    win: &window_geom::ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &mut Palette,
    local_theme_override: Option<&str>,
    force_theme: Option<bool>,
    scale: f32,
) {
    if let Some(ref gate) = state.gate_text.clone() {
        show_warn(conn, screen_num, win, surf, text, state, pal, scale, gate);
        return;
    }
    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        let _ = conn.flush();
    };
    let Some(raw_path) = modal_dialogs::show_profile_path_dialog(
        conn,
        screen_num,
        win.window,
        text,
        pal,
        scale,
        i18n::tr("Import Portable Home Profile"),
        i18n::tr("Choose a .nfua-profile.json or .json profile file to preview before applying."),
        "~/nfua-home-profile.json",
        i18n::tr("Preview…"),
        true,
        &mut repaint,
    ) else {
        return;
    };
    let in_path = settings::expand_user(&raw_path);
    let summary = match profile_sync::preview_profile(&in_path) {
        Ok(s) => s,
        Err(why) => {
            let tr_why = i18n::tr_dyn(&why).into_owned();
            state.profile_status = tr_why.clone();
            state.profile_status_is_error = true;
            show_warn(conn, screen_num, win, surf, text, state, pal, scale, &tr_why);
            return;
        }
    };

    let body = if i18n::current_locale() == "en" {
        format!(
            "Apply this Portable OS Profile?\n\nTheme: {} ({}, {})\nLanguage: {}\nWallpaper: {}\nSections ({}): {}\n\nExisting NFUA config files are backed up as .bak so you can revert anytime. Shortcut bindings and shell command fields are excluded for safety.",
            summary.theme_name,
            summary.theme_mode,
            summary.ui_style,
            summary.language,
            summary.wallpaper_mode,
            summary.section_count,
            summary.sections.join(", "),
        )
    } else {
        format!(
            "{}\n\n{}: {} ({}, {})\n{}: {}\n{}: {}\n{} ({}): {}",
            i18n::tr("Apply Portable OS Profile?"),
            i18n::tr("Theme"),
            summary.theme_name,
            summary.theme_mode,
            summary.ui_style,
            i18n::t(MsgKey::Language),
            summary.language,
            i18n::tr("Wallpaper"),
            summary.wallpaper_mode,
            i18n::tr("Section"),
            summary.section_count,
            summary.sections.join(", "),
        )
    };
    let ok = dialogs::show_confirm_dialog(
        conn,
        screen_num,
        win.window,
        text,
        scale,
        pal.light,
        &ConfirmOpts {
            title: i18n::tr(DISPLAY_NAME),
            heading: i18n::tr("Apply Portable OS Profile?"),
            body: &body,
            confirm_label: i18n::tr("Apply Profile"),
            cancel_label: i18n::t(MsgKey::Cancel),
            danger: false,
        },
        &mut repaint,
    );
    if !ok {
        return;
    }

    let config_root = paths::xdg_base(XdgKind::Config);
    let home_dir = settings::home();
    match profile_sync::import_profile_into(&in_path, &config_root, &home_dir) {
        Ok(report) => {
            profile_sync::notify_shell_reload();
            refresh_home_data(state);
            *pal = current_pal(state, local_theme_override, force_theme);
            state.profile_status = if i18n::current_locale() == "en" {
                format!(
                    "Applied {} sections (.bak created for {} existing files).",
                    report.applied_count,
                    report.backed_up_sections.len()
                )
            } else {
                format!(
                    "{} ({}, .bak: {})",
                    i18n::tr("Portable OS Profile Applied"),
                    report.applied_count,
                    report.backed_up_sections.len()
                )
            };
            state.profile_status_is_error = false;
            let msg = if i18n::current_locale() == "en" {
                format!(
                    "Applied {} personality section{} ({} backed up as .bak).\n\nYour NFUA OS home look and settings are now active.",
                    report.applied_count,
                    if report.applied_count == 1 { "" } else { "s" },
                    report.backed_up_sections.len(),
                )
            } else {
                format!(
                    "{} ({}, .bak: {})",
                    i18n::tr("Portable OS Profile Applied"),
                    report.applied_count,
                    report.backed_up_sections.len(),
                )
            };
            modal_dialogs::show_message_dialog(
                conn,
                screen_num,
                win.window,
                text,
                pal,
                scale,
                i18n::tr("Portable OS Profile Applied"),
                &msg,
                false,
                &mut repaint,
            );
        }
        Err(why) => {
            let tr_why = i18n::tr_dyn(&why).into_owned();
            state.profile_status = tr_why.clone();
            state.profile_status_is_error = true;
            show_warn(conn, screen_num, win, surf, text, state, pal, scale, &tr_why);
        }
    }
}

fn window_origin(conn: &RustConnection, root: u32, win: u32) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fmt_util::{fmt_size, is_version_name, parse_iso_timestamp, parse_stamp};
    use crate::repo::{escape_restic_pattern, restic_excludes, to_abs, to_view};
    use crate::restore::{both_name, check_item, destination, own_file};
    use crate::settings::{parse_hhmm, validate_extras, BackupSettings};
    use crate::ui::PAGES;

    #[test]
    fn test_fmt_size_matches_python() {
        assert_eq!(fmt_size(0), "0 bytes");
        assert_eq!(fmt_size(18), "18 bytes");
        assert_eq!(fmt_size(1023), "1023 bytes");
        assert_eq!(fmt_size(1024), "1.00 KB");
        assert_eq!(fmt_size(200_000), "195 KB");
        assert_eq!(fmt_size(1_213_486_160), "1.13 GB");
    }

    #[test]
    fn test_stamp_and_iso_parsing() {
        assert!(is_version_name("2026-11-19_190000"));
        assert!(!is_version_name("2026-11-19"));
        assert!(!is_version_name("../etc"));
        let ts = parse_stamp("2026-11-19_190000").expect("valid stamp");
        assert!(ts > 1_700_000_000.0);
        let iso = parse_iso_timestamp("2026-11-19T19:00:00.123456789Z").expect("valid iso");
        assert!((iso - 1_795_114_800.123_456_7).abs() < 1.0);
    }

    #[test]
    fn test_hhmm_and_extras_validation() {
        assert_eq!(parse_hhmm("7:05").unwrap(), "07:05");
        assert_eq!(parse_hhmm("23:59").unwrap(), "23:59");
        assert!(parse_hhmm("24:00").is_err());
        assert!(parse_hhmm("12:60").is_err());
        assert!(parse_hhmm("bad").is_err());
        assert!(validate_extras(&["ssh".into(), "keyrings".into()]).is_ok());
        assert!(validate_extras(&["unknown_extra".into()]).is_err());
    }

    #[test]
    fn test_restore_item_safety_and_paths() {
        assert_eq!(check_item("home/Documents/a.txt").unwrap(), "home/Documents/a.txt");
        assert_eq!(check_item("/root/srv/data/").unwrap(), "root/srv/data");
        assert!(check_item("../etc/passwd").is_err());
        assert!(check_item("home/../escape").is_err());
        assert!(check_item("other/foo").is_err());
        assert!(check_item("home/bad\0name").is_err());

        let home = Path::new("/tmp/fakehome");
        assert_eq!(
            destination("home/Documents/a.txt", None, Some(home)).unwrap(),
            PathBuf::from("/tmp/fakehome/Documents/a.txt")
        );
        assert_eq!(
            destination("home/Documents/a.txt", Some(Path::new("/tmp/out")), Some(home)).unwrap(),
            PathBuf::from("/tmp/out/home/Documents/a.txt")
        );
        assert!(own_file(Path::new("/tmp/fakehome/.config/nfua/backup/settings.json"), home));
        assert!(!own_file(Path::new("/tmp/fakehome/.config/nfua/taskbar/settings.json"), home));
    }

    #[test]
    fn test_both_name_and_restic_helpers() {
        let p = both_name(Path::new("/nonexistent/report.txt"), 1_700_000_000.0);
        let s = p.to_string_lossy();
        assert!(s.contains("report (restored "));
        assert!(s.ends_with(").txt"));

        assert_eq!(to_view("/home/jdoe/Documents", "/home/jdoe"), Some("home/Documents".into()));
        assert_eq!(to_view("/home/jdoe", "/home/jdoe"), Some("home".into()));
        assert_eq!(to_view("/home", "/home/jdoe"), None);
        assert_eq!(to_view("/srv/data", "/home/jdoe"), Some("root/srv/data".into()));
        assert_eq!(to_abs("home/Documents", "/home/jdoe"), "/home/jdoe/Documents");
        assert_eq!(to_abs("root/srv/data", "/home/jdoe"), "/srv/data");
        assert_eq!(escape_restic_pattern("/a/[b]*?\\c"), "/a/\\[b\\]\\*\\?\\\\c");
        assert_eq!(
            restic_excludes(&["/.cache/".into(), "*.tmp".into()], "/home/jdoe"),
            vec!["/home/jdoe/.cache".to_string(), "*.tmp".to_string()]
        );
    }

    #[test]
    fn test_schedule_on_calendar_and_describe() {
        let mut s = BackupSettings::default();
        assert!(schedule::on_calendar(&s).is_none());
        assert!(schedule::describe(&s).starts_with("Off:"));

        s.schedule = "hourly".into();
        s.schedule_time = "19:30".into();
        assert_eq!(schedule::on_calendar(&s).as_deref(), Some("*-*-* *:30:00"));
        assert_eq!(schedule::describe(&s), "Every hour (at minute 30)");

        s.schedule = "daily".into();
        assert_eq!(schedule::on_calendar(&s).as_deref(), Some("*-*-* 19:30:00"));
        assert_eq!(schedule::describe(&s), "Every day at 19:30");

        s.schedule = "weekly".into();
        s.schedule_day = "wed".into();
        assert_eq!(schedule::on_calendar(&s).as_deref(), Some("Wed *-*-* 19:30:00"));
        assert_eq!(schedule::describe(&s), "Every Wednesday at 19:30");
    }

    #[test]
    fn test_prune_plan_keeps_newest_and_rules() {
        let mk = |name: &str| engine::SnapshotEntry {
            name: name.to_string(),
            path: PathBuf::new(),
            time: parse_stamp(name),
            manifest: Map::new(),
        };
        let snaps = vec![
            mk("2026-11-28_120000"),
            mk("2026-11-28_110000"),
            mk("2026-11-28_100000"),
            mk("2026-11-27_100000"),
            mk("2025-01-01_100000"),
        ];
        let now = parse_stamp("2026-11-28_120000").unwrap();
        let (keep, del) = engine::prune_plan(&snaps, 2, 2, 0, 0, Some(now));
        assert!(keep.contains(&"2026-11-28_120000".to_string()));
        assert!(keep.contains(&"2026-11-28_110000".to_string()));
        assert!(keep.contains(&"2026-11-27_100000".to_string()));
        assert!(del.contains(&"2025-01-01_100000".to_string()));
    }

    #[test]
    fn test_pages_constants_match_python() {
        assert_eq!(PAGES.len(), 5);
        assert_eq!(PAGES[0], ("home", "Back up"));
        assert_eq!(PAGES[1], ("what", "What to back up"));
        assert_eq!(PAGES[2], ("schedule", "Schedule"));
        assert_eq!(PAGES[3], ("restore", "Restore files"));
        assert_eq!(PAGES[4], ("versions", "Older versions"));
    }

    // ---- Batch-2 manual QA regressions (Xvfb 200%) ----

    fn qa_version(name: &str) -> VersionRow {
        VersionRow {
            name: name.to_string(),
            id: name.to_string(),
            short_id: None,
            time: None,
            status: "ok".to_string(),
            files: 1,
            bytes: 1,
            bytes_new: 1,
            warnings: 0,
            mode: None,
            path: None,
            home: None,
        }
    }

    fn qa_entry(name: &str, is_dir: bool) -> ChildEntry {
        ChildEntry {
            name: name.to_string(),
            is_dir,
            size: 4,
            mtime: None,
        }
    }

    #[test]
    fn qa_f1_hint_sits_on_the_item_f1_opens() {
        let items = help_menu_items();
        let f1: Vec<&str> = items
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { id, shortcut, .. } if shortcut.as_deref() == Some("F1") => {
                    Some(id.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(f1, vec!["about"]);
    }

    #[test]
    fn qa_typed_text_follows_the_ukrainian_layout() {
        // keycode 42: [g G] in group 1, [п П] in group 2 (legacy Cyrillic keysyms).
        let km = CoreKeymap::from_parts(42, 4, vec![0x67, 0x47, 0x06d0, 0x06f0]);
        let g2 = 1u16 << 13;
        assert_eq!(typed_char(&km, 42, 0, false), Some('g'));
        assert_eq!(typed_char(&km, 42, g2, false), Some('п'));
        assert_eq!(typed_char(&km, 42, g2 | 1, false), Some('П'));
        // Ctrl+key is a shortcut, never text.
        assert_eq!(typed_char(&km, 42, g2 | 4, true), None);
        // Before the fix only 0x20..=0x7e was accepted: ї / є were dropped.
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06a4), Some('є'));
    }

    #[test]
    fn qa_long_path_after_words_wraps_inside_the_panel() {
        // 10 px per char, 200 px wide: 20 chars per line.
        let mut m = |t: &str| t.chars().count() as i32 * 10;
        let text = "Goes back to: /tmp/sandbox/home/someone/Documents/Звіт за грудень.txt";
        let lines = ui::wrap_lines_with(text, 200, &mut m);
        assert!(lines.iter().all(|l| l.chars().count() <= 20), "{lines:?}");
        assert_eq!(lines[0], "Goes back to:");
        assert_eq!(lines.concat().replace(' ', ""), text.replace(' ', ""));
        // Short text keeps word wrapping unchanged.
        assert_eq!(ui::wrap_lines_with("a bb ccc", 200, &mut m), vec!["a bb ccc"]);
        assert_eq!(ui::wrap_lines_with("x\n\ny", 200, &mut m), vec!["x", "", "y"]);
    }

    #[test]
    fn qa_restore_filter_searches_unopened_folders_and_cyrillic_case() {
        let mut tree: std::collections::HashMap<&str, Vec<ChildEntry>> = Default::default();
        tree.insert("", vec![qa_entry("home", true)]);
        tree.insert("home", vec![qa_entry("Pictures", true), qa_entry("Documents", true)]);
        tree.insert("home/Pictures", vec![qa_entry("photo_1.jpg", false), qa_entry("cat.jpg", false)]);
        tree.insert("home/Documents", vec![qa_entry("Звіт за грудень.txt", false)]);
        let mut children = |rel: &str| tree.get(rel).cloned().unwrap_or_default();
        let go = || true;
        let rows = ui::search_snapshot("photo_1", &mut children, &go).unwrap();
        assert_eq!(rows.iter().map(|r| r.rel.as_str()).collect::<Vec<_>>(), vec!["home/Pictures/photo_1.jpg"]);
        let rows = ui::search_snapshot("звіт", &mut children, &go).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].rel, "home/Documents/Звіт за грудень.txt");
        // A newer search cancels this one.
        let stop = || false;
        assert!(ui::search_snapshot("photo", &mut children, &stop).is_none());
    }

    #[test]
    fn qa_visible_tree_rows_use_whole_snapshot_hits_only_for_current_text() {
        let mut st = AppState::new(BackupSettings::default(), None);
        st.versions = vec![qa_version("2026-12-04_003126")];
        st.selected_version = Some(0);
        st.restore_filter = "ЗВІТ".to_string();
        assert_eq!(st.restore_needle(), "звіт");
        let row = ui::FlatTreeRow {
            rel: "home/Documents/Звіт.txt".into(),
            label: "Звіт.txt".into(),
            depth: 0,
            is_dir: false,
            expanded: false,
            size: 4,
            mtime: None,
        };
        st.filter_hits = Some(("2026-12-04_003126".into(), "звіт".into(), vec![row]));
        assert_eq!(st.visible_tree_rows().len(), 1);
        // Stale hits (other text) are not shown.
        st.restore_filter = "other".to_string();
        assert!(st.visible_tree_rows().is_empty());
    }

    #[test]
    fn qa_hidden_history_row_is_never_the_delete_target() {
        let mut st = AppState::new(BackupSettings::default(), None);
        st.versions = vec![qa_version("2026-12-04_003126"), qa_version("2026-12-04_003125")];
        st.table_selected = Some(1);
        assert_eq!(st.table_selected_index(), Some(1));
        st.versions_filter = "003126".to_string();
        assert_eq!(st.visible_versions(), vec![0]);
        assert_eq!(st.table_selected_index(), None);
        assert!(st.table_selected_version().is_none());
        st.versions_filter.clear();
        assert_eq!(st.table_selected_version().map(|v| v.name.as_str()), Some("2026-12-04_003125"));
    }


    // ---- Wave 2 Diamond regressions ----

    #[test]
    fn w2_restore_summary_uses_singular_and_plural() {
        let plan = |new: u64, same: u64, replaced: u64| -> Map<String, Value> {
            let mut m = Map::new();
            m.insert("new".into(), json!(new));
            m.insert("same".into(), json!(same));
            m.insert("replaced".into(), json!(replaced));
            m.insert("skipped".into(), json!(1));
            m.insert("both".into(), json!(2));
            m
        };
        assert_eq!(
            restore_plan_summary(&plan(1, 1, 1), "replace"),
            "1 file comes back, 1 replaces the file that is there, 1 is the same already."
        );
        assert_eq!(
            restore_plan_summary(&plan(3, 0, 2), "replace"),
            "3 files come back, 2 replace the file that is there, 0 are the same already."
        );
        assert_eq!(
            restore_plan_summary(&plan(0, 2, 0), "skip"),
            "0 files come back, 1 skipped (a file is there), 2 are the same already."
        );
        assert_eq!(
            restore_plan_summary(&plan(1, 0, 0), "keep_both"),
            "1 file comes back, 2 kept beside the file that is there, 0 are the same already."
        );
        // A malformed plan (missing / wrong-typed counts) still reads as zeros, never panics.
        let mut bad = Map::new();
        bad.insert("new".into(), json!("lots"));
        bad.insert("same".into(), json!(-4));
        assert_eq!(
            restore_plan_summary(&bad, "replace"),
            "0 files come back, 0 replace the file that is there, 0 are the same already."
        );
    }

    #[test]
    fn w2_snapshots_in_the_same_minute_show_seconds() {
        let at = |t: Option<f64>| VersionRow { time: t, ..qa_version("v") };
        let base = 1_764_806_400.0; // a whole minute
        let vs = vec![at(Some(base + 25.0)), at(Some(base + 26.0)), at(Some(base + 3600.0)), at(None)];
        assert!(ui::snapshot_needs_seconds(&vs, 0));
        assert!(ui::snapshot_needs_seconds(&vs, 1));
        assert!(!ui::snapshot_needs_seconds(&vs, 2));
        assert!(!ui::snapshot_needs_seconds(&vs, 3), "no time: label is the name");
        assert!(!ui::snapshot_needs_seconds(&vs, 99), "out of range is harmless");
        assert!(!ui::snapshot_needs_seconds(&[], 0));
        let odd = vec![at(Some(f64::NAN)), at(Some(f64::NAN)), at(Some(-5.0)), at(Some(-5.0))];
        for i in 0..odd.len() {
            assert!(!ui::snapshot_needs_seconds(&odd, i));
        }
    }

    #[test]
    fn w2_corrupt_settings_values_fall_back_or_clamp() {
        let table = settings::key_table();
        let raw: Map<String, Value> = serde_json::from_str(
            r#"{"keep_last": 99999999999, "keep_daily": -3, "keep_weekly": "x",
                "keep_monthly": null, "wait_minutes": 1e30, "schedule": "every-second",
                "schedule_day": 7, "excludes": "not-a-list", "theme": ["dark"],
                "target": 12, "my_files": [1, null, "Documents"]}"#,
        )
        .unwrap();
        let eff = table.effective(&raw);
        let int = |k: &str| eff.get(k).and_then(Value::as_i64);
        let kl = int("keep_last").unwrap_or(10);
        assert!((1..=1000).contains(&kl), "keep_last {kl}");
        for (k, lo, hi) in [("keep_daily", 0, 3650), ("keep_weekly", 0, 520), ("keep_monthly", 0, 1200), ("wait_minutes", 0, 1440)] {
            if let Some(v) = int(k) {
                assert!((lo..=hi).contains(&v), "{k} {v}");
            }
        }
        assert_ne!(eff.get("schedule").and_then(Value::as_str), Some("every-second"));
        // Garbage in every field never panics and is never trusted as-is.
        let empty = table.effective(&Map::new());
        assert_eq!(empty.get("keep_last").and_then(Value::as_i64), Some(10));
    }

    #[test]
    fn w2_shared_xkb_keymap_keeps_altgr_and_caps_for_text_fields() {
        // `us,ua`: group 2's AltGr level packed into columns 4/5 (г → ґ).
        let km = CoreKeymap::from_parts(10, 6, vec![0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd]);
        let g2 = 1u16 << 13;
        assert_eq!(typed_char(&km, 10, 0, false), Some('u'));
        assert_eq!(typed_char(&km, 10, g2, false), Some('г'));
        assert_eq!(typed_char(&km, 10, g2 | 0x80, false), Some('ґ'));
        assert_eq!(typed_char(&km, 10, g2 | 0x80 | 1, false), Some('Ґ'));
        // Caps Lock capitalises Ukrainian letters; Caps+Shift goes back to lower case.
        assert_eq!(typed_char(&km, 10, g2 | 2, false), Some('Г'));
        assert_eq!(typed_char(&km, 10, g2 | 2 | 1, false), Some('г'));
        // Unknown keycodes and an empty keymap type nothing.
        assert_eq!(typed_char(&km, 200, g2, false), None);
        assert_eq!(typed_char(&CoreKeymap::default(), 10, 0, false), None);
    }

    #[test]
    fn test_laser13_restic_home_tag_validation() {
        assert_eq!(
            repo::parse_safe_home_tag("/home/alice"),
            Some(PathBuf::from("/home/alice"))
        );
        assert!(repo::parse_safe_home_tag("/home/alice/../../etc").is_none());
        assert!(repo::parse_safe_home_tag("../../etc").is_none());
        assert!(repo::parse_safe_home_tag("relative/home").is_none());
        assert!(repo::parse_safe_home_tag("/").is_none());
        assert!(repo::parse_safe_home_tag("").is_none());

        assert_eq!(
            repo::safe_stage_rel_home("/home/alice"),
            Some(PathBuf::from("home/alice"))
        );
        assert!(repo::safe_stage_rel_home("../../etc").is_none());
        assert!(repo::safe_stage_rel_home("/home/../etc").is_none());
        assert!(repo::safe_stage_rel_home("/").is_none());
        assert!(repo::safe_stage_rel_home("").is_none());
    }

    #[test]
    fn w4_backup_optical_baseline_vscrollbar_and_resize_clamp() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut st = AppState::new(BackupSettings::default(), None);
        st.page = Page::Home;
        st.home_scroll = 260;
        let pal = current_pal(&st, None, None);

        let mut surf_small = ShmSurface::new_offscreen(760, 360);
        let lay_small = ui::render_and_clamp(&mut surf_small, &mut text, &mut st, &pal, 1.0);
        if let Some((_, sb)) = lay_small.active_sb {
            assert!(sb.hit_w >= 16, "hit width {} < 16", sb.hit_w);
            assert!(sb.thumb_h >= nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(sb.track_w, sb.track_h));
            let (grab, jumped) = sb.on_press(sb.hit_x + 1, sb.thumb_y + sb.thumb_h / 2).expect("thumb press");
            assert!(jumped.is_none());
            assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 300, grab), sb.max_scroll);
        }

        let mut surf_tall = ShmSurface::new_offscreen(1000, 2200);
        let lay_tall = ui::render_and_clamp(&mut surf_tall, &mut text, &mut st, &pal, 1.0);
        assert!(lay_tall.active_sb.is_none());
        assert_eq!(st.home_scroll, 0);

        let by = text.optical_baseline_y(20, 30, 12.0, 1.0, nfua_common_rs::text::FontRole::UiRegular);
        assert!(by > 20 && by < 50);
    }

    #[test]
    fn w4_backup_versions_narrow_width_renders_cleanly() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut st = AppState::new(BackupSettings::default(), None);
        st.page = Page::Versions;
        st.versions = vec![qa_version("2026-12-04_003126")];
        let pal = current_pal(&st, None, None);
        let mut surf = ShmSurface::new_offscreen(520, 460);
        let _ = ui::render_and_clamp(&mut surf, &mut text, &mut st, &pal, 1.0);
        assert!(surf.pixels().iter().any(|&b| b != 0));
    }
}
