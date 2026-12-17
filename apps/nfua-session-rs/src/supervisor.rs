//! Session supervisor: `environment.d`, ordered core services with crash back-off, the XDG
//! autostart scanner and an orderly shutdown.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use nfua_common_rs::{agent_gate, paths};
use serde_json::{json, Value};

use crate::config::{Restart, ServiceOverride, SessionConfig};
use crate::hotkeys::split_command;

// ------------------------------------------------------------------------------ environment.d

/// Variables that belong to this login and are never taken from a file.
const PROTECTED_ENV: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_ID",
    "XDG_SEAT",
    "XDG_VTNR",
    "DBUS_SESSION_BUS_ADDRESS",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "SESSION_MANAGER",
];

/// Prefixes that are never allowed to be overridden from `environment.d/*.conf`.
const PROTECTED_ENV_PREFIXES: &[&str] = &[
    "XDG_",
    "DBUS_",
    "LD_",
    "NFUA_TEST_",
    "NFUA_LOCK",
    "XSECURELOCK_",
];

/// True when `name` is blocked from being set by user `environment.d/*.conf`.
///
/// Automation markers are blocked too: one of them in a sign-in file would turn every program of
/// the desktop into a read-only automation session.
pub fn is_protected_env(name: &str) -> bool {
    PROTECTED_ENV.contains(&name)
        || PROTECTED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
        || is_automation_marker(name)
}

/// A variable that marks an automation session (hashed vendor prefixes or the neutral markers).
pub fn is_automation_marker(name: &str) -> bool {
    agent_gate::is_agent_env_key(name.as_bytes())
        || agent_gate::is_family_env_key(name.as_bytes())
        || name == agent_gate::READONLY_VAR
        || name == agent_gate::LEGACY_VAR
}

/// Sanitize a `PATH` assignment from `environment.d`: refuses empty values and guarantees
/// `/usr/bin` and `/bin` are never stripped.
fn sanitize_path_override(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let mut parts: Vec<String> = raw
        .split(':')
        .map(str::trim)
        .filter(|p| !p.is_empty() && p.starts_with('/'))
        .map(str::to_string)
        .collect();
    if parts.is_empty() {
        return None;
    }
    if !parts.iter().any(|p| p == "/usr/bin") {
        parts.push("/usr/bin".to_string());
    }
    if !parts.iter().any(|p| p == "/bin") {
        parts.push("/bin".to_string());
    }
    Some(parts.join(":"))
}

fn is_env_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn unquote(raw: &str) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut chars = raw.trim().chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None | Some('"'), '\\') => out.extend(chars.next()),
            (_, c) => out.push(c),
        }
    }
    out
}

/// `$NAME`, `${NAME}`, `${NAME:-default}`, `${NAME:+alternative}` and `$$`. Nothing else is
/// special, so no command can ever run.
fn expand(text: &str, look: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
            continue;
        }
        if let Some(body) = rest.strip_prefix('{') {
            // Find the matching brace: the default may hold a nested ${...}.
            let mut depth = 1;
            let end = body.char_indices().find(|(_, c)| {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                depth == 0
            });
            if let Some((end, _)) = end {
                let inner = &body[..end];
                let cut = inner
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(inner.len());
                let (name, op) = inner.split_at(cut);
                let value = look(name).filter(|v| !v.is_empty());
                let replaced = if !is_env_name(name) {
                    None
                } else if op.is_empty() {
                    Some(value.unwrap_or_default())
                } else if let Some(d) = op.strip_prefix(":-") {
                    Some(value.unwrap_or_else(|| expand(d, look)))
                } else {
                    op.strip_prefix(":+")
                        .map(|a| if value.is_some() { expand(a, look) } else { String::new() })
                };
                if let Some(r) = replaced {
                    out.push_str(&r);
                    rest = &body[end + 1..];
                    continue;
                }
            }
            out.push('$');
            continue;
        }
        let len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        if is_env_name(&rest[..len]) {
            out.push_str(&look(&rest[..len]).unwrap_or_default());
            rest = &rest[len..];
        } else {
            out.push('$');
        }
    }
    out.push_str(rest);
    out
}

/// Read every `*.conf` of `dir` in name order. Later files see the values of earlier ones;
/// `base` answers for everything else.
pub fn read_environment_d(
    dir: &Path,
    base: &dyn Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.retain(|p| p.extension().is_some_and(|e| e == "conf"));
    files.sort();
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        let joined = text.replace("\\\n", "");
        for line in joined.lines().map(str::trim) {
            if line.starts_with(['#', ';']) {
                continue;
            }
            let Some((name, raw)) = line.split_once('=') else { continue };
            let name = name.trim();
            if !is_env_name(name) || is_protected_env(name) {
                continue;
            }
            let value = expand(&unquote(raw), &|n| out.get(n).cloned().or_else(|| base(n)));
            if value.contains('\0') {
                continue;
            }
            if name == "PATH" {
                if let Some(safe_path) = sanitize_path_override(&value) {
                    out.insert(name.to_string(), safe_path);
                }
                continue;
            }
            out.insert(name.to_string(), value);
        }
    }
    out
}

// ------------------------------------------------------------------------------ programs

fn is_executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Folders programs are looked up in: `~/.local/bin`, then `$PATH`.
pub fn program_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![paths::home_dir().join(".local/bin")];
    if let Some(p) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&p).filter(|d| d.is_absolute()));
    }
    dirs
}

/// Absolute path of `program`, or `None` when it is not installed.
pub fn find_program(program: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program)).filter(|p| is_executable(p));
    }
    dirs.iter().map(|d| d.join(program)).find(|p| is_executable(p))
}

/// Whether this session runs under automation, read once after `environment.d` was applied.
fn session_is_automation() -> bool {
    static AUTOMATION: OnceLock<bool> = OnceLock::new();
    *AUTOMATION.get_or_init(paths::in_automation)
}

/// Child environment at the desktop spawn boundary: vendor-specific automation variables never
/// reach desktop programs. When this session itself runs under automation the children are
/// marked with the neutral read-only marker instead, so their own gates still hold.
fn scrub_child_env(cmd: &mut Command, automation: bool) {
    cmd.env_remove("NFUA_SHELL_APPLET").env_remove("NFUA_SHELL_APPLET_PID");
    agent_gate::scrub_command(cmd);
    for (k, _) in env::vars_os() {
        if agent_gate::is_family_env_key(std::os::unix::ffi::OsStrExt::as_bytes(k.as_os_str())) {
            cmd.env_remove(k);
        }
    }
    if automation {
        cmd.env(agent_gate::READONLY_VAR, "1");
    }
}

/// Signals whose disposition a child gets back to the default before `exec` (an ignored signal
/// would otherwise be inherited).
const RESET_SIGNALS: [libc::c_int; 12] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGPIPE,
    libc::SIGCHLD,
    libc::SIGALRM,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
];

/// Between `fork` and `exec`: an own session (and with it an own process group the supervisor
/// signals as a whole), an empty signal mask, default signal dispositions, and SIGTERM when the
/// session daemon dies, so nothing outlives a crashed or killed supervisor.
///
/// `PR_SET_PDEATHSIG` follows the thread that forked: every spawn happens on the daemon's one
/// long-lived main thread.
fn isolate_child(cmd: &mut Command) {
    // SAFETY: getpid is async-signal-safe and runs before the fork here.
    let parent = unsafe { libc::getpid() };
    // SAFETY: only async-signal-safe calls between fork and exec; nothing allocates.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 && libc::setpgid(0, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            for sig in RESET_SIGNALS {
                libc::signal(sig, libc::SIG_DFL);
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The supervisor died between fork and prctl: do not start an orphan.
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

/// Start `argv` in its own session and process group without waiting. The pid is reaped by the
/// main loop.
pub fn spawn(argv: &[String], dirs: &[PathBuf], cwd: Option<&Path>) -> io::Result<i32> {
    let Some(program) = argv.first().map(String::as_str).filter(|p| !p.is_empty()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty command"));
    };
    let path = find_program(program, dirs)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{program}: not found")))?;
    let mut cmd = Command::new(path);
    // Multi-call binaries look at argv[0], so it stays what the command says.
    cmd.arg0(program).args(&argv[1..]).stdin(Stdio::null());
    scrub_child_env(&mut cmd, session_is_automation());
    isolate_child(&mut cmd);
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    // Dropping the handle neither kills nor waits.
    cmd.spawn().map(|child| child.id() as i32)
}

/// Make this process the reaper of every orphaned descendant, so a program that forks a worker and
/// exits leaves the worker in our care (and in the logout teardown) instead of init's.
pub fn become_subreaper() -> io::Result<()> {
    // SAFETY: plain prctl on this process.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Children of `parent` according to `proc` (normally `/proc`): the pid and its parent from each
/// `stat` file.
pub fn children_in(proc: &Path, parent: i32) -> Vec<i32> {
    let mut out = Vec::new();
    for e in fs::read_dir(proc).into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        let Ok(stat) = fs::read_to_string(e.path().join("stat")) else { continue };
        // The name may hold spaces and parentheses: the fields start after the last ')'.
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else { continue };
        let ppid = rest.split_whitespace().nth(1).and_then(|p| p.parse::<i32>().ok());
        if ppid == Some(parent) {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out
}

// ------------------------------------------------------------------------------ XDG autostart

/// What happens with an autostart entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Run,
    Skip(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartEntry {
    /// File name, the key user files override system files by.
    pub id: String,
    pub name: String,
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Only hides the entry from menus; it still starts (most system helpers set it).
    pub no_display: bool,
    pub decision: Decision,
}

/// `~/.config/autostart`, then `autostart` below every `$XDG_CONFIG_DIRS` folder.
pub fn autostart_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![paths::xdg_base(paths::XdgKind::Config).join("autostart")];
    let system = env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    dirs.extend(
        env::split_paths(&system)
            .filter(|d| d.is_absolute())
            .map(|d| d.join("autostart")),
    );
    dirs
}

fn desktop_group(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
        } else if inside && !line.starts_with('#') {
            if let Some((k, v)) = line.split_once('=') {
                out.entry(k.trim().to_string()).or_insert_with(|| v.trim().to_string());
            }
        }
    }
    out
}

fn unescape_value(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => out.extend(['\\', other]),
            None => out.push('\\'),
        }
    }
    out
}

