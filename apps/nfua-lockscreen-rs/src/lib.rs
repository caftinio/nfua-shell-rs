//! `nfua-lockscreen-rs`: Native Rust Lock Screen UI, Fail-Closed Auth Relay & Locker Daemon.
//!
//! 1:1 drop-in contract & pixel parity with `nfua-lockscreen`:
//! - Curtain clock/date/wallpaper UI + acrylic blurred sign-in screen + strict 90° sharp
//!   3×3 NFUA emblem (`dialogs::draw_nfua_logo_3x3`) + Accessibility & Power menus.
//! - Fail-closed `xsecurelock` / `authproto_pam` integration (`--auth`, `--saver`, `--run-locker`).
//! - Resident fail-closed logind watcher daemon (`--daemon`, `PrepareForSleep` delay inhibitor,
//!   `Session.Lock`/`Session.Unlock` strictly filtered to own session, idle lock, `was-locked`).
//! - Interactive zero-grab preview window (`--preview`, `xcursor::CursorManager`, F1 About dialog).
//! - All 14 settings keys (`--status`, `--get`, `--set`, `--keys [--json]`, `--quit`, `--version`).

mod auth;
mod daemon;
mod dm_switch;
mod graphics;
mod idle_inhibit;
mod layout_switch;
mod locker;
mod settings;
mod strings;
mod ui_app;
mod view;
mod x11_util;

