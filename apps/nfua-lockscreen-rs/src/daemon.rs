//! Resident fail-closed lock screen daemon (`--daemon`) & `--status` metadata builder.
//!
//! 1:1 contract parity with `nfua-lockscreen/lockscreen/main.py`
//! and `nfua-lockscreend-rs`.

use crate::idle_inhibit::IdleInhibitor;
use crate::locker;
use crate::settings::{self, APP, VERSION};
use crate::x11_util::{self, SignalPipe, XGrabProbe, XssIdleProbe};
use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::connection::Builder as ConnBuilder;
use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath};

const SLEEP_WHY: &str = "Lock the screen before the PC sleeps";
const SLEEP_WAIT_DEFAULT: f64 = 4.5;
const SLEEP_WAIT_MAX: f64 = 8.0;
const DBUS_NAME: &str = "io.github.nfuaos.LockScreen";
const DBUS_PATH: &str = "/io/github/nfuaos/LockScreen";

pub fn daemon_pid() -> Option<u32> {
    if cfg!(test) {
        return None;
    }
    ipc::lock_pid(APP)
}

pub fn locker_pid() -> Option<u32> {
    if cfg!(test) {
        return None;
    }
    ipc::lock_pid(&format!("{APP}-locker"))
}

pub fn ui_state_status() -> Value {
    let p = settings::ui_state_path();
    let Ok(txt) = fs::read_to_string(&p) else {
        return Value::Null;
    };
    let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&txt) else {
        return Value::Null;
    };
    obj.remove("rects");
    let alive = obj
        .get("pid")
        .and_then(Value::as_u64)
        .map(|pid| pid > 0 && x11_util::proc_alive(pid as u32))
        .unwrap_or(false);
    if alive {
        Value::Object(obj)
    } else {
        Value::Null
    }
}

/// Extra fields merged into `--status` JSON (1:1 with `lockscreen/main.py:status_extra`).
pub fn status_extra_map() -> Map<String, Value> {
    let st = settings::read_state();
    let lp = locker_pid();
    let installed = fs::read_to_string(settings::install_state_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("installed").cloned())
        .unwrap_or(Value::Null);
    let rdir = settings::runtime_dir();
    let core = locker::core_info_json(&rdir.join("auth_nfua"), &rdir.join("saver_nfua"));

    let mut m = Map::new();
    m.insert("version".into(), json!(VERSION));
    m.insert("core".into(), core);
    m.insert("locked".into(), json!(lp.is_some()));
    m.insert("locker_pid".into(), json!(lp));
    m.insert(
        "last_lock".into(),
        st.get("last_lock").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "last_unlock".into(),
        st.get("last_unlock").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "last_unlock_by".into(),
        st.get("last_unlock_by").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "last_error".into(),
        st.get("last_error").cloned().unwrap_or(Value::Null),
    );
    m.insert("ui".into(), ui_state_status());
    m.insert("installed".into(), installed);
    m.insert("packaged".into(), json!(settings::is_packaged_path(None)));
    m.insert("lock_before_sleep".into(), json!(settings::wakeup_password()));
    m.insert(
        "lock_before_sleep_from".into(),
        json!(settings::power_config_path().to_string_lossy()),
    );
    m.insert(
        "config_file".into(),
        json!(settings::config_path().to_string_lossy()),
    );
    m
}

pub fn lock_marker_is_up_in(dir: &Path, lp: Option<u32>) -> bool {
    let uid = paths::effective_uid();
    if let Some(pid) = lp {
        if x11_util::proc_alive(pid) && dir.join(format!("locked-{pid}")).exists() {
            return true;
        }
    }
    if lockwatch::dir_has_verified_locked_marker(dir, uid) {
        return true;
    }
    let legacy = dir.join("locked");
    if let Ok(txt) = fs::read_to_string(&legacy) {
        if let Ok(pid) = txt.trim().parse::<u32>() {
            return x11_util::proc_alive(pid);
        }
    }
    false
}

/// Strictly match a logind session signal path against our own resolved session path (fail-closed).
pub fn is_our_session_signal(expected_path: Option<&str>, sig_path: &str) -> bool {
    match expected_path {
        Some(exp) if !exp.is_empty() => exp == sig_path,
        _ => false,
    }
}

/// Strictly match a logind signal's D-Bus sender against the verified unique owner of `org.freedesktop.login1`.
pub fn is_authorized_logind_sender(expected_owner: Option<&str>, sender: Option<&str>) -> bool {
    match (expected_owner, sender) {
        (Some(exp), Some(snd)) if !exp.is_empty() && !snd.is_empty() => exp == snd,
        _ => false,
    }
}

/// Check that a `NameOwnerChanged` signal genuinely originated from the bus daemon.
pub fn is_dbus_daemon_sender(sender: Option<&str>) -> bool {
    sender == Some("org.freedesktop.DBus")
}

const MAX_SCREENSAVER_INHIBITORS: usize = 256;

#[derive(Clone, Debug)]
struct ScreenSaverInhibitor {
    sender: String,
    _app: String,
    _reason: String,
}

const PROBE_RETRY_BASE_MS: u64 = 250;
const PROBE_RETRY_MAX_MS: u64 = 2_000;

enum ProbeSlot<P = XGrabProbe> {
    Uninit,
    Available(Box<P>),
    RetryAfter { next_try: Instant, attempts: u32 },
}

impl<P> ProbeSlot<P> {
    /// Fail-closed grab verification with bounded-backoff retry on transient probe open failures.
    fn verify_with(
        &mut self,
        now: Instant,
        open_fn: impl FnOnce() -> Option<P>,
        held_fn: impl FnOnce(&P) -> (bool, bool),
    ) -> bool {
        let should_open = match *self {
            ProbeSlot::Uninit => true,
            ProbeSlot::RetryAfter { next_try, .. } => now >= next_try,
            ProbeSlot::Available(_) => false,
        };
        if should_open {
            let prev_attempts = match *self {
                ProbeSlot::RetryAfter { attempts, .. } => attempts,
                _ => 0,
            };
            match open_fn() {
                Some(p) => *self = ProbeSlot::Available(Box::new(p)),
                None => {
                    let attempts = prev_attempts.saturating_add(1);
                    let shift = attempts.saturating_sub(1).min(4);
                    let backoff_ms = (PROBE_RETRY_BASE_MS << shift).min(PROBE_RETRY_MAX_MS);
                    *self = ProbeSlot::RetryAfter {
                        next_try: now + Duration::from_millis(backoff_ms),
                        attempts,
                    };
                    return false;
                }
            }
        }
        match self {
            ProbeSlot::Available(probe) => {
                let (kbd, ptr) = held_fn(probe);
                kbd && ptr
            }
            ProbeSlot::Uninit | ProbeSlot::RetryAfter { .. } => false,
        }
    }
}

