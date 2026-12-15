//! System Properties (`nfua-sysprop-rs`) — 1:1 native Rust drop-in replacement for `nfua-sysprop`.

mod envd;
mod i18n;
mod idle;
mod keymap;
mod palette;
mod rules;
mod sysbus;
mod remote_ssh;
mod ssh_connect;
mod ssh_firewall;
mod ssh_install;
#[cfg(test)]
mod test_bus;
mod sysinfo;
mod ui_dialogs;
mod ui_main;
mod widgets;

use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::shm_surface;
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Value};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const APP: &str = "nfua-sysprop";

const HELP: &str = r#"System Properties (sysdm.cpl) for NFUA OS.

    nfua-sysprop [--tab name|hardware|advanced|protection|remote]
                                     System Properties on that tab (default: Computer Name)
    nfua-sysprop --env               Environment Variables on their own
    nfua-sysprop --performance | --startup | --profiles
                                     Performance Options / Startup and Recovery / User Profiles
    nfua-sysprop --list [--json] [--values]
                                     computer name, boot menu, variables, backups, swap, profiles
    nfua-sysprop --mitigations [--json]
                                     CPU security mitigations state (Current Boot vs Next Boot)
    nfua-sysprop --set-mitigations on|off [--json]
                                     toggle CPU security mitigations via the polkit root helper
    nfua-sysprop --signin --sh|--check
                                     sign-in environment.d importer
    nfua-sysprop --status            JSON: running, tab, dialogs, helper, theme fields
    nfua-sysprop --get KEY | --set KEY=VALUE [...] | --keys [--json]
    nfua-sysprop --quit              close the open window
    nfua-sysprop --standalone        run isolated without single-instance hand-over

Keys: theme (follow, dark, light), import_all (true/false).
Exit codes: 0 done, 1 refused / not readable, 2 usage."#;

fn stopped_state() -> serde_json::Map<String, Value> {
    let cfg = config::read(&ui_main::settings_path());
    let setting = cfg
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow");
    let mut m = theme::status_fields(ThemeTarget::Apps);
    m.insert("visible".into(), json!(false));
    m.insert("theme_setting".into(), json!(setting));
    m.insert("has_light".into(), json!(true));
    m
}

fn cmd_list(args: &[String]) -> i32 {
    let mut want_json = false;
    let mut want_values = false;
    for a in args {
        match a.as_str() {
            "--json" => want_json = true,
            "--values" => want_values = true,
            other => {
                eprintln!("{APP}: unknown option {other} for --list");
                return cli::USAGE;
            }
        }
    }
    let cfg = config::read(&ui_main::settings_path());
    let import_all = cfg.get("import_all").and_then(Value::as_bool).unwrap_or(true);
    let data = sysinfo::build_listing(want_values, import_all);
    if want_json {
        println!("{}", serde_json::to_string_pretty(&data).unwrap_or_default());
    } else {
        sysinfo::print_listing(&data);
    }
    cli::OK
}

fn cmd_mitigations(args: &[String]) -> i32 {
    let mut want_json = false;
    for a in args {
        if a == "--json" {
            want_json = true;
        } else {
            eprintln!("{APP}: unknown option {a} for --mitigations");
            return cli::USAGE;
        }
    }
    let st = sysinfo::mitigations();
    if want_json {
        println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
    } else {
        println!("Current Boot: {}", st.current_label);
        println!("Next Boot:    {}", st.next_label);
        if st.pending_reboot {
            println!("Pending:      reboot required for change to take effect");
        }
        println!(
            "Hardware:     {} entries ({} mitigated, {} vulnerable, {} not affected)",
            st.summary.total, st.summary.mitigated, st.summary.vulnerable, st.summary.not_affected
        );
    }
    cli::OK
}

fn cmd_set_mitigations(args: &[String]) -> i32 {
    let mut want_json = false;
    let mut rest = Vec::new();
    for a in args {
        if a == "--json" {
            want_json = true;
        } else {
            rest.push(a.as_str());
        }
    }
    if rest.len() != 1 || !matches!(rest[0], "on" | "off") {
        eprintln!("{APP}: --set-mitigations expects on or off");
        return cli::USAGE;
    }
    if let Some(why) = sysbus::gate() {
        eprintln!("{APP}: {why}");
        return cli::REFUSED;
    }
    let enabled = rest[0] == "on";
    let helper = sysbus::HelperClient;
    let st = match helper.mitigations() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{APP}: {}", e.message);
            return cli::REFUSED;
        }
    };
    let res = match helper.set_mitigations(enabled, &st.base) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{APP}: {}", e.message);
            return cli::REFUSED;
        }
    };
    if want_json {
        println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
    } else {
        let nxt = res
            .get("state")
            .and_then(|s| s.get("next_label"))
            .and_then(Value::as_str)
            .unwrap_or(if enabled {
                "On — Safe Default"
            } else {
                "Off — Max Performance"
            });
        if res.get("changed").and_then(Value::as_bool).unwrap_or(false) {
            println!("Next Boot set to: {nxt} (reboot required)");
        } else {
            println!("Already {nxt}");
        }
    }
    cli::OK
}

