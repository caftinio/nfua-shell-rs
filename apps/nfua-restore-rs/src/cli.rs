//! Command-line parser and non-GUI commands matching `nfua_restore/cli.py`.
//!
//! Zero X11 libraries are initialized for `--list`, `--status`, `--scan`, `--plan`,
//! `--result`, `--create`, `--restore`, `--cancel-restore`, `--delete`, `--pin`,
//! `--unpin`, `--configure`, `--version`, `--help`, or `--after-sign-in` when there
//! is no unseen restore result.

use std::collections::HashMap;
use std::io::{self, Write};

use serde_json::{json, Map, Value};

use crate::config;
use crate::data::{self, Ctx, PlanErr};
use crate::dbus_client::{self, RestoreClient, ServiceError};
use crate::names;
use crate::sandbox_boot;

pub const REFUSED: i32 = 4;

pub const USAGE: &str = r#"Command line of Restore points (nfua-restore):

    nfua-restore                              the System Restore wizard (window)
    nfua-restore --wizard | --create-dialog | --configure-dialog | --result-dialog
    nfua-restore --after-sign-in              shows the result of a restore once (autostart; quiet otherwise)
    nfua-restore --list [--json]              restore points, newest first
    nfua-restore --status [--json]            protection, engine, space, scheduled restore, last result, helper
    nfua-restore --sandbox-status [--json]    disposable Btrfs sandbox session state and readiness
    nfua-restore --scan ID [--json]           affected programs: what a restore to ID removes, puts back, changes
    nfua-restore --plan create | restore ID | delete ID... | configure KEY=VALUE...
                                              a dry run (JSON); changes nothing; allowed from an automation session
    nfua-restore --result [--json]            the last restore's result
    nfua-restore --create DESCRIPTION         make a point now (password)
    nfua-restore --create --type driver|install|update|settings|manual --reason TEXT [--json]
                                              always ONE JSON line on stdout; progress goes to stderr
    nfua-restore --restore ID [--yes] [--now] restore at the next start (password); then restart the computer;
                                              --now: btrfs, the snapshot becomes the system at once (one restart)
    nfua-restore --describe ID                the helper's full record of a snapshot (JSON): whether the boot
                                              menu can start it and what changed; read-only
    nfua-restore --try-once ID|current        start a btrfs snapshot once as a read-only trial at the next start
                                              (password); current = back to the current system
    nfua-restore --cancel-restore             forget a scheduled restore that has not started
    nfua-restore --delete ID... [--yes]       delete points (password)
    nfua-restore --pin ID | --unpin ID        a pinned point is never removed to make room
    nfua-restore --configure KEY=VALUE...     enabled, keep_count, max_percent, floor_gb, schedule (none|daily|
                                              weekly), auto_before_changes, rate_minutes, extra_excludes (a:b)
    nfua-restore --standalone                 open UI in standalone preview mode (no root helper required)
    nfua-restore --version