use nfua_common_rs::cli;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::paths;
use settings::{APP, VERSION};
use std::env;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HELP: &str = "\
nfua-lockscreen: lock screen UI, fail-closed auth relay, locker runner, and resident daemon.

  nfua-lockscreen --lock            lock now (the daemon does it; without a daemon this process does)
  nfua-lockscreen --switch-user     lock now, wait for verified lock, then switch to greeter
  nfua-lockscreen --preview         the lock screen in an ordinary window: no grab, no PAM
  nfua-lockscreen --status          JSON: settings in force, the core, last lock / unlock, errors
  nfua-lockscreen --get KEY | --set KEY VALUE | --set K1=V1 K2=V2
  nfua-lockscreen --keys [--json]   list all 14 settings keys and defaults
  nfua-lockscreen --daemon          resident: logind Lock, idle lock, lock before sleep inhibitor
  nfua-lockscreen --run-locker      fail-closed xsecurelock runner
  nfua-lockscreen --saver           xsecurelock saver module (reads XSCREENSAVER_WINDOW)
  nfua-lockscreen --auth            fail-closed xsecurelock auth module (relays to authproto_pam)
  nfua-lockscreen --demo STATE [--time \"YYYY-MM-DD HH:MM\"] [--user NAME] [--shot PNG] [--hard-pixel]
  nfua-lockscreen --quit            stop the running daemon
  nfua-lockscreen --restart         restart the running daemon via systemd-run
  nfua-lockscreen --version         print version
On the live USB session (`boot=casper`) --lock and --daemon do nothing (exit 0).
Exit codes: 0 done, 1 refused / failed, 2 wrong usage.";

fn print_help() {
    println!("{HELP}");
    println!("\nSettings:");
    let table = settings::key_table();
    for name in table.setting_names() {
        if let Some(spec) = table.get(name) {
            let def = serde_json::to_string(&spec.default_value()).unwrap_or_else(|_| "null".into());
            println!(
                "  {:<20} {:<28} default {:<10} {}",
                name,
                spec.takes(),
                def,
                spec.help_text()
            );
        }
    }
}

fn cmd_restart() -> i32 {
    if cfg!(test) || paths::in_automation() || paths::in_test() {
        eprintln!("{APP}: --restart refused inside an automation or test session");
        return cli::REFUSED;
    }
    if settings::is_live_session() {
        eprintln!("{APP}: the live session is never locked (--restart does nothing here)");
        return cli::OK;
    }
    let sock_path = settings::daemon_socket_path();
    let _ = ipc::ask(&sock_path, "QUIT", Duration::from_secs(3));
    let stop_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < stop_deadline {
        if ipc::ask(&sock_path, ipc::PING, Duration::from_millis(200)) == AskResult::NoServer {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let argv = paths::self_exec_argv(APP);
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--collect",
        &format!("--unit={APP}"),
        "--property=Restart=on-failure",
        "--description=NFUA Lock Screen Daemon",
        "--",
    ]);
    cmd.args(&argv);
    cmd.arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let status = cmd.output();

    match status {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            eprintln!(
                "{APP}: restart failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return cli::REFUSED;
        }
        Err(e) => {
            eprintln!("{APP}: restart failed: systemd-run: {e}");
            return cli::REFUSED;
        }
    }

    let start_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < start_deadline {
        if ipc::ask(&sock_path, ipc::PING, Duration::from_millis(250))
            == AskResult::Reply("PONG".into())
        {
            println!("{APP}: restarted: systemd user unit {APP}");
            return cli::OK;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("{APP}: restart failed: daemon did not answer PING");
    cli::REFUSED
}

fn lock_now() -> i32 {
    if settings::is_live_session() {
        eprintln!("{APP}: the live session is never locked (--lock does nothing here)");
        return 0;
    }
    if let Some(pid) = daemon::daemon_pid() {
        unsafe {
            if libc::kill(pid as libc::pid_t, libc::SIGUSR1) == 0 {
                return 0;
            }
        }
    }
    let test_mode = settings::lock_env_var("TEST_LOCK").as_deref() == Some("1");
    locker::run_locker(test_mode, 10.0)
}

/// Fail-closed switch-user flow: trigger lock, poll until a verified `locked-<pid>` marker
/// exists in `marker_dir` (refusing `locking-<pid>` or timeout), and only then invoke `switch_fn`.
pub(crate) fn switch_user_with<F, G>(
    marker_dir: &std::path::Path,
    uid: u32,
    timeout: Duration,
    trigger_lock: F,
    switch_fn: G,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
    G: FnOnce() -> Result<(), String>,
{
    if !nfua_common_rs::lockwatch::dir_has_verified_locked_marker(marker_dir, uid) {
        trigger_lock()?;
        let deadline = Instant::now() + timeout;
        while !nfua_common_rs::lockwatch::dir_has_verified_locked_marker(marker_dir, uid) {
            if Instant::now() >= deadline {
                return Err(
                    "timed out waiting for verified lock marker; refusing unlocked VT switch".into(),
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    switch_fn()
}

fn switch_user() -> i32 {
    if settings::is_live_session() {
        eprintln!("{APP}: --switch-user refused on live session (cannot verify lock)");
        return 1;
    }
    // Without a display manager that serves switch-to-greeter there is nothing to switch to:
    // refuse before locking anything.
    // The same executable the lock UI would run, resolved the same way for probe and switch.
    let dm_tool = ui_app::dm_tool_path();
    if !dm_switch::switch_to_greeter_available(&dm_tool) {
        eprintln!(
            "{APP}: --switch-user: no display manager owns {} (switching is unavailable)",
            dm_switch::DM_BUS_NAME
        );
        return 1;
    }
    let rdir = settings::runtime_dir();
    let uid = paths::effective_uid();
    let res = switch_user_with(
        &rdir,
        uid,
        Duration::from_secs(5),
        || {
            if let Some(pid) = daemon::daemon_pid() {
                if unsafe { libc::kill(pid as libc::pid_t, libc::SIGUSR1) } == 0 {
                    return Ok(());
                }
            }
            let sock = settings::daemon_socket_path();
            if let AskResult::Reply(r) = ipc::ask(&sock, "LOCK", Duration::from_millis(500)) {
                if r.starts_with("OK") {
                    return Ok(());
                }
            }
            let mut cmd = paths::self_command(APP);
            cmd.arg("--run-locker")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            paths::spawn_reaped(&mut cmd)
                .map(|_| ())
                .map_err(|e| format!("failed to spawn locker: {e}"))
        },
        || match dm_switch::run_switch_to_greeter(&dm_tool, dm_switch::SWITCH_TIMEOUT) {
            dm_switch::SwitchResult::Switched => Ok(()),
            dm_switch::SwitchResult::Failed(why) => Err(why),
        },
    );
    match res {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("{APP}: --switch-user: {msg}");
            1
        }
    }
}

fn parse_demo_args(args: &[String]) -> Result<ui_app::DemoOpts, String> {
    let mut state = String::new();
    let mut time_str = "2026-11-16 10:24".to_string();
    let mut user_override = None;
    let mut shot_path = None;
    let mut hard_pixel = false;
    let mut scale_override = None;
    let mut size_override = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--demo" => {
                i += 1;
                if i >= args.len() {
                    return Err("--demo requires a state name".into());
                }
                state = args[i].clone();
            }
            "--time" => {
                i += 1;
                if i >= args.len() {
                    return Err("--time requires \"YYYY-MM-DD HH:MM\"".into());
                }
                time_str = args[i].clone();
            }
            "--user" => {
                i += 1;
                if i >= args.len() {
                    return Err("--user requires a display name".into());
                }
                user_override = Some(args[i].clone());
            }
            "--shot" => {
                i += 1;
                if i >= args.len() {
                    return Err("--shot requires an output PNG path".into());
                }
                shot_path = Some(PathBuf::from(&args[i]));
            }
            "--hard-pixel" => {
                hard_pixel = true;
            }
            "--scale" => {
                i += 1;
                if i >= args.len() {
                    return Err("--scale requires a number".into());
                }
                scale_override = args[i].parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.5 && *v <= 4.0);
            }
            "--size" => {
                i += 1;
                if i >= args.len() {
                    return Err("--size requires WxH".into());
                }
                if let Some((ws, hs)) = args[i].split_once('x') {
                    if let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                        size_override = Some((w.max(320), h.max(200)));
                    }
                }
            }
            other => return Err(format!("unknown --demo argument {other:?}")),
        }
        i += 1;
    }
    if state.is_empty() {
        return Err("--demo requires a state name".into());
    }
    Ok(ui_app::DemoOpts {
        state,
        time_str,
        user_override,
        shot_path,
        hard_pixel,
        scale_override,
        size_override,
    })
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        print_help();
        std::process::exit(2);
    }
    let first = args[0].as_str();
    if first == "-h" || first == "--help" {
        print_help();
        std::process::exit(0);
    }
    if first == "--version" || first == "-V" {
        println!("{VERSION}");
        std::process::exit(0);
    }

    let table = settings::key_table();
    let cfg_path = settings::config_path();
    let sock_path = settings::daemon_socket_path();

    if cli::HOOKS.contains(&first) {
        let mut out = io::stdout();
        let mut err = io::stderr();
        let rc = cli::run_hooks(
            &args,
            APP,
            &table,
            Some(&sock_path),
            &cfg_path,
            true,
            daemon::status_extra_map,
            daemon::daemon_pid,
            &mut out,
            &mut err,
        )
        .unwrap_or(2);
        std::process::exit(rc);
    }

    let rc = match first {
        "--demo" => match parse_demo_args(&args) {
            Ok(opts) => ui_app::run_demo(opts),
            Err(e) => {
                eprintln!("{APP}: {e}");
                2
            }
        },
        "--touch-ready" => {
            if args.len() != 2 {
                eprintln!("{APP}: --touch-ready requires a single file path");
                2
            } else {
                match locker::touch_ready_file(std::path::Path::new(&args[1])) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("{APP}: --touch-ready failed: {e}");
                        1
                    }
                }
            }
        }
        _ if args.len() != 1 => {
            eprintln!("{APP}: {first} takes no arguments");
            2
        }
        "--lock" => lock_now(),
        "--switch-user" => switch_user(),
        "--run-locker" => {
            let test_mode = settings::lock_env_var("TEST_LOCK").as_deref() == Some("1");
            locker::run_locker(test_mode, 10.0)
        }
        "--auth" => auth::run_auth_module(),
        "--saver" => ui_app::run_saver(),
        "--preview" => ui_app::run_preview(),
        "--daemon" => daemon::run_daemon(),
        "--quit" => {
            let _ = ipc::ask(&sock_path, "QUIT", Duration::from_secs(2));
            0
        }
        "--restart" => cmd_restart(),
        other => {
            eprintln!("{APP}: unknown option {other} (see --help)");
            2
        }
    };
    std::process::exit(rc);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{read_authproto_packet, write_authproto_packet, LockedPasswordBuf};
    use crate::view::{FixedClock, LockView};
    use nfua_common_rs::dialogs::{NFUA_LOGO_BLUE, NFUA_LOGO_YELLOW};
    use nfua_common_rs::shm_surface::{self, ShmSurface};
    use nfua_common_rs::text::TextEngine;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Cursor;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, EventMask};
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

    struct XvfbGuard {
        child: Child,
        disp: String,
    }

    impl XvfbGuard {
        fn spawn(size: &str) -> Option<Self> {
            // Strictly use our assigned display slice :560..:564 ONLY!
            for d in 560..=564 {
                if Path::new(&format!("/tmp/.X{d}-lock")).exists()
                    || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
                {
                    continue;
                }
                let disp = format!(":{d}");
                let Ok(mut child) = Command::new("prlimit")
                    .args([
                        "--core=1:1",
                        "Xvfb",
                        &disp,
                        "-screen",
                        "0",
                        size,
                        "-ac",
                        "-noreset",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                else {
                    continue;
                };
                let dl = Instant::now() + Duration::from_secs(3);
                while Instant::now() < dl {
                    if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                        return Some(Self { child, disp });
                    }
                    if child.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
            }
            None
        }
    }

    impl Drop for XvfbGuard {
        fn drop(&mut self) {
            let pid = self.child.id();
            if let Ok(cmd) = fs::read(format!("/proc/{pid}/cmdline")) {
                let s = String::from_utf8_lossy(&cmd);
                if s.contains(&self.disp) {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGTERM);
                    }
                }
            }
            let _ = self.child.wait();
        }
    }

    #[test]
    fn test_settings_key_table_has_all_14_keys() {
        let t = settings::key_table();
        let names = t.setting_names();
        assert_eq!(names.len(), 14);
        for k in [
            "background",
            "picture",
            "slideshow_folder",
            "slideshow_minutes",
            "signin_picture",
            "clock_24h",
            "show_date",
            "user_picture",
            "smooth_text",
            "show_network",
            "show_power",
            "show_switch_user",
            "idle_minutes",
            "signin_idle_seconds",
        ] {
            assert!(t.get(k).is_some(), "missing setting key {k}");
        }
        assert!(t.parse("background", &serde_json::json!("slideshow")).is_ok());
        assert!(t.parse("background", &serde_json::json!("invalid")).is_err());
        assert!(t.parse("signin_idle_seconds", &serde_json::json!(60)).is_ok());
        assert!(t.parse("signin_idle_seconds", &serde_json::json!(5)).is_err());
    }

    #[test]
    fn test_wakeup_password_fail_closed() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-wp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(settings::wakeup_password_from_path(&dir.join("missing.json")));
        let corrupt = dir.join("corrupt.json");
        fs::write(&corrupt, "{broken").unwrap();
        assert!(settings::wakeup_password_from_path(&corrupt));

        let empty = dir.join("empty.json");
        fs::write(&empty, "{}").unwrap();
        assert!(settings::wakeup_password_from_path(&empty));

        let off = dir.join("off.json");
        fs::write(&off, r#"{"wakeup_password": false}"#).unwrap();
        assert!(!settings::wakeup_password_from_path(&off));

        let off_str = dir.join("off_str.json");
        fs::write(&off_str, r#"{"wakeup_password": "off"}"#).unwrap();
        assert!(!settings::wakeup_password_from_path(&off_str));

        let on = dir.join("on.json");
        fs::write(&on, r#"{"wakeup_password": true}"#).unwrap();
        assert!(settings::wakeup_password_from_path(&on));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_layout_labels_and_evdev_fallback() {
        assert_eq!(settings::layout_label("us", None), "ENG");
        assert_eq!(settings::layout_label("gb", None), "ENG");
        assert_eq!(settings::layout_label("ua", None), "УКР");
        assert_eq!(settings::layout_label("ru", None), "RUS");
        assert_eq!(settings::layout_label("de", None), "DEU");
        assert_eq!(settings::layout_label("fr", None), "FRA");
        assert_eq!(settings::layout_label("pl", None), "POL");
        assert_eq!(settings::layout_label("jp", None), "JP");
    }

    #[test]
    fn test_locked_password_buf_utf8_and_wipe() {
        let mut pw = LockedPasswordBuf::new().expect("mlock buf");
        for &b in "aБ!".as_bytes() {
            assert!(pw.push_byte(b));
        }
        assert_eq!(pw.len(), 4);
        assert_eq!(pw.char_count(), 3);
        pw.backspace();
        assert_eq!(pw.char_count(), 2);
        pw.backspace();
        assert_eq!(pw.char_count(), 1);
        assert_eq!(pw.as_bytes(), b"a");
        pw.wipe();
        assert!(pw.is_empty());
        assert_eq!(pw.char_count(), 0);
    }

    #[test]
    fn test_authproto_packet_framing_and_sanitization() {
        let mut wire = Vec::new();
        write_authproto_packet(&mut wire, b'P', b"Password:").unwrap();
        write_authproto_packet(&mut wire, b'i', b"Line1\nLine2\x07").unwrap();
        write_authproto_packet(&mut wire, b'p', b"secret").unwrap();

        let mut cur = Cursor::new(wire);
        let p1 = read_authproto_packet(&mut cur, 128).unwrap().unwrap();
        assert_eq!(p1, (b'P', "Password:".to_string()));
        let p2 = read_authproto_packet(&mut cur, 128).unwrap().unwrap();
        assert_eq!(p2, (b'i', "Line1 Line2 ".to_string()));
        let p3 = read_authproto_packet(&mut cur, 128).unwrap().unwrap();
        assert_eq!(p3, (b'p', "secret".to_string()));
        assert_eq!(read_authproto_packet(&mut cur, 128).unwrap(), None);
    }

    #[test]
    fn test_lock_env_scrubbing_and_display0_refusal() {
        let mut base = BTreeMap::new();
        base.insert("DISPLAY".into(), ":0".into());
        base.insert("XSECURELOCK_AUTH".into(), "/tmp/evil".into());
        base.insert("NFUA_LOCK_UI_SOCK".into(), "/tmp/evil.sock".into());
        base.insert("LD_PRELOAD".into(), "/tmp/evil.so".into());
        base.insert("PAM_WRAPPER".into(), "1".into());
        base.insert("PATH".into(), "/usr/bin".into());

        // Test mode MUST refuse DISPLAY=:0!
        let err = locker::build_lock_env(
            &base,
            Path::new("/tmp/auth_nfua"),
            Path::new("/tmp/saver_nfua"),
            true,
        );
        assert!(err.is_err());

        // Non-test mode MUST scrub hostile variables
        let clean = locker::build_lock_env(
            &base,
            Path::new("/tmp/auth_nfua"),
            Path::new("/tmp/saver_nfua"),
            false,
        )
        .unwrap();
        assert_eq!(clean.get("XSECURELOCK_AUTH").map(String::as_str), Some("/tmp/auth_nfua"));
        assert!(!clean.contains_key("LD_PRELOAD"));
        assert!(!clean.contains_key("PAM_WRAPPER"));
        assert_eq!(clean.get("XSECURELOCK_DISCARD_FIRST_KEYPRESS").map(String::as_str), Some("0"));

        // Test mode on hidden display :560 preserves TEST_KEEP
        base.insert("DISPLAY".into(), ":560".into());
        let test_env = locker::build_lock_env(
            &base,
            Path::new("/tmp/auth_nfua"),
            Path::new("/tmp/saver_nfua"),
            true,
        )
        .unwrap();
        assert_eq!(test_env.get("PAM_WRAPPER").map(String::as_str), Some("1"));
        assert_eq!(test_env.get("LD_PRELOAD").map(String::as_str), Some("/tmp/evil.so"));
    }

    #[test]
    fn test_session_signal_filtering_and_object_path() {
        assert_eq!(
            x11_util::logind_session_object_path("2"),
            "/org/freedesktop/login1/session/_32"
        );
        assert_eq!(
            x11_util::logind_session_object_path("c1"),
            "/org/freedesktop/login1/session/c1"
        );
        assert!(!daemon::is_our_session_signal(
            None,
            "/org/freedesktop/login1/session/_32"
        ));
        assert!(!daemon::is_our_session_signal(
            Some("/org/freedesktop/login1/session/_31"),
            "/org/freedesktop/login1/session/_32"
        ));
        assert!(daemon::is_our_session_signal(
            Some("/org/freedesktop/login1/session/_32"),
            "/org/freedesktop/login1/session/_32"
        ));
    }

    #[test]
    fn test_fixed_clock_24h_12h_and_date() {
        struct Restore(String);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(&self.0);
            }
        }
        static LS_LOCALE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _lk = LS_LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = i18n::active_locale();
        let _restore = Restore(prev);

        let _ = i18n::set_active_locale("en");
        let fc = FixedClock::parse("2026-11-16 10:24").expect("parse");
        assert_eq!(fc.format_time(true), ("10:24".to_string(), None));
        assert_eq!(fc.format_time(false), ("10:24".to_string(), Some("AM")));
        assert_eq!(fc.format_date(), "Monday, November 16");

        let pm = FixedClock::parse("2026-11-16 15:05").expect("parse");
        assert_eq!(pm.format_time(true), ("15:05".to_string(), None));
        assert_eq!(pm.format_time(false), ("3:05".to_string(), Some("PM")));

        let _ = i18n::set_active_locale("uk");
        assert_eq!(
            fc.format_date(),
            format!("{}, {} 16", i18n::tr("Monday"), i18n::tr("November"))
        );
        assert_ne!(fc.format_date(), "Monday, November 16");
        assert_ne!(i18n::tr("High Contrast"), "High Contrast");
        assert_ne!(i18n::tr(view::WRONG_TEXT), view::WRONG_TEXT);
    }

    #[test]
    fn test_graphics_default_picture_and_acrylic_blur() {
        let pic = graphics::default_picture(320, 180);
        assert_eq!(pic.data.len(), 320 * 180 * 4);
        // Bright point around (0.58 * 320, 0.42 * 180) = (185, 75) must be brighter than corner (0, 0)
        let c0 = 0usize;
        let cp = (75 * 320 + 185) * 4;
        let lum0 = pic.data[c0] as u32 + pic.data[c0 + 1] as u32 + pic.data[c0 + 2] as u32;
        let lump = pic.data[cp] as u32 + pic.data[cp + 1] as u32 + pic.data[cp + 2] as u32;
        assert!(lump > lum0 + 150, "bright glow point should stand out over deep blue corner");

        let blur = graphics::acrylic_blur(&pic, 60.0);
        assert_eq!(blur.data.len(), pic.data.len());
        // Blurred + dimmed center must be dimmer than unblurred bright point
        let lumb = blur.data[cp] as u32 + blur.data[cp + 1] as u32 + blur.data[cp + 2] as u32;
        assert!(lumb < lump, "acrylic blur + dim scrim should soften bright point");
    }

    #[test]
    fn test_xvfb_render_curtain_signin_logo_and_raii_grab_probe() {
        let Some(xvfb) = XvfbGuard::spawn("1920x1080x24") else {
            return;
        };
        let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
        let depth = conn.setup().roots[screen_num].root_depth;
        let (win, gc) =
            shm_surface::create_popup_window(&conn, screen_num, 0, 0, 1920, 1080, EventMask::EXPOSURE)
                .unwrap();
        conn.map_window(win).unwrap();
        conn.sync().unwrap();

        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut surf = ShmSurface::new(&conn);
        surf.ensure_size(&conn, 1920, 1080);

        // 1. Render curtain state
        let mut cfg = settings::LockConfig::default();
        let mut view = LockView::new(cfg.clone(), true);
        view.fixed_clock = FixedClock::parse("2026-11-16 10:24");
        view.user_name = "NFUA User".to_string();
        view.render(&mut surf, &mut text, 1.0);
        surf.present(&conn, win, gc, depth).unwrap();

        // Verify strict 90-degree sharp NFUA 3x3 logo center square (#ffd60a) & outer square (#2b9df4)
        // Logo drawn at (48, 34, 28): gap=2, sq=8, total=28 -> center square [58..66, 44..52], top-left [48..56, 34..42]
        let px_at = |s: &ShmSurface, x: usize, y: usize| -> (u8, u8, u8) {
            let off = (y * s.width() as usize + x) * 4;
            let buf = s.pixels();
            (buf[off + 2], buf[off + 1], buf[off])
        };
        assert_eq!(px_at(&surf, 62, 48), NFUA_LOGO_YELLOW, "NFUA logo center square must be yellow");
        assert_eq!(px_at(&surf, 48, 34), NFUA_LOGO_BLUE, "NFUA logo corner pixel must be strict 90° sharp blue (rx=0)");

        // 2. Render sign-in state + verify hit boxes
        ui_app::apply_demo_preset(&mut view, &mut cfg, "signin");
        view.render(&mut surf, &mut text, 1.0);
        surf.present(&conn, win, gc, depth).unwrap();
        assert!(view.rects.contains_key("field"));
        assert!(view.rects.contains_key("arrow"));
        assert!(view.rects.contains_key("layout"));
        assert!(view.rects.contains_key("a11y"));
        assert!(view.rects.contains_key("power"));
        assert!(view.rects.contains_key("user:other"));

        // No display manager that can switch: the "Other user" tile (and its hit box) is gone,
        // while the current user's tile stays.
        view.dm_switch_available = false;
        view.render(&mut surf, &mut text, 1.0);
        assert!(!view.rects.contains_key("user:other"));
        assert!(view.rects.contains_key("user:me"));
        view.dm_switch_available = true;

        let arr = view.rects["arrow"];
        assert_eq!(view.hit(arr.cx(), arr.cy()).as_deref(), Some("arrow"));

        // 3. Render power & a11y menus + wrong state
        ui_app::apply_demo_preset(&mut view, &mut cfg, "power");
        view.render(&mut surf, &mut text, 1.0);
        assert!(view.rects.contains_key("menu:Shut down"));
        assert!(view.rects.contains_key("menu:Restart"));

        ui_app::apply_demo_preset(&mut view, &mut cfg, "a11y");
        view.render(&mut surf, &mut text, 1.0);
        assert!(view.rects.contains_key("a11y:contrast"));
        assert!(view.rects.contains_key("a11y:large_text"));
        assert!(view.rects.contains_key("a11y:osk"));

        ui_app::apply_demo_preset(&mut view, &mut cfg, "wrong");
        view.render(&mut surf, &mut text, 1.0);
        assert!(view.rects.contains_key("ok"));

        // 4. Verify RAII XGrabProbe reports ungrabbed cleanly and leaks zero grabs
        let probe = x11_util::XGrabProbe::open(Some(&xvfb.disp)).expect("probe");
        assert_eq!(probe.held(), (false, false));
        // Second call confirms first probe did not leak its own grab!
        assert_eq!(probe.held(), (false, false));

        surf.release(&conn);
    }

    #[test]
    fn test_all_19_demo_presets_and_state_transitions() {
        let mut cfg = settings::LockConfig::default();
        let mut view = LockView::new(cfg.clone(), true);
        view.fixed_clock = FixedClock::parse("2026-11-16 10:24");

        for &preset in ui_app::DEMO_STATES {
            let mut c = settings::LockConfig::default();
            let mut v = LockView::new(c.clone(), true);
            let _cursor = ui_app::apply_demo_preset(&mut v, &mut c, preset);
            match preset {
                "lock" | "lock-12h" | "secondary" => assert_eq!(v.state, view::LockState::Lock),
                "busy" => assert_eq!(v.state, view::LockState::Busy),
                "wrong" | "locked-out" => assert_eq!(v.state, view::LockState::Wrong),
                "welcome" => assert_eq!(v.state, view::LockState::Welcome),
                _ => assert_eq!(v.state, view::LockState::SignIn),
            }
        }

        // Verify Lock -> SignIn -> Lock transitions and slide targets
        view.enter_signin();
        assert_eq!(view.state, view::LockState::SignIn);
        assert!(view.is_animating());
        view.enter_lock();
        assert_eq!(view.state, view::LockState::Lock);
        assert_eq!(view.dots, 0);
        assert!(!view.power_menu);
        assert!(!view.a11y_menu);
        let _ = &mut cfg;
    }

    #[test]
    fn test_cli_hooks_status_get_set_keys_roundtrip() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-cli-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_p = dir.join("config.json");
        let sock_p = dir.join("none.sock");
        let table = settings::key_table();

        // --keys --json
        let mut out = Vec::new();
        let mut err = Vec::new();
        let rc = cli::run_hooks(
            &["--keys".into(), "--json".into()],
            APP,
            &table,
            Some(&sock_p),
            &cfg_p,
            true,
            daemon::status_extra_map,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        let keys_json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(keys_json.as_object().unwrap().len(), 14);

        // --set clock_24h=off idle_minutes=15
        out.clear();
        err.clear();
        let rc = cli::run_hooks(
            &["--set".into(), "clock_24h=off".into(), "idle_minutes=15".into()],
            APP,
            &table,
            Some(&sock_p),
            &cfg_p,
            true,
            daemon::status_extra_map,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0), "stderr: {}", String::from_utf8_lossy(&err));

        // --get clock_24h
        out.clear();
        let rc = cli::run_hooks(
            &["--get".into(), "clock_24h".into()],
            APP,
            &table,
            Some(&sock_p),
            &cfg_p,
            true,
            daemon::status_extra_map,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        assert_eq!(String::from_utf8_lossy(&out).trim(), "false");

        // --status JSON contract check
        out.clear();
        let rc = cli::run_hooks(
            &["--status".into()],
            APP,
            &table,
            Some(&sock_p),
            &cfg_p,
            true,
            daemon::status_extra_map,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        let st: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(st["version"], VERSION);
        assert!(st.get("core").is_some());
        assert!(st.get("locked").is_some());
        assert!(st.get("lock_before_sleep").is_some());
        assert_eq!(st["settings"]["clock_24h"], false);
        assert_eq!(st["settings"]["idle_minutes"], 15);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_was_locked_marker_atomic_lifecycle() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-wl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("was-locked");
        assert!(!p.exists());
        fs::write(&p, format!("{}\n", settings::now_text())).unwrap();
        assert!(p.exists());
        assert!(!daemon::lock_marker_is_up_in(&dir, None));
        let me = std::process::id();
        fs::write(dir.join(format!("locked-{me}")), "1").unwrap();
        assert!(daemon::lock_marker_is_up_in(&dir, Some(me)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_effective_idle_minutes_respects_explicit_and_power_never() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let lock_cfg = dir.join("lockscreen.json");
        let power_cfg = dir.join("power.json");

        // 1. Explicit lockscreen/config.json "idle_minutes": 15 ALWAYS wins over Power = Never
        fs::write(&lock_cfg, r#"{"idle_minutes": 15}"#).unwrap();
        fs::write(
            &power_cfg,
            r#"{"display_off": 0, "sleep_after": 0, "presentation_mode": true}"#,
        )
        .unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("performance"), false, false),
            15
        );

        // Explicit "idle_minutes": 0 ALWAYS wins even when Power has active timeouts
        fs::write(&lock_cfg, r#"{"idle_minutes": 0}"#).unwrap();
        fs::write(&power_cfg, r#"{"display_off": 10, "sleep_after": 30}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // 2. No explicit idle_minutes + power/config.json display=0 & sleep=0 (Never) -> 0
        fs::write(&lock_cfg, r#"{"clock_24h": true}"#).unwrap();
        fs::write(&power_cfg, r#"{"display_off": 0, "sleep_after": 0}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // String "never" values also suppress auto-lock
        fs::write(&power_cfg, r#"{"display_off": "never", "sleep_after": "never"}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // Per-plan timeouts under plan_timeouts.performance override stale top-level timeouts
        fs::write(
            &power_cfg,
            r#"{"display_off": 10, "sleep_after": 30, "plan_timeouts": {"performance": {"display_off": 0, "sleep_after": 0}}}"#,
        )
        .unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("performance"), false, false),
            0
        );

        // High Performance with empty power config defaults to (0, 0) on AC -> 0,
        // while on battery its defaults are (30, 60) -> 10
        fs::write(&power_cfg, r#"{}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("performance"), false, false),
            0
        );
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("performance"), true, false),
            10
        );

        // Battery-specific Never suppresses idle lock on battery
        fs::write(
            &power_cfg,
            r#"{"display_off_battery": 0, "sleep_after_battery": 0}"#,
        )
        .unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), true, false),
            0
        );

        // Explicit presentation_mode=true suppresses idle lock
        fs::write(
            &power_cfg,
            r#"{"display_off": 10, "sleep_after": 30, "presentation_mode": true}"#,
        )
        .unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // 3. No explicit idle_minutes + power/config.json with display=10 / sleep=30 -> default 10
        fs::write(&power_cfg, r#"{"display_off": 10, "sleep_after": 30}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            10
        );

        // Live session with no explicit idle_minutes -> 0
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, true),
            0
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_battery_detection_and_xset_idle_parser() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-psu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Empty sysfs (desktop) -> AC (false)
        assert!(!settings::is_on_battery_in(&dir));

        // Laptop plugged in (Mains online=1, Battery present) -> AC (false)
        fs::create_dir_all(dir.join("AC")).unwrap();
        fs::write(dir.join("AC/type"), "Mains\n").unwrap();
        fs::write(dir.join("AC/online"), "1\n").unwrap();
        fs::create_dir_all(dir.join("BAT0")).unwrap();
        fs::write(dir.join("BAT0/type"), "Battery\n").unwrap();
        fs::write(dir.join("BAT0/status"), "Full\n").unwrap();
        assert!(!settings::is_on_battery_in(&dir));

        // Laptop unplugged (Mains online=0, Battery discharging) -> Battery (true)
        fs::write(dir.join("AC/online"), "0\n").unwrap();
        fs::write(dir.join("BAT0/status"), "Discharging\n").unwrap();
        assert!(settings::is_on_battery_in(&dir));

        let _ = fs::remove_dir_all(&dir);

        // xset s off -dpms -> suppresses idle lock
        let xset_never = "\
Screen Saver:
  prefer blanking:  yes    allow exposures:  yes
  timeout:  0    cycle:  600
DPMS (Display Power Management Signaling):
  Standby: 600    Suspend: 600    Off: 600
  DPMS is Disabled
";
        assert!(settings::parse_xset_q_suppresses_idle(xset_never));

        // xset s off +dpms dpms 0 0 600 -> does NOT suppress idle lock
        let xset_active = "\
Screen Saver:
  prefer blanking:  yes    allow exposures:  yes
  timeout:  0    cycle:  600
DPMS (Display Power Management Signaling):
  Standby: 0    Suspend: 0    Off: 600
  DPMS is Enabled
  Monitor is On
";
        assert!(!settings::parse_xset_q_suppresses_idle(xset_active));

        // Non-zero screensaver timeout -> does NOT suppress idle lock
        let xset_ss = "\
Screen Saver:
  timeout:  600    cycle:  600
DPMS (Display Power Management Signaling):
  DPMS is Disabled
";
        assert!(!settings::parse_xset_q_suppresses_idle(xset_ss));
    }

    #[test]
    fn test_restart_refused_in_test_session_and_help_lists_restart() {
        assert!(HELP.contains("--restart"));
        // Inside cargo test / test harness or automation, cmd_restart must refuse without touching systemd.
        std::env::set_var("NFUA_COMMON_TEST", "1");
        let rc = cmd_restart();
        assert_eq!(rc, cli::REFUSED);
    }

    // --- Batch-2 manual QA regressions (2026-12-04) ---

    #[test]
    fn test_preview_counts_ukrainian_keysyms_as_typing() {
        use crate::ui_app::keysym_is_printable;
        // Latin + space
        assert!(keysym_is_printable(0x61));
        assert!(keysym_is_printable(0x20));
        // Cyrillic legacy keysyms: Cyrillic_ef, Cyrillic_ghe, Ukrainian_yi, Ukrainian_ie, Ukrainian_GHE_WITH_UPTURN
        for ks in [0x6c6u32, 0x6c7, 0x6a7, 0x6a4, 0x6bd] {
            assert!(keysym_is_printable(ks), "Cyrillic keysym {ks:#x} must type a dot");
        }
        // Unicode keysym (U+0457 ї) and Latin-1 (é)
        assert!(keysym_is_printable(0x0100_0457));
        assert!(keysym_is_printable(0xe9));
        // Non-printables: Return, Escape, Shift_L, Caps_Lock, ISO_Next_Group, F1, unicode C1 control
        for ks in [0xff0du32, 0xff1b, 0xffe1, 0xffe5, 0xfe08, 0xffbe, 0x0100_0085, 0] {
            assert!(!keysym_is_printable(ks), "keysym {ks:#x} must not type");
        }
    }

    #[test]
    fn test_preview_clear_chord_on_both_layouts() {
        use crate::ui_app::keysym_is_clear_chord;
        for ks in [0x61u32, 0x41, 0x75, 0x55, 0x6c6, 0x6e6, 0x6c7, 0x6e7] {
            assert!(keysym_is_clear_chord(ks));
        }
        assert!(!keysym_is_clear_chord(0x62));
        assert!(!keysym_is_clear_chord(0x6c1));
    }

    #[test]
    fn test_password_buf_never_keeps_half_a_utf8_char_at_limit() {
        let mut pw = LockedPasswordBuf::new().expect("mlock buf");
        for _ in 0..(auth::PWMAX - 1) {
            assert!(pw.push_byte(b'x'));
        }
        // "ї" = d1 97: 2 bytes, only 1 byte of room left -> both bytes rejected.
        assert!(!pw.push_byte(0xd1));
        assert!(!pw.push_byte(0x97));
        assert_eq!(pw.len(), auth::PWMAX - 1);
        assert!(std::str::from_utf8(pw.as_bytes()).is_ok());
        // A 1-byte char still fits in the last slot.
        assert!(pw.push_byte(b'y'));
        assert_eq!(pw.len(), auth::PWMAX);
        assert_eq!(pw.char_count(), auth::PWMAX);
        // After a backspace a 2-byte char still does not fit (1 slot), but ASCII does.
        pw.backspace();
        assert!(!pw.push_byte(0xd0));
        assert!(!pw.push_byte(0xb0));
        assert!(pw.push_byte(b'z'));
        assert!(std::str::from_utf8(pw.as_bytes()).is_ok());
        // Wipe resets the skip state: a full Cyrillic char is accepted again.
        pw.wipe();
        assert!(pw.push_byte(0xd1));
        assert!(pw.push_byte(0x97));
        assert_eq!(pw.char_count(), 1);
    }

    #[test]
    fn test_long_user_name_is_elided_to_fit() {
        let mut text = TextEngine::new(None).expect("TextEngine");
        let long = "Олександра Костянтинівна Шевченко-Григоренко-Довгоназвенко";
        let s = 2.0f32;
        let max_w = 212.0 * s; // the user tile's text room at 200%
        let fitted = crate::view::fit_label(&mut text, long, max_w, 15.0, s);
        assert!(fitted.ends_with('…'), "got {fitted:?}");
        assert!(fitted.starts_with("Олександра"));
        let w = text.measure_width(&fitted, 15.0, s, nfua_common_rs::text::FontRole::UiRegular);
        assert!(w as f32 <= max_w, "elided width {w} > {max_w}");
        // A short name is untouched.
        assert_eq!(crate::view::fit_label(&mut text, "Alex", max_w, 15.0, s), "Alex");
    }

    // ---- Wave 2 Diamond regression tests ----

    #[test]
    fn test_daemon_poll_timeout_sleeps_until_near_deadline() {
        use crate::daemon::daemon_poll_timeout_ms as t;
        let unit = 60_000u64;
        // Pinned 10 min, just active: sleep 5 min (cap), not 15 s.
        assert_eq!(t(10, true, Some(0), unit, 15_000, false), 300_000);
        // 8 min idle of 10: wake at 9 min (60 s fine window before the deadline).
        assert_eq!(t(10, true, Some(8 * 60_000), unit, 15_000, false), 60_000);
        // Inside the fine window / past the deadline / while locked: the 15 s base.
        assert_eq!(t(10, true, Some(9 * 60_000 + 30_000), unit, 15_000, false), 15_000);
        assert_eq!(t(10, true, Some(u64::MAX), unit, 15_000, false), 15_000);
        // Not pinned (Power Options may change over D-Bus): capped at 60 s.
        assert_eq!(t(10, false, Some(0), unit, 15_000, false), 60_000);
        // Idle lock off: pinned -> sleep until an event; unpinned -> 60 s.
        assert_eq!(t(0, true, Some(0), unit, 15_000, false), -1);
        assert_eq!(t(0, false, Some(0), unit, 15_000, false), 60_000);
        // No XScreenSaver: event-driven unless the sleep inhibitor needs a retry.
        assert_eq!(t(10, true, None, unit, 15_000, false), -1);
        assert_eq!(t(10, true, None, unit, 15_000, true), 15_000);
        assert_eq!(t(10, true, Some(0), unit, 15_000, true), 15_000);
        // Test mode (1 s units, 1 s base) keeps the fine cadence.
        assert_eq!(t(5, true, Some(0), 1_000, 1_000, false), 1_000);
        // Absurd values never overflow or go negative.
        assert_eq!(t(i64::MAX, true, Some(0), u64::MAX, 15_000, false), 300_000);
        assert_eq!(t(-5, true, Some(0), unit, 15_000, false), -1);
        assert_eq!(t(10, true, Some(0), unit, 0, true), 1);
    }

    #[test]
    fn test_preview_idle_has_zero_wakeups_and_x_hangup_detected() {
        use crate::ui_app::{preview_poll_timeout_ms, x_fd_hung_up};
        assert_eq!(preview_poll_timeout_ms(false, true), -1);
        assert_eq!(preview_poll_timeout_ms(false, false), 1000);
        assert_eq!(preview_poll_timeout_ms(true, true), 8);
        assert!(!x_fd_hung_up(0));
        assert!(!x_fd_hung_up(libc::POLLIN));
        assert!(x_fd_hung_up(libc::POLLHUP));
        assert!(x_fd_hung_up(libc::POLLERR | libc::POLLIN));
        assert!(x_fd_hung_up(libc::POLLNVAL));
    }

    #[test]
    fn test_graphics_helpers_never_panic_on_degenerate_input() {
        use crate::graphics::{acrylic_blur, box_blur_bgra, point_in_poly, BgraImage};
        let mut empty = BgraImage { w: 0, h: 0, data: Vec::new() };
        box_blur_bgra(&mut empty, 3);
        let mut zero_w = BgraImage { w: 0, h: 5, data: Vec::new() };
        box_blur_bgra(&mut zero_w, 3);
        // Header claims 4x4 but the buffer is short: untouched, no panic.
        let mut short = BgraImage { w: 4, h: 4, data: vec![7u8; 8] };
        box_blur_bgra(&mut short, 2);
        assert_eq!(short.data, vec![7u8; 8]);
        // 1x1 image with a radius far larger than the image.
        let mut one = BgraImage { w: 1, h: 1, data: vec![10, 20, 30, 255] };
        box_blur_bgra(&mut one, 50);
        assert_eq!(one.data, vec![10, 20, 30, 255]);
        let tiny = BgraImage { w: 1, h: 1, data: vec![0, 0, 0, 255] };
        let out = acrylic_blur(&tiny, 64.0);
        assert_eq!((out.w, out.h), (1, 1));
        assert!(!point_in_poly(0.0, 0.0, &[]));
        assert!(!point_in_poly(0.0, 0.0, &[(0.0, 0.0)]));
        assert!(!point_in_poly(0.0, 0.0, &[(0.0, 0.0), (1.0, 1.0)]));
        let sq = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
        assert!(point_in_poly(0.0, 0.0, &sq));
        assert!(!point_in_poly(2.0, 0.0, &sq));
    }

    #[test]
    fn test_chaos_configs_fall_back_to_safe_defaults() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-chaos-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let power = dir.join("power.json");
        let def = settings::LockConfig::default();
        // Binary garbage / invalid UTF-8, truncated JSON, wrong root type, a directory
        // in place of the file, a dangling symlink and a missing file.
        let garbage = dir.join("garbage.json");
        fs::write(&garbage, [0xff, 0xfe, 0x00, b'{', 0xc3]).unwrap();
        let trunc = dir.join("trunc.json");
        fs::write(&trunc, r#"{"idle_minutes": 5, "clock_24h": tr"#).unwrap();
        let arr = dir.join("array.json");
        fs::write(&arr, "[1, 2, 3]").unwrap();
        let as_dir = dir.join("dir.json");
        fs::create_dir_all(&as_dir).unwrap();
        let dangling = dir.join("dangling.json");
        let _ = std::os::unix::fs::symlink(dir.join("nowhere/x.json"), &dangling);
        let missing = dir.join("missing.json");
        for p in [&garbage, &trunc, &arr, &as_dir, &dangling, &missing] {
            let cfg = settings::load_config_from(p);
            assert_eq!(cfg.background, def.background, "{}", p.display());
            assert_eq!(
                settings::effective_idle_minutes_with(p, &power, None, false, false),
                10,
                "{}",
                p.display()
            );
        }
        // Wrong types / out-of-range values are clamped or replaced, never trusted.
        let bad = dir.join("bad.json");
        fs::write(&bad, r#"{"idle_minutes": "lots", "background": 42}"#).unwrap();
        assert_eq!(settings::load_config_from(&bad).background, def.background);
        let huge = dir.join("huge.json");
        fs::write(&huge, r#"{"idle_minutes": 99999999}"#).unwrap();
        let m = settings::effective_idle_minutes_with(&huge, &power, None, false, false);
        assert!((0..=720).contains(&m), "idle minutes {m} out of range");
        let neg = dir.join("neg.json");
        fs::write(&neg, r#"{"idle_minutes": -3}"#).unwrap();
        let m = settings::effective_idle_minutes_with(&neg, &power, None, false, false);
        assert!((0..=720).contains(&m), "idle minutes {m} out of range");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_layout_labels_have_no_russian_text() {
        // The indicator labels come from code, so a Russian-language label could ship
        // without anyone noticing: only Latin or Ukrainian letters are allowed.
        for code in ["us", "gb", "ua", "ru", "de", "fr", "pl", "by", "kz", "xx"] {
            let lbl = settings::layout_label(code, None);
            assert!(!lbl.is_empty());
            assert!(
                !lbl.chars().any(|c| matches!(c, 'Ы' | 'Э' | 'Ъ' | 'Ё' | 'ы' | 'э' | 'ъ' | 'ё')),
                "{code}: {lbl}"
            );
            if code != "ua" {
                assert!(lbl.is_ascii(), "{code}: {lbl} must be Latin");
            }
        }
    }

    #[test]
    fn test_lock_theme_sync_modern_classic_cozy_warm_and_fallback_backdrop() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-theme-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let theme_p = dir.join("theme.json");

        // 1. Cozy Warm light preset with modern_colors overrides & app_ui_styles.lockscreen
        fs::write(
            &theme_p,
            r##"{
                "shell": "light",
                "accent": "#c2410c",
                "ui_style": "classic",
                "app_ui_styles": {"lockscreen": "modern"},
                "active_preset": "warm-cream",
                "modern_colors": {
                    "canvas": "#fff9ef",
                    "card": "#ffffff",
                    "card2": "#fbf5ea",
                    "text": "#2c2218",
                    "muted": "#6e5c4a"
                }
            }"##,
        )
        .unwrap();
        let th = settings::LockTheme::from_theme_path(&theme_p, None, None, None);
        assert!(th.is_light);
        assert!(th.rounded, "app_ui_styles.lockscreen=modern should override global classic");
        assert_eq!(th.canvas, (0xff, 0xf9, 0xef));
        assert_eq!(th.card2, (0xfb, 0xf5, 0xea));
        assert_eq!(th.active_preset.as_deref(), Some("warm-cream"));

        // 2. Mismatched dark/light overrides should be rejected cleanly when polarity conflicts
        let forced_dark = settings::LockTheme::from_theme_path(
            &theme_p,
            Some(nfua_common_rs::theme::UiStyle::Classic),
            Some("#000000"),
            Some(nfua_common_rs::theme::ThemeMode::Dark),
        );
        assert!(!forced_dark.is_light);
        assert!(!forced_dark.rounded);
        assert_ne!(forced_dark.canvas, (0xff, 0xf9, 0xef));
        assert!(
            nfua_common_rs::theme::contrast_ratio_rgb(forced_dark.accent, forced_dark.card) >= 3.5,
            "extreme #000000 accent on dark lock card must be lifted for WCAG legibility"
        );

        // 3. Fallback static picture resolution inside isolated directory + solid light backdrop check
        let bg_dir = dir.join("backgrounds");
        fs::create_dir_all(&bg_dir).unwrap();
        assert_eq!(settings::resolve_fallback_picture_in(std::slice::from_ref(&bg_dir)), None);
        let fallback_img = bg_dir.join("nfua-crimson-chevron-4k.jpg");
        fs::write(&fallback_img, b"fake-jpeg-marker").unwrap();
        assert_eq!(
            settings::resolve_fallback_picture_in(std::slice::from_ref(&bg_dir)).as_ref(),
            Some(&fallback_img)
        );

        // 4. Light solid backdrop detection (Warm Cream vs Crimson/Blue)
        let warm_img = graphics::solid_bgra((0xff, 0xf9, 0xef), 32, 32);
        assert!(graphics::backdrop_is_light(&warm_img));
        let blue_img = graphics::default_picture(64, 36);
        assert!(!graphics::backdrop_is_light(&blue_img));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_switch_user_fails_closed_until_verified_locked_marker() {
        let dir = env::temp_dir().join(format!("nfua-ls-switch-user-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let uid = paths::effective_uid();
        let pid = std::process::id();

        // 1. Pre-lock locking-<pid> alone MUST NOT allow switching; times out & fails closed.
        fs::write(dir.join(format!("locking-{pid}")), "").unwrap();
        let mut switched = false;
        let err = switch_user_with(
            &dir,
            uid,
            Duration::from_millis(80),
            || Ok(()),
            || {
                switched = true;
                Ok(())
            },
        );
        assert!(err.is_err(), "must fail closed without verified locked-<pid>");
        assert!(!switched, "must NEVER run dm-tool when not verified locked");

        // 2. When trigger_lock produces verified locked-<pid>, switch_fn runs.
        let dir_clone = dir.clone();
        let ok = switch_user_with(
            &dir,
            uid,
            Duration::from_millis(500),
            move || {
                fs::write(dir_clone.join(format!("locked-{pid}")), "").map_err(|e| e.to_string())
            },
            || {
                switched = true;
                Ok(())
            },
        );
        assert!(ok.is_ok());
        assert!(switched);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_packaged_refuses_test_env_overrides() {
        assert!(!settings::lock_env_var_allowed("NO_LOGIND", true));
        assert!(!settings::lock_env_var_allowed("TEST_LOCK", true));
        assert!(!settings::lock_env_var_allowed("LOCKER_CMD", true));
        assert!(settings::lock_env_var_allowed("NO_LOGIND", false));
        assert!(settings::lock_env_var_allowed("TEST_LOCK", false));

        // Packaged build ignores NFUA_TEST_LIVE_SESSION=1 unless kernel cmdline has boot=casper.
        assert!(!settings::is_live_session_with(true, Some("1"), "BOOT_IMAGE=/vmlinuz quiet"));
        assert!(settings::is_live_session_with(true, Some("0"), "BOOT_IMAGE=/vmlinuz boot=casper"));
        assert!(settings::is_live_session_with(false, Some("1"), "BOOT_IMAGE=/vmlinuz quiet"));
    }
}
