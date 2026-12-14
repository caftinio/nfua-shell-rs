//! Fail-closed `xsecurelock` lock runner (`--run-locker`), 1:1 port of `lockscreen/locker.py`.
//!
//! Responsibilities:
//! - Checks xsecurelock + helper availability (`authproto_pam`, `auth_x11`, `saver_multiplex`).
//! - Scrubs hostile environment prefixes (`XSECURELOCK_*`, `NFUA_LOCK_*`, `LD_*`, `PAM_WRAPPER*`).
//! - Strictly refuses test-mode locks on `DISPLAY=:0` or empty `DISPLAY`.
//! - Holds single-instance `nfua-lockscreen-locker` flock so two runners never race.
//! - Announces `org.freedesktop.login1.Session.Lock` via `zbus` (rate-limited every 2 s) so shell
//!   flyouts/popups drop their grabs.
//! - Relocks immediately if `xsecurelock` terminates non-zero after the lock was up (fail-closed!).
//! - Honors `SIGUSR2` from the daemon on verified `logind Unlock`, cleanly terminating `xsecurelock`.
//! - Must-lock mode (`until-locked` flag or post-suspend wake detected via `CLOCK_BOOTTIME`):
//!   never gives up, escalating `XSECURELOCK_FORCE_GRAB=1` then `2` for the first 2 attempts.

use crate::settings::{self, APP};
use crate::x11_util::{self, SignalPipe};
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, InstanceLock};
use nfua_common_rs::paths;
use nfua_common_rs::text;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const XSECURELOCK: &str = "/usr/bin/xsecurelock";
pub const HELPERS: &str = "/usr/libexec/xsecurelock";
pub const PAM_SERVICE_PACKAGED: &str = "nfua-lockscreen";
pub const PAM_SERVICE_FALLBACKS: &[&str] = &["login", "system-auth"];
pub const PAM_DIR: &str = "/etc/pam.d";
pub const UI_GRACE_MS: u64 = 10_000;
pub const ANNOUNCE_EVERY_SECS: f64 = 2.0;
pub const FORCE_TRIES: u32 = 2;

const SCRUB_PREFIXES: &[&str] = &[
    "XSECURELOCK_",
    "NFUA_LOCK_",
    "NFUA_LOCKSCREEN_",
    "LD_",
    "PAM_WRAPPER",
];
const TEST_KEEP: &[&str] = &[
    "LD_PRELOAD",
    "PAM_WRAPPER",
    "PAM_WRAPPER_SERVICE_DIR",
    "PAM_WRAPPER_DEBUGLEVEL",
];

/// Resolve the active PAM service file under `pam_dir`: prefer `nfua-lockscreen` regardless
/// of install prefix, falling back to `login` / `system-auth` only when present on disk.
pub fn pam_service_in(pam_dir: &Path) -> Option<&'static str> {
    if pam_dir.join(PAM_SERVICE_PACKAGED).is_file() {
        return Some(PAM_SERVICE_PACKAGED);
    }
    PAM_SERVICE_FALLBACKS
        .iter()
        .copied()
        .find(|&cand| pam_dir.join(cand).is_file())
}

pub fn pam_service() -> &'static str {
    pam_service_in(Path::new(PAM_DIR)).unwrap_or(PAM_SERVICE_PACKAGED)
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

pub fn check_core_in(xsecurelock: &Path, helpers: &Path, pam_dir: &Path) -> Option<String> {
    if !is_executable(xsecurelock) {
        return Some("xsecurelock is not installed (sudo apt install xsecurelock)".to_string());
    }
    for h in ["authproto_pam", "auth_x11", "saver_multiplex"] {
        if !is_executable(&helpers.join(h)) {
            return Some(format!("xsecurelock helper {h} is missing"));
        }
    }
    if pam_service_in(pam_dir).is_none() {
        return Some(format!(
            "PAM service configuration is missing in {} (expected {} or login)",
            pam_dir.display(),
            PAM_SERVICE_PACKAGED
        ));
    }
    None
}