Exit codes: 0 done, 1 failed, 2 usage, 4 refused (automation session, no permission, helper missing, busy,
protection off).
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowMode {
    Wizard,
    CreateDialog,
    ConfigureDialog,
    ResultDialog,
    AfterSignIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliMode {
    Window(WindowMode),
    List,
    Status,
    Result,
    Version,
    Help,
    Scan,
    Plan,
    Create,
    Restore,
    CancelRestore,
    Delete,
    Pin,
    Unpin,
    Configure,
    TryOnce,
    Describe,
    SandboxStatus,
}

#[derive(Debug, Clone)]
pub struct ParsedArgs {
    pub mode: CliMode,
    pub json: bool,
    pub yes: bool,
    /// `--restore ID --now`: instant restore.
    pub now: bool,
    pub standalone: bool,
    pub args: Vec<String>,
    pub create_type: Option<String>,
    pub shot: Option<String>,
    pub shot_page: Option<String>,
    pub theme_override: Option<String>,
    pub scale_override: Option<f32>,
}

pub fn parse(argv: &[String]) -> Result<ParsedArgs, i32> {
    let mut mode: Option<CliMode> = None;
    let mut json_flag = false;
    let mut yes_flag = false;
    let mut now_flag = false;
    let mut standalone = false;
    let mut args: Vec<String> = Vec::new();
    let mut create_type: Option<String> = None;
    let mut description: Option<String> = None;
    let mut shot: Option<String> = None;
    let mut shot_page: Option<String> = None;
    let mut theme_override: Option<String> = None;
    let mut scale_override: Option<f32> = None;

    let mut i = 0usize;
    while i < argv.len() {
        let x = argv[i].as_str();
        let nxt = argv.get(i + 1).map(String::as_str);
        i += 1;
        match x {
            "--wizard" => mode = Some(CliMode::Window(WindowMode::Wizard)),
            "--create-dialog" => mode = Some(CliMode::Window(WindowMode::CreateDialog)),
            "--configure-dialog" => mode = Some(CliMode::Window(WindowMode::ConfigureDialog)),
            "--result-dialog" => mode = Some(CliMode::Window(WindowMode::ResultDialog)),
            "--after-sign-in" => mode = Some(CliMode::Window(WindowMode::AfterSignIn)),
            "--list" => mode = Some(CliMode::List),
            "--status" => mode = Some(CliMode::Status),
            "--sandbox-status" => mode = Some(CliMode::SandboxStatus),
            "--result" => mode = Some(CliMode::Result),
            "--version" => mode = Some(CliMode::Version),
            "--cancel-restore" => mode = Some(CliMode::CancelRestore),
            "-h" | "--help" => mode = Some(CliMode::Help),
            "--standalone" => standalone = true,
            "--json" => json_flag = true,
            "--yes" => yes_flag = true,
            "--now" => now_flag = true,
            "--shot" => {
                let Some(p) = nxt else { return Err(2); };
                shot = Some(p.to_string());
                i += 1;
            }
            "--page" => {
                let Some(p) = nxt else { return Err(2); };
                shot_page = Some(p.to_string());
                i += 1;
            }
            "--theme" => {
                let Some(t) = nxt else { return Err(2); };
                theme_override = Some(t.to_string());
                i += 1;
            }
            "--scale" => {
                let Some(s) = nxt else { return Err(2); };
                let parsed = s.parse::<f32>().map_err(|_| 2)?;
                if !parsed.is_finite() || !(0.5..=4.0).contains(&parsed) {
                    return Err(2);
                }
                scale_override = Some(parsed);
                i += 1;
            }
            "--create" if nxt.is_none() || nxt.unwrap().starts_with("--") => {
                mode = Some(CliMode::Create);
            }
            "--type" | "--description" | "--reason" => {
                let Some(val) = nxt else { return Err(2); };
                if x != "--type" && description.is_some() {
                    return Err(2);
                }
                if x == "--type" {
                    create_type = Some(val.to_string());
                } else {
                    description = Some(val.to_string());
                }
                i += 1;
            }
            "--scan" | "--restore" | "--pin" | "--unpin" | "--create" | "--try-once" | "--describe" => {
                let Some(val) = nxt else { return Err(2); };
                mode = Some(match x {
                    "--scan" => CliMode::Scan,
                    "--restore" => CliMode::Restore,
                    "--try-once" => CliMode::TryOnce,
                    "--describe" => CliMode::Describe,
                    "--pin" => CliMode::Pin,
                    "--unpin" => CliMode::Unpin,
                    "--create" => CliMode::Create,
                    _ => unreachable!(),
                });
                args = vec![val.to_string()];
                i += 1;
            }
            "--plan" | "--delete" | "--configure" => {
                mode = Some(match x {
                    "--plan" => CliMode::Plan,
                    "--delete" => CliMode::Delete,
                    "--configure" => CliMode::Configure,
                    _ => unreachable!(),
                });
                args.clear();
            }
            other if !other.starts_with("--")
                && matches!(
                    mode,
                    Some(CliMode::Plan | CliMode::Delete | CliMode::Configure)
                ) =>
            {
                args.push(other.to_string());
            }
            _ => return Err(2),
        }
    }

    let final_mode = mode.unwrap_or(CliMode::Window(WindowMode::Wizard));
    if now_flag && final_mode != CliMode::Restore {
        return Err(2);
    }
    if (create_type.is_some() || description.is_some()) && final_mode != CliMode::Create {
        return Err(2);
    }

    if final_mode == CliMode::Create {
        if let Some(desc) = description.clone() {
            if !args.is_empty() {
                return Err(2);
            }
            args = vec![desc];
            json_flag = true; // callers' form always answers in one JSON line
        }
        if args.is_empty() {
            return Err(2);
        }
        let raw_t = create_type.as_deref().unwrap_or("manual");
        let Some(norm_t) = names::parse_create_type(raw_t) else {
            return Err(2);
        };
        create_type = Some(norm_t.to_string());
    }

    Ok(ParsedArgs {
        mode: final_mode,
        json: json_flag,
        yes: yes_flag,
        now: now_flag,
        standalone,
        args,
        create_type,
        shot,
        shot_page,
        theme_override,
        scale_override,
    })
}

/// Run non-GUI CLI modes. Returns `None` when a GUI window should be opened.
pub fn run_cli(parsed: &ParsedArgs) -> Option<i32> {
    if let CliMode::Window(WindowMode::AfterSignIn) = parsed.mode {
        let ctx = Ctx::from_env();
        if data::unseen_result(&ctx).is_none() {
            return Some(0);
        }
    }
    if matches!(parsed.mode, CliMode::Window(_)) {
        return None;
    }

    match parsed.mode {
        CliMode::Help => {
            println!("{USAGE}");
            return Some(0);
        }
        CliMode::Version => {
            println!("{}", names::VERSION);
            return Some(0);
        }
        _ => {}
    }

    let ctx = Ctx::from_env();
    match parsed.mode {
        CliMode::Status => {
            let helper = dbus_client::helper_state_json();
            let mut st = data::status_json(&ctx, helper);
            if let Some(m) = st.as_object_mut() {
                let prot = m
                    .get("protection")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let lim = m
                    .get("disk")
                    .and_then(|d| d.get("limit"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let newest = m.get("newest").cloned().unwrap_or(Value::Null);
                m.insert("enabled".into(), json!(prot));
                m.insert("limit_bytes".into(), lim);
                m.insert("last_point".into(), newest);
                m.insert("read_only".into(), json!(names::gate_refusal().is_some()));
                m.insert("sandbox".into(), sandbox_boot::SandboxStatus::inspect(&ctx).to_json());
            }
            if parsed.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&st).unwrap_or_else(|_| st.to_string())
                );
            } else {
                let prot = st["protection"].as_bool().unwrap_or(false);
                let eng = st["engine"].as_str().unwrap_or("rsync");
                let pts = st["points"].as_u64().unwrap_or(0);
                let used = st["used_bytes"].as_u64();
                let free = st["disk"]["free"].as_u64();
                let floor = st["disk"]["floor"].as_u64();
                println!(
                    "System protection: {} ({eng} engine)",
                    if prot { "On" } else { "Off" }
                );
                println!(
                    "Restore points: {pts}, using {}; {} free, {} always stays free",
                    names::fmt_size(used, "not measured"),
                    names::fmt_size(free, "not measured"),
                    names::fmt_size(floor, "not measured")
                );
                if let Some(pid) = st["pending"].get("id").and_then(Value::as_str) {
                    println!("Scheduled: restore to {pid} at the next start");
                }
                if let Some(msg) = st["last_result"].get("message").and_then(Value::as_str) {
                    println!("Last restore: {msg}");
                }
                let inst = st["helper"]
                    .get("installed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                println!(
                    "Helper: {}",
                    if inst { "installed" } else { "not installed" }
                );
            }
            Some(0)
        }
        CliMode::SandboxStatus => {
            let sb = sandbox_boot::SandboxStatus::inspect(&ctx);
            if parsed.json {
                let v = sb.to_json();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
                );
            } else if let Some(ref name) = sb.active_sandbox {
                println!("Disposable sandbox: ACTIVE ({name})");
            } else if sb.can_launch {
                println!("Disposable sandbox: ready (Btrfs @ root)");
            } else {
                println!("Disposable sandbox: unavailable ({} engine)", sb.engine);
            }
            Some(0)
        }
        CliMode::List => {
            let pts = data::points_newest_first(&ctx);
            if parsed.json {
                let on = config::load(&ctx.root).enabled;
                let pts_val: Vec<Value> = pts.iter().map(data::PointMeta::to_value).collect();
                let obj = json!({
                    "protection": on,
                    "enabled": on,
                    "points": pts_val,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&obj).unwrap_or_else(|_| obj.to_string())
                );
            } else if pts.is_empty() {
                println!("No restore points.");
            } else {
                for m in &pts {
                    let label = m.label().map(|l| format!("  [{l}]")).unwrap_or_default();
                    let good = if m.known_good() == Some(true) { "  [good start]" } else { "" };
                    println!(
                        "{:<18} {:<16} {:<9} {}{}{label}{good}",
                        m.id,
                        m.when_cli(),
                        m.r#type,
                        m.description,
                        if m.pinned { "  [pinned]" } else { "" }
                    );
                }
            }
            Some(0)
        }
        CliMode::Result => {
            let r = data::boot_last_result(&ctx);
            if parsed.json {
                let val = r.map(Value::Object).unwrap_or(Value::Null);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
            } else if let Some(msg) = r.as_ref().and_then(|m| m.get("message")).and_then(Value::as_str) {
                println!("{msg}");
            } else {
                println!("No restore has run yet.");
            }
            Some(0)
        }
        CliMode::Scan => {
            let pid = parsed.args.first().map(String::as_str).unwrap_or("");
            match data::scan(&ctx, pid) {
                Ok(rep) => {
                    if parsed.json {
                        let v = rep.to_json();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
                        );
                    } else {
                        println!(
                            "Restore point {}, {}: {}",
                            rep.point.id,
                            rep.point.when_cli(),
                            rep.point.description
                        );
                        if let Some(c) = &rep.apt_changed {
                            let list = |k: &str| c.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
                            let row = |v: &Value| {
                                v.as_array()
                                    .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
                                    .unwrap_or_default()
                            };
                            println!("What the update after this point changed:");
                            for (k, word) in [("added", "added"), ("removed", "removed"), ("changed", "changed")] {
                                for v in list(k) {
                                    println!("  {word}: {}", row(&v));
                                }
                            }
                        }
                        let empty = data::PkgDiff::default();
                        let d = rep.packages.as_ref().unwrap_or(&empty);
                        println!("Removed by the restore ({}):", d.removed.len());
                        for x in &d.removed {
                            println!("  {} {}", x.name, x.version);
                        }
                        println!("Put back by the restore ({}):", d.added.len());
                        for x in &d.added {
                            println!("  {} {}", x.name, x.version);
                        }
                        println!("Changed to the point's version ({}):", d.changed.len());
                        for x in &d.changed {
                            println!("  {} {} -> {}", x.name, x.now, x.then);
                        }
                        for n in &rep.notes {
                            println!("* {n}");
                        }
                        println!("* {}", rep.boot_loader);
                    }
                    Some(0)
                }
                Err(f) => {
                    eprintln!("nfua-restore: {}", f.message);
                    Some(if f.kind == "Invalid" { 2 } else { 1 })
                }
            }
        }
        CliMode::Describe => {
            let pid = parsed.args.first().map(String::as_str).unwrap_or("");
            if !names::is_valid_id(pid) {
                eprintln!("nfua-restore: --describe takes a restore point id");
                return Some(2);
            }
            match RestoreClient::connect(None).and_then(|c| c.describe(pid)) {
                Ok(v) => {
                    let v = Value::Object(v);
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()));
                    Some(0)
                }
                Err(e) => Some(report_service_error(parsed, &e)),
            }
        }
        CliMode::Plan => {
            let Some(op) = parsed.args.first() else {
                eprintln!(
                    "nfua-restore: --plan takes create, restore ID, delete ID... or configure KEY=VALUE..."
                );
                return Some(2);
            };
            match data::plan_json(&ctx, op, &parsed.args[1..]) {
                Ok(v) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
                    );
                    Some(0)
                }
                Err(PlanErr::Invalid(e)) => {
                    eprintln!("nfua-restore: {e}");
                    Some(2)
                }
                Err(PlanErr::Failure(f)) => {
                    eprintln!("nfua-restore: {}", f.message);
                    Some(1)
                }
            }
        }
        // ---- Mutating commands: strictly gated in automation sessions!
        CliMode::Create
        | CliMode::Restore
        | CliMode::CancelRestore
        | CliMode::Delete
        | CliMode::Pin
        | CliMode::Unpin
        | CliMode::Configure
        | CliMode::TryOnce => {
            if let Some(why) = names::gate_refusal() {
                if parsed.json && parsed.mode == CliMode::Create {
                    println!(
                        "{}",
                        json!({"ok": false, "error": "AutomationSession", "message": why})
                    );
                }
                eprintln!("nfua-restore: {why}");
                return Some(REFUSED);
            }
            Some(run_mutating(&ctx, parsed))
        }
        CliMode::Window(_) | CliMode::Help | CliMode::Version => None,
    }
}