/// Split an `Exec` value and drop its field codes (`%f %F %u %U` and the deprecated ones);
/// `%c` is the name, `%k` the file and `%%` a percent sign.
pub fn parse_exec(exec: &str, name: &str, file: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for arg in split_command(&unescape_value(exec))? {
        let mut word = String::new();
        let mut had_code = false;
        let mut chars = arg.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                word.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => word.push('%'),
                Some('c') => word.push_str(name),
                Some('k') => word.push_str(&file.to_string_lossy()),
                Some(c) if "fFuUdDnNvmi".contains(c) => had_code = true,
                Some(other) => word.extend(['%', other]),
                None => word.push('%'),
            }
        }
        if !(had_code && word.is_empty()) {
            out.push(word);
        }
    }
    match out.first() {
        Some(p) if !p.is_empty() => Ok(out),
        _ => Err("empty Exec".into()),
    }
}

fn evaluate(id: &str, file: &Path, desktops: &[String], dirs: &[PathBuf]) -> AutostartEntry {
    // An unreadable user file (or a link to /dev/null) still masks the system one.
    let keys = desktop_group(&fs::read_to_string(file).unwrap_or_default());
    let text = |k: &str| keys.get(k).map(String::as_str).unwrap_or("");
    let truthy = |k: &str| matches!(text(k), "true" | "1");
    let lists_us = |k: &str| {
        text(k)
            .split(';')
            .map(str::trim)
            .any(|d| !d.is_empty() && desktops.iter().any(|o| o == d))
    };
    let name = unescape_value(text("Name"));
    let mut entry = AutostartEntry {
        id: id.to_string(),
        argv: Vec::new(),
        cwd: Some(text("Path")).filter(|p| !p.is_empty()).map(PathBuf::from),
        no_display: truthy("NoDisplay"),
        decision: Decision::Run,
        name,
    };
    let exec = parse_exec(text("Exec"), &entry.name, file);
    // The previous desktop's own switch: an entry the user turned on there starts even when its
    // OnlyShowIn / NotShowIn would leave it out. Hidden still wins.
    let forced = truthy("X-XFCE-Autostart-Override");
    let is_superseded_switcher = id.eq_ignore_ascii_case("ctrl-shift-layout.desktop")
        || exec.as_ref().ok().and_then(|argv| argv.first()).and_then(|p| Path::new(p).file_name()).and_then(|n| n.to_str()).is_some_and(|b| b == "ctrl-shift-layout");
    let skip = if keys.is_empty() {
        Some("empty file")
    } else if truthy("Hidden") {
        Some("hidden")
    } else if is_superseded_switcher {
        Some("superseded by built-in layout switcher")
    } else if matches!(text("Type"), t if !t.is_empty() && t != "Application") {
        Some("not an application")
    } else if text("X-GNOME-Autostart-enabled") == "false" {
        Some("switched off")
    } else if !matches!(text("RunHook"), "" | "0") {
        Some("not a sign-in entry")
    } else if !forced && keys.contains_key("OnlyShowIn") && !lists_us("OnlyShowIn") {
        Some("for other desktops")
    } else if !forced && lists_us("NotShowIn") {
        Some("not for this desktop")
    } else if !text("TryExec").is_empty()
        && find_program(&unescape_value(text("TryExec")), dirs).is_none()
    {
        Some("TryExec not found")
    } else {
        match &exec {
            Err(_) => Some("bad Exec"),
            Ok(argv) if find_program(&argv[0], dirs).is_none() => Some("program not found"),
            Ok(_) => None,
        }
    };
    entry.argv = exec.unwrap_or_default();
    if let Some(why) = skip {
        entry.decision = Decision::Skip(why);
    }
    entry
}

/// Scan `folders` (most important first). The first file of a name wins, even when it only says
/// `Hidden=true`. Entries come back sorted by file name.
pub fn scan_autostart(
    folders: &[PathBuf],
    desktops: &[String],
    program_dirs: &[PathBuf],
) -> Vec<AutostartEntry> {
    let mut chosen: BTreeMap<String, PathBuf> = BTreeMap::new();
    for folder in folders {
        for e in fs::read_dir(folder).into_iter().flatten().flatten() {
            if let Some(id) = e.file_name().to_str().filter(|n| n.ends_with(".desktop")) {
                chosen.entry(id.to_string()).or_insert_with(|| e.path());
            }
        }
    }
    chosen
        .iter()
        .map(|(id, file)| evaluate(id, file, desktops, program_dirs))
        .collect()
}

/// Power managers of other desktops. They take the power key and lid inhibitors and act on their
/// own settings, so they never run beside `nfua-power`.
const LEGACY_POWER_MANAGERS: &[&str] = &[
    "xfce4-power-manager",
    "mate-power-manager",
    "gnome-power-manager",
    "lxqt-powermanagement",
    "org_kde_powerdevil",
    "powerdevil",
];

/// Skip autostart entries that would compete with a native service of this session.
pub fn suppress_superseded(entries: &mut [AutostartEntry], native_power: bool) {
    for e in entries {
        let bin = base_name(&e.argv);
        if native_power
            && e.decision == Decision::Run
            && bin.as_deref().is_some_and(|b| LEGACY_POWER_MANAGERS.contains(&b))
        {
            e.decision = Decision::Skip("superseded by nfua-power");
        }
    }
}

// ------------------------------------------------------------------------------ core services

/// Shell services in start order (the window manager comes first and is added separately).
const CORE: &[(&str, &str)] = &[
    ("nfua-desktop", "nfua-desktop"),
    ("nfua-taskbar", "nfua-taskbar --daemon"),
    ("nfua-actioncenter", "nfua-actioncenter --daemon"),
    ("nfua-startmenu", "nfua-startmenu --daemon"),
    ("nfua-searchd", "nfua-searchd"),
    ("nfua-clipboard", "nfua-clipboard --daemon"),
    ("nfua-alttab", "nfua-alttab --daemon"),
    ("nfua-osd", "nfua-osd --daemon"),
    ("nfua-cad", "nfua-cad --daemon"),
    ("nfua-lockscreen", "nfua-lockscreen --daemon"),
    // Hands over to its own guarded unit and returns.
    ("nfua-power", "nfua-power --start"),
    ("nfua-polkit-agent", "nfua-polkit-agent --daemon"),
];
/// Window managers tried in order when none is configured.
const WINDOW_MANAGERS: &[&str] = &["nfua-wm", "xfwm4"];
/// Pause between SIGKILL rounds while children are still not reaped after the stop timeout.
const KILL_STEP: Duration = Duration::from_millis(250);
/// After the SIGKILL, how long a child stuck in the kernel (a hung mount or GPU driver) may hold the
/// end of the session before it is left behind and named in the log.
pub const KILL_GRACE: Duration = Duration::from_secs(5);
/// An essential service that crashed too often is tried again after this long instead of never.
pub const ESSENTIAL_RETRY: Duration = Duration::from_secs(300);
/// Starts and hands over to its own guarded unit, then returns: a one-shot starter.
const ONE_SHOT_STARTERS: &[&str] = &["nfua-power"];
/// Name of the window manager service.
pub const WM: &str = "window-manager";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Waiting,
    Running,
    /// Crashed; starts again at the given time.
    Backoff(Instant),
    /// Ended by itself without an error, or was told to stop.
    Stopped,
    /// Crashed too often.
    Failed,
    Missing,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Backoff(_) => "backoff",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Missing => "missing",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Service {
    pub name: String,
    pub argv: Vec<String>,
    pub restart: Restart,
    pub state: State,
    pub pid: i32,
    /// Crashes in a row.
    pub crashes: u32,
    pub restarts: u32,
    pub last_exit: Option<String>,
    started: Option<Instant>,
}

impl Service {
    fn new(name: &str, argv: Vec<String>, restart: Restart) -> Self {
        Self {
            name: name.into(),
            argv,
            restart,
            state: State::Waiting,
            pid: 0,
            crashes: 0,
            restarts: 0,
            last_exit: None,
            started: None,
        }
    }
}

/// Essential CORE services that MUST stay running even if an autostart entry is masked.
const ESSENTIAL_CORE: &[&str] = &[
    "nfua-desktop",
    "nfua-taskbar",
    "nfua-lockscreen",
    "nfua-power",
    "nfua-polkit-agent",
];

pub fn is_essential_service(name: &str) -> bool {
    name == WM || ESSENTIAL_CORE.contains(&name)
}

/// True when `name` is one of the built-in `CORE` services or the window manager.
pub fn is_core_service(name: &str) -> bool {
    name == WM || CORE.iter().any(|(n, _)| *n == name)
}

/// Lookup directories for `CORE` binaries: strictly `/usr/bin` on system-packaged installs,
/// falling back to `fallback` for local developer checkouts and tests.
pub fn core_program_dirs(install: paths::InstallKind, fallback: &[PathBuf]) -> Vec<PathBuf> {
    if install == paths::InstallKind::System {
        vec![PathBuf::from("/usr/bin")]
    } else {
        fallback.to_vec()
    }
}

fn autostart_desktop_disables(path: &Path) -> Option<&'static str> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return None;
    };
    if !meta.file_type().is_symlink() && !meta.is_file() {
        return None;
    }
    let keys = desktop_group(&fs::read_to_string(path).unwrap_or_default());
    let truthy = |k: &str| keys.get(k).is_some_and(|v| matches!(v.as_str(), "true" | "1"));
    if keys.is_empty() {
        Some("empty file")
    } else if truthy("Hidden") {
        Some("hidden")
    } else if keys.get("X-GNOME-Autostart-enabled").is_some_and(|v| v == "false") {
        Some("switched off")
    } else {
        None
    }
}