struct LockCoordinator {
    started: Instant,
    session_bus: Mutex<Option<Connection>>,
    session_path: Mutex<Option<String>>,
    logind_owner: Mutex<Option<String>>,
    sleep_fd: Mutex<Option<ZOwnedFd>>,
    sleep_wait: Mutex<f64>,
    probe: Mutex<ProbeSlot>,
    sleeping: AtomicBool,
    sleep_missed: AtomicBool,
    idle_inhibited: AtomicBool,
    lock_triggers: AtomicU64,
    unlock_triggers: AtomicU64,
    last_reason: Mutex<String>,
    last_error: Mutex<Option<String>>,
    ss_inhibitors: Mutex<HashMap<u32, ScreenSaverInhibitor>>,
    ss_next_cookie: AtomicU32,
    #[cfg(test)]
    isolated_dir: Option<PathBuf>,
}

impl LockCoordinator {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            session_bus: Mutex::new(None),
            session_path: Mutex::new(None),
            logind_owner: Mutex::new(None),
            sleep_fd: Mutex::new(None),
            sleep_wait: Mutex::new(SLEEP_WAIT_DEFAULT),
            probe: Mutex::new(ProbeSlot::Uninit),
            sleeping: AtomicBool::new(false),
            sleep_missed: AtomicBool::new(false),
            idle_inhibited: AtomicBool::new(false),
            lock_triggers: AtomicU64::new(0),
            unlock_triggers: AtomicU64::new(0),
            last_reason: Mutex::new(String::new()),
            last_error: Mutex::new(None),
            ss_inhibitors: Mutex::new(HashMap::new()),
            ss_next_cookie: AtomicU32::new(1),
            #[cfg(test)]
            isolated_dir: None,
        }
    }

    #[cfg(test)]
    fn new_isolated(dir: PathBuf) -> Self {
        let mut s = Self::new();
        s.isolated_dir = Some(dir);
        s
    }

    fn write_state_patch(&self, patch: Map<String, Value>) {
        #[cfg(test)]
        if let Some(ref d) = self.isolated_dir {
            let _ = config::merge_write(&d.join("state.json"), &patch, &[], true);
            return;
        }
        settings::write_state_patch(patch);
    }

    fn read_state(&self) -> Map<String, Value> {
        #[cfg(test)]
        if let Some(ref d) = self.isolated_dir {
            return config::read(&d.join("state.json"));
        }
        settings::read_state()
    }

    fn effective_runtime_dir(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(ref d) = self.isolated_dir {
            return d.clone();
        }
        settings::runtime_dir()
    }

    fn effective_locker_pid(&self) -> Option<u32> {
        #[cfg(test)]
        if self.isolated_dir.is_some() {
            return None;
        }
        locker_pid()
    }

    fn record_error(&self, msg: &str) {
        let stamped = format!("{} {msg}", settings::now_text());
        *self
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(stamped.clone());
        let mut patch = Map::new();
        patch.insert("last_error".into(), json!(stamped));
        self.write_state_patch(patch);
    }

    fn lock_verified(&self) -> bool {
        let lp = self.effective_locker_pid();
        if !lock_marker_is_up_in(&self.effective_runtime_dir(), lp) {
            return false;
        }
        let st = self.read_state();
        if let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) {
            if xpid == 0 || !x11_util::proc_alive(xpid as u32) {
                return false;
            }
        }
        #[cfg(test)]
        if self.isolated_dir.is_some() {
            return true;
        }
        let test_mode = settings::lock_env_var("TEST_LOCK").as_deref() == Some("1");
        let want_probe = !test_mode || settings::lock_env_var("PROBE_GRABS").as_deref() == Some("1");
        if want_probe {
            let mut slot = self.probe.lock().unwrap_or_else(|e| e.into_inner());
            return slot.verify_with(Instant::now(), || XGrabProbe::open(None), |p| p.held());
        }
        true
    }

    fn ui_ready(&self) -> bool {
        let st = settings::read_state();
        let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) else {
            return settings::lock_env_var("TEST_LOCK").as_deref() == Some("1");
        };
        let ui_st = config::read(&settings::ui_state_path());
        let Some(upid) = ui_st.get("pid").and_then(Value::as_u64) else {
            return false;
        };
        let upid32 = upid as u32;
        if !x11_util::proc_alive(upid32) {
            return false;
        }
        let cmd_ok = x11_util::proc_cmdline_bytes(upid32)
            .map(|b| {
                let s = String::from_utf8_lossy(&b);
                s.contains("lockui.py") || s.contains("nfua-lockscreen")
            })
            .unwrap_or(false);
        cmd_ok
            && x11_util::proc_descends(upid32, xpid as u32, 6)
            && settings::ui_socket_path(None).exists()
    }

    fn end_ineffective_lock(&self) -> bool {
        let lp = locker_pid();
        if !lock_marker_is_up_in(&settings::runtime_dir(), lp) || self.lock_verified() {
            return false;
        }
        let st = settings::read_state();
        let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) else {
            return false;
        };
        let xpid32 = xpid as u32;
        if xpid32 <= 1 || !x11_util::proc_argv_basename_is(xpid32, "xsecurelock", 2) {
            return false;
        }
        unsafe { libc::kill(xpid32 as libc::pid_t, libc::SIGTERM) == 0 }
    }

    fn set_session_bus(&self, bus: Option<Connection>) {
        *self
            .session_bus
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = bus;
    }

    fn emit_locking(&self) {
        let bus = self
            .session_bus
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(bus) = bus {
            let _ = bus.emit_signal(
                None::<&str>,
                DBUS_PATH,
                DBUS_NAME,
                "Locking",
                &(),
            );
            let _ = bus.emit_signal(
                None::<&str>,
                "/org/freedesktop/ScreenSaver",
                "org.freedesktop.ScreenSaver",
                "ActiveChanged",
                &(true,),
            );
            let _ = bus.emit_signal(
                None::<&str>,
                "/ScreenSaver",
                "org.freedesktop.ScreenSaver",
                "ActiveChanged",
                &(true,),
            );
        }
    }

    fn emit_active_changed(&self, active: bool) {
        let bus = self
            .session_bus
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(bus) = bus {
            let _ = bus.emit_signal(
                None::<&str>,
                "/org/freedesktop/ScreenSaver",
                "org.freedesktop.ScreenSaver",
                "ActiveChanged",
                &(active,),
            );
            let _ = bus.emit_signal(
                None::<&str>,
                "/ScreenSaver",
                "org.freedesktop.ScreenSaver",
                "ActiveChanged",
                &(active,),
            );
        }
    }

    fn trigger_lock(&self, reason: &str, must: bool) -> bool {
        self.lock_triggers.fetch_add(1, Ordering::Relaxed);
        *self
            .last_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reason.to_string();
        // Announce pre-lock signals BEFORE spawning --run-locker so grab-holders drop grabs.
        self.emit_locking();
        if must {
            locker::ask_until_locked();
        }
        let mut patch = Map::new();
        patch.insert("last_lock".into(), json!(settings::now_text()));
        patch.insert("last_lock_reason".into(), json!(reason));
        self.write_state_patch(patch);

        let sp = self
            .session_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if paths::in_test() {
            if let Some(cmd_str) = settings::lock_env_var("LOCKER_CMD") {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", &cmd_str])
                    .env("NFUA_LOCKSCREEN_LOCK_REASON", reason)
                    .env("NFUA_LOCKSCREEN_MUST_LOCK", if must { "1" } else { "0" })
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Some(ref s) = sp {
                    cmd.env("NFUA_LOCKSCREEN_SESSION_PATH", s);
                }
                return paths::spawn_reaped(&mut cmd).is_ok();
            }
        }

        if settings::in_hidden_test() {
            self.record_error("test mode without NFUA_LOCKSCREEN_LOCKER_CMD");
            return false;
        }

        if locker_pid().is_some() {
            return true;
        }

        let mut cmd = paths::self_command(APP);
        cmd.arg("--run-locker")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ref s) = sp {
            cmd.env("NFUA_LOCKSCREEN_SESSION_PATH", s);
        }
        paths::spawn_reaped(&mut cmd).is_ok()
    }

    fn trigger_unlock(&self, reason: &str) {
        self.unlock_triggers.fetch_add(1, Ordering::Relaxed);
        if let Some(pid) = locker_pid() {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGUSR2);
            }
        }
        let mut patch = Map::new();
        patch.insert("last_unlock".into(), json!(settings::now_text()));
        patch.insert("last_unlock_by".into(), json!(reason));
        self.write_state_patch(patch);
        self.emit_active_changed(false);
    }

    fn take_sleep_inhibitor(&self, bus: &Connection) {
        let mut guard = self.sleep_fd.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return;
        }
        match bus.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("sleep", APP, SLEEP_WHY, "delay"),
        ) {
            Ok(reply) => {
                if let Ok(fd) = reply.body().deserialize::<ZOwnedFd>() {
                    *guard = Some(fd);
                }
            }
            Err(e) => {
                drop(guard);
                self.record_error(&format!("sleep delay inhibitor unavailable: {e}"));
            }
        }
    }

    fn release_sleep_inhibitor(&self) {
        let mut g = self.sleep_fd.lock().unwrap_or_else(|e| e.into_inner());
        *g = None;
    }

    fn handle_prepare_sleep(&self, going: bool, bus: &Connection) {
        self.sleeping.store(going, Ordering::SeqCst);
        if !going {
            self.release_sleep_inhibitor();
            if self.sleep_missed.swap(false, Ordering::SeqCst) && settings::wakeup_password() {
                self.end_ineffective_lock();
                self.trigger_lock("after waking (lock was not up before sleep)", true);
            }
            self.take_sleep_inhibitor(bus);
            return;
        }
        self.sleep_missed.store(false, Ordering::SeqCst);
        if !settings::wakeup_password() {
            self.release_sleep_inhibitor();
            return;
        }
        if self.lock_verified() {
            self.release_sleep_inhibitor();
            return;
        }
        self.trigger_lock("before sleep", true);
        let has_fd = self
            .sleep_fd
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !has_fd {
            self.sleep_missed
                .store(!self.lock_verified(), Ordering::SeqCst);
            return;
        }
        let budget = *self.sleep_wait.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_secs_f64(budget);
        while Instant::now() < deadline {
            if self.lock_verified() && self.ui_ready() {
                self.release_sleep_inhibitor();
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if self.lock_verified() {
            self.release_sleep_inhibitor();
            return;
        }
        self.sleep_missed.store(true, Ordering::SeqCst);
        let msg = format!(
            "NOT LOCKED before sleep after {budget:.1}s; until-locked remains armed and will retry on wake"
        );
        self.record_error(&msg);
        let _ = i18n::reload_active_locale();
        x11_util::notify_desktop(
            i18n::tr("The PC went to sleep NOT locked: another program held the keyboard or mouse. It locks as soon as it can."),
        );
        self.release_sleep_inhibitor();
    }

    fn add_ss_inhibitor(&self, sender: String, app: String, reason: String) -> Option<u32> {
        let mut g = self
            .ss_inhibitors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if g.len() >= MAX_SCREENSAVER_INHIBITORS {
            return None;
        }
        for _ in 0..=MAX_SCREENSAVER_INHIBITORS {
            let cookie = self.ss_next_cookie.fetch_add(1, Ordering::Relaxed);
            if cookie == 0 || g.contains_key(&cookie) {
                continue;
            }
            g.insert(
                cookie,
                ScreenSaverInhibitor {
                    sender,
                    _app: app,
                    _reason: reason,
                },
            );
            return Some(cookie);
        }
        None
    }

    fn remove_ss_inhibitor(&self, sender: Option<&str>, cookie: u32) {
        let mut g = self
            .ss_inhibitors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let matches = match g.get(&cookie) {
            Some(entry) => entry.sender.is_empty() || Some(entry.sender.as_str()) == sender,
            None => false,
        };
        if matches {
            g.remove(&cookie);
        }
    }

    fn has_active_ss_inhibitor(&self, session_bus: Option<&Connection>) -> bool {
        let senders: HashSet<String> = {
            let g = self
                .ss_inhibitors
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if g.is_empty() {
                return false;
            }
            g.values()
                .map(|v| v.sender.clone())
                .filter(|s| !s.is_empty())
                .collect()
        };
        if let Some(bus) = session_bus {
            let mut dead = HashSet::new();
            for s in senders {
                if let Ok(rep) = bus.call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "NameHasOwner",
                    &(s.as_str(),),
                ) {
                    if let Ok(alive) = rep.body().deserialize::<bool>() {
                        if !alive {
                            dead.insert(s);
                        }
                    }
                }
            }
            if !dead.is_empty() {
                let mut g = self
                    .ss_inhibitors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                g.retain(|_, v| !dead.contains(&v.sender));
                return !g.is_empty();
            }
        }
        !self
            .ss_inhibitors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    fn status_map(&self) -> Map<String, Value> {
        let mut m = status_extra_map();
        m.insert(
            "locked".into(),
            json!(self.lock_verified() || locker_pid().is_some()),
        );
        m.insert(
            "sleep_inhibitor_held".into(),
            json!(self
                .sleep_fd
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()),
        );
        m.insert(
            "sleep_missed".into(),
            json!(self.sleep_missed.load(Ordering::SeqCst)),
        );
        m.insert(
            "idle_inhibited".into(),
            json!(self.idle_inhibited.load(Ordering::Relaxed)),
        );
        m.insert(
            "session_path".into(),
            json!(self
                .session_path
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()),
        );
        m.insert(
            "lock_triggers".into(),
            json!(self.lock_triggers.load(Ordering::Relaxed)),
        );
        m.insert(
            "unlock_triggers".into(),
            json!(self.unlock_triggers.load(Ordering::Relaxed)),
        );
        m.insert(
            "last_lock_reason".into(),
            json!(self
                .last_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()),
        );
        if let Some(ref e) = *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) {
            m.insert("last_error".into(), json!(e));
        }
        m.insert("uptime_s".into(), json!(self.started.elapsed().as_secs()));
        m
    }
}