fn cmd_signin(args: &[String]) -> i32 {
    let cfg = config::read(&ui_main::settings_path());
    let import_all = cfg.get("import_all").and_then(Value::as_bool).unwrap_or(true);
    let env_map = sysinfo::session_env();
    match args.first().map(String::as_str) {
        Some("--sh") => {
            let r = envd::signin_compute(&env_map, import_all, None);
            for (k, v) in &r.exports_map {
                println!("export {}={}", k, envd::sh_quote(v));
            }
            cli::OK
        }
        Some("--check") => {
            let r = envd::signin_compute(&env_map, import_all, None);
            let out = json!({
                "import_all": r.import_all,
                "export": r.export,
                "skipped": r.skipped,
                "path_before": r.path_before,
                "path_after": r.path_after,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            cli::OK
        }
        _ => {
            eprintln!("{APP}: --signin expects --sh or --check");
            cli::USAGE
        }
    }
}

fn run_main() -> i32 {
    shm_surface::configure_glibc_allocator();
    let args: Vec<String> = env::args().skip(1).collect();

    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP}");
        return cli::OK;
    }

    let sock = ipc::socket_path(APP, false);
    if let Some(first) = args.first() {
        if cli::HOOKS.contains(&first.as_str()) {
            let keys = ui_main::app_keys();
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            if let Some(rc) = cli::run_hooks(
                &args,
                APP,
                &keys,
                Some(&sock),
                &ui_main::settings_path(),
                true,
                stopped_state,
                || ipc::lock_pid(APP),
                &mut stdout,
                &mut stderr,
            ) {
                return rc;
            }
        }
        match first.as_str() {
            "--list" => return cmd_list(&args[1..]),
            "--mitigations" => return cmd_mitigations(&args[1..]),
            "--set-mitigations" => return cmd_set_mitigations(&args[1..]),
            "--signin" => return cmd_signin(&args[1..]),
            "--quit" => {
                let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
                return cli::OK;
            }
            _ => {}
        }
    }

    // Parse GUI flags
    let mut standalone = false;
    let mut shot_path: Option<PathBuf> = None;
    let mut target = ui_main::LaunchTarget::Tab(0);
    let mut wire_line = "TAB\tname".to_string();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => {
                standalone = true;
                i += 1;
            }
            "--shot" => {
                let Some(p) = args.get(i + 1) else {
                    eprintln!("{APP}: --shot needs a file path");
                    return cli::USAGE;
                };
                shot_path = Some(PathBuf::from(p));
                standalone = true;
                i += 2;
            }
            "--tab" => {
                let Some(t) = args.get(i + 1) else {
                    eprintln!("{APP}: --tab needs one of {}", ui_main::TABS.join(", "));
                    return cli::USAGE;
                };
                let Some(idx) = ui_main::TABS.iter().position(|&x| x == t.as_str()) else {
                    eprintln!("{APP}: --tab needs one of {}", ui_main::TABS.join(", "));
                    return cli::USAGE;
                };
                target = ui_main::LaunchTarget::Tab(idx);
                wire_line = format!("TAB\t{t}");
                i += 2;
            }
            "--env" => {
                target = ui_main::LaunchTarget::Dialog("env".into());
                wire_line = "OPEN\tenv".into();
                i += 1;
            }
            "--performance" => {
                target = ui_main::LaunchTarget::Dialog("performance".into());
                wire_line = "OPEN\tperformance".into();
                i += 1;
            }
            "--startup" => {
                target = ui_main::LaunchTarget::Dialog("startup".into());
                wire_line = "OPEN\tstartup".into();
                i += 1;
            }
            "--profiles" => {
                target = ui_main::LaunchTarget::Dialog("profiles".into());
                wire_line = "OPEN\tprofiles".into();
                i += 1;
            }
            other => {
                eprintln!("{APP}: unknown argument {other} (see --help)");
                return cli::USAGE;
            }
        }
    }

    if !standalone {
        match ipc::ask(&sock, &wire_line, Duration::from_secs(5)) {
            AskResult::Reply(r) => {
                if let Some(err) = r.strip_prefix("ERR ") {
                    eprintln!("{APP}: {err}");
                    return cli::REFUSED;
                }
                return cli::OK;
            }
            AskResult::NoReply => {
                eprintln!("{APP}: the open System Properties window does not answer");
                return cli::REFUSED;
            }
            AskResult::NoServer => {}
        }

        let lock = match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => l,
            Ok(None) => {
                return if ipc::hand_over(
                    &sock,
                    &wire_line,
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                )
                .is_some()
                {
                    cli::OK
                } else {
                    cli::REFUSED
                };
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                return cli::REFUSED;
            }
        };
        let mut server = match LineServer::bind(&sock) {
            Ok(Some(s)) => s,
            Ok(None) => {
                return if ipc::hand_over(
                    &sock,
                    &wire_line,
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                )
                .is_some()
                {
                    cli::OK
                } else {
                    cli::REFUSED
                };
            }
            Err(e) => {
                eprintln!("{APP}: socket error: {e}");
                return cli::REFUSED;
            }
        };
        let rc = match ui_main::run_gui(target, Some(&mut server), None) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("{APP}: {e}");
                cli::REFUSED
            }
        };
        drop(server);
        drop(lock);
        return rc;
    }

    match ui_main::run_gui(target, None, shot_path.as_deref()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    i18n::reload();
    ExitCode::from((run_main() & 0xff) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempEnv {
        root: PathBuf,
        home: PathBuf,
        cfg: PathBuf,
        rt: PathBuf,
        fake_sys: PathBuf,
    }

    impl TempEnv {
        fn new(tag: &str) -> Self {
            let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = env::temp_dir().join(format!(
                "nfua-rust-lab-sysprop-{tag}-{}-{id}",
                std::process::id()
            ));
            let home = root.join("home");
            let cfg = home.join(".config");
            let rt = root.join("rt");
            let fake_sys = root.join("sysroot");
            fs::create_dir_all(cfg.join("nfua").join("shell")).unwrap();
            fs::create_dir_all(cfg.join("environment.d")).unwrap();
            fs::create_dir_all(&rt).unwrap();
            // A private runtime dir (0700), or the app falls back to the shared one and two
            // parallel live tests reach each other's window through one IPC socket.
            fs::set_permissions(&rt, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
            fs::create_dir_all(fake_sys.join("etc").join("default").join("grub.d")).unwrap();
            fs::create_dir_all(fake_sys.join("etc").join("samba")).unwrap();
            fs::create_dir_all(fake_sys.join("proc").join("sys").join("kernel")).unwrap();
            fs::write(fake_sys.join("etc").join("hostname"), "test-box\n").unwrap();
            fs::write(fake_sys.join("proc").join("sys").join("kernel").join("hostname"), "test-box\n").unwrap();
            fs::write(fake_sys.join("etc").join("hosts"), "127.0.0.1 localhost\n127.0.1.1 test-box\n").unwrap();
            fs::write(fake_sys.join("etc").join("samba").join("smb.conf"), "[global]\nworkgroup = TESTGRP\n").unwrap();
            fs::write(fake_sys.join("etc").join("environment"), "PATH=\"/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"\n").unwrap();
            fs::write(fake_sys.join("etc").join("default").join("grub"), "GRUB_DEFAULT=0\nGRUB_TIMEOUT=2\nGRUB_TIMEOUT_STYLE=menu\n").unwrap();
            fs::write(cfg.join("nfua").join("shell").join("theme.json"), "{\"apps\":\"dark\",\"shell\":\"dark\",\"accent\":\"#0078d7\"}\n").unwrap();
            fs::write(cfg.join("nfua").join("shell").join("fonts.json"), "{\"smoothing\":\"off\"}\n").unwrap();
            fs::write(cfg.join("environment.d").join("99-nfua-sysprop.conf"), "DEMO_VAR=hello_nfua\n").unwrap();
            Self {
                root,
                home,
                cfg,
                rt,
                fake_sys,
            }
        }

        fn apply_cmd(&self, cmd: &mut Command) {
            cmd.env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", &self.home)
                .env("XDG_CONFIG_HOME", &self.cfg)
                .env("XDG_DATA_HOME", self.home.join(".local").join("share"))
                .env("XDG_STATE_HOME", self.home.join(".local").join("state"))
                .env("XDG_CACHE_HOME", self.home.join(".cache"))
                .env("XDG_RUNTIME_DIR", &self.rt)
                .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
                .env("NFUA_HARNESS", "1")
                .env("NFUA_SYSPROP_ROOT", &self.fake_sys)
                .env("LANG", "C.UTF-8");
        }
    }

    impl Drop for TempEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct XvfbGuard {
        disp: String,
        child: Child,
    }

    impl XvfbGuard {
        fn start_in_slice() -> Option<Self> {
            // Tests run in parallel: pick and start one display at a time, or two tests
            // could both see the first Xvfb's socket and share its display.
            static PICK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _pick = PICK.lock().unwrap_or_else(|e| e.into_inner());
            for d in 412..=414 {
                let lock = format!("/tmp/.X{d}-lock");
                let sock = format!("/tmp/.X11-unix/X{d}");
                if Path::new(&lock).exists() || Path::new(&sock).exists() {
                    continue;
                }
                if let Ok(mut child) = Command::new("prlimit")
                    .args(["--core=1:1", "Xvfb", &format!(":{d}"), "-screen", "0", "1600x1200x24", "-noreset"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let dl = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < dl {
                        if Path::new(&sock).exists() {
                            return Some(Self {
                                disp: format!(":{d}"),
                                child,
                            });
                        }
                        if child.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            None
        }
    }

    impl Drop for XvfbGuard {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
            }
            let _ = self.child.wait();
        }
    }

    struct ChildGuard(std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn bin() -> PathBuf {
        let target = env::var_os("CARGO_TARGET_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
        let p = target
            .join("debug")
            .join("nfua-sysprop-rs");
        assert!(p.is_file(), "debug binary missing at {}; run cargo build -p nfua-sysprop-rs", p.display());
        p
    }

    #[test]
    fn test_cli_list_json_and_agent_readonly_gate() {
        let exe = bin();
        if !exe.is_file() {
            return;
        }
        let te = TempEnv::new("cli");

        // --list --json --values
        let mut c = Command::new(&exe);
        te.apply_cmd(&mut c);
        c.env("CLAUDE_CODE", "1");
        let out = c.args(["--list", "--json", "--values"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["computer"]["name"], "test-box");
        assert_eq!(v["computer"]["workgroup"], "TESTGRP");
        assert_eq!(v["changes_allowed"], false);
        assert!(v["gate"].as_str().is_some());
        let uvars = v["user_variables"].as_array().unwrap();
        assert!(uvars.iter().any(|r| r["name"] == "DEMO_VAR" && r["value"] == "hello_nfua"));

        // --set-mitigations MUST refuse under the agent-session gate (exit 1)
        let mut c2 = Command::new(&exe);
        te.apply_cmd(&mut c2);
        c2.env("CLAUDE_CODE", "1");
        let out2 = c2.args(["--set-mitigations", "off"]).output().unwrap();
        assert_eq!(out2.status.code(), Some(1));

        // --keys --json & --get / --set / --status when stopped
        let mut c3 = Command::new(&exe);
        te.apply_cmd(&mut c3);
        let out3 = c3.args(["--keys", "--json"]).output().unwrap();
        assert_eq!(out3.status.code(), Some(0));
        let kv: Value = serde_json::from_slice(&out3.stdout).unwrap();
        assert!(kv.get("theme").is_some());
        assert!(kv.get("import_all").is_some());

        let mut c4 = Command::new(&exe);
        te.apply_cmd(&mut c4);
        let out4 = c4.args(["--set", "theme=light", "import_all=false"]).output().unwrap();
        assert_eq!(out4.status.code(), Some(0));

        let mut c5 = Command::new(&exe);
        te.apply_cmd(&mut c5);
        let out5 = c5.args(["--get", "theme"]).output().unwrap();
        assert_eq!(out5.status.code(), Some(0));
        let got: Value = serde_json::from_slice(&out5.stdout).unwrap();
        assert_eq!(got, "light");

        let mut c6 = Command::new(&exe);
        te.apply_cmd(&mut c6);
        let out6 = c6.args(["--signin", "--check"]).output().unwrap();
        assert_eq!(out6.status.code(), Some(0));
        let sv: Value = serde_json::from_slice(&out6.stdout).unwrap();
        assert_eq!(sv["import_all"], false);
        assert!(sv["export"].as_array().unwrap().iter().any(|x| x == "DEMO_VAR"));
    }

    #[test]
    fn test_cli_list_values_hides_secret_looking_values() {
        let exe = bin();
        if !exe.is_file() {
            return;
        }
        let te = TempEnv::new("secrets");
        fs::write(
            te.cfg.join("environment.d").join("99-nfua-sysprop.conf"),
            "REPO_TOKEN=ghp_abcdef1234567890\nDB_URL=postgres://bob:pw123@db/x\nEDITOR=nano\n",
        )
        .unwrap();
        fs::write(te.fake_sys.join("etc").join("environment"), "API_TOKEN=supersecret123\n").unwrap();
        let mut c = Command::new(&exe);
        te.apply_cmd(&mut c);
        let out = c.args(["--list", "--json", "--values"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8_lossy(&out.stdout);
        for leak in ["ghp_abcdef1234567890", "pw123", "supersecret123"] {
            assert!(!text.contains(leak), "{leak} leaked: {text}");
        }
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        let row = |key: &str, name: &str| -> Value {
            v[key].as_array().unwrap().iter().find(|r| r["name"] == name).cloned().unwrap()
        };
        assert_eq!(row("user_variables", "REPO_TOKEN")["value"], rules::HIDDEN_VALUE);
        assert_eq!(row("user_variables", "REPO_TOKEN")["hidden"], true);
        assert_eq!(row("user_variables", "DB_URL")["value"], rules::HIDDEN_VALUE);
        assert_eq!(row("user_variables", "EDITOR")["value"], "nano");
        assert!(row("user_variables", "EDITOR").get("hidden").is_none());
        assert_eq!(row("system_variables", "API_TOKEN")["value"], rules::HIDDEN_VALUE);

        // The plain-text listing hides them too.
        let mut c2 = Command::new(&exe);
        te.apply_cmd(&mut c2);
        let out2 = c2.args(["--list", "--values"]).output().unwrap();
        let text2 = String::from_utf8_lossy(&out2.stdout);
        assert!(!text2.contains("ghp_abcdef") && !text2.contains("supersecret") && text2.contains("nano"));
    }

    #[test]
    fn test_live_xvfb_ipc_tab_switch_and_quit() {
        let exe = bin();
        if !exe.is_file() {
            return;
        }
        let Some(xvfb) = XvfbGuard::start_in_slice() else {
            return;
        };
        let te = TempEnv::new("live");

        let mut child_cmd = Command::new(&exe);
        te.apply_cmd(&mut child_cmd);
        nfua_common_rs::test_env::command_with_scale(&mut child_cmd, "2")
            .env("DISPLAY", &xvfb.disp)
            .env("NFUA_SHELL_THEME", "dark:dark")
            .env("NFUA_HIDDEN_DISPLAY", "1")
            .args(["--tab", "name"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child_guard = ChildGuard(child_cmd.spawn().unwrap());
        let child = &mut child_guard.0;

        // Wait until --status reports running: true
        let dl = Instant::now() + Duration::from_secs(5);
        let mut running_ok = false;
        while Instant::now() < dl {
            let mut st = Command::new(&exe);
            te.apply_cmd(&mut st);
            st.env("DISPLAY", &xvfb.disp);
            let out = st.args(["--status"]).output().unwrap();
            if out.status.code() == Some(0) {
                if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                    if v["running"] == true && v["tab"] == "name" {
                        running_ok = true;
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(running_ok, "live nfua-sysprop-rs did not report running=true on Xvfb");

        // Switch tab via second invocation IPC hand-over (--tab advanced)
        let mut sw = Command::new(&exe);
        te.apply_cmd(&mut sw);
        sw.env("DISPLAY", &xvfb.disp);
        let sw_out = sw.args(["--tab", "advanced"]).output().unwrap();
        assert_eq!(sw_out.status.code(), Some(0));

        // Verify --status now reports tab: "advanced"
        let mut st2 = Command::new(&exe);
        te.apply_cmd(&mut st2);
        st2.env("DISPLAY", &xvfb.disp);
        let out2 = st2.args(["--status"]).output().unwrap();
        let v2: Value = serde_json::from_slice(&out2.stdout).unwrap();
        assert_eq!(v2["tab"], "advanced");
        assert_eq!(v2["visible"], true);

        // Live theme switch via --set theme=light
        let mut th = Command::new(&exe);
        te.apply_cmd(&mut th);
        th.env("DISPLAY", &xvfb.disp);
        let th_out = th.args(["--set", "theme=light"]).output().unwrap();
        assert_eq!(th_out.status.code(), Some(0));

        let mut st3 = Command::new(&exe);
        te.apply_cmd(&mut st3);
        st3.env("DISPLAY", &xvfb.disp);
        let out3 = st3.args(["--status"]).output().unwrap();
        let v3: Value = serde_json::from_slice(&out3.stdout).unwrap();
        assert_eq!(v3["theme"], "light");

        // Clean quit via --quit
        let mut qt = Command::new(&exe);
        te.apply_cmd(&mut qt);
        qt.env("DISPLAY", &xvfb.disp);
        let qt_out = qt.args(["--quit"]).output().unwrap();
        assert_eq!(qt_out.status.code(), Some(0));

        let exit_dl = Instant::now() + Duration::from_secs(3);
        let mut exited = false;
        while Instant::now() < exit_dl {
            if let Ok(Some(status)) = child.try_wait() {
                assert!(status.success(), "child exited non-zero: {status:?}");
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
            panic!("nfua-sysprop-rs did not exit after --quit");
        }
        let _ = child.wait();

        // Verify windows.json geometry was persisted on close
        let win_json = te.cfg.join("nfua").join("sysprop").join("windows.json");
        assert!(win_json.is_file(), "windows.json was not saved on close");
    }

    #[test]
    fn test_live_xvfb_real_x11_click_tab_switch() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xtest;
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as _;

        let exe = bin();
        if !exe.is_file() {
            return;
        }
        let Some(xvfb) = XvfbGuard::start_in_slice() else {
            return;
        };
        let te = TempEnv::new("click");

        let mut child_cmd = Command::new(&exe);
        te.apply_cmd(&mut child_cmd);
        nfua_common_rs::test_env::command_with_scale(&mut child_cmd, "2")
            .env("DISPLAY", &xvfb.disp)
            .env("NFUA_SHELL_THEME", "dark:dark")
            .env("NFUA_HIDDEN_DISPLAY", "1")
            .args(["--tab", "name"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child_guard = ChildGuard(child_cmd.spawn().unwrap());
        let child = &mut child_guard.0;

        // Wait for running
        let dl = Instant::now() + Duration::from_secs(5);
        let mut ready = false;
        while Instant::now() < dl {
            let mut st = Command::new(&exe);
            te.apply_cmd(&mut st);
            st.env("DISPLAY", &xvfb.disp);
            if let Ok(o) = st.args(["--status"]).output() {
                if let Ok(v) = serde_json::from_slice::<Value>(&o.stdout) {
                    if v["running"] == true {
                        ready = true;
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(ready);

        // Locate our mapped window on Xvfb and click on the "Hardware" tab using real XTEST!
        let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let tree = x11rb::protocol::xproto::ConnectionExt::query_tree(&conn, root)
            .unwrap()
            .reply()
            .unwrap();
        let mut target_geom = None;
        for &w in &tree.children {
            if let Ok(c) = x11rb::protocol::xproto::ConnectionExt::get_geometry(&conn, w) {
                if let Ok(g) = c.reply() {
                    if g.width >= 800 && g.height >= 900 {
                        target_geom = Some((g.x, g.y));
                        break;
                    }
                }
            }
        }
        if let Some((wx, wy)) = target_geom {
            // At 200% scale, "Hardware" tab sits around x + 280, y + 36
            let click_x = wx + 280;
            let click_y = wy + 36;
            let _ = xtest::fake_input(&conn, x11rb::protocol::xproto::MOTION_NOTIFY_EVENT, 0, 0, root, click_x, click_y, 0);
            let _ = xtest::fake_input(&conn, x11rb::protocol::xproto::BUTTON_PRESS_EVENT, 1, 0, root, click_x, click_y, 0);
            let _ = xtest::fake_input(&conn, x11rb::protocol::xproto::BUTTON_RELEASE_EVENT, 1, 0, root, click_x, click_y, 0);
            let _ = conn.sync();
            std::thread::sleep(Duration::from_millis(180));

            let mut st = Command::new(&exe);
            te.apply_cmd(&mut st);
            st.env("DISPLAY", &xvfb.disp);
            let out = st.args(["--status"]).output().unwrap();
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(v["tab"], "hardware", "X11 click on Hardware tab did not switch tab!");
        }

        // Quit cleanly
        let mut qt = Command::new(&exe);
        te.apply_cmd(&mut qt);
        qt.env("DISPLAY", &xvfb.disp);
        let _ = qt.args(["--quit"]).output();
        let _ = child.wait();
    }
}
