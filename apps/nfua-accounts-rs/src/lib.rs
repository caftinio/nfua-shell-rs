//! NFUA OS User Accounts (`nfua-accounts-rs`) — 1:1 native Rust rewrite of `nfua-accounts`.
//!
//! Provides Control Panel User Accounts (`nusrmgr.cpl`), Advanced User Accounts (`netplwiz`),
//! Local Users and Groups (`lusrmgr.msc`), Settings `--dialog` entry points, and full CLI
//! (`--list --json`, `--autologin`, `--plan`, `--changes`, `--undo`, `--status/--get/--set/--keys/--quit`).
//!
//! Every change goes through AccountsService + polkit (`ALLOW_INTERACTIVE_AUTHORIZATION`) and
//! the stage-2 root helper `io.github.nfuaos.Accounts1`. Own passwords are set ONLY via
//! AccountsService `SetPassword` with an in-process yescrypt hash (never `passwd` / PAM).
//! Agent sessions (see `agent_gate`, in env or ancestor chain) and `$NFUA_ACCOUNTS_READONLY` stay
//! strictly read-only.

mod accounts;
mod autologin;
mod changes;
mod hashing;
mod keymap;
mod names;
mod palette;
mod pictures;
mod rules;
mod ui;
mod widgets;

use accounts as A;
use autologin as AL;
use changes::{self as C, ChangeError, Changes, ExpiryPolicy};
use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use serde_json::{json, Value};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use ui::{CplPage, LaunchOpts, LusrNode, ViewMode};

const APP: &str = "nfua-accounts";
const PAGES: &[&str] = &[
    "home", "manage", "create", "user", "name", "password", "picture", "type", "delete",
];
const DIALOGS: &[&str] = &[
    "password",
    "add",
    "type",
    "remove",
    "picture",
    "name",
    "autologin",
];

const HELP: &str = "\
nfua-accounts: User Accounts for NFUA OS (AccountsService + polkit)

    nfua-accounts                          User Accounts (Control Panel)
    nfua-accounts --page PAGE [NAME]       home | manage | create | user | name | password | picture | type | delete
    nfua-accounts --account NAME           that account's page (NAME = you: User Accounts home)
    nfua-accounts --netplwiz               the User Accounts dialog (netplwiz)
    nfua-accounts --lusrmgr [users|groups] Local Users and Groups (lusrmgr.msc)
    nfua-accounts --lusrmgr [users|groups] --embed-into SLOT [--embed-top TOP]
    nfua-accounts --dialog WHAT [NAME]     password | add | type | remove | picture | name | autologin
    nfua-accounts --list [--json]          accounts, groups, automatic sign-in, read-only gate
    nfua-accounts --autologin status       effective LightDM automatic sign-in (read-only)
    nfua-accounts --autologin on USER|off --yes
    nfua-accounts --plan VERB ARGS...      dry-run verdict + D-Bus calls (never sent)
    nfua-accounts --changes [--json]       change journal; --undo ID --yes undoes one
    nfua-accounts --status | --get KEY | --set KEY=VALUE | --keys | --do refresh | --quit
    nfua-accounts --standalone             bypass single-instance lock/hand-over
    nfua-accounts --theme dark|light       override theme mode
    nfua-accounts --props NAME             open user/group properties modal on startup
    nfua-accounts --shot PATH              render initial frame to PNG and exit";

fn usage(msg: &str) -> i32 {
    eprintln!("{APP}: {msg} (see --help)");
    2
}

fn stopped_state() -> serde_json::Map<String, Value> {
    let settings_path = C::config_dir().join("settings.json");
    let cfg = config::read(&settings_path);
    let pin = cfg
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow");
    let mut map = theme::status_fields(ThemeTarget::Apps);
    map.insert("visible".into(), json!(false));
    map.insert("theme_setting".into(), json!(pin));
    map
}