struct LockScreenIface {
    coord: Arc<LockCoordinator>,
}

#[interface(name = "io.github.nfuaos.LockScreen")]
impl LockScreenIface {
    fn lock(&self) -> bool {
        self.coord.trigger_lock("dbus Lock", false)
    }

    fn get_locked(&self) -> bool {
        self.coord.lock_verified()
    }
}

struct ScreenSaverIface {
    coord: Arc<LockCoordinator>,
}

#[interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaverIface {
    #[zbus(name = "GetActive")]
    fn get_active(&self) -> bool {
        self.coord.lock_verified()
    }

    #[zbus(name = "GetActiveTime")]
    fn get_active_time(&self) -> u32 {
        0
    }

    #[zbus(name = "Lock")]
    fn lock(&self) {
        let _ = self.coord.trigger_lock("ScreenSaver Lock", false);
    }

    #[zbus(name = "SetActive")]
    fn set_active(&self, active: bool) -> bool {
        if active {
            let _ = self.coord.trigger_lock("ScreenSaver SetActive", false);
        }
        self.coord.lock_verified()
    }

    #[zbus(name = "SimulateUserActivity")]
    fn simulate_user_activity(&self) {}

    #[zbus(name = "Inhibit")]
    fn inhibit(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        application_name: String,
        reason_for_inhibit: String,
    ) -> zbus::fdo::Result<u32> {
        let sender = hdr.sender().map(|s| s.as_str().to_string()).unwrap_or_default();
        self.coord
            .add_ss_inhibitor(sender, application_name, reason_for_inhibit)
            .ok_or_else(|| zbus::fdo::Error::LimitsExceeded("too many screensaver inhibitors".into()))
    }

    #[zbus(name = "UnInhibit")]
    fn un_inhibit(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        cookie: u32,
    ) {
        let sender = hdr.sender().map(|s| s.as_str());
        self.coord.remove_ss_inhibitor(sender, cookie);
    }
}

