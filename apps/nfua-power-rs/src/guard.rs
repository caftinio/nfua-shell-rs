//! Power-button guard (`--guard`, `--guard-check`) and service lifecycle helpers
//! (`--start`, `--restart`, `--quit`) matching `nfua-power/run.py`.

use crate::power::{self, APP, WHO, XFPM};
use nfua_common_rs::{ipc, paths};
use serde_json::json;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const UNIT: &str = "nfua-power";
pub const UNIT_DESCRIPTION: &str = "Power button handler";
pub const GUARD_PREFIX: &str = "nfua-power-guard";
pub const GUARD_DESCRIPTION: &str = "Power button guard (short-lived)";

const ENDING_WORDS: &[&str] = &[
    "exit.target",
    "shutdown.target",
    "reboot.target",
    "poweroff.target",
    "halt.target",
    "kexec.target",
    "app.slice",
    "session.slice",
    "default.target",
];

fn timestamp_ymdhms() -> String {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: Standard POSIX time formatting.
    unsafe {
        libc::gettimeofday(&mut tv, std::ptr::null_mut());
        libc::localtime_r(&tv.tv_sec, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn guard_log(text: &str) {
    let p = power::cache_dir().join("guard.log");
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{} {}", timestamp_ymdhms(), text);
    }
}

pub fn guard_delay() -> f64 {
    power::power_env("GUARD_DELAY")
        .and_then(|s| s.parse::<f64>().ok())
        .map(|v| v.max(0.5))
        .unwrap_or(6.0)
}

pub fn refused_for_ending(detail: &str) -> bool {
    detail.contains("is destructive") && ENDING_WORDS.iter().any(|w| detail.contains(w))
}

pub fn manager_state() -> String {
    if let Some(st) = power::power_env("TEST_MANAGER_STATE") {
        return st;
    }
    if power::in_test() {
        return String::new();
    }
    Command::new("systemctl")
        .args(["--user", "is-system-running"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn session_ending() -> String {
    if manager_state() == "stopping" {
        return "the user manager is stopping (log off / restart / shut down)".into();
    }
    if power::logind_prop_bool(None, "PreparingForShutdown").unwrap_or(false) {
        return "the system is preparing to restart or shut down".into();
    }
    String::new()
}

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

fn notify(icon: &str, text: &str, urgent: bool) {
    if let Some(exe) = power::which("notify-send") {
        let mut cmd = Command::new(exe);
        if urgent {
            cmd.args(["-u", "critical"]);
        }
        let _ = nfua_common_rs::i18n::reload_active_locale();
        let title = crate::ui::tr_power("Power Options");
        cmd.args(["-i", icon, title.as_ref(), text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = paths::spawn_reaped(&mut cmd);
    }
}

pub fn run_guard() -> i32 {
    let argv = paths::self_exec_argv(APP);
    let delay = guard_delay();
    if power::in_test() || power::power_env("GUARD_DETACHED").as_deref() == Some("1") {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep \"$0\"; exec \"$@\"", &delay.to_string()]);
        cmd.args(&argv);
        cmd.arg("--guard-check")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = paths::spawn_reaped(&mut cmd);
        return 0;
    }
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--collect",
        "--quiet",
        &format!("--unit={GUARD_PREFIX}-{ms}"),
        &format!("--description={GUARD_DESCRIPTION}"),
        &format!("--on-active={}s", delay.round() as u64),
        "--timer-property=AccuracySec=100ms",
    ]);
    for key in [
        "DISPLAY",
        "XAUTHORITY",
        "HOME",
        "PATH",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "LANG",
    ] {
        if let Ok(v) = env::var(key) {
            cmd.arg(format!("--setenv={key}={v}"));
        }
    }
    cmd.arg("--");
    cmd.args(&argv);
    cmd.arg("--guard-check");
    match cmd.stdin(Stdio::null()).output() {
        Ok(o) if o.status.success() => 0,
        _ => guard_check(),
    }
}

pub fn guard_check() -> i32 {
    let Some(rows) = power::inhibitors(None) else {
        guard_log("logind not reachable: nothing done");
        return 1;
    };
    if power::keys_holder(Some(&rows), &[WHO]).is_some() {
        return 0;
    }
    if power::keys_holder(Some(&rows), &[XFPM]).is_some() || !power::xfpm_pids().is_empty() {
        return 0;
    }
    let why = session_ending();
    if !why.is_empty() {
        guard_log(&format!(
            "handler stopped while {why}: nothing started (not needed)"
        ));
        return 0;
    }
    if power::in_test() {
        guard_log("handler not holding the power key (test mode: refusing live systemctl)");
        return 1;
    }
    let (ok, detail) = restart_own_unit();
    if ok {
        guard_log(&format!(
            "handler not holding the power key: restarted nfua-power: {detail}"
        ));
        return 0;
    }
    if refused_for_ending(&detail) {
        guard_log(&format!(
            "handler stopped while the session is ending: nothing started ({detail})"
        ));
        return 0;
    }
    if power::which(XFPM).is_none() {
        guard_log(&format!(
            "handler not holding the power key: nfua-power could not be restarted ({detail}) and xfce4-power-manager is not installed"
        ));
        notify(
            "dialog-warning",
            crate::tr_tpl(
                "The power button handler stopped and could not be restarted: the power button now powers off at once. Run: nfua-power --start",
                "Обробник кнопки живлення зупинився, і його не вдалося перезапустити: тепер кнопка живлення одразу вимикає ПК. Виконайте: nfua-power --start",
            ),
            true,
        );
        return 1;
    }
    let res = Command::new("systemd-run")
        .args([
            "--user",
            "--collect",
            "--description=Fallback power manager (started by the Power Options guard)",
            XFPM,
        ])
        .stdin(Stdio::null())
        .output();
    match res {
        Ok(o) if o.status.success() => {
            guard_log("handler not holding the power key: started xfce4-power-manager");
            notify(
                "system-shutdown",
                crate::tr_tpl(
                    "The power button handler stopped. The fallback power manager handles the power button again.",
                    "Обробник кнопки живлення зупинився. Кнопку живлення знову обробляє резервний менеджер живлення.",
                ),
                false,
            );
            0
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if refused_for_ending(&err) {
                guard_log(&format!(
                    "handler stopped while the session is ending: nothing started ({err})"
                ));
                return 0;
            }
            guard_log(&format!(
                "handler not holding the power key: xfce4-power-manager could NOT be started: {err}"
            ));
            notify(
                "dialog-warning",
                crate::tr_tpl(
                    "The power button handler stopped and the fallback power manager could not be started: the power button now powers off at once. Run: nfua-power --start",
                    "Обробник кнопки живлення зупинився, а резервний менеджер живлення не вдалося запустити: тепер кнопка живлення одразу вимикає ПК. Виконайте: nfua-power --start",
                ),
                true,
            );
            1
        }
        Err(e) => {
            guard_log(&format!(
                "handler not holding the power key: xfce4-power-manager could NOT be started: {e}"
            ));
            1
        }
    }
}

fn restart_own_unit() -> (bool, String) {
    let argv = paths::self_exec_argv(APP);
    if power::packaged() {
        match Command::new("systemctl")
            .args(["--user", "restart", &format!("{UNIT}.service")])
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => (true, format!("systemctl --user restart {UNIT}.service")),
            Ok(o) => (
                false,
                String::from_utf8_lossy(&o.stderr).trim().to_string(),
            ),
            Err(e) => (false, e.to_string()),
        }
    } else {
        let exec_stop = format!(
            "ExecStopPost={} --guard",
            argv.iter()
                .map(|s| systemd_quote(s))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--collect",
            &format!("--unit={UNIT}"),
            &format!("--description={UNIT_DESCRIPTION}"),
            "-p",
            "Restart=on-failure",
            "-p",
            "RestartSec=1",
            "-p",
            &exec_stop,
            "-p",
            "StartLimitIntervalSec=60",
            "-p",
            "StartLimitBurst=5",
            "--",
        ]);
        cmd.args(&argv);
        cmd.arg("--daemon");
        match cmd.stdin(Stdio::null()).output() {
            Ok(o) if o.status.success() => (true, format!("systemd-run {UNIT}")),
            Ok(o) => (
                false,
                String::from_utf8_lossy(&o.stderr).trim().to_string(),
            ),
            Err(e) => (false, e.to_string()),
        }
    }
}

fn handler_runs_without_lock() -> bool {
    power::daemon_status(Duration::from_millis(800)).is_some_and(|d| {
        !d.get("inhibitor_held_by_me").and_then(|v| v.as_bool()).unwrap_or(false)
    })
}

pub fn start_or_restart(restart: bool) -> i32 {
    if crate::cooling::in_automation() {
        eprintln!(
            "{APP} {}: refused from an automation session",
            if restart { "--restart" } else { "--start" }
        );
        return 3;
    }
    // A handler that runs but holds no key lock (e.g. it lost its X display and handed the
    // keys back to logind) is replaced, not left alone: `start` alone would be a no-op.
    let restart = restart || handler_runs_without_lock();
    let verb = if restart { "restart" } else { "start" };
    let (ok, detail) = if power::packaged() {
        match Command::new("systemctl")
            .args(["--user", verb, &format!("{UNIT}.service")])
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => (true, format!("systemctl --user {verb} {UNIT}.service")),
            Ok(o) => (
                false,
                String::from_utf8_lossy(&o.stderr).trim().to_string(),
            ),
            Err(e) => (false, e.to_string()),
        }
    } else {
        if restart {
            let _ = quit_handler();
        }
        restart_own_unit()
    };
    if !ok {
        eprintln!("{APP}: {detail}");
        return 1;
    }
    for _ in 0..60 {
        if let Some(d) = power::daemon_status(Duration::from_millis(1500)) {
            if d.get("inhibitor_held_by_me")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                println!(
                    "{}",
                    json!({"started": true, "pid": d.get("pid"), "unit": UNIT})
                );
                return 0;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    eprintln!("{APP}: started ({detail}) but no inhibitor yet");
    1
}

pub fn quit_handler() -> i32 {
    if crate::cooling::in_automation() {
        eprintln!("{APP} --quit: refused from an automation session");
        return 3;
    }
    let s = power::daemon_socket_path();
    let reply = if s.exists() {
        ipc::ask(&s, "QUIT", Duration::from_secs(2))
    } else {
        ipc::AskResult::NoServer
    };
    match reply {
        ipc::AskResult::Reply(r) if r.starts_with("OK") => 0,
        ipc::AskResult::NoServer => {
            eprintln!("{APP}: the handler is not running");
            1
        }
        _ => 1,
    }
}