fn cmd_list(as_json: bool) -> i32 {
    let mut bus = A::Bus::new(None);
    let st = A::read_state(&mut bus);
    let why = C::gate(&mut bus);
    let auto = AL::status(Some(&st));

    if as_json {
        let mut obj = match st.to_json() {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        obj.insert(
            "groups".into(),
            Value::Array(st.groups.iter().map(A::Group::to_json).collect()),
        );
        obj.insert(
            "autologin".into(),
            serde_json::to_value(&auto).unwrap_or(Value::Null),
        );
        obj.insert("helper_installed".into(), json!(st.helper));
        obj.insert("read_only".into(), json!(why.is_some()));
        obj.insert("read_only_reason".into(), json!(why));
        println!(
            "{}",
            serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_default()
        );
        return if st.accounts_ok { 0 } else { 1 };
    }

    println!(
        "Accounts on this PC{}:",
        if st.stand_in { " (stand-in)" } else { "" }
    );
    for u in &st.users {
        let disp: String = u.display().chars().take(24).collect();
        println!(
            "  {:<16} {:<24} {:<14} {:<20}{}{}",
            u.name,
            disp,
            if u.admin() {
                "Administrator"
            } else {
                "Standard user"
            },
            u.password_text(),
            if u.signed_in { "  signed in" } else { "" },
            if u.me { "  (you)" } else { "" }
        );
    }
    println!(
        "Automatic sign-in: {}{}",
        if auto.effective_user.is_empty() {
            "off"
        } else {
            &auto.effective_user
        },
        auto.from
            .as_deref()
            .map(|p| format!(" (from {p})"))
            .unwrap_or_default()
    );
    if !auto.blockers.is_empty() {
        println!(
            "  set outside AccountsService in: {}",
            auto.blockers.join(", ")
        );
    }
    println!(
        "Accounts helper (groups, Keep Files): {}",
        if st.helper {
            "installed"
        } else {
            "not installed"
        }
    );
    if let Some(ref w) = why {
        println!("Read-only: {w}");
    }
    for e in &st.errors {
        println!("Note: {e}");
    }
    if st.accounts_ok { 0 } else { 1 }
}

fn cmd_autologin(args: &[String]) -> i32 {
    if args.is_empty() || args[0] == "status" {
        let mut bus = A::Bus::new(None);
        let st = A::read_state(&mut bus);
        let status = AL::status(Some(&st));
        println!(
            "{}",
            serde_json::to_string_pretty(&status).unwrap_or_default()
        );
        return 0;
    }
    let yes = args.iter().any(|a| a == "--yes");
    let rest: Vec<&str> = args
        .iter()
        .filter(|a| a.as_str() != "--yes")
        .map(String::as_str)
        .collect();
    let target = match rest.as_slice() {
        ["on", who] => Some(*who),
        ["off"] => None,
        _ => return usage("--autologin status | on USER | off"),
    };

    let mut ch = Changes::new(A::Bus::new(None), false);
    let st = match ch.state() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let v = if let Some(who) = target {
        let Some(u) = st.user(who) else {
            eprintln!("There is no account called {who}.");
            return 1;
        };
        rules::autologin(&st, Some(u), true)
    } else {
        rules::autologin(&st, None, false)
    };
    if let Some(ref warn) = v.warning {
        if !yes {
            println!("{warn}");
            println!("Add --yes to go ahead (polkit will ask for the password).");
            return 1;
        }
    }
    match ch.set_autologin(target) {
        Ok(r) => {
            println!(
                "{}",
                r.note
                    .unwrap_or_else(|| "Done. Takes effect the next time the PC starts.".into())
            );
            0
        }
        Err(ChangeError::Refused(e)) => {
            eprintln!("{e}");
            1
        }
        Err(e) => {
            eprintln!("Not changed: {e}");
            1
        }
    }
}

fn cmd_plan(args: &[String]) -> i32 {
    if args.is_empty() {
        return usage("--plan needs a verb");
    }
    let mut ch = Changes::new(A::Bus::new(None), true);
    let st = match ch.state() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let verb = args[0].as_str();
    let rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    let mut verdict: Option<rules::Verdict> = None;

    let res = match (verb, rest.as_slice()) {
        ("create", [disp, login]) | ("create", [disp, login, _]) => {
            let t = if rest.get(2) == Some(&"administrator") {
                A::ADMINISTRATOR
            } else {
                A::STANDARD
            };
            if t == A::ADMINISTRATOR {
                verdict = Some(rules::create(disp, login, true, false));
            }
            let pw = if t == A::ADMINISTRATOR {
                Some("plan-only")
            } else {
                None
            };
            ch.create(disp, login, t, pw, "", None)
        }
        ("delete", [who]) | ("delete", [who, _]) => {
            let files = rest.get(1).copied().unwrap_or("delete");
            if let Some(u) = st.user(who) {
                verdict = Some(if files == "keep" {
                    rules::keep_files(&st, u, st.helper)
                } else {
                    rules::delete(&st, u, files == "delete")
                });
            }
            ch.delete(who, files)
        }
        ("name", [who, text]) => ch.set_real_name(who, text),
        ("rename", [who, new_name]) => {
            if let Some(u) = st.user(who) {
                verdict = Some(rules::rename(&st, u));
            }
            ch.set_user_name(who, new_name)
        }
        ("type", [who, kind]) => {
            let t = if *kind == "administrator" {
                A::ADMINISTRATOR
            } else {
                A::STANDARD
            };
            if let Some(u) = st.user(who) {
                verdict = Some(rules::set_type(&st, u, t));
            }
            ch.set_account_type(who, t)
        }
        ("password", [who]) | ("password", [who, _]) => {
            let empty = rest.get(1) == Some(&"empty");
            if let Some(u) = st.user(who) {
                verdict = Some(rules::password(&st, u, empty, None));
            }
            ch.set_password(who, if empty { None } else { Some("plan-only") }, "")
        }
        ("disable", [who]) | ("enable", [who]) => {
            let lock = verb == "disable";
            if let Some(u) = st.user(who) {
                verdict = Some(rules::set_locked(&st, u, lock));
            }
            ch.set_locked(who, lock)
        }
        ("autologin", [who]) => {
            if *who == "off" {
                verdict = Some(rules::autologin(&st, None, false));
                ch.set_autologin(None)
            } else {
                if let Some(u) = st.user(who) {
                    verdict = Some(rules::autologin(&st, Some(u), true));
                }
                ch.set_autologin(Some(who))
            }
        }
        ("never-expires", [who, yn]) => ch.set_expiry(
            who,
            Some(*yn == "yes"),
            None,
            Some(ExpiryPolicy {
                min: 0,
                max: -1,
                warn: 7,
                inactive: -1,
                ..ExpiryPolicy::default()
            }),
        ),
        _ => return usage(&format!("unknown --plan verb or wrong arguments: {}", args.join(" "))),
    };

    match res {
        Err(ChangeError::Refused(reason)) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"verb": verb, "refused": reason}))
                    .unwrap_or_default()
            );
            1
        }
        Err(e) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"verb": verb, "refused": e.to_string()}))
                    .unwrap_or_default()
            );
            1
        }
        Ok(r) => {
            let mut obj = match r.to_json() {
                Value::Object(m) => m,
                _ => serde_json::Map::new(),
            };
            if let Some(Value::Array(arr)) = obj.get_mut("calls") {
                for item in arr.iter_mut() {
                    if let Some(s) = item.as_str() {
                        *item = Value::String(s.replace("plan-only", "…"));
                    }
                }
            }
            if let Some(v) = verdict {
                obj.insert("verdict".into(), v.to_json());
            }
            obj.insert("gate".into(), json!(ch.gate()));
            println!(
                "{}",
                serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_default()
            );
            0
        }
    }
}