fn query_logind_owner(bus: &Connection) -> Option<String> {
    let rep = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &("org.freedesktop.login1",),
        )
        .ok()?;
    let owner: String = rep.body().deserialize().ok()?;
    let trimmed = owner.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn resolve_logind_session_path(bus: &Connection) -> Option<OwnedObjectPath> {
    let by_sid = env::var("XDG_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .and_then(|sid| {
            bus.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "GetSession",
                &(sid,),
            )
            .ok()
            .and_then(|m| m.body().deserialize::<OwnedObjectPath>().ok())
        });
    if by_sid.is_some() {
        return by_sid;
    }
    bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "GetSessionByPID",
        &(std::process::id(),),
    )
    .ok()
    .and_then(|m| m.body().deserialize::<OwnedObjectPath>().ok())
}

fn connect_logind_bus() -> Option<Connection> {
    if settings::lock_env_var("NO_LOGIND").is_some() {
        return None;
    }
    if let Some(addr) = settings::lock_env_var("LOGIND_BUS") {
        return ConnBuilder::address(addr.as_str())
            .and_then(|b| b.build())
            .ok();
    }
    if settings::in_hidden_test() {
        return None;
    }
    Connection::system().ok()
}

fn spawn_logind_listener(coord: Arc<LockCoordinator>) -> Option<Connection> {
    let Some(bus) = connect_logind_bus() else {
        coord.record_error("logind bus not reachable");
        return None;
    };
    Some(spawn_logind_listener_on(coord, bus))
}

