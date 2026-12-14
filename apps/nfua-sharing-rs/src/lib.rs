//! NFUA OS Folder Sharing (`nfua-sharing-rs`).
//!
//! 1:1 native Rust X11 MIT-SHM drop-in replacement for `nfua-sharing`:
//! - Control Panel: Advanced sharing settings (`--advanced [shares|list|all]`)
//! - Give access to > Specific people... (`--share PATH`)
//! - Give access to > Remove access (`--stop PATH`)
//! - Folder Properties > Sharing tab (`--properties PATH`)
//! - Advanced Sharing + Permissions + Select Users (`--advanced-sharing PATH`)
//! - Network (Samba) password dialog (`--password`)
//! - Read-only CLI queries (`--list [--json]`, `--check PATH [--json]`)
//! - Standard shell hooks (`--status`, `--get`, `--set`, `--keys`, `--quit`)

mod cpl;
mod dbus_client;
mod dialogs;
mod icons;
mod shares;
mod theme_pal;
mod typing;
mod widgets;

use crate::dialogs::UiCtx;
use crate::shares::{Conf, VerdictLevel};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::shm_surface;
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use serde_json::{json, Map, Value};
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use x11rb::rust_connection::RustConnection;

const HELP_TEXT: &str = "\
nfua-sharing: network folder sharing (Samba usershares) for NFUA OS.

    nfua-sharing --share PATH             Give access to > Specific people... (Network access)
    nfua-sharing --stop PATH              Give access to > Remove access
    nfua-sharing --properties PATH        \"<folder> Properties\" with the Sharing tab
    nfua-sharing --advanced-sharing PATH  Advanced Sharing for one folder
    nfua-sharing --advanced [shares]      Control Panel: Advanced sharing settings (one window;
                                          \"shares\" opens its list of shared folders)
    nfua-sharing --password               set your network (Samba) password
    nfua-sharing --list [--json]          shares, Samba / wsdd state, settings (read-only)
    nfua-sharing --check PATH [--json]    may this folder be shared, and why not (read-only)
    nfua-sharing --status | --get KEY | --set KEY=VALUE | --keys
    nfua-sharing --quit                   close the Advanced sharing settings window
    nfua-sharing --standalone [...]       open a standalone window without single-instance handover

Exit codes: 0 done (dialogs: OK / Done), 1 refused / cancelled / nothing to show, 2 usage.
Read-only from the command line: a folder is shared, a share removed or a switch changed only by
the user's click in a window. Opened from an automation session every window is read-only.";

pub fn build_keys() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "dark / light: follow the shell (apps key), or pin Dark / Light",
        ),
    );
    t.insert(
        "warn_folders",
        KeySpec::Names {
            default: Vec::new(),
            most: 50,
            max_len: 256,
            help: "folders under home that get the red warning before sharing (top-level names, e.g. Projects)".into(),
        },
    );
    t
}

fn stopped_state() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("visible".into(), json!(false));
    let cfg = config::read(&shares::settings_path());
    let setting = cfg.get("theme").and_then(Value::as_str).unwrap_or("follow");
    let snap = theme::current_theme();
    let eff = match setting {
        "dark" => "dark",
        "light" => "light",
        _ => snap.mode(ThemeTarget::Apps).as_str(),
    };
    m.insert("theme".into(), json!(eff));
    m.insert("theme_which".into(), json!(ThemeTarget::Apps.as_str()));
    m
}