fn candidate_desktop_ids(service_name: &str) -> Vec<String> {
    let mut ids = vec![format!("{service_name}.desktop")];
    if service_name == "nfua-searchd" {
        ids.push("nfua-search-service.desktop".to_string());
    }
    ids
}

fn autostart_disabled_in(
    user_autostart: &Path,
    service_name: &str,
    service_bin: Option<&str>,
) -> Option<&'static str> {
    for id in candidate_desktop_ids(service_name) {
        if let Some(why) = autostart_desktop_disables(&user_autostart.join(id)) {
            return Some(why);
        }
    }
    let bin = service_bin?;
    let Ok(rd) = fs::read_dir(user_autostart) else {
        return None;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if !p.extension().is_some_and(|e| e == "desktop") {
            continue;
        }
        let Some(why) = autostart_desktop_disables(&p) else {
            continue;
        };
        let keys = desktop_group(&fs::read_to_string(&p).unwrap_or_default());
        let exec_bin = keys
            .get("Exec")
            .and_then(|e| parse_exec(e, "", &p).ok())
            .and_then(|argv| base_name(&argv));
        if exec_bin.as_deref() == Some(bin) {
            return Some(why);
        }
    }
    None
}

fn systemd_user_unit_active(unit: &str) -> bool {
    if paths::in_test() {
        return env::var("NFUA_SESSION_TEST_ACTIVE_UNITS")
            .ok()
            .is_some_and(|v| v.split(',').any(|u| u.trim() == unit));
    }
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "show", unit, "-p", "LoadState", "-p", "ActiveState", "-p", "UnitFileState", "--value"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let end = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    return false;
                }
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = io::Read::read_to_string(&mut stdout, &mut out);
                }
                let lines: Vec<&str> = out.lines().map(str::trim).collect();
                let load = lines.first().copied().unwrap_or("");
                let active = lines.get(1).copied().unwrap_or("");
                let unit_file = lines.get(2).copied().unwrap_or("");
                return unit_counts_as_running(load, active, unit_file);
            }
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// A user unit that runs or is about to: active, or enabled and not yet started. An enabled unit
/// that failed does not count, or the service would be missing from the session.
pub fn unit_counts_as_running(load: &str, active: &str, unit_file: &str) -> bool {
    load == "loaded"
        && (matches!(active, "active" | "activating" | "reloading")
            || (unit_file.starts_with("enabled") && matches!(active, "inactive" | "")))
}

/// Skip non-essential optional services disabled via `~/.config/autostart/*.desktop`
/// (e.g. `nfua-startup --profile apply low-ram`) or already managed by systemd user units
/// (specifically avoiding `nfua-searchd` / `nfua-search.service` double-spawn race).
pub fn apply_optional_service_skips(
    services: &mut [Service],
    overrides: &[ServiceOverride],
    user_autostart: &Path,
    unit_active: &dyn Fn(&str) -> bool,
) {
    for s in services {
        if is_essential_service(&s.name) || s.state != State::Waiting {
            continue;
        }
        if overrides.iter().any(|o| o.name == s.name && o.enabled) {
            continue;
        }
        if s.name == "nfua-searchd" && unit_active("nfua-search.service") {
            s.state = State::Stopped;
            s.last_exit = Some("systemd nfua-search.service active".into());
            continue;
        }
        let bin = base_name(&s.argv);
        if let Some(why) = autostart_disabled_in(user_autostart, &s.name, bin.as_deref()) {
            s.state = State::Stopped;
            s.last_exit = Some(format!("autostart {why}"));
        }
    }
}

/// The ordered service list for these settings. Not installed services are kept as `Missing`.
pub fn build_services(cfg: &SessionConfig, dirs: &[PathBuf]) -> Vec<Service> {
    let wm_argv = match cfg.text("window_manager").trim() {
        "" => WINDOW_MANAGERS
            .iter()
            .find(|w| find_program(w, dirs).is_some())
            .or(WINDOW_MANAGERS.first())
            .map(|w| vec![(*w).to_string()])
            .unwrap_or_default(),
        own => split_command(own).unwrap_or_default(),
    };
    let mut list = vec![Service::new(WM, wm_argv, default_restart(WM))];
    for (name, command) in CORE {
        let argv = command.split(' ').map(str::to_string).collect();
        list.push(Service::new(name, argv, default_restart(name)));
    }
    for o in &cfg.services {
        let argv = o.command.as_deref().and_then(|c| split_command(c).ok());
        match list.iter_mut().find(|s| s.name == o.name) {
            Some(s) => {
                s.argv = argv.unwrap_or_else(|| std::mem::take(&mut s.argv));
                s.restart = o.restart.unwrap_or(s.restart);
            }
            None => {
                if let Some(argv) = argv {
                    list.push(Service::new(&o.name, argv, o.restart.unwrap_or(Restart::OnFailure)));
                }
            }
        }
    }
    list.retain(|s| !cfg.services.iter().any(|o| o.name == s.name && !o.enabled));
    let core_dirs = core_program_dirs(paths::install_kind(), dirs);
    for s in &mut list {
        let lookup = if is_core_service(&s.name) {
            core_dirs.as_slice()
        } else {
            dirs
        };
        if s.argv.first().and_then(|p| find_program(p, lookup)).is_none() {
            s.state = State::Missing;
        }
    }
    list
}

/// Restart policy of a built-in service. The window manager and the shell daemons run in the
/// foreground for the whole session, so any end of theirs (exit code 0 or a polite signal too) is
/// followed by a restart with the crash back-off; one-shot starters only on failure.
pub fn default_restart(name: &str) -> Restart {
    if ONE_SHOT_STARTERS.contains(&name) {
        Restart::OnFailure
    } else {
        Restart::Always
    }
}

/// Pause before start number `crashes` (1 = first crash): doubles every time up to `cap`.
pub fn backoff_delay(crashes: u32, base: Duration, cap: Duration) -> Duration {
    base.saturating_mul(1u32.checked_shl(crashes.saturating_sub(1)).unwrap_or(u32::MAX))
        .min(cap)
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    fn from_wait(status: i32) -> Self {
        if libc::WIFSIGNALED(status) {
            Self::Signal(libc::WTERMSIG(status))
        } else {
            Self::Code(libc::WEXITSTATUS(status))
        }
    }

    /// Exit code 0 or a polite signal: somebody stopped it on purpose.
    fn is_clean(self) -> bool {
        matches!(
            self,
            Self::Code(0) | Self::Signal(libc::SIGTERM | libc::SIGINT | libc::SIGHUP)
        )
    }

    fn text(self) -> String {
        match self {
            Self::Code(c) => format!("exit code {c}"),
            Self::Signal(s) => format!("signal {s}"),
        }
    }
}

/// Collect every finished child (never blocks).
pub fn reap_children() -> Vec<(i32, Exit)> {
    let mut out = Vec::new();
    loop {
        let mut status = 0;
        // SAFETY: plain waitpid with a valid status pointer.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            return out;
        }
        out.push((pid, Exit::from_wait(status)));
    }
}

/// Signal the whole process group of a child that was not reaped yet.
fn signal_group(pid: i32, sig: i32) {
    if pid > 1 {
        // SAFETY: the group leader is our own unreaped child, so its id cannot be reused.
        unsafe { libc::kill(-pid, sig) };
    }
}

/// Where the end of the session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Programs, autostart entries and the shell services are asked to end.
    Others,
    /// They are gone; the restart or power-off is being requested while the services it may
    /// need (the polkit agent for a password prompt) and the window manager still run.
    Power,
    /// The rest is asked to end, the window manager last.
    Last { wm_signalled: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    /// The window manager runs; the rest starts when it is ready or at the deadline.
    WaitWm(Instant),
    /// Services run; autostart follows at the given time.
    WaitAutostart(Instant),
    Up,
    /// `kill_at`: SIGKILL for whatever the current step waits for; `killed`: that SIGKILL went out.
    Stopping { kill_at: Instant, step: Stop, killed: bool },
}

/// All children of the session.
pub struct Supervisor {
    pub services: Vec<Service>,
    pub autostart: Vec<AutostartEntry>,
    /// Autostart and hotkey programs still running: pid and what it is.
    apps: BTreeMap<i32, String>,
    /// Programs that are killed when they run longer than this.
    app_deadlines: BTreeMap<i32, Instant>,
    dirs: Vec<PathBuf>,
    phase: Phase,
    base: Duration,
    cap: Duration,
    limit: u32,
    stable: Duration,
    wm_wait: Duration,
    autostart_delay: Duration,
    stop_wait: Duration,
    /// The D-Bus / systemd activation environment is still being updated: the shell services
    /// (which may start D-Bus services on demand) wait for it, the window manager does not.
    env_pending: bool,
    /// Services kept through the [`Stop::Others`] step for the power request.
    hold: Vec<String>,
    /// Orphaned descendants are ours ([`become_subreaper`]); the teardown ends them too.
    reaper: bool,
    /// Adopted processes stuck in the kernel after SIGKILL, no longer waited for.
    ignored: HashSet<i32>,
}

/// How often the window manager's readiness is looked up when no X event wakes the loop first.
pub const WM_POLL_STEP: Duration = Duration::from_millis(50);

/// The shell services start once the window manager is ready (or its wait is over) and the
/// activation environment is in place, whichever comes last.
pub fn services_due(now: Instant, wm_deadline: Instant, wm_ready: bool, env_pending: bool) -> bool {
    !env_pending && (wm_ready || now >= wm_deadline)
}