fn spawn_logind_listener_on(coord: Arc<LockCoordinator>, bus: Connection) -> Connection {

    if let Some(sp) = resolve_logind_session_path(&bus) {
        *coord
            .session_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sp.to_string());
    }

    if let Ok(rep) = bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.login1.Manager", "InhibitDelayMaxUSec"),
    ) {
        if let Ok(val) = rep.body().deserialize::<zbus::zvariant::OwnedValue>() {
            if let Ok(usec) = u64::try_from(&val) {
                let budget = ((usec as f64 / 1e6) - 0.5).clamp(0.5, SLEEP_WAIT_MAX);
                *coord.sleep_wait.lock().unwrap_or_else(|e| e.into_inner()) = budget;
            }
        }
    }

    coord.take_sleep_inhibitor(&bus);

    // Subscribe to the connection message stream BEFORE adding rules and querying the
    // initial `org.freedesktop.login1` owner so we never miss a NameOwnerChanged edge.
    let iter = zbus::blocking::MessageIterator::from(&bus);
    let rules = [
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.interface("org.freedesktop.DBus"))
            .and_then(|b| b.member("NameOwnerChanged"))
            .and_then(|b| b.arg(0, "org.freedesktop.login1"))
            .map(|b| b.build())
            .ok(),
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.login1")
            .and_then(|b| b.interface("org.freedesktop.login1.Session"))
            .and_then(|b| b.member("Lock"))
            .map(|b| b.build())
            .ok(),
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.login1")
            .and_then(|b| b.interface("org.freedesktop.login1.Session"))
            .and_then(|b| b.member("Unlock"))
            .map(|b| b.build())
            .ok(),
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.login1")
            .and_then(|b| b.interface("org.freedesktop.login1.Manager"))
            .and_then(|b| b.member("PrepareForSleep"))
            .map(|b| b.build())
            .ok(),
    ];
    for rule in rules.into_iter().flatten() {
        let _ = bus.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "AddMatch",
            &(rule.to_string(),),
        );
    }

    let initial_owner = query_logind_owner(&bus);
    *coord
        .logind_owner
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = initial_owner;

    let b_ret = bus.clone();
    thread::spawn(move || {
        for item in iter {
            let Ok(msg) = item else { break };
            if msg.message_type() != zbus::message::Type::Signal {
                continue;
            }
            let hdr = msg.header();
            let sender = hdr.sender().map(|s| s.as_str());
            let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
            let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
            let path = hdr.path().map(|p| p.as_str()).unwrap_or("");
            match (iface, member) {
                ("org.freedesktop.DBus", "NameOwnerChanged") => {
                    if !is_dbus_daemon_sender(sender) {
                        continue;
                    }
                    if let Ok((name, _old, new_owner)) =
                        msg.body().deserialize::<(String, String, String)>()
                    {
                        if name == "org.freedesktop.login1" {
                            let trimmed = new_owner.trim();
                            let next_owner = if trimmed.is_empty() {
                                None
                            } else {
                                Some(trimmed.to_string())
                            };
                            *coord
                                .logind_owner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = next_owner.clone();
                            coord.release_sleep_inhibitor();
                            if next_owner.is_some() {
                                if coord
                                    .session_path
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .is_none()
                                {
                                    if let Some(sp) = resolve_logind_session_path(&bus) {
                                        *coord
                                            .session_path
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(sp.to_string());
                                    }
                                }
                                if !coord.sleeping.load(Ordering::SeqCst) {
                                    coord.take_sleep_inhibitor(&bus);
                                }
                            }
                        }
                    }
                }
                ("org.freedesktop.login1.Session", "Lock") => {
                    let owner = coord
                        .logind_owner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if !is_authorized_logind_sender(owner.as_deref(), sender) {
                        continue;
                    }
                    let expected = coord
                        .session_path
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if is_our_session_signal(expected.as_deref(), path) {
                        coord.trigger_lock("logind Lock", false);
                    }
                }
                ("org.freedesktop.login1.Session", "Unlock") => {
                    let owner = coord
                        .logind_owner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if !is_authorized_logind_sender(owner.as_deref(), sender) {
                        continue;
                    }
                    let expected = coord
                        .session_path
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if is_our_session_signal(expected.as_deref(), path) {
                        coord.trigger_unlock("logind Unlock");
                    }
                }
                ("org.freedesktop.login1.Manager", "PrepareForSleep") => {
                    let owner = coord
                        .logind_owner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if !is_authorized_logind_sender(owner.as_deref(), sender) {
                        continue;
                    }
                    if let Ok(going) = msg.body().deserialize::<bool>() {
                        coord.handle_prepare_sleep(going, &bus);
                    }
                }
                _ => {}
            }
        }
    });
    b_ret
}

/// Upper bound for one daemon sleep while an idle lock is armed (safety net for missed
/// changes that do not touch a watched file).
const IDLE_SLEEP_CAP_MS: u64 = 300_000;
/// How long before the idle deadline the daemon switches back to fine polling, so the
/// fullscreen / gamepad inhibitor is sampled inside its own 60 s activity window.
const IDLE_FINE_WINDOW_MS: u64 = 60_000;

/// Daemon poll timeout in ms (`-1` = sleep until an fd event).
///
/// With an idle lock armed and the X idle time known, sleep until shortly before the
/// deadline (`threshold - idle - 60 s`, at least `base_ms`, at most 5 min) instead of
/// waking every `base_ms`. A config change still wakes the loop through inotify. Without
/// an explicit `idle_minutes` the Power Options plan can change over D-Bus without a file
/// change, so the sleep is capped at 60 s there (the old cadence).
pub fn daemon_poll_timeout_ms(
    idle_mins: i64,
    pinned_idle: bool,
    x_idle_ms: Option<u64>,
    idle_unit_ms: u64,
    base_ms: libc::c_int,
    need_sleep_retry: bool,
) -> libc::c_int {
    let base = u64::try_from(base_ms.max(1)).unwrap_or(1);
    let mut t: Option<u64> = None;
    if let Some(idle) = x_idle_ms {
        if idle_mins > 0 {
            let threshold = u64::try_from(idle_mins)
                .unwrap_or(0)
                .saturating_mul(idle_unit_ms);
            let wait = threshold
                .saturating_sub(idle)
                .saturating_sub(IDLE_FINE_WINDOW_MS);
            let cap = if pinned_idle { IDLE_SLEEP_CAP_MS } else { 60_000 };
            t = Some(wait.clamp(base, cap.max(base)));
        } else if !pinned_idle {
            t = Some(60_000);
        }
    }
    if need_sleep_retry {
        t = Some(t.map_or(base, |v| v.min(base)));
    }
    match t {
        Some(v) => libc::c_int::try_from(v).unwrap_or(libc::c_int::MAX),
        None => -1,
    }
}