fn onoff(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn cmd_list(as_json: bool) -> i32 {
    let st = shares::state_json(true);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".into())
        );
        return 0;
    }
    let u = &st["units"];
    let smbd_installed = u["smbd"]["installed"].as_bool().unwrap_or(false);
    let smbd_active = u["smbd"]["active"].as_bool().unwrap_or(false);
    let smbd_enabled = u["smbd"]["enabled"].as_bool().unwrap_or(false);
    if smbd_installed {
        println!(
            "Samba (smbd): {}, {} at start-up",
            if smbd_active { "running" } else { "stopped" },
            if smbd_enabled { "starts" } else { "doesn't start" }
        );
    } else {
        println!("Samba (smbd): not installed");
    }
    let wsdd_installed = u["wsdd"]["installed"].as_bool().unwrap_or(false);
    let wsdd_active = u["wsdd"]["active"].as_bool().unwrap_or(false);
    if wsdd_installed {
        println!("Network discovery (wsdd): {}", onoff(wsdd_active));
    } else {
        println!("Network discovery (wsdd): not installed");
    }
    let mdns: shares::MdnsState = serde_json::from_value(st["mdns"].clone()).unwrap_or_default();
    println!("Network announcement (mDNS): {}", mdns.summary());
    let prot = st["password_protected"].as_bool().unwrap_or(true);
    let m2g = st["map_to_guest"].as_str().unwrap_or("never");
    println!(
        "Password protected sharing: {} (usershare allow guests = {}, map to guest = {m2g})",
        onoff(prot),
        if prot { "no" } else { "yes" }
    );
    println!(
        "User shares: {} ({})",
        st["usershares"].as_str().unwrap_or("unknown"),
        st["usershare_dir"].as_str().unwrap_or("")
    );
    println!(
        "System part: {}; settings file included in smb.conf: {}",
        if st["service_installed"].as_bool().unwrap_or(false) {
            "installed"
        } else {
            "not installed"
        },
        if st["include"].as_bool().unwrap_or(false) {
            "yes"
        } else {
            "no"
        }
    );
    let addrs: Vec<&str> = st["addresses"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    println!(
        "This PC on the network: \\\\{}  {}",
        st["host"].as_str().unwrap_or(""),
        addrs.join(" ")
    );
    if let Some(gate) = st["write_gate"].as_str() {
        println!("Changes: {gate}");
    }
    let shares_arr = st["shares"].as_array().cloned().unwrap_or_default();
    if shares_arr.is_empty() {
        println!("Shared folders: none");
    } else {
        println!("Shared folders:");
        for s in &shares_arr {
            let ppl: Vec<String> = s["people"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|p| {
                            format!(
                                "{} {}",
                                p["name"].as_str().unwrap_or(""),
                                p["level"].as_str().unwrap_or("")
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let guest_tag = if s["guest_ok"].as_bool().unwrap_or(false) {
                "  (guests too)"
            } else {
                ""
            };
            println!(
                "  {:<20} {:<40} {}{}",
                s["network_path"].as_str().unwrap_or(""),
                s["path"].as_str().unwrap_or(""),
                ppl.join(", "),
                guest_tag
            );
        }
    }
    0
}

fn abs_path(p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        pb
    } else {
        env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(pb)
    }
}

fn cmd_check(raw_path: &str, as_json: bool) -> i32 {
    let p = abs_path(raw_path);
    let v = shares::check_folder(&p, true);
    let conf = Conf::load(None);
    let rp = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
    if as_json {
        let mut obj = match v.as_json() {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        obj.insert("path".into(), json!(rp.to_string_lossy()));
        let sh: Vec<Value> = shares::shares_for(&p, &conf)
            .iter()
            .map(shares::Share::as_json)
            .collect();
        obj.insert("shares".into(), Value::Array(sh));
        println!(
            "{}",
            serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_else(|_| "{}".into())
        );
    } else {
        let hdr = match v.level {
            VerdictLevel::Ok => "Can be shared.",
            VerdictLevel::Warn => "Can be shared after a warning:",
            VerdictLevel::Refuse => "Can't be shared:",
        };
        println!("{hdr}");
        for r in &v.reasons {
            println!("  {r}");
        }
        if !v.note.is_empty() {
            println!("  {}", v.note);
        }
    }
    if v.level == VerdictLevel::Refuse { 1 } else { 0 }
}

fn dispatch(raw_args: &[String]) -> i32 {
    if raw_args.first().map(String::as_str).is_some_and(|a| a == "--help" || a == "-h") {
        println!("{HELP_TEXT}");
        return 0;
    }
    if raw_args.first().map(String::as_str).is_some_and(|a| a == "--version" || a == "-V") {
        println!("{} 0.1.0", shares::APP);
        return 0;
    }

    let keys = build_keys();
    let sock = ipc::socket_path(shares::APP, false);
    let cfg = shares::settings_path();

    // Standard shell CLI hooks (--status, --get, --set, --keys, --do)
    if raw_args
        .first()
        .map(|s| cli::HOOKS.contains(&s.as_str()))
        .unwrap_or(false)
    {
        let mut out = io::stdout();
        let mut err = io::stderr();
        if let Some(rc) = cli::run_hooks(
            raw_args,
            shares::APP,
            &keys,
            Some(&sock),
            &cfg,
            true,
            stopped_state,
            || ipc::lock_pid(shares::APP),
            &mut out,
            &mut err,
        ) {
            return rc;
        }
    }

    if raw_args.first().map(String::as_str) == Some("--list") {
        for a in &raw_args[1..] {
            if a != "--json" {
                eprintln!("{}: unknown option {a} for --list", shares::APP);
                return 2;
            }
        }
        return cmd_list(raw_args.iter().any(|a| a == "--json"));
    }

    if raw_args.first().map(String::as_str) == Some("--check") {
        let rest: Vec<&String> = raw_args[1..].iter().filter(|a| *a != "--json").collect();
        if rest.len() != 1 {
            eprintln!("{}: --check needs one folder", shares::APP);
            return 2;
        }
        return cmd_check(rest[0], raw_args.iter().any(|a| a == "--json"));
    }

    if raw_args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return 0;
    }

    // Parse optional wrapper flags (--standalone, --theme dark|light, --shot FILE)
    let mut standalone = false;
    let mut theme_override: Option<ThemeMode> = None;
    let mut shot_path: Option<PathBuf> = None;
    let mut args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--standalone" => {
                standalone = true;
                i += 1;
            }
            "--theme" => {
                if i + 1 >= raw_args.len() {
                    eprintln!("{}: --theme needs dark or light", shares::APP);
                    return 2;
                }
                match ThemeMode::from_str_opt(&raw_args[i + 1]) {
                    Some(m) => theme_override = Some(m),
                    None => {
                        eprintln!("{}: invalid --theme value {}", shares::APP, raw_args[i + 1]);
                        return 2;
                    }
                }
                i += 2;
            }
            "--shot" => {
                if i + 1 >= raw_args.len() {
                    eprintln!("{}: --shot needs an output PNG path", shares::APP);
                    return 2;
                }
                shot_path = Some(PathBuf::from(&raw_args[i + 1]));
                standalone = true;
                i += 2;
            }
            _ => {
                args.push(raw_args[i].clone());
                i += 1;
            }
        }
    }

    // Determine window mode
    enum Mode {
        Share(PathBuf),
        Stop(PathBuf),
        Properties(PathBuf),
        AdvancedSharing(PathBuf),
        Password,
        Advanced(Option<String>),
    }

    let path_flags = ["--share", "--stop", "--properties", "--advanced-sharing"];
    let mode = if let Some(first) = args.first().map(String::as_str) {
        if path_flags.contains(&first) {
            if args.len() != 2 {
                eprintln!("{}: {first} needs one folder", shares::APP);
                return 2;
            }
            let p = abs_path(&args[1]);
            if !p.is_dir() {
                eprintln!("{}: {} is not a folder", shares::APP, args[1]);
                return 1;
            }
            match first {
                "--share" => Mode::Share(p),
                "--stop" => Mode::Stop(p),
                "--properties" => Mode::Properties(p),
                "--advanced-sharing" => Mode::AdvancedSharing(p),
                _ => unreachable!(),
            }
        } else if first == "--password" && args.len() == 1 {
            Mode::Password
        } else if first == "--advanced" && args.len() <= 2 {
            let extra = args.get(1).cloned();
            if let Some(ref ex) = extra {
                if !matches!(ex.as_str(), "shares" | "list" | "all" | "all-open") {
                    eprintln!("{}: --advanced takes 'shares' or nothing", shares::APP);
                    return 2;
                }
            }
            if !standalone {
                let wire = format!("SHOW\t{}", extra.as_deref().unwrap_or(""));
                match ipc::ask(&sock, &wire, Duration::from_secs(5)) {
                    AskResult::Reply(r) => return if r.starts_with("OK") { 0 } else { 1 },
                    AskResult::NoReply => {
                        eprintln!(
                            "{}: the open Advanced sharing settings window does not answer",
                            shares::APP
                        );
                        return 1;
                    }
                    AskResult::NoServer => {}
                }
            }
            Mode::Advanced(extra)
        } else {
            eprintln!("{}: unknown argument {first} (see --help)", shares::APP);
            return 2;
        }
    } else {
        if !standalone {
            if let AskResult::Reply(_) = ipc::ask(&sock, "SHOW\t", Duration::from_secs(5)) {
                return 0;
            }
        }
        Mode::Advanced(None)
    };

    // Connect to X11 display
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: cannot connect to X11 display: {e}", shares::APP);
            return 1;
        }
    };
    // Key events must carry the active layout group so text fields type Ukrainian letters.
    typing::enable_xkb_group_reporting(&conn);
    let mut ctx = match UiCtx::new(&conn, screen_num, theme_override, standalone, shot_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {e}", shares::APP);
            return 1;
        }
    };

    match mode {
        Mode::Share(p) => {
            if dialogs::run_network_access(&conn, screen_num, &mut ctx, Path::new(&p), None) {
                0
            } else {
                1
            }
        }
        Mode::Stop(p) => {
            if dialogs::run_stop_sharing(&conn, screen_num, &mut ctx, Path::new(&p), None) {
                0
            } else {
                1
            }
        }
        Mode::Properties(p) => {
            if dialogs::run_properties(&conn, screen_num, &mut ctx, Path::new(&p)) {
                0
            } else {
                1
            }
        }
        Mode::AdvancedSharing(p) => {
            if dialogs::run_advanced_sharing(&conn, screen_num, &mut ctx, Path::new(&p), None) {
                0
            } else {
                1
            }
        }
        Mode::Password => {
            if dialogs::run_password_dialog(&conn, screen_num, &mut ctx, None) {
                0
            } else {
                1
            }
        }
        Mode::Advanced(extra) => {
            cpl::run_advanced_settings(&conn, screen_num, &mut ctx, extra.as_deref(), &keys)
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    shm_surface::configure_glibc_allocator();
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    let code = dispatch(&args);
    ExitCode::from((code & 0xff) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpl::{build_save_plan, SwitchState};
    use crate::dbus_client::SaveStep;
    use crate::dialogs::{click_letter, letter_rights};
    use std::fs;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-sharing-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_mdns_announcement_state_is_read_without_touching_it() {
        let dir = make_temp_dir("mdns");
        let file = dir.join("services").join("smb.service");
        let none = shares::mdns_state_at(&file);
        assert_eq!(none, shares::MdnsState::default());
        assert_eq!(none.summary(), "mDNS daemon not installed");

        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let off = shares::mdns_state_at(&file);
        assert_eq!(off, shares::MdnsState { installed: true, advertised: false, foreign: false });
        assert!(off.summary().starts_with("off"));

        let ours = format!(
            "<?xml version=\"1.0\" standalone='no'?>\n<!-- {} (_smb._tcp) -->\n<service-group>\n  <name replace-wildcards=\"yes\">%h</name>\n  <service>\n    <type>_smb._tcp</type>\n    <port>445</port>\n  </service>\n</service-group>\n",
            shares::MDNS_MARK
        );
        fs::write(&file, &ours).unwrap();
        let on = shares::mdns_state_at(&file);
        assert!(on.installed && on.advertised && !on.foreign);
        assert_eq!(on.summary(), "on (_smb._tcp, port 445)");
        assert_eq!(fs::read_to_string(&file).unwrap(), ours, "reading never rewrites the file");

        fs::write(&file, "<service-group><name>by hand</name></service-group>\n").unwrap();
        let foreign = shares::mdns_state_at(&file);
        assert!(foreign.installed && !foreign.advertised && foreign.foreign);
        let v = serde_json::to_value(foreign).unwrap();
        assert_eq!(v, json!({"installed": true, "advertised": false, "foreign": true}));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_conf_and_includes() {
        let dir = make_temp_dir("conf");
        let inc = dir.join("nfua-sharing.conf");
        let smb = dir.join("smb.conf");
        fs::write(
            &inc,
            "usershare max shares = 100\nusershare allow guests = no\nmap to guest = never\n",
        )
        .unwrap();
        fs::write(
            &smb,
            format!(
                "[global]\nworkgroup = MYGROUP\nusershare path = {}\ninclude = {}\n\n[DataShare]\npath = /tmp\n",
                dir.join("usershares").display(),
                inc.display()
            ),
        )
        .unwrap();
        let (g, sections) = shares::read_conf(&smb, 0);
        assert_eq!(g.get("workgroup").map(String::as_str), Some("MYGROUP"));
        assert_eq!(g.get("usershare max shares").map(String::as_str), Some("100"));
        assert_eq!(g.get("usershare allow guests").map(String::as_str), Some("no"));
        assert_eq!(sections, vec!["DataShare".to_string()]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_acl_parse_and_canonical_order() {
        let parsed = shares::parse_acl("S-1-22-1-1000:F, S-1-1-0:r, S-1-22-1-1001:D");
        assert_eq!(
            parsed,
            vec![
                ("S-1-22-1-1000".into(), 'F'),
                ("S-1-1-0".into(), 'R'),
                ("S-1-22-1-1001".into(), 'D'),
            ]
        );
        // Deny entries MUST come first, and letters MUST be lowercase for net usershare 4.23
        assert_eq!(
            shares::acl_text(&parsed),
            "S-1-22-1-1001:d,S-1-22-1-1000:f,S-1-1-0:r"
        );
    }

    #[test]
    fn test_parse_share_file() {
        let dir = make_temp_dir("sharefile");
        let f = dir.join("docs");
        fs::write(
            &f,
            "#VERSION 2\npath=/tmp/docs\ncomment=Work files\nusershare_acl=S-1-1-0:R,S-1-22-1-1000:F\nguest_ok=n\nsharename=Docs\n",
        )
        .unwrap();
        let sh = shares::parse_share_file(&f).expect("share parsed");
        assert_eq!(sh.name, "Docs");
        assert_eq!(sh.path, "/tmp/docs");
        assert_eq!(sh.comment, "Work files");
        assert!(!sh.guest_ok);
        assert_eq!(sh.acl.len(), 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_hostile_names_paths_and_comments_are_refused() {
        use std::os::unix::ffi::OsStrExt;
        let dir = make_temp_dir("hostile");
        let smb = dir.join("smb.conf");
        fs::write(&smb, "[global]\n").unwrap();
        let conf = Conf::load(Some(&smb));
        for bad in [
            "a\u{7f}b",
            "a\u{85}b",
            "tab\tname",
            "line\nbreak",
            "a,b",
            "-flag",
            "--help",
        ] {
            assert!(shares::name_problem(bad, &conf, &[], &[]).is_some(), "{bad:?}");
        }
        assert!(shares::comment_problem("-leading-dash").is_some());
        assert!(shares::comment_problem("--option").is_some());
        assert!(shares::comment_problem("normal comment").is_none());
        assert!(shares::delete_share("-flag", &conf).is_err());
        assert_eq!(shares::clean_name("Фото\u{7f}\u{9b}\n 2026"), "Фото 2026");
        assert_eq!(shares::clean_name("\u{1}\u{7f}"), "Share");
        assert_eq!(shares::clean_name("--bad-folder"), "bad-folder");
        assert_eq!(shares::clean_name("---"), "Share");

        for uk in [false, true] {
            let (title, desc, badge) = crate::cpl::security_policy_copy(uk);
            assert!(!title.is_empty());
            assert!(!badge.is_empty());
            assert!(!desc.contains("signing enforced"), "must not falsely claim SMB 2/3 signing is enforced");
            assert!(desc.contains("hosts allow"));
            assert!(!crate::cpl::file_sharing_copy(uk).is_empty());
        }
        // Non-UTF-8 paths and line breaks in a path never reach `net usershare add`.
        let raw = std::ffi::OsStr::from_bytes(b"/tmp/bad\xff\xfename");
        assert!(shares::share_path_arg(Path::new(raw)).is_err());
        assert!(shares::share_path_arg(Path::new("/tmp/x\nusershare_acl=S-1-1-0:F")).is_err());
        assert_eq!(
            shares::share_path_arg(Path::new("/tmp/Фото відпустка")).as_deref(),
            Ok("/tmp/Фото відпустка")
        );
        // Empty / truncated / binary usershare files parse to nothing or a sane share, never panic.
        for (i, body) in [
            &b""[..],
            &b"path"[..],
            &b"\xff\xfe\x00garbage=\n=\n"[..],
            &b"path=/tmp/p\nusershare_acl=S-1-:Q,,::,S-1-1-0\nguest_ok=\n"[..],
        ]
        .iter()
        .enumerate()
        {
            let f = dir.join(format!("share{i}"));
            fs::write(&f, body).unwrap();
            if let Some(sh) = shares::parse_share_file(&f) {
                assert!(!sh.name.is_empty());
                assert!(!sh.guest_ok);
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_folder_picker_output_parsing() {
        use crate::cpl::picked_dir;
        use std::os::unix::ffi::OsStrExt;
        let dir = make_temp_dir("picker");
        let spaced = dir.join("Фото відпустка ");
        fs::create_dir_all(&spaced).unwrap();
        let mut out = spaced.as_os_str().as_bytes().to_vec();
        out.extend_from_slice(b"\r\n");
        assert_eq!(picked_dir(&out), Some(spaced.clone()), "trailing space kept");
        let raw = dir.join(std::ffi::OsStr::from_bytes(b"bin\xff"));
        fs::create_dir_all(&raw).unwrap();
        assert_eq!(picked_dir(raw.as_os_str().as_bytes()), Some(raw.clone()));
        assert_eq!(picked_dir(b""), None);
        assert_eq!(picked_dir(b"\n"), None);
        assert_eq!(picked_dir(b"relative/dir\n"), None);
        assert_eq!(picked_dir(b"/nonexistent/nfua-sharing-picker\n"), None);
        let file = dir.join("file.txt");
        fs::write(&file, "x").unwrap();
        assert_eq!(picked_dir(file.as_os_str().as_bytes()), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_scrollbar_thumb_never_panics_and_stays_in_track() {
        use crate::widgets::thumb_geometry;
        // Normal case
        let (y, h) = thumb_geometry(100, 400, 1600, 400, 0, 56, 6);
        assert_eq!((y, h), (106, 100));
        let (y, h) = thumb_geometry(100, 400, 1600, 400, 1200, 56, 6);
        assert_eq!(y + h, 500 - 6);
        // Tiny tracks, zero / negative sizes, scroll offsets beyond the range
        for track_h in [-5, 0, 1, 10, 30, 57, 62] {
            for scroll in [i32::MIN / 2, -50, 0, 7, 10_000, i32::MAX / 2] {
                for content in [0, 1, 500, 100_000] {
                    let (y, h) = thumb_geometry(20, track_h, content, 40, scroll, 56, 6);
                    assert!(h >= 1 && h <= track_h.max(1), "h={h} track={track_h}");
                    assert!(y >= 20 && y + h <= 20 + track_h.max(1), "y={y} h={h} track={track_h}");
                }
            }
        }
    }

    #[test]
    fn test_idle_loops_sleep_until_an_event_or_deadline() {
        use crate::dialogs::{idle_timeout_ms, WORKER_POLL_MS};
        use std::time::{Duration, Instant};
        let now = Instant::now();
        // Idle with inotify: no timeout at all (0 wakeups).
        assert_eq!(idle_timeout_ms(now, &[], false, true), -1);
        assert_eq!(idle_timeout_ms(now, &[None, None], false, true), -1);
        // Without inotify the theme is checked once a second, never faster.
        assert_eq!(idle_timeout_ms(now, &[], false, false), 1000);
        // A pending worker (mpsc has no fd) polls briefly.
        assert_eq!(idle_timeout_ms(now, &[], true, true), WORKER_POLL_MS);
        // Deadlines: rounded up, at least 1 ms, past ones fire at once.
        let d = now + Duration::from_micros(1_500_400);
        assert_eq!(idle_timeout_ms(now, &[Some(d)], false, true), 1501);
        assert_eq!(idle_timeout_ms(now, &[Some(now)], false, true), 1);
        let past = now.checked_sub(Duration::from_secs(5)).unwrap_or(now);
        assert_eq!(idle_timeout_ms(now, &[Some(past)], false, true), 1);
        // The nearest wins.
        let near = now + Duration::from_millis(300);
        let far = now + Duration::from_secs(9);
        assert_eq!(idle_timeout_ms(now, &[Some(far), None, Some(near)], false, false), 300);
        assert_eq!(idle_timeout_ms(now, &[Some(far)], true, true), WORKER_POLL_MS);
        // Far-future deadlines never overflow into a negative (infinite) timeout.
        let huge = now + Duration::from_secs(60 * 60 * 24 * 365 * 30);
        assert!(idle_timeout_ms(now, &[Some(huge)], false, true) > 0);
    }

    #[test]
    fn test_name_validation_and_unique() {
        let dir = make_temp_dir("names");
        let smb = dir.join("smb.conf");
        fs::write(&smb, "[global]\n[ExistingConf]\npath = /tmp\n").unwrap();
        let conf = Conf::load(Some(&smb));
        let existing = vec![shares::Share {
            name: "Documents".into(),
            path: "/tmp/a".into(),
            comment: String::new(),
            acl: vec![],
            guest_ok: false,
            file: PathBuf::new(),
        }];

        assert!(shares::name_problem("", &conf, &existing, &[]).is_some());
        assert!(shares::name_problem(" Docs", &conf, &existing, &[]).is_some());
        assert!(shares::name_problem("bad/name", &conf, &existing, &[]).is_some());
        assert!(shares::name_problem("printers", &conf, &existing, &[]).is_some());
        assert!(shares::name_problem("existingconf", &conf, &existing, &[]).is_some());
        assert!(shares::name_problem("documents", &conf, &existing, &[]).is_some());
        // Own name allowed when replacing
        assert!(shares::name_problem("documents", &conf, &existing, &["Documents"]).is_none());
        assert!(shares::name_problem("Фото 2026", &conf, &existing, &[]).is_none());

        assert_eq!(shares::clean_name("a<b>c:d"), "abcd");
        assert_eq!(
            shares::unique_name(Path::new("/tmp/Documents"), &conf, &existing),
            "Documents2"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_check_folder_safety_rules() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = make_temp_dir("safety");
        let fake_home = dir.join("home");
        let docs = fake_home.join("Documents");
        let ssh = fake_home.join(".ssh");
        let cache = fake_home.join(".cache");
        let with_key = fake_home.join("Drop");
        fs::create_dir_all(&docs).unwrap();
        fs::create_dir_all(&ssh).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&with_key).unwrap();
        fs::write(with_key.join("id_ed25519"), "dummy").unwrap();

        let old_home = env::var_os("HOME");
        env::set_var("HOME", &fake_home);

        assert_eq!(shares::check_folder(Path::new("/"), true).level, VerdictLevel::Refuse);
        assert_eq!(shares::check_folder(Path::new("/etc"), true).level, VerdictLevel::Refuse);
        assert_eq!(shares::check_folder(&fake_home, true).level, VerdictLevel::Refuse);
        assert_eq!(shares::check_folder(&ssh, true).level, VerdictLevel::Refuse);
        assert_eq!(shares::check_folder(&cache, true).level, VerdictLevel::Warn);
        assert_eq!(shares::check_folder(&with_key, true).level, VerdictLevel::Warn);
        assert_eq!(shares::check_folder(&docs, true).level, VerdictLevel::Ok);

        if let Some(h) = old_home {
            env::set_var("HOME", h);
        } else {
            env::remove_var("HOME");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_write_gate_blocks_in_agent_session_on_real_conf() {
        let _g = ENV_LOCK.lock().unwrap();
        let old_smb = env::var_os("NFUA_SHARING_SMBCONF");
        let old_cl = env::var_os("CLAUDE_CODE_TEST");
        env::remove_var("NFUA_SHARING_SMBCONF");
        env::set_var("CLAUDE_CODE_TEST", "1");

        let gate = shares::write_gate();
        assert!(gate.is_some(), "real smb.conf MUST be gated in an agent session");

        // Private smb.conf is writable for isolated test sandboxes
        let dir = make_temp_dir("gate");
        let priv_smb = dir.join("smb.conf");
        fs::write(&priv_smb, "[global]\n").unwrap();
        env::set_var("NFUA_SHARING_SMBCONF", &priv_smb);
        assert!(shares::write_gate().is_none());

        if let Some(v) = old_smb {
            env::set_var("NFUA_SHARING_SMBCONF", v);
        } else {
            env::remove_var("NFUA_SHARING_SMBCONF");
        }
        if let Some(v) = old_cl {
            env::set_var("CLAUDE_CODE_TEST", v);
        } else {
            env::remove_var("CLAUDE_CODE_TEST");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_permissions_letter_state_machine() {
        assert_eq!(letter_rights(Some('F')), ([true, true, true], [false, false, false]));
        assert_eq!(letter_rights(Some('R')), ([false, false, true], [false, false, false]));
        assert_eq!(letter_rights(Some('D')), ([false, false, false], [true, true, true]));
        assert_eq!(click_letter(Some('R'), true, 0, true), Some('F'));
        assert_eq!(click_letter(Some('F'), true, 1, false), Some('R'));
        assert_eq!(click_letter(Some('R'), true, 2, false), None);
        assert_eq!(click_letter(Some('R'), false, 2, true), Some('D'));
        assert_eq!(click_letter(Some('D'), false, 2, false), None);
        assert_eq!(click_letter(Some('R'), false, 0, true), Some('R'));
    }

    #[test]
    fn test_save_plan_ordering() {
        let init = SwitchState {
            discovery: false,
            filesharing: false,
            public: false,
            protected: true,
        };
        let want = SwitchState {
            discovery: true,
            filesharing: true,
            public: true,
            protected: false,
        };
        let steps = build_save_plan(want, init, Some(false));
        assert_eq!(steps.len(), 7);
        assert!(matches!(steps[0], SaveStep::RootBool("SetPasswordProtected", false)));
        assert!(matches!(steps[1], SaveStep::UserGuests(true)));
        assert!(matches!(steps[2], SaveStep::UserPublic(true)));
        assert!(matches!(steps[3], SaveStep::RootBool("SetFileSharing", true)));
        assert!(matches!(steps[4], SaveStep::FirewallFileSharing(true)));
        assert!(matches!(steps[5], SaveStep::RootBool("SetDiscovery", true)));
        assert!(matches!(steps[6], SaveStep::FirewallDiscovery(true)));

        // Turning on Discovery ONLY must NOT schedule FirewallFileSharing (SMB 445).
        let disc_only = build_save_plan(
            SwitchState { discovery: true, ..init },
            init,
            Some(false),
        );
        assert_eq!(
            disc_only,
            vec![
                SaveStep::RootBool("SetDiscovery", true),
                SaveStep::FirewallDiscovery(true),
            ]
        );

        // Turning password protection ON reverses guests -> root order
        let steps_on = build_save_plan(
            SwitchState { protected: true, ..want },
            want,
            Some(true),
        );
        assert_eq!(steps_on.len(), 2);
        assert!(matches!(steps_on[0], SaveStep::UserGuests(false)));
        assert!(matches!(steps_on[1], SaveStep::RootBool("SetPasswordProtected", true)));

        // Preflight blocks Sharing1 when no Private network exists.
        let mut sharing_calls: Vec<(String, bool)> = Vec::new();
        let out_no_priv = dbus_client::run_save_steps_with(
            vec![SaveStep::RootBool("SetFileSharing", true), SaveStep::FirewallFileSharing(true)],
            || Ok(false),
            |m, v| {
                sharing_calls.push((m.into(), v));
                Ok(())
            },
            |_, _| Ok(()),
            |_| Ok(()),
        );
        assert!(!out_no_priv.errors.is_empty());
        assert!(sharing_calls.is_empty(), "Sharing1 must not be enabled without a Private network");

        // Rollback disables Sharing1 when Firewall1 fails.
        let mut rb_calls: Vec<(String, bool)> = Vec::new();
        let out_rb = dbus_client::run_save_steps_with(
            vec![SaveStep::RootBool("SetFileSharing", true), SaveStep::FirewallFileSharing(true)],
            || Ok(true),
            |m, v| {
                rb_calls.push((m.into(), v));
                Ok(())
            },
            |_, _| Err("The firewall change was cancelled.".into()),
            |_| Ok(()),
        );
        assert!(out_rb.errors.is_empty());
        assert_eq!(out_rb.fw_errors.len(), 1);
        assert_eq!(
            rb_calls,
            vec![("SetFileSharing".into(), true), ("SetFileSharing".into(), false)],
            "Sharing1 must roll back when Firewall1 fails"
        );
    }

    #[test]
    fn test_cli_hooks_and_keys() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = make_temp_dir("cli");
        let cfg = dir.join("settings.json");
        let keys = build_keys();
        let mut out = Vec::new();
        let mut err = Vec::new();

        // --keys
        let rc = cli::run_hooks(
            &["--keys".into()],
            shares::APP,
            &keys,
            None,
            &cfg,
            true,
            stopped_state,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        let tbl = String::from_utf8(out.clone()).unwrap();
        assert!(tbl.contains("theme"));
        assert!(tbl.contains("warn_folders"));

        // --set theme=light then --get theme
        out.clear();
        let rc = cli::run_hooks(
            &["--set".into(), "theme=light".into()],
            shares::APP,
            &keys,
            None,
            &cfg,
            true,
            stopped_state,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        out.clear();
        let rc = cli::run_hooks(
            &["--get".into(), "theme".into()],
            shares::APP,
            &keys,
            None,
            &cfg,
            true,
            stopped_state,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        assert_eq!(String::from_utf8(out).unwrap().trim(), "\"light\"");

        // --set invalid value rejected
        let mut out2 = Vec::new();
        let rc = cli::run_hooks(
            &["--set".into(), "theme=neon".into()],
            shares::APP,
            &keys,
            None,
            &cfg,
            true,
            stopped_state,
            || None,
            &mut out2,
            &mut err,
        );
        assert_eq!(rc, Some(1));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_resolve_name_and_sid_format() {
        assert_eq!(shares::resolve_name("Everyone").as_deref(), Some(shares::EVERYONE));
        assert_eq!(shares::resolve_name("everyone").as_deref(), Some(shares::EVERYONE));
        assert_eq!(shares::resolve_name("HOST\\Everyone").as_deref(), Some(shares::EVERYONE));
        assert_eq!(shares::resolve_name("S-1-22-1-1000").as_deref(), Some("S-1-22-1-1000"));
        assert_eq!(shares::resolve_name("nonexistent_user_xyz_999"), None);
        assert_eq!(shares::sid_name(shares::EVERYONE), "Everyone");
    }

    #[test]
    fn test_text_input_editing_masking_and_zeroize() {
        let mut inp = widgets::TextInput::new("");
        inp.password = true;
        inp.insert_str("sec");
        inp.insert_str("ret");
        assert_eq!(inp.text, "secret");
        assert_eq!(inp.display_text(), "••••••");
        inp.clear_secure();
        assert!(inp.text.is_empty());
        assert_eq!(inp.cursor, 0);

        let mut ml = widgets::TextInput::new("a");
        ml.multiline = true;
        ml.insert_str("\nb");
        assert_eq!(ml.text, "a\nb");
        assert_eq!(widgets::keysym_to_char(0x0041), Some('A'));
        assert_eq!(widgets::keysym_to_char(0x06c1), Some('а'));
        // Regression: the old hand-written table had no Ukrainian ghe with upturn.
        assert_eq!(widgets::keysym_to_char(0x06ad), Some('ґ'));
        assert_eq!(widgets::keysym_to_char(0x06bd), Some('Ґ'));
        assert_eq!(widgets::keysym_to_char(0x06b0), Some('№'));
    }

    #[test]
    fn test_palettes_and_read_shares_with_mock_net() {
        let _g = ENV_LOCK.lock().unwrap();
        let dark = theme_pal::Palette::for_mode(false, "#0078d7");
        let light = theme_pal::Palette::for_mode(true, "#0078d7");
        assert!(!dark.light && light.light);
        assert_ne!(dark.cp_page, light.cp_page);
        assert_ne!(dark.cp_head, light.cp_head);

        let dir = make_temp_dir("mocknet");
        let fake_home = dir.join("home");
        let docs = fake_home.join("Documents");
        let ush = dir.join("usershares");
        fs::create_dir_all(&docs).unwrap();
        fs::create_dir_all(&ush).unwrap();
        let inc = dir.join("nfua-sharing.conf");
        fs::write(&inc, "usershare max shares = 100\nusershare allow guests = no\n").unwrap();
        let smb = dir.join("smb.conf");
        fs::write(
            &smb,
            format!(
                "[global]\nusershare path = {}\ninclude = {}\n",
                ush.display(),
                inc.display()
            ),
        )
        .unwrap();
        // Stand-in net script that writes/deletes usershare files inside `ush`
        let net_script = dir.join("mock_net.sh");
        fs::write(
            &net_script,
            format!(
                "#!/bin/sh\n\
                 while [ \"$1\" = \"-s\" ]; do shift 2; done\n\
                 if [ \"$1\" = \"usershare\" ] && [ \"$2\" = \"add\" ]; then\n\
                   name=\"$3\"; path=\"$4\"; cmt=\"$5\"; acl=\"$6\"; guest=\"$7\"\n\
                   gval=$(echo \"$guest\" | sed 's/guest_ok=//')\n\
                   printf '#VERSION 2\\npath=%s\\ncomment=%s\\nusershare_acl=%s\\nguest_ok=%s\\nsharename=%s\\n' \"$path\" \"$cmt\" \"$acl\" \"$gval\" \"$name\" > \"{}/$name\"\n\
                   exit 0\n\
                 elif [ \"$1\" = \"usershare\" ] && [ \"$2\" = \"delete\" ]; then\n\
                   rm -f \"{}/$3\"\n\
                   exit 0\n\
                 fi\n\
                 exit 1\n",
                ush.display(),
                ush.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&net_script, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let old_home = env::var_os("HOME");
        let old_smb = env::var_os("NFUA_SHARING_SMBCONF");
        let old_inc = env::var_os("NFUA_SHARING_INCLUDE");
        let old_net = env::var_os("NFUA_SHARING_NET");
        let old_data = env::var_os("XDG_DATA_HOME");
        env::set_var("HOME", &fake_home);
        env::set_var("NFUA_SHARING_SMBCONF", &smb);
        env::set_var("NFUA_SHARING_INCLUDE", &inc);
        env::set_var("NFUA_SHARING_NET", &net_script);
        env::set_var("XDG_DATA_HOME", dir.join("data"));

        let conf = Conf::load(None);
        assert!(conf.included);
        assert!(conf.password_protected());
        assert_eq!(shares::usershare_dir_state(&conf), "ok");

        // Add share with guest_ok=true MUST be refused when password_protected is on
        let acl = vec![(shares::sid_of_me(), 'F'), (shares::EVERYONE.to_string(), 'R')];
        assert!(shares::add_share("Docs", &docs, &acl, "hi", true, false, &conf, false).is_err());

        // Add valid share
        shares::add_share("Docs", &docs, &acl, "hi", false, false, &conf, false).unwrap();
        let list = shares::shares_for(&docs, &conf);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Docs");
        assert_eq!(list[0].comment, "hi");

        // Verify state_json contains the share
        let st = shares::state_json(false);
        assert_eq!(st["shares"].as_array().unwrap().len(), 1);
        assert_eq!(st["password_protected"], json!(true));

        // Stop sharing removes it cleanly
        let stopped = shares::stop_sharing(&docs, &conf).unwrap();
        assert_eq!(stopped, vec!["Docs".to_string()]);
        assert!(shares::shares_for(&docs, &conf).is_empty());

        // Restore env
        for (k, old) in [
            ("HOME", old_home),
            ("NFUA_SHARING_SMBCONF", old_smb),
            ("NFUA_SHARING_INCLUDE", old_inc),
            ("NFUA_SHARING_NET", old_net),
            ("XDG_DATA_HOME", old_data),
        ] {
            if let Some(v) = old {
                env::set_var(k, v);
            } else {
                env::remove_var(k);
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_cli_list_and_check_exit_codes() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = make_temp_dir("clicheck");
        let fake_home = dir.join("home");
        let ok_dir = fake_home.join("Public");
        fs::create_dir_all(&ok_dir).unwrap();
        let old_home = env::var_os("HOME");
        env::set_var("HOME", &fake_home);

        assert_eq!(dispatch(&["--help".into()]), 0);
        assert_eq!(dispatch(&["--version".into()]), 0);
        assert_eq!(dispatch(&["--list".into(), "--bad".into()]), 2);
        assert_eq!(dispatch(&["--check".into()]), 2);
        assert_eq!(dispatch(&["--check".into(), "/".into(), "--json".into()]), 1);
        assert_eq!(
            dispatch(&["--check".into(), ok_dir.to_string_lossy().into_owned(), "--json".into()]),
            0
        );
        assert_eq!(dispatch(&["--unknown-flag".into()]), 2);

        if let Some(h) = old_home {
            env::set_var("HOME", h);
        } else {
            env::remove_var("HOME");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_share_access_badge_labels() {
        let ro = shares::Share {
            name: "Media".into(),
            path: "/tmp/media".into(),
            comment: String::new(),
            acl: vec![(shares::EVERYONE.into(), 'R')],
            guest_ok: false,
            file: PathBuf::new(),
        };
        assert_eq!(cpl::share_access_badge(&ro), ("Read-only", false));

        let rw = shares::Share {
            name: "Drop".into(),
            path: "/tmp/drop".into(),
            comment: String::new(),
            acl: vec![(shares::EVERYONE.into(), 'F')],
            guest_ok: false,
            file: PathBuf::new(),
        };
        assert_eq!(cpl::share_access_badge(&rw), ("Read & Write", true));
    }

    #[test]
    fn test_cpl_hero_folder_cards_and_corner_styles() {
        use crate::cpl::{render_cpl_frame, CplState, SwitchState};
        use crate::shares::{Share, UnitInfo, UnitStates};
        use crate::theme_pal::{px, CornerStyle, Palette};
        use nfua_common_rs::icon_loader::IconLoader;
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons_ld = IconLoader::new();

        for (light, smbd_active, corners) in [
            (false, true, CornerStyle::Rounded),
            (false, false, CornerStyle::Sharp),
            (true, true, CornerStyle::Rounded),
            (true, false, CornerStyle::Sharp),
        ] {
            let pal = Palette::for_mode_with_corners(light, "#3898ff", corners);
            let scale = 2.0f32;
            let w = px(820, scale);
            let h = px(720, scale);
            let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
            let st = CplState {
                host: "NFUA-NODE".into(),
                addrs: vec!["192.168.1.50".into()],
                units: UnitStates {
                    smbd: UnitInfo {
                        installed: true,
                        active: smbd_active,
                        enabled: smbd_active,
                        ..UnitInfo::default()
                    },
                    wsdd: UnitInfo {
                        installed: true,
                        active: smbd_active,
                        enabled: smbd_active,
                        ..UnitInfo::default()
                    },
                    nmbd: UnitInfo::default(),
                },
                initial: Some(SwitchState {
                    discovery: smbd_active,
                    filesharing: smbd_active,
                    public: false,
                    protected: true,
                }),
                wanted: Some(SwitchState {
                    discovery: smbd_active,
                    filesharing: smbd_active,
                    public: false,
                    protected: true,
                }),
                shares: vec![
                    Share {
                        name: "Docs".into(),
                        path: "/srv/docs".into(),
                        comment: String::new(),
                        acl: vec![(shares::EVERYONE.into(), 'R')],
                        guest_ok: false,
                        file: PathBuf::new(),
                    },
                    Share {
                        name: "Exchange".into(),
                        path: "/srv/exchange".into(),
                        comment: String::new(),
                        acl: vec![(shares::EVERYONE.into(), 'F')],
                        guest_ok: false,
                        file: PathBuf::new(),
                    },
                ],
                ..Default::default()
            };

            let mut scroll_y = 0;
            let hit = render_cpl_frame(
                &mut surf,
                &mut text,
                &mut icons_ld,
                &st,
                w,
                h,
                &mut scroll_y,
                -1,
                -1,
                scale,
                &pal,
            );
            assert!(hit.add_share_btn.w > 0 && hit.add_share_btn.h > 0);
            assert_eq!(hit.share_rows.len(), 2);
            for row in &hit.share_rows {
                assert!(row.copy_btn.w > 0);
                assert!(row.adv_btn.w > 0);
                assert!(row.stop_btn.w > 0);
                assert!(row.copy_btn.right() <= row.adv_btn.x);
                assert!(row.adv_btn.right() <= row.stop_btn.x);
            }

            // Hero card top-left corner pixel: Sharp draws border, Rounded leaves cp_page
            let hero_x = px(22, scale);
            let hero_y = px(68, scale) + px(16, scale);
            let idx = (hero_y as usize * w as usize + hero_x as usize) * 4;
            let px_col = (surf.pixels()[idx + 2], surf.pixels()[idx + 1], surf.pixels()[idx]);
            if corners == CornerStyle::Sharp {
                assert_ne!(px_col, pal.cp_page, "sharp hero card corner must be drawn");
            } else {
                assert_eq!(px_col, pal.cp_page, "rounded hero card outer corner must remain canvas");
            }
        }
    }

    struct LocaleReset(&'static str);
    impl Drop for LocaleReset {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(self.0);
        }
    }

    #[test]
    fn test_i18n_ukrainian_cpl_render_and_widths() {
        let _g = ENV_LOCK.lock().unwrap();
        let prev = i18n::current_locale();
        let _guard = LocaleReset(prev);
        i18n::set_active_locale("uk").unwrap();

        assert!(dialogs::tr_text("Account Unknown (S-1-22-1-9999)").contains("Невідомий"));
        assert!(dialogs::tr_text("Only a folder on this PC can be shared.").contains("Спільний доступ"));
        assert!(dialogs::tr_trouble_text("TEST-PC").contains("TEST-PC"));

        use crate::cpl::{render_cpl_frame, CplState, SwitchState};
        use crate::shares::{Share, UnitInfo, UnitStates};
        use crate::theme_pal::{px, Palette};
        use nfua_common_rs::icon_loader::IconLoader;
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons_ld = IconLoader::new();
        let pal = Palette::for_mode(false, "#3898ff");
        let scale = 2.0f32;
        let w = px(820, scale);
        let h = px(720, scale);
        let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
        let st = CplState {
            host: "NFUA-NODE".into(),
            addrs: vec!["192.168.1.50".into()],
            units: UnitStates {
                smbd: UnitInfo {
                    installed: true,
                    active: true,
                    enabled: true,
                    ..UnitInfo::default()
                },
                wsdd: UnitInfo {
                    installed: true,
                    active: false,
                    enabled: false,
                    ..UnitInfo::default()
                },
                nmbd: UnitInfo::default(),
            },
            initial: Some(SwitchState {
                discovery: false,
                filesharing: true,
                public: false,
                protected: true,
            }),
            wanted: Some(SwitchState {
                discovery: false,
                filesharing: true,
                public: false,
                protected: false,
            }),
            shares: vec![Share {
                name: "Docs".into(),
                path: "/srv/docs".into(),
                comment: String::new(),
                acl: vec![(shares::EVERYONE.into(), 'R')],
                guest_ok: true,
                file: PathBuf::new(),
            }],
            ..Default::default()
        };
        let mut scroll_y = 0;
        let hit = render_cpl_frame(
            &mut surf,
            &mut text,
            &mut icons_ld,
            &st,
            w,
            h,
            &mut scroll_y,
            -1,
            -1,
            scale,
            &pal,
        );
        assert!(hit.add_share_btn.w > 0 && hit.add_share_btn.right() <= w);
        assert!(hit.save_btn.right() <= hit.cancel_btn.x);
        assert_eq!(hit.share_rows.len(), 1);
        let row = &hit.share_rows[0];
        assert!(row.copy_btn.right() <= row.adv_btn.x);
        assert!(row.adv_btn.right() <= row.stop_btn.x);
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_cpl_state() {
        use nfua_common_rs::icon_loader::IconLoader;
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let pal = theme_pal::Palette::for_mode(true, "#0067c0");
        let st = cpl::CplState {
            wanted: Some(SwitchState {
                discovery: true,
                filesharing: true,
                protected: true,
                public: false,
            }),
            ..Default::default()
        };
        let mut scroll_y = 0i32;
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons.clear();
            let w = (820.0 * ch.new).round() as i32;
            let h = (660.0 * ch.new).round() as i32;
            let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
            let hit = cpl::render_cpl_frame(
                &mut surf,
                &mut text,
                &mut icons,
                &st,
                w,
                h,
                &mut scroll_y,
                -1,
                -1,
                ch.new,
                &pal,
            );
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert!(hit.add_share_btn.w > 0);
            let w_st = st.wanted.as_ref().unwrap();
            assert!(w_st.discovery && w_st.filesharing);
        }
        let csrc = include_str!("cpl.rs");
        assert!(csrc.contains("WindowScale::attach(conn, win.root, win.window, scale)"));
        assert!(csrc.contains("win_scale.on_event(conn, &ev)"));
    }
}
