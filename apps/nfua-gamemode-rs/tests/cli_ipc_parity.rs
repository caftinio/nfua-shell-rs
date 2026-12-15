//! End-to-end isolated CLI, IPC, rollback, watcher safety-net, and `--run` integration tests
//! against the compiled `nfua-gamemode-rs` binary.
//!
//! 100% sandboxed: private temp HOME / XDG_* / XDG_RUNTIME_DIR, `NFUA_GAMEMODE_TEST_ROOT`
//! bound strictly to our own test PID, `NFUA_GAMEMODE_NO_SYSTEMD=1`, zero real `sudo`,
//! zero live `:0` or `~/.config/nfua/` access!

use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_nfua-gamemode-rs")
}

struct TestEnv {
    dir: PathBuf,
    home: PathBuf,
    rt: PathBuf,
    logs: PathBuf,
    fake_bin: PathBuf,
    sock: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-gm-int-{}-{}-{}",
            name,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let rt = dir.join("rt");
        let logs = dir.join("logs");
        let fake_bin = dir.join("bin");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&rt).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&fake_bin).unwrap();
        let _ = fs::set_permissions(&rt, fs::Permissions::from_mode(0o700));

        // Stub pactl & notify-send so tests never touch host PulseAudio/notifications
        for (fname, body) in [
            ("pactl", "#!/bin/sh\necho '[]'\n"),
            ("notify-send", "#!/bin/sh\nexit 0\n"),
        ] {
            let p = fake_bin.join(fname);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let sock = rt.join("gm-test.sock");
        Self {
            dir,
            home,
            rt,
            logs,
            fake_bin,
            sock,
        }
    }

    fn cmd(&self, with_test_root: bool) -> Command {
        let mut c = Command::new(bin());
        c.env_clear();
        let orig_path = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        c.env("PATH", format!("{}:{orig_path}", self.fake_bin.display()));
        c.env("HOME", &self.home);
        c.env("XDG_CONFIG_HOME", self.home.join(".config"));
        c.env("XDG_DATA_HOME", self.home.join(".local/share"));
        c.env("XDG_STATE_HOME", self.home.join(".local/state"));
        c.env("XDG_CACHE_HOME", self.home.join(".cache"));
        c.env("XDG_RUNTIME_DIR", &self.rt);
        c.env("W", &self.dir);
        c.env("NFUA_GAMEMODE_LOGS", &self.logs);
        c.env("NFUA_GAMEMODE_NO_SYSTEMD", "1");
        c.env("NFUA_GAMEMODE_SERVER", &self.sock);
        c.env("NFUA_GAMEMODE_WATCH_INTERVAL", "0.25");
        if with_test_root {
            c.env("NFUA_GAMEMODE_TEST_ROOT", std::process::id().to_string());
        }
        c.stdin(Stdio::null());
        c
    }

    fn state_path(&self) -> PathBuf {
        self.rt.join("nfua/gamemode/state.json")
    }

    fn settings_path(&self) -> PathBuf {
        self.home.join(".config/nfua/gamemode/settings.json")
    }

    fn read_state(&self) -> Value {
        fs::read_to_string(self.state_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({"on": false}))
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        if let Some(wpid) = self.read_state()["watcher"].as_u64() {
            if wpid > 0 && wpid <= i32::MAX as u64 {
                // SAFETY: `wpid` is our own test watcher recorded in our sandboxed state.json.
                unsafe {
                    extern "C" {
                        fn kill(pid: i32, sig: i32) -> i32;
                    }
                    let _ = kill(wpid as i32, 15);
                }
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn ipc_ask(sock: &Path, msg: &str) -> String {
    let mut s = UnixStream::connect(sock).expect("connect ipc sock");
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    writeln!(s, "{msg}").unwrap();
    s.flush().unwrap();
    let mut br = BufReader::new(s);
    let mut line = String::new();
    br.read_line(&mut line).unwrap();
    line.trim_end_matches(['\r', '\n']).to_string()
}

fn wait_for<F: FnMut() -> bool>(mut cond: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

fn reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn cli_keys_get_set_status_and_error_codes() {
    let env = TestEnv::new("cli-contract");

    // --keys & --keys --json
    let rk = env.cmd(true).arg("--keys").output().unwrap();
    assert_eq!(rk.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&rk.stdout).contains("cpu_mode"));

    let rkj = env.cmd(true).args(["--keys", "--json"]).output().unwrap();
    assert_eq!(rkj.status.code(), Some(0));
    let kj: Value = serde_json::from_slice(&rkj.stdout).unwrap();
    assert_eq!(kj["cpu_mode"]["choices"], json!(["auto", "manual", "off"]));
    assert_eq!(kj["cpu_mode"]["default"], json!("auto"));

    // --set KEY=VALUE and --set KEY VALUE round-trip via --get and --status [--json]
    for (argv, expected) in [
        (vec!["--set", "cpu_mode=manual"], "manual"),
        (vec!["--set", "cpu_mode", "off"], "off"),
        (vec!["--set", "cpu_mode=auto"], "auto"),
    ] {
        let rs = env.cmd(true).args(&argv).output().unwrap();
        assert_eq!(rs.status.code(), Some(0));
        let sj: Value = serde_json::from_slice(&rs.stdout).unwrap();
        assert_eq!(sj["ok"], true);
        assert_eq!(sj["cpu_mode"], expected);

        let rg = env.cmd(true).args(["--get", "cpu_mode"]).output().unwrap();
        assert_eq!(rg.status.code(), Some(0));
        let gv: Value = serde_json::from_slice(&rg.stdout).unwrap();
        assert_eq!(gv, json!(expected));

        for st_args in [vec!["--status"], vec!["--status", "--json"]] {
            let rst = env.cmd(true).args(&st_args).output().unwrap();
            assert_eq!(rst.status.code(), Some(0));
            let st: Value = serde_json::from_slice(&rst.stdout).unwrap();
            assert_eq!(st["cpu_mode"], expected);
            assert_eq!(st["settings"]["cpu_mode"], expected);
            assert_eq!(st["split"], false);
            assert!(st["kept"].as_object().unwrap().get("cpu_mode").is_none());
        }
    }

    // Invalid key/value/usage exit codes matching Python 1:1
    assert_eq!(
        env.cmd(true).args(["--set", "split=false"]).status().unwrap().code(),
        Some(1)
    );
    assert_eq!(
        env.cmd(true)
            .args(["--set", "cpu_mode=invalid"])
            .status()
            .unwrap()
            .code(),
        Some(1)
    );
    assert_eq!(
        env.cmd(true).args(["--set", "cpu_mode"]).status().unwrap().code(),
        Some(2)
    );
    assert_eq!(
        env.cmd(true).arg("--unknown-flag").status().unwrap().code(),
        Some(2)
    );

    // --list, --list-games, --results, --launch-option
    let rl = env.cmd(true).arg("--list").output().unwrap();
    assert_eq!(rl.status.code(), Some(0));
    let lv: Value = serde_json::from_slice(&rl.stdout).unwrap();
    assert!(lv["apps"].is_array() && lv["topology"].is_object());

    let rlg = env.cmd(true).arg("--list-games").output().unwrap();
    assert_eq!(rlg.status.code(), Some(0));
    let lgv: Value = serde_json::from_slice(&rlg.stdout).unwrap();
    assert!(lgv["games"].is_array() && lgv["game_pids"].is_array());

    let rr = env.cmd(true).arg("--results").output().unwrap();
    assert_eq!(rr.status.code(), Some(0));
    let rv: Value = serde_json::from_slice(&rr.stdout).unwrap();
    assert!(rv["runs"].is_array() && rv["compare"].is_object());

    let rlo = env.cmd(true).arg("--launch-option").output().unwrap();
    assert_eq!(rlo.status.code(), Some(0));
    let lo = String::from_utf8_lossy(&rlo.stdout);
    assert!(lo.contains("MANGOHUD=1 MANGOHUD_CONFIG=read_cfg,output_folder="));
    assert!(!lo.contains("no_display"));
    assert!(lo.trim().ends_with("nfua-gamemode --run %command%"));

    let rcol = env.cmd(true).arg("--collect").output().unwrap();
    assert_eq!(rcol.status.code(), Some(0));
    let col_v: Value = serde_json::from_slice(&rcol.stdout).unwrap();
    assert_eq!(col_v["ok"], true);
    assert!(col_v["telemetry"]["cpu_count"].as_u64().unwrap_or(0) >= 1);
    assert!(col_v["settings"]["mangohud_preset"].is_string());
}

#[test]
fn automation_gate_refuses_mutations_without_test_root() {
    let env = TestEnv::new("auto-gate");
    for marker in ["CLAUDECODE", "ANTIGRAVITY_AGENT", "AGY_ACCOUNT"] {
        let out = env
            .cmd(false)
            .env(marker, "1")
            .arg("--on")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{marker} must exit 1 on --on");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["ok"], false);
        assert!(!env.read_state()["on"].as_bool().unwrap_or(false));
    }

    // --dry-run forces dry-run even with test_root set
    let out = env.cmd(true).args(["--on", "--dry-run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["dry_run"], true);
}

#[test]
fn run_wrapper_exit_code_signal_nested_and_errors() {
    let env = TestEnv::new("run-wrap");

    // Missing command -> exit 2
    assert_eq!(
        env.cmd(true).arg("--run").status().unwrap().code(),
        Some(2)
    );

    // Non-existent command -> exit 127 & Game Mode back off
    let missing = env.dir.join("no-such-binary");
    assert_eq!(
        env.cmd(true)
            .args(["--run", &missing.to_string_lossy()])
            .status()
            .unwrap()
            .code(),
        Some(127)
    );
    assert_eq!(env.read_state()["on"], false);

    // Normal exit code passed through (3) and Game Mode cleanly turned off
    let rc = env
        .cmd(true)
        .args(["--run", "/bin/sh", "-c", "exit 3"])
        .status()
        .unwrap()
        .code();
    assert_eq!(rc, Some(3));
    assert!(wait_for(
        || !env.read_state()["on"].as_bool().unwrap_or(false),
        Duration::from_secs(5)
    ));

    // Signal kill inside wrapped game -> 128 + 9 = 137 & Game Mode cleanly off
    let rc_kill = env
        .cmd(true)
        .args(["--run", "/bin/sh", "-c", "kill -9 $$"])
        .status()
        .unwrap()
        .code();
    assert_eq!(rc_kill, Some(137));
    assert!(wait_for(
        || !env.read_state()["on"].as_bool().unwrap_or(false),
        Duration::from_secs(5)
    ));

    // Nested --run inside --run passes through via execvp (marker preserved, exit code 5)
    let marker_file = env.dir.join("nested.txt");
    let rc_nested = env
        .cmd(true)
        .args([
            "--run",
            bin(),
            "--run",
            "/bin/sh",
            "-c",
            &format!(
                "printf '%s %s' \"$NFUA_GAMEMODE_GAME\" \"$NFUA_GAMEMODE_WRAPPER\" > '{}'; exit 5",
                marker_file.display()
            ),
        ])
        .status()
        .unwrap()
        .code();
    assert_eq!(rc_nested, Some(5));
    let txt = fs::read_to_string(&marker_file).unwrap();
    assert!(txt.starts_with("1 "), "expected marker '1 <pid>', got {txt:?}");
    assert!(wait_for(
        || !env.read_state()["on"].as_bool().unwrap_or(false),
        Duration::from_secs(5)
    ));

    // Without test_root (automation session): game still runs and returns its exit code, nothing changed
    let rc_auto = env
        .cmd(false)
        .env("CLAUDECODE", "1")
        .args(["--run", "/bin/sh", "-c", "exit 4"])
        .status()
        .unwrap()
        .code();
    assert_eq!(rc_auto, Some(4));
    assert_eq!(env.read_state()["on"], false);
}

#[test]
fn daemon_ipc_lifecycle_and_sigterm_rollback() {
    let env = TestEnv::new("daemon-ipc");

    let mut daemon = env
        .cmd(true)
        .arg("--daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    assert!(
        wait_for(|| env.sock.exists(), Duration::from_secs(4)),
        "daemon socket did not appear"
    );

    assert_eq!(ipc_ask(&env.sock, "PING"), "PONG");
    let st: Value = serde_json::from_str(&ipc_ask(&env.sock, "STATUS")).unwrap();
    assert_eq!(st["running"], true);
    assert_eq!(st["on"], false);

    assert_eq!(ipc_ask(&env.sock, "SET cpu_mode \"off\""), "OK \"off\"");
    assert_eq!(ipc_ask(&env.sock, "GET cpu_mode"), "OK \"off\"");

    let on_v: Value = serde_json::from_str(&ipc_ask(&env.sock, "ON")).unwrap();
    assert_eq!(on_v["ok"], true);
    assert_eq!(on_v["on"], true);
    assert_eq!(env.read_state()["on"], true);

    // Send --quit via CLI binary
    assert_eq!(
        env.cmd(true).arg("--quit").status().unwrap().code(),
        Some(0)
    );
    assert!(wait_for(
        || daemon.try_wait().ok().flatten().is_some(),
        Duration::from_secs(4)
    ));
    // Rollback guaranteed on daemon exit!
    assert_eq!(env.read_state()["on"], false);
    reap(&mut daemon);
}

#[test]
fn corrupt_state_and_preflight_hook_recovery() {
    let env = TestEnv::new("corrupt-preflight");

    // Mock fast syscheck preflight
    let pf = env.dir.join("mock-syscheck");
    fs::write(
        &pf,
        "#!/bin/sh\necho '{\"ok\":true,\"elapsed_ms\":2.1,\"critical\":[],\"advisories\":[]}'\n",
    )
    .unwrap();
    fs::set_permissions(&pf, fs::Permissions::from_mode(0o755)).unwrap();

    // Turn on with mock preflight
    let r_on = env
        .cmd(true)
        .env("NFUA_GAMEMODE_SYSCHECK", &pf)
        .arg("--on")
        .output()
        .unwrap();
    assert_eq!(r_on.status.code(), Some(0));
    let on_v: Value = serde_json::from_slice(&r_on.stdout).unwrap();
    assert_eq!(on_v["on"], true);
    assert_eq!(on_v["preflight"]["ok"], true);

    // Corrupt state.json AND settings.json -> --off must still succeed cleanly and reset state
    fs::write(env.state_path(), "{corrupt json").unwrap();
    fs::write(env.settings_path(), "not-json").unwrap();
    let r_off = env.cmd(true).arg("--off").output().unwrap();
    assert_eq!(r_off.status.code(), Some(0));
    let off_v: Value = serde_json::from_slice(&r_off.stdout).unwrap();
    assert_eq!(off_v["ok"], true);
    assert_eq!(off_v["on"], false);
    assert_eq!(env.read_state()["on"], false);

    // Slow syscheck (>0.22s) must NOT stall --on
    let slow = env.dir.join("slow-syscheck");
    fs::write(&slow, "#!/bin/sh\nsleep 2\n").unwrap();
    fs::set_permissions(&slow, fs::Permissions::from_mode(0o755)).unwrap();
    let t0 = Instant::now();
    let r_slow = env
        .cmd(true)
        .env("NFUA_GAMEMODE_SYSCHECK", &slow)
        .arg("--on")
        .output()
        .unwrap();
    let dt = t0.elapsed();
    assert_eq!(r_slow.status.code(), Some(0));
    assert!(dt < Duration::from_secs(1), "slow preflight stalled launch: {dt:?}");
    let _ = env.cmd(true).arg("--off").status();
}

#[test]
fn watcher_safety_net_token_guard_and_death_rollback() {
    let env = TestEnv::new("watch-safety");

    // Turn Game Mode on -> spawns --watch supervisor + --watch-loop child
    let r_on = env.cmd(true).arg("--on").output().unwrap();
    assert_eq!(r_on.status.code(), Some(0));
    assert!(wait_for(
        || env.read_state()["watcher"].as_u64().unwrap_or(0) > 0,
        Duration::from_secs(4)
    ));
    let st1 = env.read_state();
    let tok1 = st1["watch_token"].as_str().unwrap().to_string();
    let sup_pid = st1["watcher"].as_u64().unwrap() as i32;

    // Stale token MUST NOT end the current Game Mode
    assert_eq!(
        env.cmd(true)
            .args(["--off-token", "stale-token-999"])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    assert_eq!(env.read_state()["on"], true);

    // Find watcher loop child and SIGKILL it -> supervisor MUST turn Game Mode off automatically
    let mut loop_pid: Option<i32> = None;
    let found = wait_for(
        || {
            if let Ok(txt) = fs::read_to_string(format!("/proc/{sup_pid}/task/{sup_pid}/children")) {
                if let Some(p) = txt.split_whitespace().next().and_then(|s| s.parse::<i32>().ok()) {
                    loop_pid = Some(p);
                    return true;
                }
            }
            false
        },
        Duration::from_secs(4),
    );
    assert!(found, "watcher loop child did not appear");
    // SAFETY: `loop_pid` is strictly our own spawned child under the isolated test env.
    unsafe {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let _ = kill(loop_pid.unwrap(), 9);
    }
    assert!(
        wait_for(
            || !env.read_state()["on"].as_bool().unwrap_or(false),
            Duration::from_secs(5)
        ),
        "supervisor failed to turn Game Mode off after loop SIGKILL (token {tok1})"
    );
}

#[test]
fn cgroup_freezer_toggle_status_and_startup_reconciliation_on_fake_cgroupfs() {
    let env = TestEnv::new("cgroup-freeze");

    // 1. Default OFF (opt-in) in --keys, --get, and --status
    let rkj = env.cmd(true).args(["--keys", "--json"]).output().unwrap();
    assert_eq!(rkj.status.code(), Some(0));
    let kj: Value = serde_json::from_slice(&rkj.stdout).unwrap();
    assert_eq!(kj["cgroup_freeze"]["kind"], json!("bool"));
    assert_eq!(kj["cgroup_freeze"]["default"], json!(false));

    let rg = env.cmd(true).args(["--get", "cgroup_freeze"]).output().unwrap();
    assert_eq!(rg.status.code(), Some(0));
    assert_eq!(serde_json::from_slice::<Value>(&rg.stdout).unwrap(), json!(false));

    let rs = env.cmd(true).args(["--set", "cgroup_freeze=true"]).output().unwrap();
    assert_eq!(rs.status.code(), Some(0));
    let rg2 = env.cmd(true).args(["--get", "cgroup_freeze"]).output().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&rg2.stdout).unwrap(), json!(true));

    // 2. Build an isolated fake cgroupfs tree + fake /proc inside temp dir (NEVER touches /sys/fs/cgroup!)
    let uid = unsafe {
        extern "C" {
            fn getuid() -> u32;
        }
        getuid()
    };
    let fake_cg = env.dir.join("fake_cgroup");
    let fake_proc = env.dir.join("fake_proc");
    let app_slice = fake_cg.join(format!("user.slice/user-{uid}.slice/user@{uid}.service/app.slice"));
    let chrome_scope = app_slice.join("app-google\\x2dchrome-7001.scope");
    fs::create_dir_all(&chrome_scope).unwrap();
    fs::write(chrome_scope.join("cgroup.freeze"), "1\n").unwrap();
    fs::write(chrome_scope.join("cgroup.procs"), "7001\n").unwrap();
    fs::create_dir_all(fake_proc.join("7001")).unwrap();
    fs::write(fake_proc.join("7001/comm"), "chrome\n").unwrap();
    fs::write(
        fake_proc.join("7001/stat"),
        "7001 (chrome) S 1 7001 7001 0 -1 4194304 0 0 0 0 1 1 0 0 20 0 1 0 100 1000 100 0\n",
    )
    .unwrap();
    fs::write(fake_proc.join("7001/cmdline"), b"/opt/google/chrome/chrome\0").unwrap();

    // Seed a crash-leftover persistent ledger (`frozen-cgroups.json`)
    let ledger_dir = env.rt.join("nfua/gamemode");
    fs::create_dir_all(&ledger_dir).unwrap();
    let rel = format!("user.slice/user-{uid}.slice/user@{uid}.service/app.slice/app-google\\x2dchrome-7001.scope");
    let ledger = json!({
        "version": 1,
        "owner_pid": 999999,
        "updated_at": 1.0,
        "entries": [{
            "cgroup_rel_path": rel,
            "scope_name": "app-google\\x2dchrome-7001.scope",
            "category": "browser",
            "frozen_at": 1.0,
            "pids": [7001],
        }]
    });
    fs::write(
        ledger_dir.join("frozen-cgroups.json"),
        serde_json::to_string_pretty(&ledger).unwrap(),
    )
    .unwrap();

    // --status reports active frozen cgroup from ledger + fake cgroupfs availability
    let st_out = env
        .cmd(true)
        .env("NFUA_GAMEMODE_CGROUP_ROOT", &fake_cg)
        .env("NFUA_GAMEMODE_PROC_ROOT", &fake_proc)
        .arg("--status")
        .output()
        .unwrap();
    assert_eq!(st_out.status.code(), Some(0));
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["cgroup_freeze"], true);
    assert_eq!(st["cgroup_freezer"]["enabled"], true);
    assert_eq!(st["cgroup_freezer"]["available"], true);
    assert_eq!(st["cgroup_freezer"]["active"], true);
    assert_eq!(st["cgroup_freezer"]["frozen_count"], 1);

    // 3. Starting --daemon reconciles stale ledger automatically and thaws cgroup.freeze -> 0!
    let mut daemon = env
        .cmd(true)
        .env("NFUA_GAMEMODE_CGROUP_ROOT", &fake_cg)
        .env("NFUA_GAMEMODE_PROC_ROOT", &fake_proc)
        .arg("--daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    assert!(
        wait_for(|| env.sock.exists(), Duration::from_secs(4)),
        "daemon socket did not appear"
    );
    assert!(
        wait_for(
            || fs::read_to_string(chrome_scope.join("cgroup.freeze"))
                .map(|s| s.trim() == "0")
                .unwrap_or(false),
            Duration::from_secs(3)
        ),
        "daemon startup reconciliation failed to thaw leftover frozen cgroup"
    );
    assert!(!ledger_dir.join("frozen-cgroups.json").exists());

    // Cleanly stop daemon
    let _ = env.cmd(true).arg("--quit").status();
    let _ = wait_for(
        || daemon.try_wait().ok().flatten().is_some(),
        Duration::from_secs(4),
    );
    reap(&mut daemon);
}