/// Returns `None` when xsecurelock, required helpers, and a valid PAM service exist.
pub fn check_core() -> Option<String> {
    check_core_in(Path::new(XSECURELOCK), Path::new(HELPERS), Path::new(PAM_DIR))
}

/// Native replacement for `touch <ready_file>`: creates/opens the marker with
/// `O_NOFOLLOW | O_CLOEXEC` and updates its mtime/atime via `futimens(2)`.
pub fn touch_ready_file(path: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let rc = unsafe { libc::futimens(file.as_raw_fd(), std::ptr::null()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Core diagnostic JSON object matching `lockscreen/main.py:core_info()`.
pub fn core_info_json(auth_mod: &Path, saver_mod: &Path) -> Value {
    let ver = Command::new("dpkg-query")
        .args(["-W", "-f=${Version}", "xsecurelock"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() { None } else { Some(s) }
        });
    let problem = check_core();
    json!({
        "name": "xsecurelock",
        "version": ver,
        "binary": XSECURELOCK,
        "auth_module": auth_mod.to_string_lossy(),
        "saver_module": saver_mod.to_string_lossy(),
        "authproto": Path::new(HELPERS).join("authproto_pam").to_string_lossy(),
        "pam_service": pam_service(),
        "ok": problem.is_none(),
        "problem": problem,
    })
}

fn shell_single_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// Format the executable `auth_nfua` and `saver_nfua` wrapper scripts for `argv`.
pub fn format_wrapper_scripts(argv: &[String]) -> (String, String) {
    let quoted = if argv.is_empty() {
        shell_single_quote(APP)
    } else {
        argv.iter()
            .map(|a| shell_single_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let auth_script = format!("#!/bin/sh\nexec {quoted} --auth \"$@\"\n");
    let saver_script = format!(
        "#!/bin/sh\n[ -n \"${{NFUA_LOCK_UI_SOCK:-}}\" ] && (umask 077; echo $$ > \"$NFUA_LOCK_UI_SOCK.pid\") 2>/dev/null\nexec {quoted} --saver \"$@\"\n"
    );
    (auth_script, saver_script)
}

/// Ensure thin executable wrapper scripts `auth_nfua` and `saver_nfua` exist in `runtime_dir`
/// pointing to our current `nfua-lockscreen` command (`--auth` / `--saver`), because
/// `xsecurelock` requires `XSECURELOCK_AUTH` and `XSECURELOCK_SAVER` to be bare executables
/// without arguments (and `saver_nfua` writes `<sock>.pid` before exec).
pub fn ensure_xsecurelock_wrappers() -> std::io::Result<(PathBuf, PathBuf)> {
    let argv = paths::self_exec_argv(APP);
    let (auth_script, saver_script) = format_wrapper_scripts(&argv);
    let rdir = settings::runtime_dir();
    let auth_p = rdir.join("auth_nfua");
    let saver_p = rdir.join("saver_nfua");

    write_exec_wrapper(&auth_p, &auth_script)?;
    write_exec_wrapper(&saver_p, &saver_script)?;
    Ok((auth_p, saver_p))
}

fn write_exec_wrapper(path: &Path, content: &str) -> std::io::Result<()> {
    if let Ok(md) = fs::symlink_metadata(path) {
        if md.is_file() && (md.permissions().mode() & 0o777) == 0o700 {
            if let Ok(existing) = fs::read_to_string(path) {
                if existing == content {
                    return Ok(());
                }
            }
        }
    }
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    if let Err(e) = file.write_all(content.as_bytes()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Build the scrubbed environment for `xsecurelock`, matching `locker.py:lock_env()`.
pub fn build_lock_env(
    base: &BTreeMap<String, String>,
    auth_mod: &Path,
    saver_mod: &Path,
    test_mode: bool,
) -> Result<BTreeMap<String, String>, String> {
    let disp = base.get("DISPLAY").map(String::as_str).unwrap_or(":0");
    let disp_base = disp.split('.').next().unwrap_or("");
    if test_mode && (disp_base == ":0" || disp_base.is_empty()) {
        return Err("nfua-lockscreen: test locks never run on the real screen".to_string());
    }

    let mut env_map = BTreeMap::new();
    for (k, v) in base {
        if !SCRUB_PREFIXES.iter().any(|p| k.starts_with(p)) {
            env_map.insert(k.clone(), v.clone());
        }
    }

    if test_mode {
        for &k in TEST_KEEP {
            if let Some(v) = base.get(k) {
                env_map.insert(k.to_string(), v.clone());
            }
        }
        for k in ["NFUA_LOCK_TEST_ACTIVE_VT", "NFUA_LOCK_TEST_POWER_WAIT"] {
            if let Some(v) = base.get(k).filter(|s| !s.is_empty()) {
                env_map.insert(k.to_string(), v.clone());
            }
        }
        if let Some(ap) = base.get("NFUA_LOCK_TEST_AUTHPROTO").filter(|s| !s.is_empty()) {
            env_map.insert("XSECURELOCK_AUTHPROTO".to_string(), ap.clone());
        }
    }

    let cfg = settings::load_config();
    let saver_val = if test_mode {
        base.get("NFUA_LOCK_TEST_SAVER")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| saver_mod.to_string_lossy().into_owned())
    } else {
        saver_mod.to_string_lossy().into_owned()
    };

    let ui_fam = text::resolve_role_family("ui").unwrap_or_else(|| "sans-serif".to_string());
    env_map.insert(
        "XSECURELOCK_AUTH".into(),
        auth_mod.to_string_lossy().into_owned(),
    );
    env_map.insert("XSECURELOCK_SAVER".into(), saver_val);
    env_map.insert("XSECURELOCK_PAM_SERVICE".into(), pam_service().into());
    env_map.insert("XSECURELOCK_DISCARD_FIRST_KEYPRESS".into(), "0".into());
    env_map.insert("XSECURELOCK_BLANK_TIMEOUT".into(), "-1".into());
    env_map.insert("XSECURELOCK_SAVER_STOP_ON_BLANK".into(), "0".into());
    env_map.insert("XSECURELOCK_BURNIN_MITIGATION".into(), "0".into());
    env_map.insert("XSECURELOCK_SHOW_HOSTNAME".into(), "0".into());
    env_map.insert("XSECURELOCK_PASSWORD_PROMPT".into(), "asterisks".into());
    env_map.insert("XSECURELOCK_FONT".into(), format!("{ui_fam}:pixelsize=32"));
    env_map.insert(
        "NFUA_LOCK_UI_SOCK".into(),
        settings::ui_socket_path(Some(disp))
            .to_string_lossy()
            .into_owned(),
    );
    env_map.insert("NFUA_LOCK_IDLE".into(), cfg.signin_idle_seconds.to_string());
    let grace = if test_mode {
        base.get("NFUA_LOCK_TEST_UI_GRACE")
            .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
            .cloned()
            .unwrap_or_else(|| UI_GRACE_MS.to_string())
    } else {
        UI_GRACE_MS.to_string()
    };
    env_map.insert("NFUA_LOCK_UI_GRACE".into(), grace);
    Ok(env_map)
}

pub fn marker_path(pid: u32) -> PathBuf {
    settings::runtime_dir().join(format!("locked-{pid}"))
}

pub fn locking_marker_path(pid: u32) -> PathBuf {
    settings::runtime_dir().join(format!("locking-{pid}"))
}

fn ready_marker_path(pid: u32, attempt: u64) -> PathBuf {
    settings::runtime_dir().join(format!("ready-{pid}-{attempt}"))
}

pub fn until_locked_flag() -> PathBuf {
    settings::runtime_dir().join("until-locked")
}

pub fn ask_until_locked() {
    let f = until_locked_flag();
    let _ = fs::write(&f, format!("{}\n", settings::now_text()));
}

pub fn must_lock_active(started_wall_secs: f64) -> bool {
    let Ok(md) = fs::metadata(until_locked_flag()) else {
        return false;
    };
    let Ok(mt) = md.modified() else {
        return false;
    };
    let secs = mt
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    secs >= started_wall_secs - 5.0
}

fn session_object_path() -> String {
    if let Some(p) = settings::lock_env_var("SESSION_PATH") {
        if p.starts_with("/org/freedesktop/login1/session/") && p.len() > 32 {
            return p;
        }
    }
    if let Ok(sid) = env::var("XDG_SESSION_ID") {
        if !sid.is_empty() {
            return x11_util::logind_session_object_path(&sid);
        }
    }
    "/org/freedesktop/login1/session/auto".to_string()
}

fn set_locked_hint(value: bool) {
    if settings::lock_env_var("NO_LOGIND").is_some() {
        return;
    }
    let obj = session_object_path();
    let bus = match settings::lock_env_var("LOGIND_BUS") {
        Some(ref addr) => zbus::blocking::connection::Builder::address(addr.as_str())
            .and_then(|b| b.build())
            .ok(),
        None => zbus::blocking::Connection::system().ok(),
    };
    if let Some(bus) = bus {
        let _ = bus.call_method(
            Some("org.freedesktop.login1"),
            obj.as_str(),
            Some("org.freedesktop.login1.Session"),
            "SetLockedHint",
            &(value,),
        );
    }
}

fn announce_session_lock() {
    if settings::lock_env_var("NO_LOGIND").is_some() {
        return;
    }
    let obj = session_object_path();
    let bus_addr = settings::lock_env_var("LOGIND_BUS");
    std::thread::spawn(move || {
        let bus = match bus_addr {
            Some(ref addr) => zbus::blocking::connection::Builder::address(addr.as_str())
                .and_then(|b| b.build())
                .ok(),
            None => zbus::blocking::Connection::system().ok(),
        };
        if let Some(conn) = bus {
            let _ = conn.call_method(
                Some("org.freedesktop.login1"),
                obj.as_str(),
                Some("org.freedesktop.login1.Session"),
                "Lock",
                &(),
            );
        }
    });
}

fn finish_unlocked(by: &str) -> i32 {
    let mut patch = Map::new();
    patch.insert("locked".into(), json!(false));
    patch.insert("locking".into(), json!(false));
    patch.insert("last_unlock".into(), json!(settings::now_text()));
    patch.insert("last_unlock_by".into(), json!(by));
    patch.insert("xsecurelock_pid".into(), Value::Null);
    settings::write_state_patch(patch);
    if by == "password" || by == "logind Unlock" {
        settings::clear_was_locked();
    }
    set_locked_hint(false);
    let _ = ipc::ask(
        &settings::daemon_socket_path(),
        "UNLOCKED",
        Duration::from_millis(150),
    );
    0
}

/// Run the fail-closed lock runner (`--run-locker`).
pub fn run_locker(test_mode: bool, max_wait_secs: f64) -> i32 {
    if cfg!(test) {
        eprintln!("{APP}: unit tests never start the locker");
        return 1;
    }
    let _ = i18n::reload_active_locale();
    let sig_pipe = match SignalPipe::install(false, true) {
        Ok(p) => p,
        Err(_) => return 1,
    };

    if !test_mode {
        if let Some(why) = check_core() {
            let mut p = Map::new();
            p.insert("last_error".into(), json!(format!("{} {why}", settings::now_text())));
            settings::write_state_patch(p);
            x11_util::notify_desktop(&format!("Couldn't lock the PC: {why}"));
            return 1;
        }
    }

    let _locker_lock = match InstanceLock::acquire_app(&format!("{APP}-locker")) {
        Ok(Some(l)) => l,
        Ok(None) => return 0, // A locker already holds the screen
        Err(_) => return 1,
    };

    let (auth_mod, saver_mod) = match ensure_xsecurelock_wrappers() {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("{APP}: cannot create wrappers: {e}");
            return 1;
        }
    };

    let base_env: BTreeMap<String, String> = env::vars().collect();
    let env_map = match build_lock_env(&base_env, &auth_mod, &saver_mod, test_mode) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let xsl = if test_mode && !settings::is_packaged_path(None) {
        env::var("NFUA_LOCK_TEST_XSECURELOCK")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| XSECURELOCK.to_string())
    } else {
        XSECURELOCK.to_string()
    };

    let my_pid = std::process::id();
    let up_file = marker_path(my_pid);
    let locking_file = locking_marker_path(my_pid);
    // Write pre-lock marker BEFORE spawning xsecurelock so all grab-holders drop grabs immediately.
    let _ = fs::write(&locking_file, format!("{my_pid}\n"));
    let start = Instant::now();
    let start_wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut slept_at = x11_util::sleep_offset_secs();
    let mut slept = false;
    let mut quick_crashes: u32 = 0;
    let mut ever_locked = false;
    let mut attempt: u64 = 0;
    let mut fails: u32 = 0;
    let mut forced: u32 = 0;
    let mut told = false;
    {
        let mut patch = Map::new();
        patch.insert("locker_pid".into(), json!(my_pid));
        patch.insert("locking".into(), json!(true));
        patch.insert("core".into(), json!("xsecurelock"));
        settings::write_state_patch(patch);
    }

    announce_session_lock();
    let mut last_announce: Option<Instant> = Some(Instant::now());

    let rc = loop {
        if sig_pipe.take_usr2() {
            break finish_unlocked("logind Unlock");
        }
        attempt = attempt.saturating_add(1);
        let ready_file = ready_marker_path(my_pid, attempt);
        let _ = fs::remove_file(&ready_file);
        if !ever_locked {
            let _ = fs::remove_file(&up_file);
        }
        let off = x11_util::sleep_offset_secs();
        if off - slept_at > 1.0 {
            slept_at = off;
            slept = true;
            forced = 0;
        }
        let must = slept || must_lock_active(start_wall);
        let force = must && !ever_locked && forced < FORCE_TRIES;
        let mut run_env = env_map.clone();
        if force {
            forced += 1;
            run_env.insert(
                "XSECURELOCK_FORCE_GRAB".into(),
                if forced == 1 { "1" } else { "2" }.into(),
            );
        }

        let t0 = Instant::now();
        let mut cmd = Command::new(&xsl);
        let self_argv = paths::self_exec_argv(APP);
        cmd.arg("--")
            .args(&self_argv)
            .arg("--touch-ready")
            .arg(&ready_file)
            .env_clear()
            .envs(&run_env)
            .stdin(Stdio::null());
        let mut child: Child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let mut patch = Map::new();
                patch.insert(
                    "last_error".into(),
                    json!(format!("{} cannot spawn xsecurelock: {e}", settings::now_text())),
                );
                settings::write_state_patch(patch);
                let _ = fs::remove_file(&ready_file);
                break 1;
            }
        };
        let child_pid = child.id();
        {
            let mut patch = Map::new();
            patch.insert("xsecurelock_pid".into(), json!(child_pid));
            settings::write_state_patch(patch);
        }

        let mut notified = false;
        let mut unlock_requested = false;
        let exit_status = loop {
            if sig_pipe.take_usr2() {
                unlock_requested = true;
                unsafe {
                    libc::kill(child_pid as libc::pid_t, libc::SIGTERM);
                }
            }
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if !notified && ready_file.exists() {
                        notified = true;
                        let _ = fs::write(&up_file, format!("{my_pid}\n"));
                        if !ever_locked {
                            ever_locked = true;
                            settings::mark_was_locked();
                            let mut patch = Map::new();
                            patch.insert("locked".into(), json!(true));
                            patch.insert("last_lock".into(), json!(settings::now_text()));
                            if told {
                                patch.insert(
                                    "last_error".into(),
                                    json!(format!(
                                        "{} locked after {:.0} s of trying",
                                        settings::now_text(),
                                        start.elapsed().as_secs_f64()
                                    )),
                                );
                            }
                            settings::write_state_patch(patch);
                            set_locked_hint(true);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break child.wait().unwrap_or_else(|_| std::process::ExitStatus::default()),
            }
        };

        let was_up = ready_file.exists() || notified;
        if was_up && !up_file.exists() {
            let _ = fs::write(&up_file, format!("{my_pid}\n"));
        }
        if was_up && !ever_locked {
            ever_locked = true;
            settings::mark_was_locked();
            set_locked_hint(true);
        }
        let _ = fs::remove_file(&ready_file);
        if exit_status.success() {
            break finish_unlocked("password");
        }
        if unlock_requested || sig_pipe.take_usr2() {
            break finish_unlocked("logind Unlock");
        }
        if was_up || ever_locked {
            if t0.elapsed() < Duration::from_secs(5) {
                quick_crashes = quick_crashes.saturating_add(1);
            } else {
                quick_crashes = 0;
            }
            let mut patch = Map::new();
            patch.insert(
                "last_error".into(),
                json!(format!(
                    "{} xsecurelock ended ({:?}) while locked; locked again",
                    settings::now_text(),
                    exit_status.code()
                )),
            );
            settings::write_state_patch(patch);
            let backoff = (0.05 * (1u64 << quick_crashes.min(6)) as f64).min(2.0);
            std::thread::sleep(Duration::from_secs_f64(backoff));
            continue;
        }

        fails = fails.saturating_add(1);
        if last_announce
            .map(|t| t.elapsed().as_secs_f64() >= ANNOUNCE_EVERY_SECS)
            .unwrap_or(true)
        {
            announce_session_lock();
            last_announce = Some(Instant::now());
        }
        let waited = start.elapsed().as_secs_f64();
        if must {
            if !told && waited >= max_wait_secs {
                told = true;
                let msg = format!(
                    "could not lock yet: another program holds the keyboard or mouse (rc {:?}); still trying (lock before sleep)",
                    exit_status.code()
                );
                let mut patch = Map::new();
                patch.insert("last_error".into(), json!(format!("{} {msg}", settings::now_text())));
                settings::write_state_patch(patch);
                eprintln!("{APP}: NOT LOCKED: {msg}");
                x11_util::notify_desktop(
                    i18n::tr("The PC is NOT locked yet: another program holds the keyboard or mouse. It locks as soon as that ends."),
                );
            }
            let backoff = (0.25 * (1u64 << fails.saturating_sub(1).min(3)) as f64).min(2.0);
            std::thread::sleep(Duration::from_secs_f64(backoff));
            continue;
        }
        if waited < max_wait_secs {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let mut patch = Map::new();
        patch.insert("locking".into(), json!(false));
        patch.insert("locked".into(), json!(false));
        patch.insert("xsecurelock_pid".into(), Value::Null);
        patch.insert(
            "last_error".into(),
            json!(format!(
                "{} could not lock: another program holds the keyboard or mouse (rc {:?})",
                settings::now_text(),
                exit_status.code()
            )),
        );
        settings::write_state_patch(patch);
        x11_util::notify_desktop(
            i18n::tr("Couldn't lock the PC: another program holds the keyboard or mouse."),
        );
        break 1;
    };

    let _ = fs::remove_file(&locking_file);
    let _ = fs::remove_file(&up_file);
    if must_lock_active(start_wall) {
        let _ = fs::remove_file(until_locked_flag());
    }
    rc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_wrapper_scripts_multicall_and_symlink() {
        let (auth_multi, saver_multi) = format_wrapper_scripts(&[
            "/usr/lib/nfua-os/nfua-shell-bin".into(),
            "nfua-lockscreen".into(),
        ]);
        assert_eq!(
            auth_multi,
            "#!/bin/sh\nexec '/usr/lib/nfua-os/nfua-shell-bin' 'nfua-lockscreen' --auth \"$@\"\n"
        );
        assert!(saver_multi.contains(
            "exec '/usr/lib/nfua-os/nfua-shell-bin' 'nfua-lockscreen' --saver \"$@\"\n"
        ));

        let (auth_sym, saver_sym) =
            format_wrapper_scripts(&["/home/u/.local/bin/nfua-lockscreen".into()]);
        assert_eq!(
            auth_sym,
            "#!/bin/sh\nexec '/home/u/.local/bin/nfua-lockscreen' --auth \"$@\"\n"
        );
        assert!(saver_sym.contains("exec '/home/u/.local/bin/nfua-lockscreen' --saver \"$@\"\n"));

        let (auth_quote, _) = format_wrapper_scripts(&["/tmp/a'b/nfua-lockscreen".into()]);
        assert_eq!(
            auth_quote,
            "#!/bin/sh\nexec '/tmp/a'\\''b/nfua-lockscreen' --auth \"$@\"\n"
        );
    }

    #[test]
    fn test_write_exec_wrapper_creates_mode_0700_atomically() {
        let dir = env::temp_dir().join(format!("nfua-lock-wrap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("auth_nfua");
        let body = "#!/bin/sh\nexec /bin/true\n";
        write_exec_wrapper(&target, body).unwrap();
        let md = fs::symlink_metadata(&target).unwrap();
        assert!(md.is_file());
        assert_eq!(md.permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::read_to_string(&target).unwrap(), body);
        // Re-writing identical content is a clean no-op.
        write_exec_wrapper(&target, body).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_pam_service_resolution_and_check_core_fail_closed() {
        let dir = env::temp_dir().join(format!("nfua-lock-pam-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("xsecurelock");
        let helpers = dir.join("helpers");
        let pam = dir.join("pam.d");
        fs::create_dir_all(&helpers).unwrap();
        fs::create_dir_all(&pam).unwrap();
        for p in [
            bin.clone(),
            helpers.join("authproto_pam"),
            helpers.join("auth_x11"),
            helpers.join("saver_multiplex"),
        ] {
            fs::write(&p, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Empty pam.d fails closed (never falls back to missing xfce4-screensaver).
        assert_eq!(pam_service_in(&pam), None);
        assert!(check_core_in(&bin, &helpers, &pam).is_some());

        // Fallback to login when nfua-lockscreen is absent.
        fs::write(pam.join("login"), b"@include common-auth\n").unwrap();
        assert_eq!(pam_service_in(&pam), Some("login"));
        assert_eq!(check_core_in(&bin, &helpers, &pam), None);

        // Dedicated nfua-lockscreen always takes precedence.
        fs::write(pam.join("nfua-lockscreen"), b"@include common-auth\n").unwrap();
        assert_eq!(pam_service_in(&pam), Some("nfua-lockscreen"));
        assert_eq!(check_core_in(&bin, &helpers, &pam), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_env_scrubs_nfua_lockscreen_prefix_and_native_touch_rejects_symlink() {
        let mut base = BTreeMap::new();
        base.insert("DISPLAY".into(), ":105".into());
        base.insert("HOME".into(), "/tmp".into());
        base.insert("NFUA_LOCKSCREEN_EXTRA".into(), "evil".into());
        base.insert("NFUA_LOCK_OVERRIDE".into(), "evil2".into());
        let env = build_lock_env(&base, Path::new("/tmp/a"), Path::new("/tmp/s"), true).unwrap();
        assert!(!env.contains_key("NFUA_LOCKSCREEN_EXTRA"));
        assert!(!env.contains_key("NFUA_LOCK_OVERRIDE"));

        let dir = env::temp_dir().join(format!("nfua-lock-touch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("ready");
        touch_ready_file(&marker).unwrap();
        assert!(marker.is_file());
        assert_eq!(fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777, 0o600);
        // Symlink target MUST be refused (O_NOFOLLOW).
        let target = dir.join("victim");
        let link = dir.join("symlink_ready");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(touch_ready_file(&link).is_err());
        assert!(!target.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
