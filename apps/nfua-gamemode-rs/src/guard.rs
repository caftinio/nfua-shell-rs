//! Watcher supervisor (`--watch`), D-Bus-aware watcher loop (`--watch-loop`),
//! automatic mode (`--auto`), and ultra-lean IPC resident daemon (`--daemon`).
//!
//! Single-threaded `poll(2)` architecture: zero GLib, zero background threads,
//! < 3 MB RSS, < 0.1% idle CPU, guaranteed rollback on crash/SIGTERM/lock/shutdown.

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::paths;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::dbus_mini::{self, DbusConn, DbusMessage};
use crate::{core, feedback, focus, sys, topo, x11_probe};

const LOGIN: &str = "org.freedesktop.login1";
const XFSM: &str = "org.xfce.SessionManager";
const XFSM_SHUTDOWN: u32 = 3;

fn systemd_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| !b.is_ascii_whitespace() && b != b'"' && b != b'\'' && b != b'\\')
    {
        s.to_string()
    } else {
        let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
}

fn spawn_detached(args: &[&str]) {
    let mut cmd = paths::self_command(core::APP);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid()` is async-signal-safe in `pre_exec`.
    unsafe {
        cmd.pre_exec(|| {
            extern "C" {
                fn setsid() -> std::ffi::c_int;
            }
            let _ = setsid();
            Ok(())
        });
    }
    let _ = paths::spawn_reaped(&mut cmd);
}

/// Start the watcher for the currently active Game Mode (exact parity with `run.py:start_watcher`).
pub fn start_watcher() {
    if cfg!(test) {
        return;
    }
    if !core::read_state()
        .get("on")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return;
    }
    let token = core::new_watch_token();
    if core::test_root().is_some()
        || env::var("NFUA_GAMEMODE_NO_SYSTEMD").as_deref() == Ok("1")
    {
        spawn_detached(&["--watch", &token]);
        return;
    }
    let unit = format!("{}-watch", core::APP);
    let _ = Command::new("systemctl")
        .args(["--user", "stop", &unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let disp = env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
    let argv = paths::self_exec_argv(core::APP);
    let post = format!(
        "ExecStopPost={} --off-token {token}",
        argv.iter()
            .map(|s| systemd_quote(s))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--collect",
        "--quiet",
        &format!("--unit={unit}"),
        "-E",
        &format!("DISPLAY={disp}"),
        "-p",
        &post,
        "--",
    ]);
    cmd.args(&argv);
    cmd.args(["--watch", &token])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    if !ok {
        spawn_detached(&["--watch", &token]);
    }
}

/// `--watch TOKEN`: supervisor that spawns `--watch-loop TOKEN` and restores Game Mode
/// if the loop crashes/is killed or the supervisor itself receives SIGTERM/SIGINT/SIGHUP.
pub fn supervise(token: &str) -> i32 {
    core::set_watcher(std::process::id());
    sys::install_signal_handlers(&[sys::SIGTERM, sys::SIGINT, sys::SIGHUP]);
    let Ok(mut child) = paths::self_command(core::APP)
        .args(["--watch-loop", token])
        .env("NFUA_GAMEMODE_SUPERVISOR", std::process::id().to_string())
        .stdin(Stdio::null())
        .spawn()
    else {
        core::off_if_token(token, "the watcher could not start");
        return 1;
    };

    loop {
        if sys::caught_signal() != 0 {
            sys::ignore_signals(&[sys::SIGTERM, sys::SIGINT, sys::SIGHUP]);
            core::off_if_token(token, "the watcher was stopped");
            let _ = sys::send_signal(child.id(), sys::SIGTERM);
            let _ = child.wait();
            return 0;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status.code().unwrap_or(-1);
                core::off_if_token(token, &format!("the watcher stopped (exit {code})"));
                return 0;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => {
                core::off_if_token(token, "the watcher stopped");
                return 0;
            }
        }
    }
}

// ------------------------------------------------------------------ --watch-loop

struct GuardLoop {
    token: String,
    interval: Duration,
    system: Option<DbusConn>,
    session: Option<DbusConn>,
    session_path: String,
    inhibit_fd: Option<OwnedFd>,
    reason: Option<String>,
}

impl GuardLoop {
    fn new(token: String) -> Self {
        let interval_s = env::var("NFUA_GAMEMODE_WATCH_INTERVAL")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|&v| v > 0.05 && v <= 60.0)
            .unwrap_or(2.0);
        Self {
            token,
            interval: Duration::from_secs_f64(interval_s),
            system: None,
            session: None,
            session_path: String::new(),
            inhibit_fd: None,
            reason: None,
        }
    }

    fn setup_session(&mut self) {
        let Ok(mut bus) = DbusConn::connect_session() else {
            return;
        };
        let _ = bus.add_match(
            "type='signal',interface='org.xfce.Session.Manager',member='StateChanged',path='/org/xfce/SessionManager'",
        );
        let _ = bus.set_nonblocking(true);
        self.session = Some(bus);
    }

    fn setup_logind(&mut self) {
        let has_override = env::var("NFUA_GAMEMODE_SYSTEM_BUS")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        if core::test_root().is_some() && !has_override {
            return;
        }
        let Ok(mut bus) = DbusConn::connect_system() else {
            return;
        };
        let path = "/org/freedesktop/login1";

        // 1. Delay inhibitor for shutdown:sleep
        let mut inh_body = Vec::new();
        dbus_mini::write_dbus_str(&mut inh_body, "shutdown:sleep");
        dbus_mini::write_dbus_str(&mut inh_body, i18n::tr("Game Mode"));
        dbus_mini::write_dbus_str(&mut inh_body, i18n::tr("Unfreezing the apps Game Mode froze"));
        dbus_mini::write_dbus_str(&mut inh_body, "delay");
        if let Ok(reply) = bus.call(
            LOGIN,
            path,
            "org.freedesktop.login1.Manager",
            "Inhibit",
            "ssss",
            &inh_body,
            0,
            Duration::from_secs(5),
        ) {
            if let Some(fd) = reply.fds.into_iter().next() {
                self.inhibit_fd = Some(fd);
            }
        }

        // 2. Subscribe to PrepareForShutdown & PrepareForSleep
        let _ = bus.add_match(
            "type='signal',interface='org.freedesktop.login1.Manager',member='PrepareForShutdown',path='/org/freedesktop/login1'",
        );
        let _ = bus.add_match(
            "type='signal',interface='org.freedesktop.login1.Manager',member='PrepareForSleep',path='/org/freedesktop/login1'",
        );

        // 3. Find graphical session path
        let mut uid_body = Vec::new();
        dbus_mini::write_dbus_u32(&mut uid_body, sys::real_uid());
        if let Ok(u_rep) = bus.call(
            LOGIN,
            path,
            "org.freedesktop.login1.Manager",
            "GetUser",
            "u",
            &uid_body,
            0,
            Duration::from_secs(5),
        ) {
            if let Some((user_path, _)) = dbus_mini::read_dbus_str(&u_rep.body, 0) {
                let mut prop_body = Vec::new();
                dbus_mini::write_dbus_str(&mut prop_body, "org.freedesktop.login1.User");
                dbus_mini::write_dbus_str(&mut prop_body, "Display");
                if let Ok(d_rep) = bus.call(
                    LOGIN,
                    &user_path,
                    "org.freedesktop.DBus.Properties",
                    "Get",
                    "ss",
                    &prop_body,
                    0,
                    Duration::from_secs(5),
                ) {
                    if let Some(sp) = dbus_mini::decode_variant_display_path(&d_rep.body) {
                        if !sp.is_empty() && sp != "/" {
                            self.session_path = sp;
                        }
                    }
                }
            }
        }

        if !self.session_path.is_empty() {
            let _ = bus.add_match(&format!(
                "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='{}'",
                self.session_path
            ));
            let _ = bus.add_match(&format!(
                "type='signal',interface='org.freedesktop.login1.Session',member='Lock',path='{}'",
                self.session_path
            ));
            if self.query_locked_hint(&mut bus) {
                self.on_locked();
            }
        }
        let _ = bus.set_nonblocking(true);
        self.system = Some(bus);
    }

    fn query_locked_hint(&self, bus: &mut DbusConn) -> bool {
        if self.session_path.is_empty() {
            return false;
        }
        let mut body = Vec::new();
        dbus_mini::write_dbus_str(&mut body, "org.freedesktop.login1.Session");
        dbus_mini::write_dbus_str(&mut body, "LockedHint");
        let res = bus.call(
            LOGIN,
            &self.session_path,
            "org.freedesktop.DBus.Properties",
            "Get",
            "ss",
            &body,
            0,
            Duration::from_secs(3),
        );
        let _ = bus.set_nonblocking(true);
        res.ok()
            .and_then(|r| dbus_mini::decode_variant_bool(&r.body))
            .unwrap_or(false)
    }

    fn on_locked(&mut self) {
        if core::read_settings()
            .get("off_on_lock")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            self.end("the screen was locked");
        }
    }

    fn end(&mut self, reason: &str) {
        if self.reason.is_none()
            && core::read_state()
                .get("watch_token")
                .and_then(Value::as_str)
                == Some(self.token.as_str())
        {
            self.reason = Some(reason.to_string());
            let _ = core::off(reason, false);
        }
        self.release();
    }

    fn release(&mut self) {
        self.inhibit_fd = None;
    }

    fn handle_system_msg(&mut self, msg: DbusMessage) {
        if msg.interface == "org.freedesktop.login1.Manager"
            && (msg.member == "PrepareForShutdown" || msg.member == "PrepareForSleep")
        {
            if let Some((true, _)) = dbus_mini::read_dbus_bool(&msg.body, 0) {
                let why = if msg.member == "PrepareForShutdown" {
                    "the computer shuts down"
                } else {
                    "the computer goes to sleep"
                };
                self.end(why);
            }
        } else if msg.interface == "org.freedesktop.login1.Session"
            && msg.member == "Lock"
            && msg.path == self.session_path
        {
            self.on_locked();
        } else if msg.interface == "org.freedesktop.DBus.Properties"
            && msg.member == "PropertiesChanged"
            && msg.path == self.session_path
        {
            let (changed_true, invalidated) = dbus_mini::decode_locked_hint_change(&msg.body);
            if changed_true {
                self.on_locked();
            } else if invalidated {
                let mut locked = false;
                if let Some(mut bus) = self.system.take() {
                    locked = self.query_locked_hint(&mut bus);
                    self.system = Some(bus);
                }
                if locked {
                    self.on_locked();
                }
            }
        }
    }

    fn handle_session_msg(&mut self, msg: DbusMessage) {
        if (msg.interface == "org.xfce.Session.Manager" || msg.interface == XFSM)
            && msg.member == "StateChanged"
        {
            if let Some((_old, next)) = dbus_mini::read_dbus_u32(&msg.body, 0) {
                if let Some((new_st, _)) = dbus_mini::read_dbus_u32(&msg.body, next) {
                    if new_st >= XFSM_SHUTDOWN {
                        self.end("signing out");
                    }
                }
            }
        }
    }

    fn run(mut self) -> i32 {
        sys::install_signal_handlers(&[sys::SIGTERM, sys::SIGINT, sys::SIGHUP]);
        self.setup_session();
        self.setup_logind();

        let mut next_tick = Instant::now() + self.interval;
        while self.reason.is_none() {
            if sys::caught_signal() != 0 {
                self.end("the watcher was stopped");
                break;
            }
            let now = Instant::now();
            if now >= next_tick {
                let st = core::tick(None);
                let still_mine = st.get("on").and_then(Value::as_bool).unwrap_or(false)
                    && st.get("watch_token").and_then(Value::as_str) == Some(self.token.as_str());
                if !still_mine {
                    self.release();
                    break;
                }
                next_tick = Instant::now() + self.interval;
            }

            let wait_ms = next_tick
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(250) as i32;

            let mut pfds = Vec::new();
            let mut idx_sys = None;
            let mut idx_sess = None;
            if let Some(ref b) = self.system {
                idx_sys = Some(pfds.len());
                pfds.push(sys::PollFd {
                    fd: b.as_raw_fd(),
                    events: sys::POLLIN,
                    revents: 0,
                });
            }
            if let Some(ref b) = self.session {
                idx_sess = Some(pfds.len());
                pfds.push(sys::PollFd {
                    fd: b.as_raw_fd(),
                    events: sys::POLLIN,
                    revents: 0,
                });
            }

            if pfds.is_empty() {
                std::thread::sleep(Duration::from_millis(wait_ms.max(10) as u64));
                continue;
            }
            let rc = sys::poll_fds(&mut pfds, wait_ms.max(10));
            if rc <= 0 {
                continue;
            }
            if let Some(i) = idx_sys {
                if pfds[i].revents != 0 {
                    let msgs = self
                        .system
                        .as_mut()
                        .and_then(|b| b.poll_incoming().ok())
                        .unwrap_or_default();
                    for m in msgs {
                        self.handle_system_msg(m);
                        if self.reason.is_some() {
                            break;
                        }
                    }
                }
            }
            if self.reason.is_some() {
                break;
            }
            if let Some(i) = idx_sess {
                if pfds[i].revents != 0 {
                    let msgs = self
                        .session
                        .as_mut()
                        .and_then(|b| b.poll_incoming().ok())
                        .unwrap_or_default();
                    for m in msgs {
                        self.handle_session_msg(m);
                        if self.reason.is_some() {
                            break;
                        }
                    }
                }
            }
        }
        self.release();
        0
    }
}

impl Drop for GuardLoop {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn watch_loop(token: &str) -> i32 {
    i18n::reload_active_locale();
    sys::set_parent_death_sigterm();
    if let Ok(sup_s) = env::var("NFUA_GAMEMODE_SUPERVISOR") {
        if let Ok(sup) = sup_s.parse::<u32>() {
            if sys::parent_pid() != sup {
                core::off_if_token(token, "the watcher stopped");
                return 0;
            }
        }
    }
    GuardLoop::new(token.to_string()).run()
}

// ------------------------------------------------------------------ --auto

pub fn auto_pid_path() -> PathBuf {
    core::runtime_dir().join("auto.pid")
}

pub fn auto_lock_path() -> PathBuf {
    core::runtime_dir().join("auto.lock")
}

pub fn auto_running() -> Option<u32> {
    let raw = fs::read_to_string(auto_pid_path()).ok()?;
    let pid = raw.trim().parse::<u32>().ok()?;
    if pid > 0 && sys::alive(pid) {
        Some(pid)
    } else {
        None
    }
}

pub fn auto_stop() {
    if let Some(pid) = auto_running() {
        let _ = sys::send_signal(pid, sys::SIGTERM);
    }
}

struct AutoScan {
    known: HashMap<u32, String>,
    game: BTreeSet<u32>,
}

impl AutoScan {
    fn new() -> Self {
        Self {
            known: HashMap::new(),
            game: BTreeSet::new(),
        }
    }

    fn games(&mut self) -> BTreeSet<u32> {
        if core::test_root().is_some() {
            return core::processes(false)
                .into_iter()
                .filter(|(_, v)| v.game && !core::is_game_helper(&v.comm, &v.argv))
                .map(|(p, _)| p)
                .collect();
        }
        let uid = sys::real_uid();
        let up = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .unwrap_or(0.0);
        let young = (up - core::YOUNG_S) * sys::clk_tck();

        let (allowlist, blocklist) = core::settings_game_lists();
        let baseline = core::own_env_baseline();
        let mut new_known = HashMap::new();
        if let Ok(rd) = fs::read_dir("/proc") {
            for entry in rd.flatten() {
                let fname = entry.file_name();
                let Some(ns) = fname.to_str() else { continue };
                if !ns.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let Ok(pid) = ns.parse::<u32>() else { continue };
                let Ok(meta) = fs::metadata(format!("/proc/{pid}")) else {
                    continue;
                };
                if meta.uid() != uid {
                    continue;
                }
                let (_, Some(start)) = core::proc_state_and_start(pid) else {
                    continue;
                };
                new_known.insert(pid, start.clone());
                let is_young = start.parse::<f64>().map(|n| n >= young).unwrap_or(true);
                if self.known.get(&pid) == Some(&start) && !is_young {
                    continue;
                }
                let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let raw = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let argv: Vec<String> = raw
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect();
                let env_b = fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
                let exe = fs::read_link(format!("/proc/{pid}/exe"))
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let is_g = core::detect_game(
                    &comm,
                    &argv,
                    &exe,
                    &env_b,
                    (&allowlist, &blocklist),
                    &baseline,
                ) && !core::is_game_helper(&comm, &argv);
                if is_g {
                    self.game.insert(pid);
                } else {
                    self.game.remove(&pid);
                }
            }
        }
        self.game.retain(|p| new_known.contains_key(p));
        self.known = new_known;
        self.game.clone()
    }
}

pub fn auto_main() -> i32 {
    i18n::reload_active_locale();
    let interval_s = env::var("NFUA_GAMEMODE_AUTO_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&v| v > 0.05 && v <= 60.0)
        .unwrap_or(3.0);
    let Ok(Some(_lock)) = sys::FileLock::try_lock(&auto_lock_path()) else {
        return 0;
    };
    let _ = fs::write(auto_pid_path(), std::process::id().to_string());
    sys::install_signal_handlers(&[sys::SIGTERM, sys::SIGINT, sys::SIGHUP]);

    let mut scan = AutoScan::new();
    let mut declined: BTreeSet<u32> = BTreeSet::new();
    let mut was_on = core::read_state()
        .get("on")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    while sys::caught_signal() == 0 {
        if !core::read_settings()
            .get("auto_on")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return 0;
        }
        let games = scan.games();
        let mut on = core::read_state()
            .get("on")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if was_on && !on {
            declined.extend(games.iter().copied());
        }
        declined.retain(|p| games.contains(p));
        let fresh_games = games.iter().any(|p| !declined.contains(p));
        if !on && fresh_games && core::may_act() && core::bench_next(None) != Some("normal") {
            let r = core::on(None, None, false);
            if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
                start_watcher();
                feedback::show(&r, None);
                on = true;
            }
        }
        was_on = on;
        let deadline = Instant::now() + Duration::from_secs_f64(interval_s);
        while Instant::now() < deadline && sys::caught_signal() == 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    0
}

// ------------------------------------------------------------------ --daemon (IPC + resident)

pub fn key_table() -> KeyTable {
    let mut kt = KeyTable::new();
    kt.insert(
        "cpu_mode",
        KeySpec::word("auto", topo::MODES, i18n::tr(core::CPU_MODE_HELP)),
    );
    kt.insert(
        "auto_focus_dnd",
        KeySpec::bool(true, i18n::tr(core::AUTO_FOCUS_DND_HELP)),
    );
    kt.insert(
        "auto_pause_wallpaper",
        KeySpec::bool(true, i18n::tr(core::AUTO_PAUSE_WALLPAPER_HELP)),
    );
    kt.insert(
        "cgroup_freeze",
        KeySpec::bool(crate::freezer::DEFAULT_ENABLED, i18n::tr(core::CGROUP_FREEZE_HELP)),
    );
    kt
}

/// Recover stale `on: true` state on daemon startup when no live watcher process exists:
/// disengage Game Mode and explicitly thaw any `SIGSTOP`-stopped apps.
pub fn recover_stale_on_state() -> bool {
    let st = core::read_state();
    let stale_on = st.get("on").and_then(Value::as_bool).unwrap_or(false)
        && !core::watcher_alive(Some(&st));
    if !stale_on {
        if core::may_act() && !st.get("on").and_then(Value::as_bool).unwrap_or(false) {
            let _ = crate::freezer::reconcile_default_ledger();
        }
        return false;
    }
    if core::may_act() {
        let _ = core::off("watcher missing at daemon start", false);
        let empty_pids = BTreeSet::new();
        let empty_units = BTreeSet::new();
        let _ = core::thaw_stopped_apps(None, None, &empty_pids, &empty_units, &[]);
        let _ = crate::freezer::reconcile_default_ledger();
    }
    true
}

pub fn daemon_main() -> i32 {
    i18n::reload_active_locale();
    let sock = ipc::socket_path(core::APP, false);
    let _inst_lock = match InstanceLock::acquire_app(core::APP) {
        Ok(Some(l)) => l,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{}: lock error: {e}", core::APP);
            return 1;
        }
    };
    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => s,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{}: socket bind error: {e}", core::APP);
            return 1;
        }
    };

    sys::install_signal_handlers(&[sys::SIGTERM, sys::SIGINT, sys::SIGHUP]);
    let _ = recover_stale_on_state();
    let mut locale_watcher = FileWatcher::new(&[i18n::locale_file()]).ok();
    let mut kt = key_table();
    let mut scan = AutoScan::new();
    let mut declined: BTreeSet<u32> = BTreeSet::new();
    let mut focus_declined: BTreeSet<u32> = BTreeSet::new();
    let mut was_on = core::read_state()
        .get("on")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut owned_on = false;
    let mut quit = false;
    let mut next_tick = Instant::now() + Duration::from_secs(2);

    while !quit && sys::caught_signal() == 0 {
        let mut pfds = vec![sys::PollFd {
            fd: server.listener_fd(),
            events: sys::POLLIN,
            revents: 0,
        }];
        if let Some(ref lw) = locale_watcher {
            let lfd = lw.as_raw_fd();
            if lfd >= 0 {
                pfds.push(sys::PollFd {
                    fd: lfd,
                    events: sys::POLLIN,
                    revents: 0,
                });
            }
        }
        for cfd in server.client_fds() {
            pfds.push(sys::PollFd {
                fd: cfd,
                events: sys::POLLIN,
                revents: 0,
            });
        }
        let wait_ms = next_tick
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(250) as i32;
        let _ = sys::poll_fds(&mut pfds, wait_ms.max(10));

        if let Some(ref mut lw) = locale_watcher {
            if !lw.drain_changes().is_empty() {
                i18n::reload_active_locale();
                kt = key_table();
            }
        }

        server.poll_once(|line, _peer| {
            let trimmed = line.trim();
            if trimmed == "QUIT" {
                quit = true;
                return Some("OK".to_string());
            }
            if trimmed == "ON" {
                let r = core::on(None, None, false);
                if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
                    owned_on = true;
                    start_watcher();
                }
                return Some(serde_json::to_string(&r).unwrap_or_else(|_| "{}".into()));
            }
            if trimmed == "OFF" {
                let r = core::off("user", false);
                owned_on = false;
                return Some(serde_json::to_string(&r).unwrap_or_else(|_| "{}".into()));
            }
            if trimmed == "TOGGLE" {
                let r = core::toggle(false);
                owned_on = r.get("on").and_then(Value::as_bool).unwrap_or(false);
                if owned_on {
                    start_watcher();
                }
                return Some(serde_json::to_string(&r).unwrap_or_else(|_| "{}".into()));
            }
            if trimmed == "LIST" {
                return Some(serde_json::to_string(&core::plan(None)).unwrap_or_else(|_| "{}".into()));
            }
            if trimmed == "LIST_GAMES" {
                return Some(
                    serde_json::to_string(&core::list_games()).unwrap_or_else(|_| "{}".into()),
                );
            }
            if trimmed == "RESULTS" {
                return Some(serde_json::to_string(&core::results()).unwrap_or_else(|_| "{}".into()));
            }
            if trimmed == "STATUS" {
                let mut st = core::status();
                if let Some(obj) = st.as_object_mut() {
                    obj.insert("running".into(), json!(true));
                    obj.insert("pid".into(), json!(std::process::id()));
                }
                return Some(serde_json::to_string(&st).unwrap_or_else(|_| "{}".into()));
            }
            cli::serve_hook(
                trimmed,
                &kt,
                || {
                    core::read_settings()
                        .as_object()
                        .cloned()
                        .unwrap_or_default()
                },
                |k, v| {
                    let owned;
                    let val_s = if let Some(s) = v.as_str() {
                        s
                    } else if let Some(b) = v.as_bool() {
                        owned = if b { "true" } else { "false" }.to_string();
                        &owned
                    } else {
                        return Err("expected string or bool".to_string());
                    };
                    core::set_setting(k, val_s).map(|_| ())
                },
                || {
                    core::status()
                        .as_object()
                        .cloned()
                        .unwrap_or_else(Map::new)
                },
            )
        });

        if Instant::now() >= next_tick {
            let st_on = core::read_state()
                .get("on")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if st_on {
                let _ = core::tick(None);
            } else {
                let settings = core::read_settings();
                let auto_on = settings
                    .get("auto_on")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let policy = focus::FocusPolicy::from_settings(&settings);
                if auto_on {
                    let games = scan.games();
                    if was_on && !st_on {
                        declined.extend(games.iter().copied());
                    }
                    declined.retain(|p| games.contains(p));
                    if games.iter().any(|p| !declined.contains(p))
                        && core::may_act()
                        && core::bench_next(None) != Some("normal")
                    {
                        let r = core::on(None, None, false);
                        if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
                            owned_on = true;
                            start_watcher();
                            feedback::show(&r, None);
                        }
                    }
                }
                let st_after = core::read_state()
                    .get("on")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !st_after
                    && core::may_act()
                    && (policy.auto_focus_dnd || policy.auto_pause_wallpaper)
                {
                    let procs = core::processes(true);
                    let windows = x11_probe::window_details();
                    let now = core::now_epoch();
                    focus_declined.retain(|p| procs.contains_key(p));
                    if was_on && !st_after {
                        if let Some(t) =
                            focus::detect_focus_target(&procs, &windows, &settings, false, now)
                        {
                            if let Some(pid) = t.pid {
                                focus_declined.insert(pid);
                            }
                        }
                    }
                    let declined_vec: Vec<u32> = focus_declined.iter().copied().collect();
                    let _ = focus::sync(
                        &procs,
                        &windows,
                        &settings,
                        false,
                        &declined_vec,
                        now,
                    );
                }
            }
            was_on = core::read_state()
                .get("on")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            next_tick = Instant::now() + Duration::from_secs(2);
        }
    }

    if owned_on && core::may_act() {
        let _ = core::off("the daemon stopped", false);
    } else if core::may_act() && focus::read_focus_state().active {
        let _ = focus::disengage();
    }
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn daemon_main_spawns_watcher_and_recovers_stale_on_state() {
        let src = include_str!("guard.rs");
        let daemon = src.split("pub fn daemon_main() -> i32 {").nth(1).unwrap();
        let daemon = &daemon[..daemon.find("#[cfg(test)]").unwrap()];
        assert!(daemon.contains("recover_stale_on_state()"));
        assert!(
            daemon.matches("start_watcher();").count() >= 3,
            "ON, TOGGLE, and auto_on must all spawn start_watcher()"
        );
    }
}