pub fn run_daemon() -> i32 {
    let _ = i18n::reload_active_locale();
    if settings::is_live_session() {
        eprintln!("{APP}: the live session is never locked (--daemon does nothing here)");
        return 0;
    }
    let _lock = match InstanceLock::acquire_app(APP) {
        Ok(Some(l)) => l,
        Ok(None) => {
            eprintln!("{APP}: the daemon already runs (pid {:?})", daemon_pid());
            return 1;
        }
        Err(e) => {
            eprintln!("{APP}: lock error: {e}");
            return 1;
        }
    };

    let sig_pipe = match SignalPipe::install(true, false) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: signal pipe failed: {e}");
            return 1;
        }
    };

    let coord = Arc::new(LockCoordinator::new());

    let session_dbus = ConnBuilder::session()
        .and_then(|b| b.name(DBUS_NAME))
        .map(|b| b.allow_name_replacements(false).replace_existing_names(false))
        .and_then(|b| {
            b.serve_at(
                DBUS_PATH,
                LockScreenIface {
                    coord: Arc::clone(&coord),
                },
            )
        })
        .and_then(|b| {
            b.serve_at(
                "/org/freedesktop/ScreenSaver",
                ScreenSaverIface {
                    coord: Arc::clone(&coord),
                },
            )
        })
        .and_then(|b| {
            b.serve_at(
                "/ScreenSaver",
                ScreenSaverIface {
                    coord: Arc::clone(&coord),
                },
            )
        })
        .and_then(|b| b.build())
        .ok();
    if let Some(ref bus) = session_dbus {
        let _ = bus.request_name("org.freedesktop.ScreenSaver");
    }
    coord.set_session_bus(session_dbus.clone());

    if settings::has_was_locked() {
        coord.trigger_lock("was-locked on startup", true);
    }

    let logind_bus = spawn_logind_listener(Arc::clone(&coord));

    let sock_path = settings::daemon_socket_path();
    let mut server = match LineServer::bind(&sock_path) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("{APP}: socket already served at {}", sock_path.display());
            return 0;
        }
        Err(e) => {
            eprintln!("{APP}: failed to bind socket {}: {e}", sock_path.display());
            return 1;
        }
    };

    let table = settings::key_table();
    let cfg_path = settings::config_path();
    let power_cfg_path = settings::power_config_path();
    let locale_path = i18n::locale_file();
    let mut cfg_watcher = FileWatcher::new(&[cfg_path.clone(), power_cfg_path.clone(), locale_path.clone()]).ok();
    let xss = XssIdleProbe::open();
    let mut idle_inhibitor = IdleInhibitor::new();
    let test_idle_secs = settings::lock_env_var("TEST_LOCK").as_deref() == Some("1")
        && settings::lock_env_var("IDLE_SECONDS").is_some();
    let idle_unit_ms: u64 = if test_idle_secs { 1_000 } else { 60_000 };
    let poll_timeout_ms: libc::c_int = if test_idle_secs { 1_000 } else { 15_000 };

    // Computed once per wakeup (it may ask logind / power over D-Bus) and reused for
    // the next poll timeout.
    let mut pinned_idle = settings::idle_minutes_is_explicit(&cfg_path);
    let mut idle_mins = settings::effective_idle_minutes_on_bus(&cfg_path, logind_bus.as_ref());

    let mut quit = false;
    let mut prev_locked = coord.lock_verified() || locker_pid().is_some();
    while !quit && !sig_pipe.terminated() {
        let mut pfds = vec![
            libc::pollfd {
                fd: sig_pipe.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: server.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        for cfd in server.client_fds() {
            pfds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let watcher_idx = cfg_watcher.as_ref().map(|w| {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });

        let need_sleep_retry = logind_bus.is_some()
            && !coord.sleeping.load(Ordering::SeqCst)
            && coord
                .sleep_fd
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none();
        let timeout = daemon_poll_timeout_ms(
            idle_mins,
            pinned_idle,
            xss.as_ref().map(XssIdleProbe::idle_ms),
            idle_unit_ms,
            poll_timeout_ms,
            need_sleep_retry,
        );

        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
            if sig_pipe.take_usr1() {
                coord.trigger_lock("--lock (SIGUSR1)", false);
            }
            if sig_pipe.terminated() {
                break;
            }
        }

        if let Some(idx) = watcher_idx {
            if pfds[idx].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = cfg_watcher {
                    let changed = w.drain_changes();
                    if changed.contains(&locale_path) {
                        let _ = i18n::reload_active_locale();
                    }
                }
            }
        }

        server.poll_once(|line, pid| {
            if line == "PING" {
                return None;
            }
            let verb = line
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            let mutating = matches!(verb.as_str(), "QUIT" | "SET" | "SETMANY" | "DO");
            if mutating && !paths::in_test() && ipc::peer_is_automation(pid) {
                return Some("ERR refused: automation session may not mutate lockscreen".into());
            }
            if line == "QUIT" {
                quit = true;
                return Some("OK".into());
            }
            if line == "LOCK" {
                let ok = coord.trigger_lock("socket LOCK", false);
                return Some(if ok { "OK".into() } else { "ERR lock failed".into() });
            }
            if line == "UNLOCKED" {
                prev_locked = false;
                coord.emit_active_changed(false);
                return Some("OK".into());
            }
            if let Some(reply) = cli::serve_hook(
                line,
                &table,
                || settings::load_effective_map_on_bus(&cfg_path, logind_bus.as_ref()),
                |k, v| {
                    let mut delta = Map::new();
                    delta.insert(k.to_string(), v);
                    config::merge_write(&cfg_path, &delta, &[], true)
                        .map(|_| ())
                        .map_err(|e| format!("write failed: {e}"))
                },
                || coord.status_map(),
            ) {
                return Some(reply);
            }
            Some("ERR unknown command".into())
        });

        let now_locked = coord.lock_verified() || locker_pid().is_some();
        if prev_locked && !now_locked {
            coord.emit_active_changed(false);
        }
        prev_locked = now_locked;

        if let Some(ref b) = logind_bus {
            if !coord.sleeping.load(Ordering::SeqCst)
                && coord
                    .sleep_fd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none()
            {
                coord.take_sleep_inhibitor(b);
            }
        }

        pinned_idle = settings::idle_minutes_is_explicit(&cfg_path);
        idle_mins = settings::effective_idle_minutes_on_bus(&cfg_path, logind_bus.as_ref());
        if let Some(ref probe) = xss {
            let fresh_pinned = pinned_idle;
            let fresh_idle_mins = idle_mins;
            if fresh_idle_mins > 0 && !coord.lock_verified() {
                let inhibit = idle_inhibitor.check(Instant::now());
                let dbus_inhibited = coord.has_active_ss_inhibitor(session_dbus.as_ref());
                let any_inhibit = inhibit.any() || dbus_inhibited;
                coord.idle_inhibited.store(any_inhibit, Ordering::Relaxed);
                if !any_inhibit && probe.idle_ms() >= (fresh_idle_mins as u64) * idle_unit_ms {
                    let xset_suppressed =
                        !fresh_pinned && settings::xset_suppresses_idle_lock(&power_cfg_path);
                    if !xset_suppressed {
                        coord.trigger_lock(&format!("idle {fresh_idle_mins} min"), true);
                    }
                }
            } else {
                coord.idle_inhibited.store(false, Ordering::Relaxed);
            }
        }
    }

    coord.release_sleep_inhibitor();
    drop(server);
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Child;

    struct ProcChild(Option<Child>);
    impl Drop for ProcChild {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    /// Unit tests never reach the live session, even when `cargo test` inherited the real
    /// `DISPLAY=:0`, `XDG_RUNTIME_DIR=/run/user/<uid>` and session bus.
    #[test]
    fn test_unit_fence_keeps_tests_off_the_live_session() {
        use crate::settings::test_fence;
        let base = test_fence::base_dir();
        assert!(base.starts_with("/tmp"), "{base:?}");
        for k in test_fence::SCRUBBED_ENV {
            assert!(env::var_os(k).is_none(), "{k} must be scrubbed before main");
        }
        assert_eq!(env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from), Some(settings::runtime_dir()));
        assert_eq!(env::var("GIO_USE_VFS").as_deref(), Ok("local"));
        for p in [
            settings::runtime_dir(),
            settings::state_path(),
            settings::daemon_socket_path(),
            settings::ui_socket_path(None),
            settings::ui_socket_path(Some(":0")),
            settings::ui_state_path(),
            locker::until_locked_flag(),
            locker::marker_path(1),
            locker::locking_marker_path(1),
        ] {
            assert!(p.starts_with(&base), "{p:?} escapes the test fence");
            assert!(!p.starts_with("/run"), "{p:?} is under /run");
        }

        for d in [":0", ":0.0", ":1", ":99", "", "localhost:0", "unix:0", ":abc", "host:150"] {
            assert!(!test_fence::is_hidden_test_display(d), "{d:?} must not count as hidden");
        }
        for d in [":100", ":560", ":565.0"] {
            assert!(test_fence::is_hidden_test_display(d), "{d:?} is a hidden test display");
        }
        assert!(XGrabProbe::open(Some(":0")).is_none());
        assert!(crate::idle_inhibit::X11FullscreenProbe::open(Some(":0")).is_none());
        assert_eq!(settings::query_xkb_names(Some(":0")).0, vec!["us".to_string()]);

        assert_eq!(daemon_pid(), None);
        assert_eq!(locker_pid(), None);
        assert_eq!(locker::run_locker(false, 0.1), 1, "the real locker never starts in tests");

        let dir = base.join(format!("trigger-{:?}", thread::current().id()).replace(['(', ')'], ""));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let coord = LockCoordinator::new_isolated(dir.clone());
        assert!(!coord.trigger_lock("unit fence", true), "no locker may be spawned");
        assert_eq!(coord.lock_triggers.load(Ordering::Relaxed), 1);
        assert!(coord.last_error.lock().unwrap().as_deref().unwrap_or("").contains("test mode"));
        assert!(locker::until_locked_flag().starts_with(&base));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_logind_sender_and_dbus_daemon_checks() {
        assert!(!is_authorized_logind_sender(None, Some(":1.5")));
        assert!(!is_authorized_logind_sender(Some(":1.5"), None));
        assert!(!is_authorized_logind_sender(Some(""), Some("")));
        assert!(!is_authorized_logind_sender(Some(":1.5"), Some(":1.99")));
        assert!(is_authorized_logind_sender(Some(":1.5"), Some(":1.5")));
        assert!(is_dbus_daemon_sender(Some("org.freedesktop.DBus")));
        assert!(!is_dbus_daemon_sender(Some(":1.99")));
        assert!(!is_dbus_daemon_sender(None));
    }

    #[test]
    fn test_max_performance_normalizes_and_suppresses_idle_lock() {
        assert_eq!(settings::normalize_power_plan("max-performance"), Some("max-performance"));
        assert_eq!(settings::normalize_power_plan("  Max_Performance "), Some("max-performance"));
        let dir = PathBuf::from(format!("/tmp/nfua-ls-maxperf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let lock_cfg = dir.join("lock.json");
        let power_cfg = dir.join("power.json");
        fs::write(&lock_cfg, "{}").unwrap();
        fs::write(&power_cfg, r#"{"plan":"max-performance"}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, None, false, false),
            0
        );
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, None, true, false),
            0
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_screensaver_inhibit_cookie_and_sender_isolation() {
        let coord = LockCoordinator::new();
        let c1 = coord
            .add_ss_inhibitor(":1.10".into(), "browser".into(), "video".into())
            .expect("cookie 1");
        assert!(c1 > 0);
        assert!(coord.has_active_ss_inhibitor(None));
        // Another sender cannot uninhibit c1
        coord.remove_ss_inhibitor(Some(":1.99"), c1);
        assert!(coord.has_active_ss_inhibitor(None));
        // Original sender uninhibits c1 cleanly
        coord.remove_ss_inhibitor(Some(":1.10"), c1);
        assert!(!coord.has_active_ss_inhibitor(None));
    }

    #[test]
    fn test_logind_listener_and_screensaver_dbus_security() {
        let dir = PathBuf::from(format!("/tmp/nfua-ls-dbus-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("bus");
        let addr = format!("unix:path={}", sock.display());
        let dbus = Command::new("dbus-daemon")
            .args(["--session", &format!("--address={addr}"), "--nofork", "--nopidfile"])
            .env("XDG_RUNTIME_DIR", &dir)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(child) = dbus else {
            let _ = fs::remove_dir_all(&dir);
            return;
        };
        let _dbus_guard = ProcChild(Some(child));
        let dl = Instant::now() + Duration::from_secs(3);
        while !sock.exists() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(sock.exists(), "isolated dbus-daemon did not start");

        struct MockLogin1;
        #[interface(name = "org.freedesktop.login1.Manager")]
        impl MockLogin1 {
            #[zbus(name = "GetSession")]
            fn get_session(&self, _sid: &str) -> OwnedObjectPath {
                OwnedObjectPath::try_from("/org/freedesktop/login1/session/s1").unwrap()
            }
            #[zbus(name = "GetSessionByPID")]
            fn get_session_by_pid(&self, _pid: u32) -> OwnedObjectPath {
                OwnedObjectPath::try_from("/org/freedesktop/login1/session/s1").unwrap()
            }
        }

        let login_conn = ConnBuilder::address(addr.as_str())
            .unwrap()
            .name("org.freedesktop.login1")
            .unwrap()
            .serve_at("/org/freedesktop/login1", MockLogin1)
            .unwrap()
            .build()
            .unwrap();

        let attacker_conn = ConnBuilder::address(addr.as_str())
            .unwrap()
            .build()
            .unwrap();

        let coord = Arc::new(LockCoordinator::new_isolated(dir.clone()));
        *coord.session_path.lock().unwrap() =
            Some("/org/freedesktop/login1/session/s1".to_string());
        let daemon_bus = ConnBuilder::address(addr.as_str())
            .unwrap()
            .serve_at(
                "/org/freedesktop/ScreenSaver",
                ScreenSaverIface {
                    coord: Arc::clone(&coord),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        daemon_bus.request_name("org.freedesktop.ScreenSaver").unwrap();
        let _listener_bus = spawn_logind_listener_on(Arc::clone(&coord), daemon_bus.clone());

        // 1. Spoofed Lock / Unlock / NameOwnerChanged from attacker MUST be ignored.
        let _ = attacker_conn.emit_signal(
            None::<&str>,
            "/org/freedesktop/login1/session/s1",
            "org.freedesktop.login1.Session",
            "Lock",
            &(),
        );
        let _ = attacker_conn.emit_signal(
            None::<&str>,
            "/org/freedesktop/login1/session/s1",
            "org.freedesktop.login1.Session",
            "Unlock",
            &(),
        );
        let _ = attacker_conn.emit_signal(
            None::<&str>,
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            &("org.freedesktop.login1", "", attacker_conn.unique_name().unwrap().as_str()),
        );
        let _ = attacker_conn.emit_signal(
            None::<&str>,
            "/org/freedesktop/login1/session/s1",
            "org.freedesktop.login1.Session",
            "Lock",
            &(),
        );
        thread::sleep(Duration::from_millis(80));
        assert_eq!(coord.lock_triggers.load(Ordering::Relaxed), 0);
        assert_eq!(coord.unlock_triggers.load(Ordering::Relaxed), 0);

        // 2. Real Lock & Unlock from verified owner MUST succeed.
        let _ = login_conn.emit_signal(
            None::<&str>,
            "/org/freedesktop/login1/session/s1",
            "org.freedesktop.login1.Session",
            "Lock",
            &(),
        );
        let _ = login_conn.emit_signal(
            None::<&str>,
            "/org/freedesktop/login1/session/s1",
            "org.freedesktop.login1.Session",
            "Unlock",
            &(),
        );
        let dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl
            && (coord.lock_triggers.load(Ordering::Relaxed) < 1
                || coord.unlock_triggers.load(Ordering::Relaxed) < 1)
        {
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(coord.lock_triggers.load(Ordering::Relaxed), 1);
        assert_eq!(coord.unlock_triggers.load(Ordering::Relaxed), 1);

        // 3. org.freedesktop.ScreenSaver GetActive / Inhibit / UnInhibit / Lock over D-Bus
        let client_conn = ConnBuilder::address(addr.as_str())
            .unwrap()
            .build()
            .unwrap();
        let active: bool = client_conn
            .call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "GetActive",
                &(),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(!active);

        let cookie: u32 = client_conn
            .call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "Inhibit",
                &("chromium", "Playing video"),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(cookie > 0);
        assert!(coord.has_active_ss_inhibitor(Some(&daemon_bus)));

        client_conn
            .call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "UnInhibit",
                &(cookie,),
            )
            .unwrap();
        assert!(!coord.has_active_ss_inhibitor(Some(&daemon_bus)));

        client_conn
            .call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "Lock",
                &(),
            )
            .unwrap();
        assert_eq!(coord.lock_triggers.load(Ordering::Relaxed), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_trigger_lock_emits_locking_and_active_changed_signals() {
        let dir = PathBuf::from(format!("/tmp/nfua-ls-dbus-sig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("bus");
        let addr = format!("unix:path={}", sock.display());
        let dbus = Command::new("dbus-daemon")
            .args(["--session", &format!("--address={addr}"), "--nofork", "--nopidfile"])
            .env("XDG_RUNTIME_DIR", &dir)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(child) = dbus else {
            let _ = fs::remove_dir_all(&dir);
            return;
        };
        let _dbus_guard = ProcChild(Some(child));
        let dl = Instant::now() + Duration::from_secs(3);
        while !sock.exists() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(sock.exists());

        let coord = Arc::new(LockCoordinator::new_isolated(dir.clone()));
        let daemon_bus = ConnBuilder::address(addr.as_str())
            .unwrap()
            .name(DBUS_NAME)
            .unwrap()
            .build()
            .unwrap();
        daemon_bus.request_name("org.freedesktop.ScreenSaver").unwrap();
        coord.set_session_bus(Some(daemon_bus.clone()));

        let watcher_bus = ConnBuilder::address(addr.as_str()).unwrap().build().unwrap();
        let iter = zbus::blocking::MessageIterator::from(&watcher_bus);
        for rule in [
            "type='signal',interface='io.github.nfuaos.LockScreen',member='Locking'",
            "type='signal',interface='org.freedesktop.ScreenSaver',member='ActiveChanged'",
        ] {
            let _ = watcher_bus.call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "AddMatch",
                &(rule,),
            );
        }

        // Emit pre-lock signals directly via emit_locking and unlock via trigger_unlock.
        coord.emit_locking();
        coord.trigger_unlock("password");

        let mut got_locking = false;
        let mut got_active_true = false;
        let mut got_active_false = false;
        let dl = Instant::now() + Duration::from_secs(2);
        for item in iter {
            if Instant::now() >= dl {
                break;
            }
            let Ok(msg) = item else { break };
            if msg.message_type() != zbus::message::Type::Signal {
                continue;
            }
            let hdr = msg.header();
            let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
            let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
            if iface == DBUS_NAME && member == "Locking" {
                got_locking = true;
            } else if iface == "org.freedesktop.ScreenSaver" && member == "ActiveChanged" {
                if let Ok(v) = msg.body().deserialize::<bool>() {
                    if v {
                        got_active_true = true;
                    } else {
                        got_active_false = true;
                    }
                }
            }
            if got_locking && got_active_true && got_active_false {
                break;
            }
        }
        assert!(got_locking, "expected LockScreen.Locking signal");
        assert!(got_active_true, "expected ScreenSaver.ActiveChanged(true) signal");
        assert!(got_active_false, "expected ScreenSaver.ActiveChanged(false) signal");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_slot_fails_closed_and_recovers_after_backoff() {
        let mut slot: ProbeSlot<(bool, bool)> = ProbeSlot::Uninit;
        let t0 = Instant::now();
        // Transient open failure must fail closed (false), NOT latch open.
        assert!(!slot.verify_with(t0, || None, |p| *p));
        // During backoff window it stays fail-closed without calling open_fn.
        let mut called = false;
        assert!(!slot.verify_with(
            t0 + Duration::from_millis(50),
            || {
                called = true;
                Some((true, true))
            },
            |p| *p,
        ));
        assert!(!called, "should respect retry backoff");
        // After backoff elapses, probe recovers and enforces both keyboard & pointer grabs.
        assert!(!slot.verify_with(
            t0 + Duration::from_millis(300),
            || Some((true, false)),
            |p| *p,
        ));
        // Once opened with both grabs held, returns true.
        let mut slot2: ProbeSlot<(bool, bool)> = ProbeSlot::Uninit;
        assert!(!slot2.verify_with(t0, || None, |p| *p));
        assert!(slot2.verify_with(
            t0 + Duration::from_millis(300),
            || Some((true, true)),
            |p| *p,
        ));
    }
}