fn confirm_prompt(text: &str, yes: bool) -> bool {
    if yes {
        return true;
    }
    print!("{text} [y/N] ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn run_mutating(ctx: &Ctx, parsed: &ParsedArgs) -> i32 {
    match parsed.mode {
        CliMode::Create => {
            let raw_desc = parsed.args.first().map(String::as_str).unwrap_or("");
            let desc = match names::clean_description(raw_desc) {
                Ok(d) => d,
                Err(e) => {
                    if parsed.json {
                        println!(
                            "{}",
                            json!({"ok": false, "error": "Invalid", "message": e.0})
                        );
                    }
                    eprintln!("nfua-restore: {e}");
                    return 2;
                }
            };
            let ptype = parsed.create_type.as_deref().unwrap_or("Manual");
            let client = match RestoreClient::connect(None) {
                Ok(c) => c,
                Err(e) => return report_service_error(parsed, &e),
            };
            let to_stderr = parsed.json;
            let mut last: HashMap<String, i32> = HashMap::new();
            let progress = move |phase: &str, percent: f64, text: &str| {
                let pc = percent as i32;
                let msg = if !text.is_empty() && matches!(phase, "prepare" | "authorize") {
                    Some(format!("  {text}"))
                } else {
                    let prev = *last.get(phase).unwrap_or(&-10);
                    if pc >= prev + 10 || (pc == 100 && prev != 100) {
                        last.insert(phase.to_string(), pc);
                        let word = match phase {
                            "copy" => "copying",
                            "restore" => "restoring",
                            other => other,
                        };
                        Some(format!("  {word}: {pc} %"))
                    } else {
                        None
                    }
                };
                if let Some(line) = msg {
                    if to_stderr {
                        eprintln!("{line}");
                    } else {
                        println!("{line}");
                    }
                }
            };
            match client.create(&desc, ptype, None, Some(progress)) {
                Ok(m) => {
                    if parsed.json {
                        println!(
                            "{}",
                            json!({
                                "ok": true,
                                "id": m.get("id").cloned().unwrap_or(Value::Null),
                                "type": m.get("type").cloned().unwrap_or(Value::Null),
                                "description": m.get("description").cloned().unwrap_or(Value::Null),
                                "time": m.get("time").cloned().unwrap_or(Value::Null),
                            })
                        );
                    } else {
                        println!(
                            "Restore point {} made: {}",
                            m.get("id").and_then(Value::as_str).unwrap_or(""),
                            m.get("description").and_then(Value::as_str).unwrap_or("")
                        );
                    }
                    0
                }
                Err(e) => report_service_error(parsed, &e),
            }
        }
        CliMode::Restore => {
            let pid = parsed.args.first().map(String::as_str).unwrap_or("");
            let rep = match data::scan(ctx, pid) {
                Ok(r) => r,
                Err(f) => {
                    eprintln!("nfua-restore: {}", f.message);
                    return if f.kind == "Invalid" { 2 } else { 1 };
                }
            };
            let (rem, add, chg) = rep.counts();
            let prompt = format!(
                "Restore the system to {} ({})? {rem} package(s) removed, {add} put back, {chg} changed. The computer has to restart.",
                rep.id, rep.point.description
            );
            if !confirm_prompt(&prompt, parsed.yes) {
                println!("nothing scheduled");
                return 1;
            }
            let client = match RestoreClient::connect(None) {
                Ok(c) => c,
                Err(e) => return report_service_error(parsed, &e),
            };
            match client.restore_when::<fn(&str, f64, &str)>(pid, parsed.now, None) {
                Ok(r) if r.get("done") == Some(&Value::Bool(true)) => {
                    let undo = r.get("undo_label").and_then(Value::as_str).unwrap_or("");
                    println!("Restored. The current system was kept as {undo}. Restart the computer to start the restored system.");
                    0
                }
                Ok(_) => {
                    println!("The restore runs at the next start. Restart the computer to begin (save your work first).");
                    0
                }
                Err(e) => report_service_error(parsed, &e),
            }
        }
        CliMode::TryOnce => {
            let pid = parsed.args.first().map(String::as_str).unwrap_or("");
            if pid != "current" && !names::is_valid_id(pid) {
                eprintln!("nfua-restore: --try-once takes a restore point id or current");
                return 2;
            }
            let client = match RestoreClient::connect(None) {
                Ok(c) => c,
                Err(e) => return report_service_error(parsed, &e),
            };
            match client.boot_once(pid) {
                Ok(_) if pid == "current" => {
                    println!("The next start runs the current system.");
                    0
                }
                Ok(_) => {
                    println!("At the next start the computer runs this snapshot as a trial. Nothing changes on disk.");
                    0
                }
                Err(e) => report_service_error(parsed, &e),
            }
        }
        CliMode::CancelRestore => {
            let client = match RestoreClient::connect(None) {
                Ok(c) => c,
                Err(e) => return report_service_error(parsed, &e),
            };
            match client.cancel_restore() {
                Ok(true) => {
                    println!("Scheduled restore cancelled.");
                    0
                }
                Ok(false) => {
                    println!("No restore was scheduled.");
                    0
                }
                Err(e) => report_service_error(parsed, &e),
            }
        }
        CliMode::Delete => {
            if parsed.args.is_empty() {
                eprintln!("nfua-restore: --delete takes restore point ids");
                return 2;
            }
            for id in &parsed.args {
                if let Err(e) = names::check_id(id) {
                    eprintln!("nfua-restore: {e}");
                    return 2;
                }
            }
            let prompt = format!(
                "Delete {} restore point(s)? This cannot be undone.",
                parsed.args.len()
            );
            if !confirm_prompt(&prompt, parsed.yes) {
                println!("nothing deleted");
                return 1;
            }
            let client = match RestoreClient::connect(None) {
                Ok(c) => c,
                Err(e) => return report_service_error(parsed, &e),
            };
            match client.delete::<fn(&str, f64, &str)>(&parsed.args, None) {
                Ok(r) => {
                    let v = Value::Object(r.clone());
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
                    );
                    let has_missing = r
                        .get("missing")
                        .and_then(Value::as_array)
                        .map(|a| !a.is_empty())
                        .unwrap_or(false);
                    if has_missing { 1 } else { 0 }
                }
                Err(e) => report_service_error(parsed, &e),
            }
        }
        CliMode::Pin | CliMode::Unpin => {
            let pid = parsed.args.first().map(String::as_str).unwrap_or("");
            if let Err(e) = names::check_id(pid) {
                eprintln!("nfua-restore: {e}");
                return 2;
            }
            let client = match RestoreClient::connect(None) {
                Ok(c) => c,
                Err(e) => return report_service_error(parsed, &e),
            };
            match client.pin(pid, parsed.mode == CliMode::Pin) {
                Ok(m) => {
                    let pinned = m.get("pinned").and_then(Value::as_bool).unwrap_or(false);
                    println!(
                        "{} is {}",
                        m.get("id").and_then(Value::as_str).unwrap_or(pid),
                        if pinned { "pinned" } else { "not pinned" }
                    );
                    0
                }
                Err(e) => report_service_error(parsed, &e),
            }
        }
        CliMode::Configure => {
            if parsed.args.is_empty() {
                eprintln!("nfua-restore: --configure takes KEY=VALUE");
                return 2;
            }
            let mut changes = Map::new();
            for item in &parsed.args {
                let Some((k, v)) = item.split_once('=') else {
                    eprintln!("nfua-restore: --configure takes KEY=VALUE");
                    return 2;
                };
                match config::parse_value(k, v) {
                    Ok(val) => {
                        changes.insert(k.to_string(), val);
                    }
                    Err(e) => {
                        eprintln!("nfua-restore: {e}");
                        return 2;
                    }
                }
            }
            let checked = match config::check(&changes) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("nfua-restore: {e}");
                    return 2;
                }
            };
            let client = match RestoreClient::connect(None) {
                Ok(c) => c,
                Err(e) => return report_service_error(parsed, &e),
            };
            match client.configure(&checked) {
                Ok(r) => {
                    let v = Value::Object(r);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
                    );
                    0
                }
                Err(e) => report_service_error(parsed, &e),
            }
        }
        _ => 2,
    }
}