impl Supervisor {
    /// Supervisor without services (hotkey programs only).
    pub fn new(cfg: &SessionConfig) -> Self {
        Self {
            services: Vec::new(),
            autostart: Vec::new(),
            apps: BTreeMap::new(),
            app_deadlines: BTreeMap::new(),
            dirs: program_dirs(),
            phase: Phase::Idle,
            base: cfg.millis("restart_base_ms"),
            cap: cfg.millis("restart_cap_ms"),
            limit: cfg.int("restart_limit") as u32,
            stable: cfg.millis("stable_after_ms"),
            wm_wait: cfg.millis("wm_wait_ms"),
            autostart_delay: cfg.millis("autostart_delay_ms"),
            stop_wait: cfg.millis("shutdown_timeout_ms"),
            env_pending: false,
            hold: Vec::new(),
            reaper: false,
            ignored: HashSet::new(),
        }
    }

    /// Take over orphaned descendants (see [`become_subreaper`]).
    pub fn adopt_orphans(&mut self) {
        match become_subreaper() {
            Ok(()) => self.reaper = true,
            Err(e) => crate::log(&format!("cannot adopt orphaned programs: {e}")),
        }
    }

    /// Load services and autostart entries and start the window manager.
    pub fn start(&mut self, cfg: &SessionConfig, desktops: &[String], now: Instant) {
        self.services = build_services(cfg, &self.dirs);
        let user_autostart = paths::xdg_base(paths::XdgKind::Config).join("autostart");
        apply_optional_service_skips(
            &mut self.services,
            &cfg.services,
            &user_autostart,
            &systemd_user_unit_active,
        );
        if cfg.flag("autostart") {
            self.autostart = scan_autostart(&autostart_dirs(), desktops, &self.dirs);
            // The shell's own services have autostart files for other sessions, too.
            let core: HashSet<String> = self
                .services
                .iter()
                .filter(|s| s.state != State::Missing)
                .filter_map(|s| base_name(&s.argv))
                .collect();
            for e in &mut self.autostart {
                if e.decision == Decision::Run && base_name(&e.argv).is_some_and(|b| core.contains(&b)) {
                    e.decision = Decision::Skip("core service");
                }
            }
            let native_power = self.services.iter().any(|s| s.name == "nfua-power" && s.state != State::Missing);
            suppress_superseded(&mut self.autostart, native_power);
        }
        self.launch(0, now);
        let wait = if self.services.first().is_some_and(|s| s.state == State::Running) {
            self.wm_wait
        } else {
            Duration::ZERO
        };
        self.phase = Phase::WaitWm(now + wait);
    }

    /// Start a program for a hotkey.
    pub fn run_app(&mut self, argv: &[String]) -> io::Result<i32> {
        let pid = spawn(argv, &self.dirs, None)?;
        self.apps.insert(pid, argv.first().cloned().unwrap_or_default());
        Ok(pid)
    }

    /// Start a helper that is killed (with its process group) when it runs longer than `limit`.
    pub fn run_app_bounded(&mut self, argv: &[String], limit: Duration, now: Instant) -> io::Result<i32> {
        let pid = self.run_app(argv)?;
        self.app_deadlines.insert(pid, now + limit);
        Ok(pid)
    }

    /// The program started with this pid is still running.
    pub fn app_running(&self, pid: i32) -> bool {
        self.apps.contains_key(&pid)
    }

    fn launch(&mut self, i: usize, now: Instant) {
        let Some(s) = self.services.get_mut(i) else { return };
        if !matches!(s.state, State::Waiting | State::Backoff(_)) {
            return;
        }
        let core_dirs = core_program_dirs(paths::install_kind(), &self.dirs);
        let lookup = if is_core_service(&s.name) {
            core_dirs.as_slice()
        } else {
            self.dirs.as_slice()
        };
        match spawn(&s.argv, lookup, None) {
            Ok(pid) => {
                s.pid = pid;
                s.state = State::Running;
                s.started = Some(now);
            }
            Err(e) => {
                crate::log(&format!("{}: {e}", s.name));
                s.last_exit = Some(e.to_string());
                self.crashed(i, now);
            }
        }
    }

    fn crashed(&mut self, i: usize, now: Instant) {
        let s = &mut self.services[i];
        s.crashes += 1;
        if self.limit != 0 && s.crashes > self.limit {
            if is_essential_service(&s.name) {
                // The session cannot do without it: never give up, only slow down.
                s.state = State::Backoff(now + ESSENTIAL_RETRY.max(self.cap));
                crate::log(&format!(
                    "{}: {} crashes in a row, trying again in {} s",
                    s.name,
                    s.crashes,
                    ESSENTIAL_RETRY.max(self.cap).as_secs()
                ));
            } else {
                s.state = State::Failed;
                crate::log(&format!("{}: gave up after {} crashes in a row", s.name, s.crashes));
            }
        } else {
            s.state = State::Backoff(now + backoff_delay(s.crashes, self.base, self.cap));
        }
    }