fn cmd_changes(args: &[String]) -> i32 {
    let entries = C::read_journal();
    if args.iter().any(|a| a == "--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".into())
        );
        return 0;
    }
    if entries.is_empty() {
        println!("No changes made with User Accounts yet.");
        return 0;
    }
    for e in &entries {
        println!(
            "{:4}  {}  {:<10} {:<14} {} -> {}{}",
            e.id,
            e.time,
            e.verb,
            e.user,
            e.before,
            e.after,
            if e.undone { "  (undone)" } else { "" }
        );
    }
    0
}

fn cmd_undo(args: &[String]) -> i32 {
    let yes = args.iter().any(|a| a == "--yes");
    let rest: Vec<&str> = args
        .iter()
        .filter(|a| a.as_str() != "--yes")
        .map(String::as_str)
        .collect();
    let Ok(id) = rest
        .first()
        .filter(|_| rest.len() == 1)
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or(())
    else {
        return usage("--undo ID --yes");
    };
    if !yes {
        for e in C::read_journal() {
            if e.id == id {
                println!(
                    "Undo change {} ({} of {}: {} -> {})? Add --yes to go ahead (polkit will ask).",
                    e.id, e.verb, e.user, e.after, e.before
                );
                return 1;
            }
        }
        eprintln!("There is no change {id}.");
        return 1;
    }
    let mut ch = Changes::new(A::Bus::new(None), false);
    match ch.undo(id) {
        Ok(_) => {
            println!("Undone.");
            0
        }
        Err(ChangeError::Refused(e)) => {
            eprintln!("{e}");
            1
        }
        Err(e) => {
            eprintln!("Not changed: {e}");
            1
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let rc = run_main(&raw_args);
    ExitCode::from((rc.clamp(0, 255)) as u8)
}

/// Prevent core dumps and non-root ptrace attachment from reading password buffers in memory.
pub fn harden_process_memory() {
    // SAFETY: `PR_SET_DUMPABLE` and `setrlimit(RLIMIT_CORE, 0)` only affect the current process.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        let lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        libc::setrlimit(libc::RLIMIT_CORE, &lim);
    }
}

fn run_main(raw_args: &[String]) -> i32 {
    harden_process_memory();
    let _ = i18n::reload_active_locale();
    if raw_args.first().map(String::as_str) == Some("-h")
        || raw_args.first().map(String::as_str) == Some("--help")
    {
        println!("{HELP}");
        return 0;
    }

    // Immediate non-GUI commands
    match raw_args.first().map(String::as_str) {
        Some("--list") => return cmd_list(raw_args.iter().any(|a| a == "--json")),
        Some("--autologin") => return cmd_autologin(&raw_args[1..]),
        Some("--plan") => return cmd_plan(&raw_args[1..]),
        Some("--changes") => return cmd_changes(&raw_args[1..]),
        Some("--undo") => return cmd_undo(&raw_args[1..]),
        Some("--quit") => {
            let sock = ipc::socket_path(APP, false);
            return match ipc::ask(&sock, "QUIT", Duration::from_secs(3)) {
                AskResult::Reply(_) => 0,
                _ => 1,
            };
        }
        _ => {}
    }

    // Standard shell CLI hooks (--status, --get, --set, --keys, --do)
    let sock = ipc::socket_path(APP, false);
    let settings_path = C::config_dir().join("settings.json");
    let keys = ui::app_keys();
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    if let Some(code) = cli::run_hooks(
        raw_args,
        APP,
        &keys,
        Some(&sock),
        &settings_path,
        false,
        stopped_state,
        || ipc::lock_pid(APP),
        &mut stdout,
        &mut stderr,
    ) {
        return code;
    }

    // Parse GUI options
    let mut opts = LaunchOpts::default();
    let mut handover_line = "PAGE\thome\t".to_string();
    let mut i = 0usize;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--standalone" => {
                opts.standalone = true;
                i += 1;
            }
            "--theme" => {
                let Some(val) = raw_args.get(i + 1) else {
                    return usage("--theme dark|light");
                };
                opts.theme_override = ThemeMode::from_str_opt(val);
                if opts.theme_override.is_none() {
                    return usage("--theme dark|light");
                }
                i += 2;
            }
            "--props" => {
                let Some(val) = raw_args.get(i + 1) else {
                    return usage("--props NAME");
                };
                opts.open_props = Some(val.clone());
                i += 2;
            }
            "--shot" => {
                let Some(val) = raw_args.get(i + 1) else {
                    return usage("--shot PATH");
                };
                opts.shot_path = Some(PathBuf::from(val));
                opts.standalone = true;
                i += 2;
            }
            "--embed-into" => {
                let Some(val) = raw_args.get(i + 1) else {
                    return usage("--embed-into SLOT");
                };
                let parsed = if let Some(hex) = val.strip_prefix("0x").or_else(|| val.strip_prefix("0X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    val.parse::<u32>().ok()
                };
                let Some(id) = parsed else {
                    return usage("--embed-into expects a window id");
                };
                opts.embed_into = Some(id);
                opts.standalone = true;
                i += 2;
            }
            "--embed-top" => {
                if raw_args.get(i + 1).is_none() {
                    return usage("--embed-top TOP");
                }
                i += 2;
            }
            "--page" => {
                let Some(p) = raw_args.get(i + 1) else {
                    return usage("--page PAGE [NAME]");
                };
                if !PAGES.contains(&p.as_str()) {
                    return usage(&format!("--page {} [NAME]", PAGES.join("|")));
                }
                opts.mode = ViewMode::Cpl;
                opts.page = CplPage::from_str(p);
                let mut who = String::new();
                if let Some(next) = raw_args.get(i + 2) {
                    if !next.starts_with("--") {
                        who = next.clone();
                        opts.who = Some(who.clone());
                        i += 1;
                    }
                }
                handover_line = format!("PAGE\t{p}\t{who}");
                i += 2;
            }
            "--account" => {
                let Some(who) = raw_args.get(i + 1) else {
                    return usage("--account NAME");
                };
                opts.mode = ViewMode::Cpl;
                opts.page = CplPage::User;
                opts.who = Some(who.clone());
                handover_line = format!("PAGE\tuser\t{who}");
                i += 2;
            }
            "--netplwiz" => {
                opts.mode = ViewMode::Netplwiz;
                handover_line = "NETPLWIZ".into();
                i += 1;
            }
            "--lusrmgr" => {
                opts.mode = ViewMode::Lusrmgr;
                let mut node = "users";
                if let Some(next) = raw_args.get(i + 1) {
                    if matches!(next.as_str(), "users" | "groups") {
                        node = next.as_str();
                        i += 1;
                    }
                }
                opts.lusr_node = if node == "groups" {
                    LusrNode::Groups
                } else {
                    LusrNode::Users
                };
                handover_line = format!("LUSRMGR\t{node}");
                i += 1;
            }
            "--dialog" => {
                let Some(what) = raw_args.get(i + 1) else {
                    return usage(&format!("--dialog {} [NAME]", DIALOGS.join("|")));
                };
                if !DIALOGS.contains(&what.as_str()) {
                    return usage(&format!("--dialog {} [NAME]", DIALOGS.join("|")));
                }
                let mut who = None;
                if let Some(next) = raw_args.get(i + 2) {
                    if !next.starts_with("--") {
                        who = Some(next.clone());
                        i += 1;
                    }
                }
                opts.dialog_only = Some((what.clone(), who));
                opts.standalone = true;
                i += 2;
            }
            other => return usage(&format!("unknown option {other}")),
        }
    }

    if opts.standalone {
        return ui::run_gui(opts, None);
    }

    // Single-instance hand-over
    if let AskResult::Reply(rep) = ipc::ask(&sock, &handover_line, Duration::from_secs(2)) {
        if rep.starts_with("OK") {
            return 0;
        }
    }

    let _lock = match InstanceLock::acquire_app(APP) {
        Ok(Some(l)) => l,
        Ok(None) => {
            if let AskResult::Reply(rep) = ipc::ask(&sock, &handover_line, Duration::from_secs(4)) {
                if rep.starts_with("OK") {
                    return 0;
                }
            }
            eprintln!("{APP}: another instance holds the lock and did not answer");
            return 1;
        }
        Err(e) => {
            eprintln!("{APP}: lock error: {e}");
            return 1;
        }
    };

    let server = LineServer::bind(&sock).ok().flatten();
    ui::run_gui(opts, server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::TextField;
    use std::fs;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn write_mock_fixture() -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-acc-mock-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("mock.json");
        let fixture = json!({
            "me": "alice",
            "helper": true,
            "stand_in": false,
            "users": [
                {
                    "path": "/org/freedesktop/Accounts/User1000",
                    "name": "alice",
                    "uid": 1000,
                    "real_name": "Alice Admin",
                    "home": "/home/alice",
                    "shell": "/bin/bash",
                    "account_type": 1,
                    "icon": "",
                    "locked": false,
                    "password_mode": 0,
                    "hint_set": false,
                    "autologin": true,
                    "system": false,
                    "local": true,
                    "login_time": 1700000000,
                    "groups": ["alice", "sudo", "adm"],
                    "signed_in": true,
                    "me": true,
                    "known": true
                },
                {
                    "path": "/org/freedesktop/Accounts/User1001",
                    "name": "bob",
                    "uid": 1001,
                    "real_name": "Bob Standard",
                    "home": "/home/bob",
                    "shell": "/bin/bash",
                    "account_type": 0,
                    "icon": "",
                    "locked": false,
                    "password_mode": 0,
                    "hint_set": false,
                    "autologin": false,
                    "system": false,
                    "local": true,
                    "login_time": 0,
                    "groups": ["bob", "users"],
                    "signed_in": false,
                    "me": false,
                    "known": true
                }
            ],
            "groups": [
                {
                    "name": "sudo",
                    "gid": 27,
                    "members": ["alice"],
                    "listed_members": ["alice"],
                    "primary_of": [],
                    "description": "Administrators"
                },
                {
                    "name": "users",
                    "gid": 100,
                    "members": ["bob"],
                    "listed_members": ["bob"],
                    "primary_of": [],
                    "description": "Users: ordinary accounts"
                },
                {
                    "name": "devs",
                    "gid": 1050,
                    "members": ["bob"],
                    "listed_members": ["bob"],
                    "primary_of": [],
                    "description": "Developers"
                }
            ]
        });
        fs::write(&p, serde_json::to_string_pretty(&fixture).unwrap()).unwrap();
        p
    }

    #[test]
    fn test_cli_plan_hard_blocks_and_yescrypt_setpassword() {
        let _g = ENV_LOCK.lock().unwrap();
        let mock = write_mock_fixture();
        env::set_var("NFUA_ACCOUNTS_MOCK_JSON", &mock);
        env::set_var("NFUA_ACCOUNTS_READONLY", "1");

        // Own / signed-in account delete, rename, disable, and last-admin demote MUST be refused
        assert_eq!(cmd_plan(&["delete".into(), "alice".into()]), 1);
        assert_eq!(cmd_plan(&["rename".into(), "alice".into(), "alice2".into()]), 1);
        assert_eq!(cmd_plan(&["disable".into(), "alice".into()]), 1);
        assert_eq!(cmd_plan(&["type".into(), "alice".into(), "standard".into()]), 1);

        // Non-signed-in standard account operations plan cleanly
        assert_eq!(cmd_plan(&["delete".into(), "bob".into(), "delete".into()]), 0);
        assert_eq!(cmd_plan(&["rename".into(), "bob".into(), "bobby".into()]), 0);
        assert_eq!(cmd_plan(&["disable".into(), "bob".into()]), 0);
        assert_eq!(cmd_plan(&["type".into(), "bob".into(), "administrator".into()]), 0);
        assert_eq!(cmd_plan(&["create".into(), "Олена".into(), "olena".into()]), 0);

        // Password change plans SetPassword with yescrypt hash (NEVER passwd!)
        let mut ch = Changes::new(A::Bus::new(None), true);
        let r = ch.set_password("alice", Some("s3cret-pass!"), "hint").unwrap();
        assert_eq!(r.calls.len(), 1);
        assert_eq!(r.calls[0].method, "SetPassword");
        assert!(r.calls[0].shown.contains("yescrypt hash"));
        assert!(!r.calls[0].shown.contains("s3cret-pass!"));

        // Real execution under readonly gate MUST be refused
        let mut live = Changes::new(A::Bus::new(None), false);
        assert!(matches!(
            live.set_real_name("bob", "Robert"),
            Err(ChangeError::Refused(_))
        ));

        env::remove_var("NFUA_ACCOUNTS_MOCK_JSON");
        env::remove_var("NFUA_ACCOUNTS_READONLY");
        let _ = fs::remove_dir_all(mock.parent().unwrap());
    }

    #[test]
    fn test_cli_list_and_hooks_with_mock_fixture() {
        let _g = ENV_LOCK.lock().unwrap();
        let mock = write_mock_fixture();
        env::set_var("NFUA_ACCOUNTS_MOCK_JSON", &mock);
        env::set_var("NFUA_ACCOUNTS_READONLY", "1");

        assert_eq!(cmd_list(true), 0);
        assert_eq!(cmd_list(false), 0);
        assert_eq!(run_main(&["--help".into()]), 0);
        assert_eq!(run_main(&["--keys".into(), "--json".into()]), 0);
        assert_eq!(run_main(&["--changes".into(), "--json".into()]), 0);
        assert_eq!(run_main(&["--autologin".into(), "status".into()]), 0);

        env::remove_var("NFUA_ACCOUNTS_MOCK_JSON");
        env::remove_var("NFUA_ACCOUNTS_READONLY");
        let _ = fs::remove_dir_all(mock.parent().unwrap());
    }

    #[test]
    fn test_textfield_editing_and_masking() {
        let mut f = TextField::new("ab", 5);
        assert!(f.insert_char('c'));
        assert_eq!(f.value, "abc");
        f.move_left();
        assert!(f.insert_char('X'));
        assert_eq!(f.value, "abXc");
        assert!(f.backspace());
        assert_eq!(f.value, "abc");
        f.home();
        assert!(f.delete());
        assert_eq!(f.value, "bc");
        assert!(f.insert_str("123456")); // capped at max_len=5
        assert_eq!(f.value.chars().count(), 5);

        let mut pw = TextField::password(32);
        pw.insert_str("secret");
        assert_eq!(pw.display_text(), "••••••");
        pw.clear();
        assert!(pw.value.is_empty());
    }

    #[test]
    fn test_palette_dark_and_light_distinct() {
        use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
        let d = palette::Palette::from_tokens_corners(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0078d7"),
            palette::CornerStyle::Rounded,
        );
        let l = palette::Palette::from_tokens_corners(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7"),
            palette::CornerStyle::Rounded,
        );
        assert!(!d.light && l.light);
        assert_eq!(d.cp_page, (0x06, 0x07, 0x09));
        assert_eq!(l.cp_page, (0xf5, 0xf6, 0xf9));
        assert_eq!(d.tok.card, (0x12, 0x15, 0x1c));
        assert_eq!(l.tok.card, (0xff, 0xff, 0xff));
        assert_eq!(d.cp_head, (0xff, 0xff, 0xff));
        assert_eq!(l.cp_head, (0x17, 0x19, 0x23));
    }
}