fn report_service_error(parsed: &ParsedArgs, e: &ServiceError) -> i32 {
    if parsed.json && parsed.mode == CliMode::Create {
        println!(
            "{}",
            json!({"ok": false, "error": e.kind, "message": e.words()})
        );
    }
    eprintln!("nfua-restore: {}", e.words());
    if e.is_refused() { REFUSED } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn test_cli_parse_variants() {
        let p = parse(&s(&[])).unwrap();
        assert_eq!(p.mode, CliMode::Window(WindowMode::Wizard));

        let p = parse(&s(&["--list", "--json"])).unwrap();
        assert_eq!(p.mode, CliMode::List);
        assert!(p.json);

        let p = parse(&s(&["--create", "--type", "driver", "--reason", "GPU update"])).unwrap();
        assert_eq!(p.mode, CliMode::Create);
        assert!(p.json);
        assert_eq!(p.create_type.as_deref(), Some("Driver"));
        assert_eq!(p.args, vec!["GPU update"]);

        let p = parse(&s(&["--plan", "configure", "enabled=on", "keep_count=12"])).unwrap();
        assert_eq!(p.mode, CliMode::Plan);
        assert_eq!(p.args, vec!["configure", "enabled=on", "keep_count=12"]);

        assert_eq!(parse(&s(&["--create", "--type", "undo", "--reason", "x"])).unwrap_err(), 2);
        assert_eq!(parse(&s(&["--unknown-flag"])).unwrap_err(), 2);
        let p = parse(&s(&["--restore", "20261209-211400", "--now", "--yes"])).unwrap();
        assert_eq!((p.mode, p.now, p.yes), (CliMode::Restore, true, true));
        assert_eq!(parse(&s(&["--list", "--now"])).unwrap_err(), 2, "--now only goes with --restore");
        let p = parse(&s(&["--try-once", "current"])).unwrap();
        assert_eq!((p.mode, p.args), (CliMode::TryOnce, vec!["current".to_string()]));
        assert_eq!(parse(&s(&["--describe", "20261209-211400"])).unwrap().mode, CliMode::Describe);
    }
}