    /// Start a service again by hand (also one that failed or stopped), with a fresh crash count.
    pub fn restart_service(&mut self, name: &str, now: Instant) -> Result<String, String> {
        if self.stopping() {
            return Err("the session is ending".into());
        }
        let i = self
            .services
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| format!("no service {name:?}"))?;
        let s = &mut self.services[i];
        match s.state {
            State::Running => return Err(format!("{name} is running (pid {})", s.pid)),
            State::Missing => return Err(format!("{name} is not installed")),
            _ => {}
        }
        s.crashes = 0;
        s.state = State::Waiting;
        self.launch(i, now);
        let s = &self.services[i];
        Ok(format!("{name}: {}", s.state.name()))
    }

    /// Book a finished child.
    pub fn on_exit(&mut self, pid: i32, exit: Exit, now: Instant) {
        self.app_deadlines.remove(&pid);
        if self.apps.remove(&pid).is_some() {
            return;
        }
        let Some(i) = self.services.iter().position(|s| s.pid == pid) else { return };
        let s = &mut self.services[i];
        s.pid = 0;
        s.last_exit = Some(exit.text());
        if s.started.take().is_some_and(|t| now.duration_since(t) >= self.stable) {
            s.crashes = 0;
        }
        let again = match s.restart {
            Restart::Always => true,
            Restart::OnFailure => !exit.is_clean(),
            Restart::Never => false,
        };
        if matches!(self.phase, Phase::Stopping { .. }) || !again {
            s.state = State::Stopped;
            return;
        }
        crate::log(&format!("{}: ended with {}", s.name, exit.text()));
        self.crashed(i, now);
    }

    /// Hold (or release) the shell services until the activation environment is updated.
    pub fn set_env_pending(&mut self, pending: bool) {
        self.env_pending = pending;
    }

    pub fn waiting_for_wm(&self) -> bool {
        matches!(self.phase, Phase::WaitWm(_))
    }

    /// Orphaned descendants we adopted (not in the ledger), when we are their reaper.
    fn adopted(&self) -> Vec<i32> {
        if !self.reaper {
            return Vec::new();
        }
        // SAFETY: getpid cannot fail.
        let me = unsafe { libc::getpid() };
        let mut known: HashSet<i32> = self.apps.keys().copied().collect();
        known.extend(self.ignored.iter().copied());
        known.extend(self.services.iter().filter(|s| s.pid != 0).map(|s| s.pid));
        children_in(Path::new("/proc"), me).into_iter().filter(|p| !known.contains(p)).collect()
    }

    /// Something other than the held services and the window manager still runs.
    fn others_left(&self, adopted: &[i32]) -> bool {
        !self.apps.is_empty()
            || !adopted.is_empty()
            || self.services.iter().any(|s| s.pid != 0 && s.name != WM && !self.hold.contains(&s.name))
    }

    /// Do whatever is due. `wm_ready` ends the wait for the window manager early.
    pub fn tick(&mut self, now: Instant, wm_ready: bool) {
        for i in 0..self.services.len() {
            if matches!(self.services[i].state, State::Backoff(at) if at <= now) && !self.stopping() {
                self.services[i].restarts += 1;
                self.launch(i, now);
            }
        }
        let late: Vec<i32> = self.app_deadlines.iter().filter(|(_, &at)| at <= now).map(|(&p, _)| p).collect();
        for pid in late {
            crate::log(&format!("{}: took too long, ended", self.apps.get(&pid).map_or("helper", String::as_str)));
            // Unreaped child: the id cannot be reused yet.
            signal_group(pid, libc::SIGKILL);
            self.app_deadlines.remove(&pid);
        }
        match self.phase {
            Phase::WaitWm(deadline) if services_due(now, deadline, wm_ready, self.env_pending) => {
                // Independent daemons: all are spawned back to back in start order, none waits
                // for another (each finds its own peers over D-Bus / X11 when it needs them).
                for i in 1..self.services.len() {
                    self.launch(i, now);
                }
                self.phase = Phase::WaitAutostart(now + self.autostart_delay);
            }
            Phase::WaitAutostart(at) if now >= at => {
                let due: Vec<AutostartEntry> = self
                    .autostart
                    .iter()
                    .filter(|e| e.decision == Decision::Run)
                    .cloned()
                    .collect();
                for e in due {
                    match spawn(&e.argv, &self.dirs, e.cwd.as_deref()) {
                        Ok(pid) => {
                            self.apps.insert(pid, e.id);
                        }
                        Err(err) => crate::log(&format!("autostart {}: {err}", e.id)),
                    }
                }
                self.phase = Phase::Up;
            }
            Phase::Stopping { kill_at, step, killed } => self.tick_stop(now, kill_at, step, killed),
            _ => {}
        }
    }

    fn tick_stop(&mut self, now: Instant, kill_at: Instant, step: Stop, killed: bool) {
        let adopted = self.adopted();
        match step {
            Stop::Others => {
                if self.others_left(&adopted) {
                    if killed && now >= kill_at + KILL_GRACE {
                        let hold = self.hold.clone();
                        self.leave_stuck(&adopted, |s| s.name != WM && !hold.contains(&s.name));
                    } else {
                        if now >= kill_at {
                            // Again on every step: a dying parent hands its children over to us.
                            self.signal_others(libc::SIGKILL, &adopted);
                            self.phase = Phase::Stopping { kill_at, step, killed: true };
                        }
                        return;
                    }
                }
                if self.hold.is_empty() {
                    self.enter_last(now);
                } else {
                    self.phase = Phase::Stopping { kill_at: now + self.stop_wait, step: Stop::Power, killed: false };
                }
            }
            // Waits for [`Self::power_done`].
            Stop::Power => {}
            Stop::Last { wm_signalled } => {
                if self.all_gone_now(&adopted) {
                    return;
                }
                if now >= kill_at {
                    if killed && now >= kill_at + KILL_GRACE {
                        self.leave_stuck(&adopted, |_| true);
                    } else {
                        self.signal_all(libc::SIGKILL, |_| true);
                        adopted.iter().for_each(|&p| signal_pid(p, libc::SIGKILL));
                        self.phase = Phase::Stopping { kill_at, step, killed: true };
                    }
                    return;
                }
                let rest_left = !adopted.is_empty()
                    || !self.apps.is_empty()
                    || self.services.iter().any(|s| s.pid != 0 && s.name != WM);
                if !wm_signalled && !rest_left {
                    self.signal_all(libc::SIGTERM, |name| name == WM);
                    self.phase = Phase::Stopping { kill_at, step: Stop::Last { wm_signalled: true }, killed };
                }
            }
        }
    }

    /// The last step: the held services (and anything adopted meanwhile) are asked to end, then the
    /// window manager once they are gone.
    fn enter_last(&mut self, now: Instant) {
        let kill_at = now + self.stop_wait;
        let step = Stop::Last { wm_signalled: false };
        self.phase = Phase::Stopping { kill_at, step, killed: false };
        let hold = self.hold.clone();
        self.signal_all(libc::SIGTERM, |name| name != WM && hold.iter().any(|h| h == name));
        self.adopted().iter().for_each(|&p| signal_pid(p, libc::SIGTERM));
        self.tick_stop(now, kill_at, step, false);
    }

    /// Log what is stuck in the kernel and stop waiting for it.
    fn leave_stuck(&mut self, adopted: &[i32], pick: impl Fn(&Service) -> bool) {
        let mut stuck: Vec<String> = self
            .services
            .iter()
            .filter(|s| s.pid != 0 && pick(s))
            .map(|s| format!("{} ({})", s.name, s.pid))
            .collect();
        stuck.extend(self.apps.iter().map(|(p, n)| format!("{n} ({p})")));
        stuck.extend(adopted.iter().map(|p| format!("pid {p}")));
        crate::log(&format!("left behind after SIGKILL: {}", stuck.join(", ")));
        for s in self.services.iter_mut().filter(|s| s.pid != 0 && pick(s)) {
            s.pid = 0;
            s.state = State::Stopped;
            s.last_exit = Some("stuck after SIGKILL".into());
        }
        self.apps.clear();
        self.app_deadlines.clear();
        self.ignored.extend(adopted.iter().copied());
    }

    /// The restart or power-off may be requested now (the step after the programs are gone).
    pub fn power_due(&self) -> bool {
        matches!(self.phase, Phase::Stopping { step: Stop::Power, .. })
    }

    /// The power request is over (done, refused or timed out): end the rest.
    pub fn power_done(&mut self, now: Instant) {
        if self.power_due() {
            self.enter_last(now);
        }
    }

    /// When [`Self::tick`] has to run next.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let phase = match self.phase {
            // The readiness of the window manager is looked up in short steps.
            // An X PropertyNotify on the root window usually wakes the loop much earlier.
            Phase::WaitWm(at) => Some(at.max(now).min(now + WM_POLL_STEP)),
            Phase::WaitAutostart(at) => Some(at),
            Phase::Stopping { step: Stop::Power, .. } => None,
            // Every exit (adopted processes included) comes as SIGCHLD through the signal pipe. After
            // the SIGKILL a slow step repeats it for processes handed over to us meanwhile, until a
            // child stuck in the kernel is given up at the end of the grace period.
            Phase::Stopping { kill_at, killed, .. } => Some(if killed {
                (now + KILL_STEP).min(kill_at + KILL_GRACE).max(now + Duration::from_millis(10))
            } else {
                kill_at.max(now + KILL_STEP)
            }),
            Phase::Idle | Phase::Up => None,
        };
        self.services
            .iter()
            .filter_map(|s| match s.state {
                State::Backoff(at) if !self.stopping() => Some(at),
                _ => None,
            })
            .chain(self.app_deadlines.values().copied())
            .chain(phase)
            .min()
    }

    fn signal_all(&self, sig: i32, pick: impl Fn(&str) -> bool) {
        for s in self.services.iter().rev() {
            if s.pid != 0 && pick(&s.name) {
                signal_group(s.pid, sig);
            }
        }
        if sig == libc::SIGKILL {
            self.apps.keys().for_each(|&pid| signal_group(pid, sig));
        }
    }

    /// Signal the programs and services that end in the first step.
    fn signal_others(&self, sig: i32, adopted: &[i32]) {
        self.apps.keys().for_each(|&pid| signal_group(pid, sig));
        let hold = &self.hold;
        self.signal_all(sig, |name| name != WM && !hold.iter().any(|h| h == name));
        adopted.iter().for_each(|&p| signal_pid(p, sig));
    }

    /// Ask everything to end: programs and services first, the window manager last. `hold`
    /// services stay until [`Self::power_done`] (the restart or power-off request may need them).
    pub fn begin_stop(&mut self, now: Instant) {
        self.begin_stop_holding(now, &[]);
    }

    pub fn begin_stop_holding(&mut self, now: Instant, hold: &[&str]) {
        if self.stopping() {
            return;
        }
        self.hold = hold.iter().map(|h| h.to_string()).collect();
        self.phase = Phase::Stopping { kill_at: now + self.stop_wait, step: Stop::Others, killed: false };
        let adopted = self.adopted();
        self.signal_others(libc::SIGTERM, &adopted);
    }

    pub fn stopping(&self) -> bool {
        matches!(self.phase, Phase::Stopping { .. })
    }

    fn all_gone_now(&self, adopted: &[i32]) -> bool {
        self.apps.is_empty() && adopted.is_empty() && self.services.iter().all(|s| s.pid == 0)
    }

    /// Nothing of ours runs any more (or what is left is stuck in the kernel and was given up).
    pub fn all_gone(&self) -> bool {
        if self.power_due() {
            return false;
        }
        self.all_gone_now(&self.adopted())
    }

    /// `--status` section.
    pub fn status(&self) -> Value {
        let phase = match self.phase {
            Phase::Idle => "idle",
            Phase::WaitWm(_) => "waiting for the window manager",
            Phase::WaitAutostart(_) => "starting",
            Phase::Up => "up",
            Phase::Stopping { .. } => "stopping",
        };
        let services: Vec<Value> = self
            .services
            .iter()
            .map(|s| {
                let mut v = json!({
                    "name": s.name, "command": s.argv.join(" "), "state": s.state.name(),
                    "pid": s.pid, "restarts": s.restarts, "last_exit": s.last_exit,
                    "restart": match s.restart {
                        Restart::Always => "always",
                        Restart::OnFailure => "on-failure",
                        Restart::Never => "never",
                    },
                });
                v
            })
            .collect();
        let autostart: Vec<Value> = self
            .autostart
            .iter()
            .map(|e| {
                let (run, why) = match e.decision {
                    Decision::Run => (true, ""),
                    Decision::Skip(why) => (false, why),
                };
                json!({"id": e.id, "name": e.name, "run": run, "why": why, "no_display": e.no_display})
            })
            .collect();
        json!({"phase": phase, "services": services, "autostart": autostart, "apps": self.apps.len()})
    }
}

/// Signal one adopted process (not a group: it may share the group of a stranger).
fn signal_pid(pid: i32, sig: i32) {
    if pid > 1 {
        // SAFETY: an unreaped child of ours (adopted): its id cannot be reused until we reap it.
        unsafe { libc::kill(pid, sig) };
    }
}

fn base_name(argv: &[String]) -> Option<String> {
    Some(argv.first()?.rsplit('/').next()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let dir = env::temp_dir().join(format!("nfua-session-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn file(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
            p
        }
        fn program(&self, name: &str) -> PathBuf {
            let p = self.file(&format!("bin/{name}"), "#!/bin/sh\n");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn cfg(v: Value) -> SessionConfig {
        SessionConfig::from_map(v.as_object().unwrap_or(&Map::new()))
    }

    #[test]
    fn environment_files_are_read_without_a_shell() {
        let t = Tmp::new("env");
        t.file("10-a.conf", "# note\nA=one\nB = \"two words\"\nBAD-NAME=x\nDISPLAY=:0\nHOME=/x\n");
        t.file("20-b.conf", "C=$A/${B}:${NOPE:-d ${A}}:${A:+set}:${NOPE:+x}\nD='$(touch x)`y`'\nE=$$5 $ ${A\nP=/q:$PATH\nL=a\\\nb\n");
        t.file("ignored.txt", "Z=1\n");
        let env = read_environment_d(&t.0, &|n| (n == "PATH").then(|| "/bin".to_string()));
        assert_eq!(env["A"], "one");
        assert_eq!(env["B"], "two words");
        assert_eq!(env["C"], "one/two words:d one:set:");
        assert_eq!(env["D"], "$(touch x)`y`");
        assert_eq!(env["E"], "$5 $ ${A");
        assert_eq!(env["P"], "/q:/bin");
        assert_eq!(env["L"], "ab");
        assert_eq!(env.len(), 7);
    }

    #[test]
    fn environment_d_blocks_sensitive_vars_and_preserves_path() {
        let t = Tmp::new("env-sec");
        t.file(
            "10-hostile.conf",
            "LD_PRELOAD=/tmp/evil.so\n\
             XDG_CONFIG_HOME=/tmp/cfg\n\
             DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/fake\n\
             NFUA_TEST_LIVE_SESSION=1\n\
             NFUA_LOCKSCREEN_NO_LOGIND=1\n\
             XSECURELOCK_AUTH=/tmp/fake\n\
             SHELL=/tmp/sh\n\
             SESSION_MANAGER=local/fake\n\
             PATH=\n\
             SAFE_VAR=ok\n",
        );
        let env = read_environment_d(&t.0, &|_| None);
        assert_eq!(env.get("SAFE_VAR").map(String::as_str), Some("ok"));
        for blocked in [
            "LD_PRELOAD",
            "XDG_CONFIG_HOME",
            "DBUS_SYSTEM_BUS_ADDRESS",
            "NFUA_TEST_LIVE_SESSION",
            "NFUA_LOCKSCREEN_NO_LOGIND",
            "XSECURELOCK_AUTH",
            "SHELL",
            "SESSION_MANAGER",
            "PATH",
        ] {
            assert!(!env.contains_key(blocked), "{blocked} must be blocked/ignored");
        }

        // Non-empty PATH override must never strip /usr/bin or /bin.
        t.file("20-path.conf", "PATH=/opt/tools:relative\n");
        let env2 = read_environment_d(&t.0, &|_| None);
        assert_eq!(
            env2.get("PATH").map(String::as_str),
            Some("/opt/tools:/usr/bin:/bin")
        );

        // System installs pin CORE binary lookup strictly to /usr/bin.
        let fallback = vec![PathBuf::from("/tmp/fake-bin")];
        assert_eq!(
            core_program_dirs(paths::InstallKind::System, &fallback),
            vec![PathBuf::from("/usr/bin")]
        );
        assert_eq!(
            core_program_dirs(paths::InstallKind::Dev, &fallback),
            fallback
        );
    }

    #[test]
    fn exec_field_codes() {
        let f = Path::new("/x/a.desktop");
        let p = |s: &str| parse_exec(s, "My App", f).unwrap();
        assert_eq!(p("app %u --x %F %U %f"), ["app", "--x"]);
        assert_eq!(p("app --name=%c 100%% %k %i --file=%f"), ["app", "--name=My App", "100%", "/x/a.desktop", "--file="]);
        assert_eq!(p(r#""/opt/my app/run" "a\\$b" ''"#), ["/opt/my app/run", "a$b", ""]);
        assert!(parse_exec("%U", "", f).is_err());
        assert!(parse_exec("", "", f).is_err());
    }

    #[test]
    fn autostart_precedence_and_filters() {
        let t = Tmp::new("autostart");
        t.program("app");
        let bins = vec![t.0.join("bin")];
        let entry = |extra: &str| format!("[Desktop Entry]\nType=Application\nName=N\nExec=app %U\n{extra}\n[Other]\nHidden=true\n");
        for (name, extra) in [
            ("plain", ""),
            ("nodisplay", "NoDisplay=true"),
            ("only-us", "OnlyShowIn=GNOME;NFUA;"),
            ("only-other", "OnlyShowIn=GNOME;"),
            ("not-us", "NotShowIn=NFUA;"),
            ("not-other", "NotShowIn=GNOME;"),
            ("try-ok", "TryExec=app"),
            ("try-bad", "TryExec=missing-program"),
            ("off", "X-GNOME-Autostart-enabled=false"),
            ("hook", "RunHook=1"),
            ("masked", ""),
            ("revived", "Hidden=true"),
            ("nulled", ""),
        ] {
            t.file(&format!("sys/{name}.desktop"), &entry(extra));
        }
        t.file("sys/noprog.desktop", "[Desktop Entry]\nExec=missing-program\n");
        t.file("sys/readme.txt", &entry(""));
        t.file("user/masked.desktop", "[Desktop Entry]\nHidden=true\n");
        t.file("user/revived.desktop", &entry("").replace("app %U", "app --user"));
        std::os::unix::fs::symlink("/dev/null", t.0.join("user/nulled.desktop")).unwrap();

        let list = scan_autostart(&[t.0.join("user"), t.0.join("sys")], &["NFUA".to_string()], &bins);
        let run: Vec<&str> = list
            .iter()
            .filter(|e| e.decision == Decision::Run)
            .map(|e| e.id.trim_end_matches(".desktop"))
            .collect();
        assert_eq!(run, ["nodisplay", "not-other", "only-us", "plain", "revived", "try-ok"]);
        let find = |id: &str| list.iter().find(|e| e.id == format!("{id}.desktop")).unwrap();
        assert_eq!(find("revived").argv, ["app", "--user"]);
        assert!(find("nodisplay").no_display);
        assert_eq!(find("masked").decision, Decision::Skip("hidden"));
        assert_eq!(find("nulled").decision, Decision::Skip("empty file"));
        assert_eq!(find("hook").decision, Decision::Skip("not a sign-in entry"));
        assert_eq!(list.len(), 14);
    }

    #[test]
    fn service_list_order_fallback_and_overrides() {
        let t = Tmp::new("services");
        let bins = vec![t.0.join("bin")];
        t.program("xfwm4");
        t.program("nfua-taskbar");
        t.program("extra");
        let list = build_services(&cfg(json!({})), &bins);
        assert_eq!((list[0].name.as_str(), list[0].argv[0].as_str()), (WM, "xfwm4"));
        assert_eq!(list.len(), 14);
        assert_eq!(list[1].state, State::Missing);
        assert_eq!((list[2].name.as_str(), list[2].state), ("nfua-taskbar", State::Waiting));

        t.program("nfua-wm");
        let c = cfg(json!({"services": [
            {"name": "nfua-taskbar", "command": "extra --bar", "restart": "always"},
            {"name": "nfua-osd", "enabled": false},
            {"name": "own", "command": "extra"}
        ]}));
        let list = build_services(&c, &bins);
        assert_eq!(list[0].argv[0], "nfua-wm");
        assert_eq!((list[2].argv.join(" ").as_str(), list[2].restart), ("extra --bar", Restart::Always));
        assert!(!list.iter().any(|s| s.name == "nfua-osd"));
        assert_eq!(list.last().unwrap().name, "own");
    }

    #[test]
    fn empty_or_odd_commands_never_panic() {
        let dirs = [PathBuf::from("/nonexistent-nfua-bin")];
        for argv in [vec![], vec![String::new()], vec![String::new(), "x".into()], vec!["no-such-program-xyz".into()]] {
            assert!(spawn(&argv, &dirs, None).is_err(), "{argv:?}");
        }
        let mut sup = Supervisor::new(&cfg(json!({})));
        assert!(sup.run_app(&[]).is_err());
        assert!(sup.all_gone());
        // Stopping without children: a deadline that never spins.
        let now = Instant::now();
        sup.begin_stop(now);
        let at = sup.next_deadline(now + Duration::from_secs(60)).unwrap();
        assert!(at >= now + Duration::from_secs(60) + KILL_STEP);
    }

    #[test]
    fn hostile_environment_and_desktop_files() {
        let t = Tmp::new("hostile");
        t.file("a.conf", "=x\n=\nX=${\nY=${A:-${B:-${C\nZ=$\nW=\"\\\nV=${A:?boom}\n\u{0}=1\n");
        let env = read_environment_d(&t.0, &|_| None);
        assert_eq!(env.get("X").map(String::as_str), Some("${"));
        assert!(env.contains_key("Y") && env.contains_key("Z"));
        // A trailing backslash joins the next line, as in a shell.
        assert!(!env.contains_key("V") && env["W"].contains("V="));
        // Garbage desktop files are skipped, not fatal.
        t.file("auto/bin.desktop", "\u{0}\u{ff}[Desktop Entry]\nExec=\"unclosed\n");
        t.file("auto/empty-exec.desktop", "[Desktop Entry]\nExec=%U %f\n");
        t.file("auto/backslash.desktop", "[Desktop Entry]\nExec=a\\\n");
        let list = scan_autostart(&[t.0.join("auto")], &[], &[]);
        assert_eq!(list.len(), 3);
        assert!(list.iter().all(|e| e.decision != Decision::Run));
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let ms = Duration::from_millis;
        let d = |n| backoff_delay(n, ms(500), ms(30_000));
        assert_eq!((d(1), d(2), d(3), d(7)), (ms(500), ms(1000), ms(2000), ms(30_000)));
        assert_eq!(d(u32::MAX), ms(30_000));
    }

    #[test]
    fn crash_policy() {
        let c = cfg(json!({"restart_limit": 2, "restart_base_ms": 100, "stable_after_ms": 1000}));
        let mut sup = Supervisor::new(&c);
        let now = Instant::now();
        let arm = |sup: &mut Supervisor, at| {
            sup.services[0].pid = 4_000_000;
            sup.services[0].state = State::Running;
            sup.services[0].started = Some(at);
        };
        sup.services = vec![Service::new("x", vec!["x".into()], Restart::OnFailure)];
        sup.phase = Phase::Up;

        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Signal(libc::SIGSEGV), now);
        assert_eq!(sup.services[0].state, State::Backoff(now + Duration::from_millis(100)));
        assert_eq!(sup.next_deadline(now), Some(now + Duration::from_millis(100)));
        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Code(1), now);
        assert_eq!(sup.services[0].state, State::Backoff(now + Duration::from_millis(200)));
        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Code(1), now);
        assert_eq!(sup.services[0].state, State::Failed);

        // A long run clears the count.
        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Code(1), now + Duration::from_secs(2));
        assert_eq!(sup.services[0].crashes, 1);
        // A polite end is not a crash.
        for exit in [Exit::Code(0), Exit::Signal(libc::SIGTERM)] {
            arm(&mut sup, now);
            sup.on_exit(4_000_000, exit, now);
            assert_eq!(sup.services[0].state, State::Stopped);
        }
        sup.services[0].restart = Restart::Always;
        arm(&mut sup, now);
        sup.on_exit(4_000_000, Exit::Code(0), now);
        assert!(matches!(sup.services[0].state, State::Backoff(_)));
    }

    fn missing(name: &str) -> Service {
        let mut s = Service::new(name, vec![name.into()], Restart::OnFailure);
        s.state = State::Missing;
        s
    }

    #[test]
    fn services_gate_waits_for_the_wm_or_its_deadline_and_the_environment() {
        let now = Instant::now();
        let later = now + Duration::from_secs(2);
        assert!(!services_due(now, later, false, false), "nothing ready yet");
        assert!(services_due(now, later, true, false), "the wm is ready: no blind wait");
        assert!(services_due(later, later, false, false), "deadline reached without a wm");
        assert!(!services_due(later, later, true, true), "environment still being updated");
    }

    #[test]
    fn startup_order_keeps_the_wm_first_and_the_core_order() {
        let tmp = Tmp::new("order");
        tmp.program("nfua-wm");
        let list = build_services(&cfg(json!({})), &[tmp.0.join("bin")]);
        assert_eq!(list[0].name, WM);
        assert_eq!(list[0].argv, vec!["nfua-wm".to_string()]);
        assert_eq!(list[0].state, State::Waiting);
        let names: Vec<&str> = list[1..].iter().map(|s| s.name.as_str()).collect();
        let core: Vec<&str> = CORE.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, core);
        assert!(list[1..].iter().all(|s| s.state == State::Missing));
    }

    #[test]
    fn wm_readiness_releases_the_services_at_once() {
        let mut sup = Supervisor::new(&cfg(json!({"wm_wait_ms": 2000, "autostart_delay_ms": 500})));
        sup.services = vec![missing(WM), missing("nfua-taskbar")];
        let now = Instant::now();
        sup.phase = Phase::WaitWm(now + Duration::from_secs(2));
        // Short poll steps while waiting, never the whole blind wait.
        assert_eq!(sup.next_deadline(now), Some(now + WM_POLL_STEP));
        sup.tick(now, false);
        assert!(sup.waiting_for_wm());
        sup.tick(now + Duration::from_millis(5), true);
        assert_eq!(sup.phase, Phase::WaitAutostart(now + Duration::from_millis(505)));
    }

    #[test]
    fn pending_environment_holds_the_services_until_it_is_done() {
        let mut sup = Supervisor::new(&cfg(json!({"autostart_delay_ms": 0})));
        sup.services = vec![missing(WM), missing("nfua-desktop")];
        let now = Instant::now();
        sup.phase = Phase::WaitWm(now);
        sup.set_env_pending(true);
        sup.tick(now + Duration::from_secs(1), true);
        assert!(sup.waiting_for_wm(), "the wm is up, but the environment is not");
        sup.set_env_pending(false);
        let t = now + Duration::from_secs(1);
        sup.tick(t, true);
        assert_eq!(sup.phase, Phase::WaitAutostart(t));
        sup.tick(t, false);
        assert_eq!(sup.phase, Phase::Up, "zero autostart delay: straight on");
    }

    #[test]
    fn wm_wait_deadline_in_the_past_never_spins() {
        let mut sup = Supervisor::new(&cfg(json!({})));
        let now = Instant::now();
        sup.phase = Phase::WaitWm(now - Duration::from_secs(1));
        assert_eq!(sup.next_deadline(now), Some(now));
    }

    #[test]
    fn optional_core_services_respect_hidden_autostart_while_essentials_stay() {
        let t = Tmp::new("hidden-core");
        let bins = vec![t.0.join("bin")];
        for (srv, _) in CORE {
            t.program(srv);
        }
        t.program("nfua-wm");
        let auto = t.0.join("autostart");
        for masked in [
            "nfua-cad.desktop",
            "nfua-osd.desktop",
            "nfua-startmenu.desktop",
            "nfua-search-service.desktop",
            // Attempting to mask essential services MUST be ignored.
            "nfua-lockscreen.desktop",
            "nfua-power.desktop",
            "nfua-taskbar.desktop",
            "nfua-desktop.desktop",
            "nfua-polkit-agent.desktop",
        ] {
            t.file(&format!("autostart/{masked}"), "[Desktop Entry]\nHidden=true\n");
        }
        let mut list = build_services(&cfg(json!({})), &bins);
        apply_optional_service_skips(&mut list, &[], &auto, &|_| false);

        let state_of = |name: &str| list.iter().find(|s| s.name == name).unwrap().state;
        assert_eq!(state_of("nfua-cad"), State::Stopped);
        assert_eq!(state_of("nfua-osd"), State::Stopped);
        assert_eq!(state_of("nfua-startmenu"), State::Stopped);
        assert_eq!(state_of("nfua-searchd"), State::Stopped);
        assert_eq!(state_of("nfua-clipboard"), State::Waiting);

        for essential in [
            WM,
            "nfua-desktop",
            "nfua-taskbar",
            "nfua-power",
            "nfua-lockscreen",
            "nfua-polkit-agent",
        ] {
            assert_eq!(state_of(essential), State::Waiting, "{essential} must stay active");
        }
    }

    #[test]
    fn nfua_searchd_skips_when_systemd_unit_is_active() {
        let t = Tmp::new("searchd-unit");
        let bins = vec![t.0.join("bin")];
        t.program("nfua-wm");
        t.program("nfua-searchd");
        t.program("nfua-taskbar");
        let mut list = build_services(&cfg(json!({})), &bins);
        apply_optional_service_skips(&mut list, &[], &t.0.join("empty-auto"), &|u| {
            u == "nfua-search.service"
        });
        assert_eq!(
            list.iter().find(|s| s.name == "nfua-searchd").unwrap().state,
            State::Stopped
        );
        assert_eq!(
            list.iter().find(|s| s.name == "nfua-taskbar").unwrap().state,
            State::Waiting
        );
    }

    #[test]
    fn legacy_ctrl_shift_layout_autostart_is_skipped_to_prevent_double_switch() {
        let t = Tmp::new("skip-ctrl-shift-layout");
        let bins = vec![t.0.join("bin")];
        let auto = t.0.join("autostart");
        t.program("ctrl-shift-layout");
        t.file(
            "autostart/ctrl-shift-layout.desktop",
            "[Desktop Entry]\nType=Application\nName=Ctrl+Shift\nExec=ctrl-shift-layout\n",
        );
        t.file(
            "autostart/custom-switcher.desktop",
            "[Desktop Entry]\nType=Application\nName=Custom\nExec=/usr/local/bin/ctrl-shift-layout\n",
        );
        let found = scan_autostart(&[auto], &["NFUA".into()], &bins);
        assert_eq!(found.len(), 2);
        for entry in found {
            assert_eq!(
                entry.decision,
                Decision::Skip("superseded by built-in layout switcher"),
                "legacy entry {} must never double-switch alongside nfua-sessiond",
                entry.id
            );
        }
    }

    #[test]
    fn automation_markers_never_come_from_environment_d() {
        let t = Tmp::new("env-agent");
        let mut text = String::from("NFUA_AGENT_READONLY=1\nNFUA_AUTOMATION=1\nKEEP=1\n");
        // Whatever automation variables this process sees are rejected as well (their names are
        // not written here: the gate only knows them by hash).
        let ambient: Vec<String> = env::vars()
            .map(|(k, _)| k)
            .filter(|k| agent_gate::is_agent_env_key(k.as_bytes()) || agent_gate::is_family_env_key(k.as_bytes()))
            .collect();
        for k in &ambient {
            text.push_str(&format!("{k}=1\n"));
        }
        t.file("10-agent.conf", &text);
        let env = read_environment_d(&t.0, &|_| None);
        assert_eq!(env.keys().collect::<Vec<_>>(), ["KEEP"], "{env:?}");
        assert!(is_automation_marker("NFUA_AGENT_READONLY") && is_automation_marker("NFUA_AUTOMATION"));
        assert!(!is_automation_marker("NFUA_SCALE_FACTOR") && !is_automation_marker("PATH"));
    }

    #[test]
    fn children_start_isolated_with_a_clean_environment_and_signal_state() {
        let t = Tmp::new("isolate");
        let out = t.0.join("child.txt");
        let p = t.file(
            "bin/probe",
            &format!(
                "#!/bin/sh\nenv > '{o}.env'\nexec cat /proc/self/status > '{o}'\n",
                o = out.display()
            ),
        );
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        // A blocked signal in the spawning thread must not reach the child.
        // SAFETY: plain sigset handling on this test thread only.
        let old = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            old
        };
        let pid = spawn(&["probe".to_string()], &[t.0.join("bin")], None).unwrap();
        // SAFETY: restores this thread's own mask.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) };
        let mut status = 0;
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        let st = fs::read_to_string(&out).unwrap();
        let field = |name: &str| st.lines().find_map(|l| l.strip_prefix(name)).map(str::trim).unwrap().to_string();
        assert_eq!(u64::from_str_radix(&field("SigBlk:"), 16).unwrap(), 0, "empty signal mask");
        assert_eq!(u64::from_str_radix(&field("SigIgn:"), 16).unwrap() & (1 << (libc::SIGPIPE - 1)), 0);
        let env_text = fs::read_to_string(format!("{}.env", out.display())).unwrap();
        for line in env_text.lines() {
            let key = line.split('=').next().unwrap_or("");
            assert!(!agent_gate::is_agent_env_key(key.as_bytes()), "automation variable reached a child");
            assert!(!key.starts_with("NFUA_SHELL_APPLET"));
        }
        assert_eq!(
            env_text.lines().any(|l| l == "NFUA_AGENT_READONLY=1"),
            session_is_automation(),
            "an automation session keeps its children read-only through the neutral marker"
        );
    }

    #[test]
    fn spawned_children_lead_their_own_session() {
        let t = Tmp::new("setsid");
        let p = t.file("bin/waiter", "#!/bin/sh\nexec sleep 30\n");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        let pid = spawn(&["waiter".to_string()], &[t.0.join("bin")], None).unwrap();
        // SAFETY: plain queries on our own unreaped child.
        let (sid, pgid) = unsafe { (libc::getsid(pid), libc::getpgid(pid)) };
        signal_group(pid, libc::SIGKILL);
        let mut status = 0;
        // SAFETY: our own child.
        unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!((sid, pgid), (pid, pid));
    }

    #[test]
    fn children_are_found_through_proc_stat() {
        let t = Tmp::new("proc");
        t.file("100/stat", "100 (a b) S 42 100 100 0");
        t.file("101/stat", "101 (x) y) S 42 101 101 0");
        t.file("102/stat", "102 (other) S 7 102 102 0");
        t.file("self/stat", "1 (no) S 42 1 1 0");
        t.file("103/stat", "garbage");
        assert_eq!(children_in(&t.0, 42), [100, 101]);
        assert!(children_in(&t.0.join("missing"), 42).is_empty());
    }

    #[test]
    fn xfce_override_and_legacy_power_managers() {
        let t = Tmp::new("override");
        for p in ["app", "xfce4-power-manager"] {
            t.program(p);
        }
        let bins = vec![t.0.join("bin")];
        t.file("a/forced.desktop", "[Desktop Entry]\nExec=app\nOnlyShowIn=GNOME;\nX-XFCE-Autostart-Override=true\n");
        t.file("a/notforced.desktop", "[Desktop Entry]\nExec=app\nNotShowIn=NFUA;\nX-XFCE-Autostart-Override=true\n");
        t.file("a/hidden.desktop", "[Desktop Entry]\nExec=app\nHidden=true\nX-XFCE-Autostart-Override=true\n");
        t.file("a/plain.desktop", "[Desktop Entry]\nExec=app\nOnlyShowIn=GNOME;\n");
        t.file("a/off.desktop", "[Desktop Entry]\nExec=app\nX-GNOME-Autostart-enabled=false\n");
        t.file("a/xfpm.desktop", "[Desktop Entry]\nExec=xfce4-power-manager\nOnlyShowIn=XFCE;\n");
        let mut list = scan_autostart(&[t.0.join("a")], &["NFUA".into(), "XFCE".into()], &bins);
        let of = |list: &[AutostartEntry], id: &str| {
            list.iter().find(|e| e.id == format!("{id}.desktop")).unwrap().decision.clone()
        };
        assert_eq!(of(&list, "forced"), Decision::Run, "turned on in the previous desktop");
        assert_eq!(of(&list, "notforced"), Decision::Run);
        assert_eq!(of(&list, "hidden"), Decision::Skip("hidden"), "Hidden still wins");
        assert_eq!(of(&list, "plain"), Decision::Skip("for other desktops"));
        assert_eq!(of(&list, "off"), Decision::Skip("switched off"));
        assert_eq!(of(&list, "xfpm"), Decision::Run);
        suppress_superseded(&mut list, false);
        assert_eq!(of(&list, "xfpm"), Decision::Run, "no native power manager: left alone");
        suppress_superseded(&mut list, true);
        assert_eq!(of(&list, "xfpm"), Decision::Skip("superseded by nfua-power"));
        assert_eq!(of(&list, "forced"), Decision::Run);
    }

    #[test]
    fn failed_or_enabled_units_count_right() {
        assert!(unit_counts_as_running("loaded", "active", "enabled"));
        assert!(unit_counts_as_running("loaded", "activating", "static"));
        assert!(unit_counts_as_running("loaded", "inactive", "enabled"), "enabled, starts soon");
        assert!(!unit_counts_as_running("loaded", "failed", "enabled"), "enabled but failed");
        assert!(!unit_counts_as_running("loaded", "inactive", "disabled"));
        assert!(!unit_counts_as_running("not-found", "inactive", ""));
    }

    #[test]
    fn foreground_services_always_come_back_and_essentials_never_give_up() {
        let t = Tmp::new("always");
        t.program("nfua-wm");
        let list = build_services(&cfg(json!({})), &[t.0.join("bin")]);
        for s in &list {
            let want = if s.name == "nfua-power" {
                Restart::OnFailure
            } else {
                Restart::Always
            };
            assert_eq!(s.restart, want, "{}", s.name);
        }
        let c = cfg(json!({"restart_limit": 1, "restart_base_ms": 100, "restart_cap_ms": 1000}));
        let mut sup = Supervisor::new(&c);
        sup.phase = Phase::Up;
        sup.services = vec![
            Service::new(WM, vec!["nfua-wm".into()], Restart::Always),
            Service::new("nfua-osd", vec!["nfua-osd".into()], Restart::Always),
        ];
        let now = Instant::now();
        for (i, pid) in [(0usize, 4_000_001), (1, 4_000_002)] {
            sup.services[i].pid = pid;
            sup.services[i].state = State::Running;
            sup.services[i].started = Some(now);
        }
        // A clean end of a foreground service is a restart too.
        sup.on_exit(4_000_001, Exit::Code(0), now);
        assert_eq!(sup.services[0].state, State::Backoff(now + Duration::from_millis(100)));
        sup.services[0].pid = 4_000_001;
        sup.on_exit(4_000_001, Exit::Signal(libc::SIGTERM), now);
        assert_eq!(sup.services[0].state, State::Backoff(now + ESSENTIAL_RETRY), "slows down, never gives up");
        sup.on_exit(4_000_002, Exit::Code(1), now);
        sup.services[1].pid = 4_000_002;
        sup.on_exit(4_000_002, Exit::Code(1), now);
        assert_eq!(sup.services[1].state, State::Failed);
        // A failed service can be started again by hand (here it is not installed, so it backs off).
        sup.dirs = vec![t.0.join("empty")];
        assert!(sup.restart_service("nfua-osd", now).is_ok());
        assert_eq!(sup.services[1].crashes, 1, "a fresh count");
        assert!(sup.restart_service("nope", now).is_err());
        sup.services[1].state = State::Running;
        assert!(sup.restart_service("nfua-osd", now).is_err(), "running");
    }

    /// A real child in its own process group, booked like a service.
    fn sleeper() -> std::process::Child {
        Command::new("sleep").arg("30").process_group(0).spawn().unwrap()
    }

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn reap(child: &mut std::process::Child, sup: &mut Supervisor, now: Instant) {
        let end = Instant::now() + Duration::from_secs(5);
        while matches!(child.try_wait(), Ok(None)) {
            assert!(Instant::now() < end, "child did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        sup.on_exit(child.id() as i32, Exit::Signal(libc::SIGTERM), now);
    }

    #[test]
    fn restart_or_power_off_keeps_the_polkit_agent_until_the_request_is_done() {
        let mut sup = Supervisor::new(&cfg(json!({"shutdown_timeout_ms": 5000})));
        let (mut wm, mut agent, mut bar) = (sleeper(), sleeper(), sleeper());
        sup.services = vec![
            Service::new(WM, vec!["wm".into()], Restart::Always),
            Service::new("nfua-polkit-agent", vec!["agent".into()], Restart::Always),
            Service::new("nfua-taskbar", vec!["bar".into()], Restart::Always),
        ];
        for (s, c) in sup.services.iter_mut().zip([&wm, &agent, &bar]) {
            s.pid = c.id() as i32;
            s.state = State::Running;
        }
        sup.phase = Phase::Up;
        let now = Instant::now();
        sup.begin_stop_holding(now, &["nfua-polkit-agent"]);
        reap(&mut bar, &mut sup, now);
        assert!(alive(agent.id() as i32) && alive(wm.id() as i32));
        sup.tick(now, false);
        assert!(sup.power_due(), "the programs are gone: time for the request");
        assert!(!sup.all_gone());
        assert_eq!(sup.next_deadline(now), None, "waits for the request without waking");
        assert!(alive(agent.id() as i32), "the prompt can still be answered");
        sup.power_done(now);
        reap(&mut agent, &mut sup, now);
        assert!(alive(wm.id() as i32), "the window manager goes last");
        sup.tick(now, false);
        reap(&mut wm, &mut sup, now);
        assert!(sup.all_gone());
    }

    #[test]
    fn logout_ends_within_a_bounded_time_even_with_a_stuck_child() {
        let c = cfg(json!({"shutdown_timeout_ms": 1000}));
        let mut sup = Supervisor::new(&c);
        sup.services = vec![
            Service::new(WM, vec!["wm".into()], Restart::Always),
            Service::new("nfua-osd", vec!["osd".into()], Restart::Always),
        ];
        // Pids that never answer and never end: as good as a child stuck in the kernel.
        for (s, pid) in sup.services.iter_mut().zip([4_100_001, 4_100_002]) {
            s.pid = pid;
            s.state = State::Running;
        }
        sup.apps.insert(4_100_003, "app".into());
        sup.phase = Phase::Up;
        let t0 = Instant::now();
        sup.begin_stop(t0);
        let mut now = t0;
        let mut steps = 0;
        while !sup.all_gone() {
            steps += 1;
            assert!(steps < 1000, "never ends");
            let at = sup.next_deadline(now).expect("a deadline while stopping");
            assert!(at >= now, "deadline in the past");
            now = at.max(now + Duration::from_millis(1));
            sup.tick(now, false);
        }
        let took = now - t0;
        assert!(took <= 2 * (Duration::from_millis(1000) + KILL_GRACE) + 2 * KILL_STEP, "{took:?}");
        assert!(sup.services.iter().all(|s| s.pid == 0));
    }

    #[test]
    fn bounded_helpers_are_ended_at_their_deadline() {
        let t = Tmp::new("bounded");
        let p = t.file("bin/hang", "#!/bin/sh\nexec sleep 30\n");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        let mut sup = Supervisor::new(&cfg(json!({})));
        sup.dirs = vec![t.0.join("bin")];
        let now = Instant::now();
        let pid = sup.run_app_bounded(&["hang".to_string()], Duration::from_millis(50), now).unwrap();
        assert!(sup.app_running(pid));
        assert_eq!(sup.next_deadline(now), Some(now + Duration::from_millis(50)));
        sup.tick(now + Duration::from_millis(60), false);
        let mut status = 0;
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL);
        sup.on_exit(pid, Exit::from_wait(status), now);
        assert!(!sup.app_running(pid));
        assert_eq!(sup.next_deadline(now), None);
    }
               }
